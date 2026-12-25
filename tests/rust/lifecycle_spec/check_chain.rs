use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;
use wezterm_attention::check_chain::Bypass::{InputTooLarge, NotApplicable};
use wezterm_attention::check_chain::Stage::{
    Completed, EvidenceChanged, InvalidOutput, NotDispatched,
};
use wezterm_attention::check_chain::{
    self, DEFAULT_BUDGET, Registration, Request, Stage, validate_checks,
};
use wezterm_attention::hook_content::HookContent::{self, NotRequested};
use wezterm_attention::lifecycle::outcome::Persistence::Confirmed;
use wezterm_attention::lifecycle::{
    HookOutcome, LifecycleResult, acknowledge_activity, apply_provider_event_with_checks,
    apply_provider_event_with_outcome,
};
use wezterm_attention::observations::TurnEndStatus::{Recorded, Superseded};
use wezterm_attention::observations::{NativeCorrelation, TurnEndStatus};
use wezterm_attention::protocol::validate_record;

const SESSION: &str = "hold-session";
const HOLD_LINE: &str = "{\"hold\": true, \"answer\": \"waiting_on_own_work\"}\n";
const QUIET_LINE: &str = "{\"quiet\":true,\"answer\":\"wezpup_submitted\"}\n";
const AGENT_PROMPT: &str = "SYNTHETIC-AGENT-PROMPT";
const PEER_PROMPT: &str = "SYNTHETIC-PEER-PROMPT";
const LATE: u128 = 99_999_999_999_999_999_990;
/// Chain budget for tests that intentionally pause a check; avoids flaking under load.
const CHECK_BUDGET: Duration = Duration::from_secs(30);

fn disposition(o: &HookOutcome) -> &str {
    o.result.as_ref().unwrap().disposition.as_str()
}

fn end_status(o: &HookOutcome) -> TurnEndStatus {
    o.turn_end.as_ref().unwrap().status
}

fn tool_patch(id: &str, turn: &str) -> Value {
    json!({"tool_name": "Bash", "tool_use_id": id, "turn_id": turn})
}

fn stop_payload() -> Value {
    json!({
        "hook_event_name": "Stop",
        "session_id": SESSION,
        "last_assistant_message": "SYNTHETIC-REPLY-ONLY",
        "background_tasks": [{
            "id": "job-1",
            "type": "shell",
            "status": "running",
            "description": "SYNTHETIC-TASK-DESCRIPTION",
            "extra": {"native": true},
        }],
    })
}

fn quiet_entry(provider: &str, ev: &str, name: &str, check: &Path) -> Value {
    json!({"provider": provider, "event": ev, "kind": "quiet", "name": name, "executable": check})
}

fn overwrite_check_file(path: &Path, checks: &Value) {
    fs::write(path, json!({"schema":1, "checks":checks}).to_string()).unwrap();
}

fn general_obs(snapshot: &Value) -> &[Value] {
    snapshot["pools"]["general"]["observations"]
        .as_array()
        .unwrap()
}

fn last_end(snapshot: &Value) -> &Value {
    general_obs(snapshot)
        .iter()
        .rev()
        .find(|i| i.get("turn_end").is_some())
        .unwrap()
}

#[track_caller]
fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[track_caller]
fn assert_check(o: &HookOutcome, expected_disp: &str, expected_stage: Stage) {
    assert_eq!(disposition(o), expected_disp);
    assert_eq!(o.hold_checks[0].stage, expected_stage);
}

#[track_caller]
fn assert_tool_input(input: &Value) {
    assert_eq!(input["phase"], "before_thinking");
    assert_eq!(input["source_event"], "PreToolUse");
    assert!(input.get("prompt").is_none());
}

struct LoggingCheck {
    path: PathBuf,
    log: PathBuf,
    answer: PathBuf,
}

impl LoggingCheck {
    fn set(&self, text: &str) {
        fs::write(&self.answer, text).unwrap();
    }

    fn inputs(&self) -> Vec<Value> {
        let raw = fs::read_to_string(&self.log).unwrap_or_default();
        raw.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[track_caller]
    fn expect_inputs(&self, n: usize) -> Vec<Value> {
        let v = self.inputs();
        assert_eq!(v.len(), n);
        v
    }
}

struct HoldHarness {
    setup: Setup,
    provider: &'static str,
}

impl HoldHarness {
    fn new(provider: &'static str) -> Self {
        Self {
            setup: Setup::started(provider, SESSION),
            provider,
        }
    }

    fn scratch(&self, name: &str) -> PathBuf {
        self.setup._scratch.0.join(name)
    }

    fn script(&self, body: &str) -> PathBuf {
        let path = self.scratch(&format!("check-{}", Uuid::new_v4()));
        write_script(&path, body)
    }

    fn hold_script(&self) -> PathBuf {
        self.script(&format!("/bin/cat >/dev/null\nprintf '%s' '{HOLD_LINE}'"))
    }

    fn capturing(&self, captured: &Path, answer: &str) -> PathBuf {
        let dst = captured.display();
        self.script(&format!("/bin/cat > '{dst}'\nprintf '%s' '{answer}'"))
    }

    fn logging(&self) -> LoggingCheck {
        let log = self.scratch("check-inputs.jsonl");
        let answer = self.scratch("check-answer");
        fs::write(&answer, QUIET_LINE).unwrap();
        let (l, a) = (log.display(), answer.display());
        LoggingCheck {
            path: self.script(&format!("/bin/cat >> '{l}'\n/bin/cat '{a}'")),
            log,
            answer,
        }
    }

    fn ordered(&self, order: &Path, name: &str) -> PathBuf {
        let dst = order.display();
        self.script(&format!(
            "/bin/cat >/dev/null\necho {name} >> '{dst}'\nprintf '%s' '{QUIET_LINE}'"
        ))
    }

    fn event(&self, name: &str, patch: Value, at: u128) -> LifecycleResult {
        self.setup
            .apply(&event(self.provider, name, SESSION, patch), &mono_ns(at))
    }

    fn apply_outcome(&self, ev: &ProviderEvent, at: u128) -> HookOutcome {
        apply_provider_event_with_outcome(ev, &self.setup.env, &mono_ns(at), &self.setup.ports())
    }

    fn with_outcome(&self, name: &str, patch: Value, at: u128) -> HookOutcome {
        self.apply_outcome(&event(self.provider, name, SESSION, patch), at)
    }

    fn records(&self) -> (Value, Value) {
        let dir = self.setup.binding_dir(self.provider, SESSION);
        (
            read_json_file(dir.join("activity.json")),
            read_json_file(dir.join("lifecycle.json")),
        )
    }

    fn activity(&self) -> Value {
        read_json_file(
            self.setup
                .binding_dir(self.provider, SESSION)
                .join("activity.json"),
        )
    }

    /// Assert activity `type` and `hold_notes` (`Some(true)` = wezpup quiet, `Some(false)` = absent).
    #[track_caller]
    fn expect_act(&self, kind: &str, quiet: Option<bool>) -> Value {
        let act = self.activity();
        assert_eq!(act["type"], kind, "{act}");
        match quiet {
            Some(true) => assert_eq!(act["hold_notes"]["wezpup"]["quiet"], true, "{act}"),
            Some(false) => assert!(act.get("hold_notes").is_none(), "{act}"),
            None => {}
        }
        act
    }

    fn render(&self, mode: &str) -> String {
        super::mark_clear::plugin_reader_answer(&self.setup, mode)
    }

    fn ack(&self, event_id: &Value) -> String {
        let (addr, _) = pane_address(&self.setup.env).unwrap();
        let (root, id) = (self.setup.state_root(), event_id.as_str().unwrap());
        let unix = "00000000020000000000";
        let r = acknowledge_activity(&root, &addr, self.setup.launch_id(), id, unix).unwrap();
        r.disposition.as_str().to_owned()
    }

    fn hold_hook(&self, input: &Value, check: &Path, extra: &[&str]) -> Output {
        let flag = format!("jev={}", check.display());
        let provider = input
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("claude");
        let name = input["hook_event_name"].as_str().unwrap();
        let mut flags = vec!["--debug", "--hold-check", &flag];
        flags.extend_from_slice(extra);
        event_hook(&self.setup, provider, name, &flags, input)
    }

    #[track_caller]
    fn run_hold(&self, input: &Value, check: &Path, extra: &[&str]) -> Output {
        let output = self.hold_hook(input, check, extra);
        assert_ok(&output);
        output
    }

    fn hold_report(&self, input: &Value, check: &Path) -> Value {
        serde_json::from_slice(&self.hold_hook(input, check, &[]).stderr).unwrap()
    }

    fn cli(&self, name: &str, flags: &[&str], input: &Value) -> Output {
        event_hook(&self.setup, self.provider, name, flags, input)
    }

    fn stop_checks(
        &self,
        env: &BTreeMap<String, String>,
        stop: &ProviderEvent,
        body: &Value,
        regs: &[Registration],
        at: u128,
    ) -> HookOutcome {
        let reply = wezterm_attention::providers::reply_content(stop, body, true);
        let tasks = body["background_tasks"].as_array().map(Vec::as_slice);
        let req = Request {
            registrations: regs,
            reply: &reply,
            background_tasks: tasks,
            prompt: &NotRequested,
            budget: CHECK_BUDGET,
        };
        apply_provider_event_with_checks(stop, env, &mono_ns(at), &self.setup.ports(), &req)
    }

    /// Run a check script that pauses after draining stdin while `update` executes.
    fn paused(
        &self,
        answer: &str,
        update: impl FnOnce() + Send,
        run: impl FnOnce(&Path) -> HookOutcome,
    ) -> HookOutcome {
        let ready = self.scratch("ready");
        let released = self.scratch("released");
        let (r, rel) = (ready.display(), released.display());
        let body = format!(
            "/bin/cat >/dev/null\n: > '{r}'\nwhile [ ! -f '{rel}' ]; do :; done\nprintf '%s' '{answer}'"
        );
        let path = self.script(&body);
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let until = Instant::now() + CHECK_BUDGET;
                while !ready.exists() {
                    assert!(Instant::now() < until, "check never began");
                    thread::sleep(Duration::from_millis(2));
                }
                update();
                fs::write(&released, "").unwrap();
            });
            let outcome = run(&path);
            writer.join().unwrap();
            outcome
        })
    }

    fn paused_hold_stop(
        &self,
        env: &BTreeMap<String, String>,
        update: impl FnOnce() + Send,
    ) -> HookOutcome {
        self.paused(HOLD_LINE, update, |path| {
            let spec = [format!("jev={}", path.display())];
            let regs = check_chain::validate_registrations(&spec).unwrap();
            let body = stop_payload();
            let stop = parse_provider_event("claude", "Stop", &body, env);
            self.stop_checks(env, &stop, &body, &regs, 400)
        })
    }

    fn paused_quiet(
        &self,
        ev: &str,
        patch: Value,
        update: impl FnOnce() + Send,
        at: u128,
    ) -> HookOutcome {
        self.paused(QUIET_LINE, update, |path| self.quiet(ev, patch, path, at))
    }

    fn quiet(&self, name: &str, patch: Value, check: &Path, at: u128) -> HookOutcome {
        let spec = [format!("wezpup={}", check.display())];
        let regs = validate_checks(&[], &spec, DEFAULT_BUDGET).unwrap();
        let body = super::payload(self.provider, name, SESSION, patch);
        let ev = parse_provider_event(self.provider, name, &body, &BTreeMap::new());
        let prompt: HookContent =
            wezterm_attention::providers::prompt_content(&ev, &body, name != "Stop");
        let req = Request {
            registrations: &regs,
            reply: &NotRequested,
            background_tasks: None,
            prompt: &prompt,
            budget: CHECK_BUDGET,
        };
        apply_provider_event_with_checks(
            &ev,
            &self.setup.env,
            &mono_ns(at),
            &self.setup.ports(),
            &req,
        )
    }

    fn quiet_prompt(&self, turn: &str, text: &str, check: &Path, at: u128) -> HookOutcome {
        let patch = json!({"turn_id": turn, "prompt": text});
        self.quiet("UserPromptSubmit", patch, check, at)
    }

    fn quiet_tool(&self, id: &str, turn: &str, check: &Path, at: u128) -> HookOutcome {
        self.quiet("PreToolUse", tool_patch(id, turn), check, at)
    }

    fn quiet_stop(&self, check: &Path, at: u128) -> HookOutcome {
        self.quiet("Stop", json!({"turn_id":"driven-turn"}), check, at)
    }

    fn write_checks(&self, checks: &Value) -> PathBuf {
        let root = self.setup.state_root();
        fs::create_dir_all(&root).unwrap();
        let path = root.join("checks.json");
        overwrite_check_file(&path, checks);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn prompt_hook(&self, flags: &[&str]) -> Output {
        let budget = CHECK_BUDGET.as_millis().to_string();
        let mut args = vec!["--strict", "--check-budget-ms", &budget];
        args.extend_from_slice(flags);
        let patch = json!({"turn_id":"agent-turn", "prompt": AGENT_PROMPT});
        let body = super::payload(self.provider, "UserPromptSubmit", SESSION, patch);
        self.cli("UserPromptSubmit", &args, &body)
    }

    #[track_caller]
    fn assert_evidence_changed(&self, case: &str, outcome: &HookOutcome) {
        assert_eq!(outcome.hold_checks[0].stage, EvidenceChanged, "{case}");
        assert!(outcome.hold_checks[0].note.is_none(), "{case}");
        assert!(self.activity().get("hold_notes").is_none(), "{case}");
    }
}

#[test]
fn always_hold_keeps_running_claude_stop_out_of_checkmark() {
    let h = HoldHarness::new("claude");
    let captured = h.scratch("input.json");
    let check = h.capturing(&captured, HOLD_LINE);
    let input = stop_payload();
    assert!(h.run_hold(&input, &check, &["--strict"]).stdout.is_empty());
    let delivered: Value = read_json_file(captured);
    assert_eq!(delivered["background_tasks"], input["background_tasks"]);
    assert_eq!(delivered["reply"]["text"], input["last_assistant_message"]);
    assert_eq!(delivered["phase"], "before_turn_end");
    assert!(delivered.get("persistence").is_none() && delivered.get("transcript_path").is_none());
    let (activity, snapshot) = h.records();
    assert_eq!(activity["type"], "stop");
    let shown = h.render("held_render");
    let want =
        "raw=stop shown=thinking held=true indicator=\u{f186}  published=\u{f186}  color=#1c1730";
    assert_eq!(shown, want);
    assert!(!shown.contains('\u{f00c}'));
    assert_eq!(activity["hold_notes"]["jev"]["hold"], true);
    let end = last_end(&snapshot);
    assert_eq!(end["kind"], "response_finished");
    assert_eq!(end["turn_end"]["status"], "recorded");
    assert_eq!(end["turn_end"]["held"], true);
    assert_eq!(end["turn_end"]["hold_checks"][0]["stage"], "completed");
    assert_eq!(h.ack(&activity["event_id"]), "ignored");
    let text = snapshot.to_string() + &activity.to_string();
    assert!(!text.contains("SYNTHETIC-REPLY-ONLY"));
    assert!(!text.contains("SYNTHETIC-TASK-DESCRIPTION"));
    h.event("UserPromptSubmit", json!({}), 99_999_999_999_999_999_999);
    h.expect_act("thinking", Some(false));
}

// As of Claude Code 2.1.284, `background_tasks` lists running sub-agents by id;
// a listed child waiting on permission bypasses hold checks so its prompt stays visible.
#[test]
fn a_child_waiting_for_permission_keeps_the_hold_check_from_running() {
    for (child_event, listed, held) in [
        ("PermissionRequest", true, false),
        ("PermissionRequest", false, true),
        ("SubagentStart", true, true),
    ] {
        let case = format!("{child_event} listed={listed}");
        let h = HoldHarness::new("claude");
        let mut patch = json!({"agent_id":"child-a","agent_type":"Explore"});
        if child_event == "PermissionRequest" {
            patch["tool_name"] = json!("Bash");
        }
        h.event(child_event, patch, 300);
        let mut input = stop_payload();
        if listed {
            let task = json!({"id":"child-a","type":"subagent","status":"running"});
            input["background_tasks"].as_array_mut().unwrap().push(task);
        }
        let ran = h.scratch("ran");
        let r = ran.display();
        let check = h.script(&format!(
            "/usr/bin/touch '{r}'\n/bin/cat >/dev/null\nprintf '%s' '{HOLD_LINE}'"
        ));
        h.run_hold(&input, &check, &["--strict"]);
        assert_eq!(ran.exists(), held, "{case}");
        let (activity, snapshot) = h.records();
        assert_eq!(activity["type"], "stop", "{case}");
        assert_eq!(activity.get("hold_notes").is_some(), held, "{case}");
        let end = &last_end(&snapshot)["turn_end"];
        assert_eq!(end["held"], held, "{case}");
        if !held {
            assert_eq!(end["hold_checks"][0]["stage"], "not_dispatched");
            assert_eq!(end["hold_checks"][0]["reason"], "child_waiting");
        }
        let shown = h.render("held_render");
        let prefix = if held {
            "raw=stop shown=thinking held=true"
        } else {
            "raw=stop shown=notify held=false"
        };
        assert!(shown.starts_with(prefix), "{case}: {shown}");
    }
}

#[test]
fn timed_out_hold_check_records_unheld_stop() {
    let h = HoldHarness::new("claude");
    let budget = Duration::from_millis(2000);
    let secs = budget.as_secs() + 1;
    let check = h.script(&format!(
        "/bin/cat >/dev/null\nprintf '%s' '{HOLD_LINE}'\n/bin/sleep {secs}"
    ));
    let began = Instant::now();
    let ms = budget.as_millis().to_string();
    h.run_hold(&stop_payload(), &check, &["--check-budget-ms", &ms]);
    let elapsed = began.elapsed();
    println!("disposable Stop hook elapsed_ms={}", elapsed.as_millis());
    let (activity, snapshot) = h.records();
    let end = &last_end(&snapshot)["turn_end"];
    assert_eq!(end["hold_checks"][0]["stage"], "timed_out");
    assert!(elapsed < budget + Duration::from_millis(300), "{elapsed:?}");
    assert!(activity.get("hold_notes").is_none());
    assert_eq!(end["held"], false);
    assert_eq!(end["status"], "recorded");
    let shown = h.render("held_render");
    assert!(shown.contains("indicator=\u{f00c} "), "{shown}");
    assert!(shown.contains("shown=stop"), "{shown}");
}

/// The check freezes the hook process that started it, answers and exits. Its
/// helper thaws the hook only once the deadline has passed and the check is a
/// zombie: finished, with a hook that has not looked since. A loaded machine can
/// use up the budget before the freeze, and then a longer budget is tried.
#[test]
fn a_check_that_finished_while_the_hook_was_frozen_past_its_deadline_still_holds() {
    for budget in [2_000, 20_000] {
        let h = HoldHarness::new("claude");
        let thawed = h.scratch("thawed");
        let (past, mark) = (budget / 1000 + 1, thawed.display());
        let check = h.script(&format!(
            "/bin/cat >/dev/null\nhook=$PPID\n(\n/bin/sleep {past}\nwhile :; do\ncase $(/bin/ps -o stat= -p $$) in\nZ*) : > '{mark}'; break ;;\n'') break ;;\nesac\n/bin/sleep 0.1\ndone\nkill -CONT \"$hook\"\n) </dev/null >/dev/null 2>&1 &\nkill -STOP \"$hook\"\nprintf '%s' '{HOLD_LINE}'"
        ));
        let ms = budget.to_string();
        h.run_hold(&stop_payload(), &check, &["--check-budget-ms", &ms]);
        let (activity, snapshot) = h.records();
        let end = &last_end(&snapshot)["turn_end"];
        let entry = &end["hold_checks"][0];
        if !thawed.exists() {
            println!("the hook was not frozen in time: {entry}");
            continue;
        }
        assert!(entry["elapsed_ms"].as_u64().unwrap() > budget, "{entry}");
        assert_eq!(entry["stage"], "completed", "{entry}");
        assert_eq!(end["held"], true);
        assert_eq!(activity["hold_notes"]["jev"]["hold"], true);
        return;
    }
    panic!("the hook was never frozen past its deadline");
}

#[test]
fn next_unheld_stop_replaces_held_stop_and_delivers_exact_receipt() {
    let h = HoldHarness::new("claude");
    h.run_hold(&stop_payload(), &h.hold_script(), &["--strict"]);
    let no_hold = h.script("/bin/cat >/dev/null");
    let sink = h.scratch("delivery.json");
    let consumer = h.script(&format!("/bin/cat > '{}'", sink.display()));
    let mut finished = stop_payload();
    finished["background_tasks"] = json!([]);
    let flags = [
        "--strict",
        "--consumer",
        consumer.to_str().unwrap(),
        "--consumer-timeout-ms",
        "10000",
    ];
    h.run_hold(&finished, &no_hold, &flags);
    let (activity, snapshot) = h.records();
    assert!(activity.get("hold_notes").is_none());
    let end = last_end(&snapshot);
    let delivery: Value = read_json_file(sink);
    assert_eq!(delivery["observation_id"], end["observation_id"]);
    assert_eq!(delivery["turn_end"], end["turn_end"]);
    assert_eq!(delivery["turn_end"]["held"], false);
    assert_eq!(general_obs(&snapshot).len(), 2);
}

#[test]
fn mid_check_prompt_rotation_and_host_changes_supersede_or_abort_hold_stop() {
    // Newer prompt supersedes Stop while checks run without locks (fresh or already thinking).
    for (name, already_thinking) in [("fresh pane", false), ("already thinking", true)] {
        let h = HoldHarness::new("claude");
        if already_thinking {
            h.event("UserPromptSubmit", json!({}), 300);
        }
        let outcome = h.paused_hold_stop(&h.setup.env, || {
            let res = h.event("UserPromptSubmit", json!({}), 500);
            assert_ne!(res.disposition, "ignored", "{name}");
        });
        let end = outcome.turn_end.as_ref().unwrap();
        assert_eq!(disposition(&outcome), "ignored", "{name}");
        assert_eq!((end.status, end.held), (Superseded, Some(false)), "{name}");
        assert_eq!(h.activity()["type"], "thinking", "{name}");
    }

    // Binding rotation during hold check cannot follow the new occupant.
    let h = HoldHarness::new("claude");
    let outcome = h.paused_hold_stop(&h.setup.env, || {
        let fork = event(
            "claude",
            "SessionStart",
            "replacement",
            json!({"source":"fork"}),
        );
        assert_eq!(h.setup.apply(&fork, &mono_ns(500)).disposition, "replaced");
    });
    let rep = h.setup.binding_dir("claude", "replacement");
    let old = h.setup.binding_dir("claude", SESSION);
    assert!(outcome.admission.is_none() && outcome.turn_end.is_none());
    assert!(outcome.hold_checks[0].note.is_some());
    assert!(!rep.join("activity.json").exists() && !old.join("lifecycle.json").exists());

    // Inherited host changed during hold check writes no turn end.
    let tty = ControllingTerminal::Device(PANE_TTY_DEVICE + 1);
    let other_tty = process_facts(AGENT_PID, SHELL_PID, tty);
    for (name, state) in [
        ("gone", ProcessRead::Gone),
        ("unknown", ProcessRead::Unknown),
        ("other tty", ProcessRead::Found(other_tty)),
    ] {
        let h = HoldHarness::new("claude");
        let env = h.setup.naming(AGENT_PID);
        let before = super::self_claim::records(&h.setup);
        let outcome = h.paused_hold_stop(&env, || h.setup.processes.set(AGENT_PID, state));
        assert!(outcome.hold_checks[0].note.is_some(), "{name}");
        assert_eq!(disposition(&outcome), "ignored", "{name}");
        assert!(
            outcome.admission.is_none() && outcome.turn_end.is_none(),
            "{name}"
        );
        assert_eq!(super::self_claim::records(&h.setup), before, "{name}");
    }
}

#[test]
fn hold_check_bypasses_adjacent_events_and_unavailable_reply() {
    // Running-task gate accepts unknown task kinds without reconciliation ids.
    let h = HoldHarness::new("claude");
    let mut input = stop_payload();
    input["background_tasks"] = json!([{"type":"future_task","status":"running"}]);
    h.run_hold(&input, &h.hold_script(), &["--strict"]);
    assert_eq!(h.activity()["hold_notes"]["jev"]["hold"], true);

    for (tasks, reply, reason) in [
        (json!([]), json!("text"), "not_applicable"),
        (Value::Null, json!("text"), "not_applicable"),
        (json!({"id":"job"}), json!("text"), "not_applicable"),
        (json!([{"id":"job"}]), Value::Null, "reply_unavailable"),
    ] {
        let h = HoldHarness::new("claude");
        let ran = h.scratch("ran");
        let r = ran.display();
        let check = h.script(&format!(
            "/bin/cat >/dev/null\n/bin/touch '{r}'\nprintf '%s' '{HOLD_LINE}'"
        ));
        let mut input = stop_payload();
        input["background_tasks"] = tasks;
        input["last_assistant_message"] = reply;
        let c = &h.hold_report(&input, &check)["result"]["hold_checks"][0];
        assert_eq!(
            (&c["stage"], &c["reason"]),
            (&json!("not_dispatched"), &json!(reason))
        );
        assert!(!ran.exists() && h.activity().get("hold_notes").is_none());
    }
    let h = HoldHarness::new("claude");
    let check = h.script("exit 99");
    let child = json!({"agent_id":"child","agent_type":"worker"});
    for (provider, native, extra) in [
        ("claude", "PreToolUse", json!({"tool_name":"Bash"})),
        ("claude", "Stop", child),
        ("codex", "Stop", json!({})),
    ] {
        let mut input = stop_payload();
        input["provider"] = json!(provider);
        input["hook_event_name"] = json!(native);
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let c = &h.hold_report(&input, &check)["result"]["hold_checks"][0];
        assert_eq!(c["stage"], "not_dispatched");
    }
}

#[test]
fn native_stop_replay_ignores_execution_audit() {
    let h = HoldHarness::new("codex");
    let stop = event("codex", "Stop", SESSION, json!({"turn_id":"turn-1"}));
    let (first, second) = (h.apply_outcome(&stop, 300), h.apply_outcome(&stop, 400));
    assert_eq!(first.observation_id, second.observation_id);
    assert_eq!(first.turn_end, second.turn_end);
    assert_eq!(second.persistence.lifecycle, Confirmed);
    assert_eq!(general_obs(&h.records().1).len(), 1);

    let h = HoldHarness::new("claude");
    h.run_hold(&stop_payload(), &h.hold_script(), &["--strict"]);
    let mut snapshot: LifecycleSnapshot = serde_json::from_value(h.records().1).unwrap();
    let corr = NativeCorrelation {
        turn_id: Some("correlated-stop".into()),
        ..Default::default()
    };
    snapshot.pools.general.observations[0].correlation = Some(corr);
    let stored = snapshot.pools.general.observations[0].clone();
    let mut replay = stored.clone();
    replay.observation_id = Uuid::new_v4().to_string();
    replay.observed_mono_ns = "99999999999999999999".into();
    let end = replay.turn_end.as_mut().unwrap();
    end.held = Some(false);
    end.hold_checks[0].check_id = Some(Uuid::new_v4().to_string());
    end.hold_checks[0].elapsed_ms = 999;
    end.hold_checks[0].note = None;
    assert_ne!(stored.turn_end, replay.turn_end);
    assert!(!snapshot.reduce(replay, None).unwrap());
    assert_eq!(snapshot.pools.general.observations, [stored]);
}

#[test]
fn existing_provider_turn_end_kinds_have_unheld_receipts_and_supersede_when_older() {
    for (provider, native) in [
        ("claude", "StopFailure"),
        ("codex", "Interrupt"),
        ("pi", "agent_settled"),
    ] {
        let h = HoldHarness::new(provider);
        let result = h.with_outcome(native, json!({}), 300);
        let end = result.turn_end.as_ref().unwrap();
        assert_eq!(
            (end.held, end.status),
            (Some(false), Recorded),
            "{provider} {native}"
        );
    }
    let h = HoldHarness::new("pi");
    let patch = json!({"role":"assistant","stop_reason":"error"});
    assert!(h.with_outcome("message_end", patch, 300).turn_end.is_none());

    let h = HoldHarness::new("codex");
    h.event("UserPromptSubmit", json!({}), 500);
    assert_eq!(
        end_status(&h.with_outcome("Interrupt", json!({}), 400)),
        Superseded
    );
    h.expect_act("thinking", None);
}

#[test]
fn failed_checks_never_attach_notes() {
    let unknown = r#"{"hold":true,"answer":"a","actor":{"kind":"lead"}}"#;
    let dup = r#"{"hold":true,"answer":"a","hold":true}"#;
    for (case, answer, exit) in [
        ("failed process", HOLD_LINE, 7),
        ("unknown field", unknown, 0),
        ("duplicate field", dup, 0),
        ("trailing JSON", "{} {}", 0),
    ] {
        let h = HoldHarness::new("claude");
        let mut body = format!("/bin/cat >/dev/null\nprintf '%s' '{answer}'");
        if exit != 0 {
            body.push_str(&format!("\nexit {exit}"));
        }
        let out = h.hold_hook(&stop_payload(), &h.script(&body), &["--strict"]);
        assert_eq!(out.status.code(), Some(1), "{case}");
        let (activity, snapshot) = h.records();
        let end = &last_end(&snapshot)["turn_end"];
        assert!(activity.get("hold_notes").is_none(), "{case}");
        assert_eq!(end["held"], false, "{case}");
        assert_eq!(end["status"], "recorded", "{case}");
    }
}

#[test]
fn hold_audit_reservation_preserves_large_native_observation() {
    let h = HoldHarness::new("claude");
    let body = stop_payload();
    let mut stop = parse_provider_event("claude", "Stop", &body, &h.setup.env);
    let obs = stop.observation.as_mut().unwrap();
    obs.source_version = Some("v".repeat(256));
    obs.correlation = Some(NativeCorrelation {
        turn_id: Some("t".repeat(256)),
        message_id: Some("m".repeat(256)),
        tool_call_id: Some("c".repeat(256)),
        ..Default::default()
    });
    let original = obs.clone();
    let specs: Vec<_> = (0..3)
        .map(|n| format!("program{n}=/{}", "p".repeat(3800)))
        .collect();
    let regs = check_chain::validate_registrations(&specs).unwrap();
    let result = h.stop_checks(&h.setup.env, &stop, &body, &regs, 300);
    assert_eq!(result.persistence.lifecycle, Confirmed);
    let (_, snapshot) = h.records();
    let end = last_end(&snapshot);
    assert_eq!(end["source_version"], original.source_version.unwrap());
    let corr = serde_json::to_value(original.correlation).unwrap();
    assert_eq!(end["correlation"], corr);
    assert_eq!(end["turn_end"]["hold_checks"].as_array().unwrap().len(), 3);
    assert!(end.to_string().len() > 2048);
    validate_record(&snapshot, Some("lifecycle_snapshot")).unwrap();
    assert!(h.render("held_render").contains("indicator=\u{f00c} "));
}

#[test]
fn quiet_checks_receive_frozen_history_without_reply_or_background_tasks() {
    for provider in ["claude", "codex"] {
        let h = HoldHarness::new(provider);
        h.event("UserPromptSubmit", json!({"turn_id":"driven-turn"}), 300);
        let captured = h.scratch("quiet-input.json");
        let check = h.capturing(&captured, QUIET_LINE);
        let outcome = h.quiet_stop(&check, 400);
        assert_eq!(disposition(&outcome), "applied");
        assert_eq!(outcome.turn_end.as_ref().unwrap().held, Some(false));
        let (activity, snapshot) = h.records();
        assert_eq!(activity["type"], "stop");
        assert_eq!(activity["hold_notes"]["wezpup"]["quiet"], true);
        let note = &last_end(&snapshot)["turn_end"]["hold_checks"][0]["note"];
        assert_eq!(note["quiet"], true);
        let input: Value = read_json_file(captured);
        let want = json!({"provider": provider, "reply": {"availability": "not_requested"}, "prospective_observation": {"source_event": "Stop"}});
        assert_fields(&input, want);
        assert!(input["lifecycle"]["snapshot_id"].is_string());
        assert_eq!(
            input["lifecycle"]["observations"].as_array().unwrap().len(),
            1
        );
        assert!(
            input["prospective_observation"]
                .get("written_at_unix_ns")
                .is_none()
        );
        if provider == "codex" {
            let repeated = h.quiet_stop(&check, 500);
            assert_eq!(repeated.observation_id, outcome.observation_id);
            assert_eq!(h.activity(), activity);
            h.event("UserPromptSubmit", json!({"turn_id":"human-turn"}), 600);
            h.quiet_stop(&check, 700);
            h.expect_act("thinking", None);
        }
    }
}

#[test]
fn a_quiet_check_sees_a_question_answered_during_its_turn() {
    let h = HoldHarness::new("codex");
    let prompt = |text: &str, at| {
        let patch = json!({"turn_id":"answered-turn","prompt":text});
        h.event("UserPromptSubmit", patch, at);
    };
    prompt("start the work", 300);
    let ask = json!({
        "tool_name": "request_user_input_async",
        "tool_use_id": "call_quiet",
        "turn_id": "answered-turn",
    });
    h.event("PreToolUse", ask.clone(), 310);
    let mut post = ask;
    post["tool_response"] = json!("{\"accepted\":true}");
    h.event("PostToolUse", post, 311);
    let id = json!(["request_user_input_async", "call_quiet", 0]).to_string();
    let reply = json!([{"answer":"yes","question":"Q","questionItemId":id}]);
    let msg =
        format!("<send_user_message_question_reply>{reply}</send_user_message_question_reply>");
    prompt(&msg, 320);
    let captured = h.scratch("quiet-input.json");
    h.quiet_stop(&h.capturing(&captured, QUIET_LINE), 400);
    let input: Value = read_json_file(captured);
    let reqs = input["lifecycle"]["requests"].as_array().unwrap();
    let q = reqs
        .iter()
        .find(|g| g["correlation"]["tool_call_id"] == "call_quiet")
        .expect("question");
    assert_eq!(q["answer_observation_ids"].as_array().unwrap().len(), 1);
    let latest = &input["lifecycle"]["latest_prompt"];
    assert_eq!(latest["observed_mono_ns"], mono_ns(320));
}

#[test]
fn cli_check_flag_budget_stage_and_quiet_hook_lines() {
    // Malformed --quiet-check and out-of-range --check-budget-ms report cleanly.
    let setup = Setup::new();
    let bad_flag = "attention: bad_usage: --quiet-check requires NAME=/absolute/executable\n";
    let bad_budget =
        "invalid value '0' for '--check-budget-ms <CHECK_BUDGET_MS>': 0 is not in 1..=86400000";
    for (name, flag, arg, needle) in [
        ("malformed quiet flag", "--quiet-check", "wezpup", bad_flag),
        ("zero check budget", "--check-budget-ms", "0", bad_budget),
    ] {
        let out = event_hook(&setup, "claude", "Stop", &[flag, arg], &stop_payload());
        assert_ok(&out);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(needle), "{name}: {stderr}");
    }

    // A failed check without --debug still names its stage under --strict.
    let h = HoldHarness::new("claude");
    let hold = format!("jev={}", h.script("/bin/cat >/dev/null\nexit 99").display());
    let out = h.cli(
        "Stop",
        &["--strict", "--hold-check", &hold],
        &stop_payload(),
    );
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(report["result"]["hold_checks"][0]["stage"], "failed");

    // Quiet check on Stop and on UserPromptSubmit (without --include-prompt) attach notes silently.
    let h = HoldHarness::new("claude");
    h.event("UserPromptSubmit", json!({}), 300);
    let check = h.logging();
    let quiet = format!("wezpup={}", check.path.display());
    let mut stop_in = stop_payload();
    stop_in.as_object_mut().unwrap().remove("background_tasks");
    let out = h.cli("Stop", &["--quiet-check", &quiet], &stop_in);
    assert_ok(&out);
    assert!(out.stderr.is_empty());
    h.expect_act("stop", Some(true));

    let prompt_body = json!({"hook_event_name": "UserPromptSubmit", "session_id": SESSION, "prompt": AGENT_PROMPT});
    let out = h.cli(
        "UserPromptSubmit",
        &["--strict", "--quiet-check", &quiet],
        &prompt_body,
    );
    assert_ok(&out);
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    assert_eq!(check.expect_inputs(2)[1]["prompt"]["text"], AGENT_PROMPT);
    h.expect_act("thinking", Some(true));
}

#[test]
fn mid_check_prompt_child_permission_and_tool_mutations_discard_or_supersede() {
    // Prompts committed during quiet Stop check discard the note; a same-turn
    // prompt (kept only in prompts.json) still supersedes the older Stop.
    for (name, same_turn, order, disp, stage) in [
        ("older prompt", false, 350, "applied", EvidenceChanged),
        ("newer prompt", false, 500, "ignored", EvidenceChanged),
        ("same-turn prompt", true, 500, "ignored", Completed),
    ] {
        let h = HoldHarness::new("claude");
        let prompt = if same_turn {
            json!({"prompt_id":"turn-1"})
        } else {
            json!({})
        };
        let stop = if same_turn {
            json!({"prompt_id":"turn-1","stop_hook_active":false})
        } else {
            json!({"turn_id":"driven-turn"})
        };
        h.event("UserPromptSubmit", prompt.clone(), 300);
        let out = h.paused_quiet(
            "Stop",
            stop,
            || {
                h.event("UserPromptSubmit", prompt, order);
            },
            400,
        );
        assert_eq!(
            (disposition(&out), out.hold_checks[0].stage),
            (disp, stage),
            "{name}"
        );
        assert!(h.activity().get("hold_notes").is_none(), "{name}");
        if same_turn {
            assert_eq!(end_status(&out), Superseded, "{name}");
        } else {
            assert!(out.hold_checks[0].note.is_none(), "{name}");
        }
    }

    // Child permission committed during quiet or hold Stop check discards the note.
    for (name, hold) in [("quiet check", false), ("hold check", true)] {
        let h = HoldHarness::new("claude");
        h.event("UserPromptSubmit", json!({}), 300);
        h.event("SubagentStart", json!({"agent_id":"child-a"}), 310);
        let body = json!({
            "hook_event_name": "Stop", "session_id": SESSION, "last_assistant_message": "still waiting",
            "background_tasks": [{"id": "child-a", "type": "subagent", "status": "running"}],
        });
        let stop = parse_provider_event("claude", "Stop", &body, &h.setup.env);
        let perm = json!({"agent_id":"child-a","tool_name":"Bash"});
        let outcome = h.paused(
            if hold { HOLD_LINE } else { QUIET_LINE },
            || {
                h.event("PermissionRequest", perm, 350);
            },
            |path| {
                let spec = [format!("checker={}", path.display())];
                let (hs, qs) = if hold {
                    (&spec[..], &[][..])
                } else {
                    (&[][..], &spec[..])
                };
                let regs = validate_checks(hs, qs, DEFAULT_BUDGET).unwrap();
                h.stop_checks(&h.setup.env, &stop, &body, &regs, 400)
            },
        );
        h.assert_evidence_changed(name, &outcome);
        assert_eq!(outcome.turn_end.unwrap().held, Some(false), "{name}");
    }

    // A tool call recorded during a first prompt's check discards its note.
    let h = HoldHarness::new("claude");
    let call = json!({"tool_name":"Bash","tool_use_id":"call_1"});
    let out = h.paused_quiet(
        "UserPromptSubmit",
        json!({"prompt": AGENT_PROMPT}),
        || {
            h.event("PreToolUse", call, 290);
        },
        300,
    );
    h.assert_evidence_changed("tool during first prompt", &out);
    h.expect_act("thinking", None);
}

// External checks compare deadline_mono_ns against CLOCK_MONOTONIC_RAW;
// a single eligible check receives the full budget with no reserve withheld.
#[test]
fn a_check_in_another_language_reads_its_deadline_on_the_same_clock() {
    let h = HoldHarness::new("codex");
    h.event("UserPromptSubmit", json!({"turn_id":"driven-turn"}), 300);
    let captured = h.scratch("clock.json");
    let script = format!(
        "exec '{}' -c 'import json, sys, time\n\
         deadline = json.load(sys.stdin)[\"deadline_mono_ns\"]\n\
         reading = time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW)\n\
         open(\"{}\", \"w\").write(json.dumps([deadline, str(reading)]))'",
        super::executables::resolve("python3").display(),
        captured.display()
    );
    let parse = |text: &str| text.parse::<u128>().unwrap();
    let now = || wezterm_attention::identity::monotonic_raw_ns().unwrap();
    let before = now();
    let outcome = h.quiet_stop(&h.script(&script), 400);
    let after = now();
    let bytes =
        fs::read(&captured).unwrap_or_else(|_| panic!("wrote nothing: {:?}", outcome.hold_checks));
    let (deadline, reading): (String, String) = serde_json::from_slice(&bytes).unwrap();
    assert!(
        wezterm_attention::protocol::ns20_text(&deadline),
        "{deadline}"
    );
    assert!(before <= parse(&reading) && parse(&reading) < parse(&deadline));
    let budget = CHECK_BUDGET.as_nanos();
    assert!(before + budget <= parse(&deadline) && parse(&deadline) <= after + budget);
}

#[test]
fn the_guide_example_input_has_the_fields_a_hold_check_receives() {
    let guide = include_str!("../../../docs/consumer-guide.md");
    let example: Value = guide
        .split_once("Stdin is one JSON object, newline and EOF:")
        .and_then(|(_, rest)| rest.split_once("```json\n"))
        .and_then(|(_, rest)| rest.split_once("\n```"))
        .map(|(block, _)| serde_json::from_str(block).unwrap())
        .expect("consumer guide shows a hold-check input");
    let h = HoldHarness::new("claude");
    let captured = h.scratch("input.json");
    let check = h.script(&format!("/bin/cat > '{}'", captured.display()));
    let mut input = stop_payload();
    input["transcript_path"] = json!("/tmp/hold-session.jsonl");
    h.run_hold(&input, &check, &[]);
    let delivered: Value = read_json_file(captured);
    assert_eq!(delivered["transcript_path"], "/tmp/hold-session.jsonl");
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&example), keys(&delivered));
}

#[test]
fn a_check_input_over_the_byte_bound_is_not_dispatched() {
    let max = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .max_json_bytes;
    for hold in [true, false] {
        // The small input shows that this check would otherwise run.
        for (size, oversized) in [(1, false), (max, true)] {
            let case = format!("hold={hold} oversized={oversized}");
            let h = HoldHarness::new("claude");
            h.event("UserPromptSubmit", json!({}), 300);
            let ran = h.scratch("ran");
            let answer = if hold { HOLD_LINE } else { QUIET_LINE };
            let path = h.script(&format!(
                ": > '{}'\n/bin/cat >/dev/null\nprintf '%s' '{answer}'",
                ran.display()
            ));
            let spec = [format!("checker={}", path.display())];
            let (hs, qs) = if hold {
                (&spec[..], &[][..])
            } else {
                (&[][..], &spec[..])
            };
            let regs = validate_checks(hs, qs, DEFAULT_BUDGET).unwrap();
            let mut body = stop_payload();
            body["background_tasks"][0]["description"] = json!("x".repeat(size));
            let stop = parse_provider_event("claude", "Stop", &body, &h.setup.env);
            let outcome = h.stop_checks(&h.setup.env, &stop, &body, &regs, 400);
            assert_eq!(ran.exists(), !oversized, "{case}");
            let check = &outcome.hold_checks[0];
            let (stage, reason) = if oversized {
                (NotDispatched, Some(InputTooLarge))
            } else {
                (Completed, None)
            };
            assert_eq!((check.stage, check.reason), (stage, reason), "{case}");
            if oversized {
                let (_, snapshot) = h.records();
                let recorded = &last_end(&snapshot)["turn_end"]["hold_checks"][0];
                assert_eq!(recorded["reason"], "input_too_large", "{case}");
            }
        }
    }
}

#[test]
fn a_quiet_check_marks_a_turn_as_it_starts_and_its_later_tool_calls_keep_the_mark() {
    for provider in ["claude", "codex"] {
        let h = HoldHarness::new(provider);
        let check = h.logging();

        let out = h.quiet_prompt("agent-turn", AGENT_PROMPT, &check.path, 300);
        assert_check(&out, "applied", Completed);
        let started = h.expect_act("thinking", Some(true));
        assert_eq!(
            started["hold_notes"]["wezpup"]["answer"],
            "wezpup_submitted"
        );
        validate_record(&started, Some("activity")).unwrap();
        let i0 = &check.expect_inputs(1)[0];
        let want = json!({
            "phase": "before_thinking", "source_event": "UserPromptSubmit",
            "prompt": {"availability": "available", "text": AGENT_PROMPT},
            "transcript_path": "/tmp/session.jsonl",
            "prospective_observation": {"source_event": "UserPromptSubmit"},
        });
        assert_fields(i0, want);
        for absent in ["reply", "background_tasks", "lifecycle"] {
            assert!(i0.get(absent).is_none(), "{provider} {absent}");
        }
        let quiet_on =
            "raw=thinking shown=thinking thinking_quiet=true turn_end_quiet=false color=#0f2a3f";
        assert_eq!(h.render("quiet_render"), quiet_on);

        // First tool call re-queries without prompt; same quiet answer keeps activity unchanged.
        let out = h.quiet_tool("call_1", "agent-turn", &check.path, 310);
        assert_check(&out, "skipped", Completed);
        assert_eq!(h.activity(), started);
        assert_tool_input(&check.expect_inputs(2)[1]);

        // Subsequent tool calls in the same turn skip checks and retain the quiet note.
        check.set("");
        let out = h.quiet_tool("call_2", "agent-turn", &check.path, 315);
        assert_check(&out, "skipped", NotDispatched);
        assert_eq!(out.hold_checks[0].reason, Some(NotApplicable));
        h.event("PreToolUse", tool_patch("call_2b", "agent-turn"), 320);
        assert_eq!(h.activity(), started);
        check.expect_inputs(2);

        // A later prompt re-runs checks; an empty answer clears the quiet note.
        let out = h.quiet_prompt("agent-turn", "SYNTHETIC-TYPED-PROMPT", &check.path, 330);
        assert_eq!(disposition(&out), "applied");
        let typed = h.expect_act("thinking", Some(false));
        assert_ne!(typed["event_id"], started["event_id"]);
        assert!(check.expect_inputs(3)[2]["lifecycle"]["snapshot_id"].is_string());
        let quiet_off =
            "raw=thinking shown=thinking thinking_quiet=false turn_end_quiet=false color=#1c1730";
        assert_eq!(h.render("quiet_render"), quiet_off);

        // After Stop, a tool call starting the next turn without a prompt is checked again.
        h.event("Stop", json!({"turn_id":"agent-turn"}), 340);
        check.set(QUIET_LINE);
        let out = h.quiet_tool("call_3", "agent-turn", &check.path, 350);
        assert_eq!(disposition(&out), "applied");
        h.expect_act("thinking", Some(true));
        assert_tool_input(&check.expect_inputs(4)[3]);

        // Codex request_user_input writes notify, not thinking, so quiet checks do not run.
        if provider == "codex" {
            h.event("Stop", json!({"turn_id":"agent-turn"}), 360);
            let mut ask = tool_patch("call_4", "agent-turn");
            ask["tool_name"] = json!("request_user_input");
            h.quiet("PreToolUse", ask, &check.path, 370);
            h.expect_act("notify", None);
            check.expect_inputs(4);
        }
    }
}

#[test]
fn a_turns_first_tool_call_answer_replaces_the_prompts_note() {
    for provider in ["claude", "codex"] {
        let h = HoldHarness::new(provider);
        let check = h.logging();

        h.quiet_prompt("turn", "SYNTHETIC-PROMPT", &check.path, 300);
        h.expect_act("thinking", Some(true));
        check.set("");
        let out = h.quiet_tool("call_1", "turn", &check.path, 310);
        assert_check(&out, "applied", Completed);
        let unmarked = h.expect_act("thinking", Some(false));
        let life = &check.inputs()[1]["lifecycle"];
        let pid = &life["latest_prompt"]["observation_id"];
        let obs = life["observations"].as_array().unwrap();
        let has_prompt = obs
            .iter()
            .any(|i| i["observation_id"] == *pid && i["source_event"] == "UserPromptSubmit");
        assert!(has_prompt, "{provider}");
        check.set(QUIET_LINE);
        let c2 = h.quiet_tool("call_2", "turn", &check.path, 320);
        assert_eq!(c2.hold_checks[0].stage, NotDispatched);
        assert_eq!(h.activity(), unmarked);
        check.expect_inputs(2);

        // An unclaimed prompt can still be marked quiet by its first tool call.
        check.set("");
        h.quiet_prompt("turn", "SYNTHETIC-PROMPT", &check.path, 330);
        h.expect_act("thinking", Some(false));
        check.set(QUIET_LINE);
        let c3 = h.quiet_tool("call_3", "turn", &check.path, 340);
        assert_eq!(disposition(&c3), "applied");
        let marked = h.expect_act("thinking", Some(true));
        validate_record(&marked, Some("activity")).unwrap();

        // Invalid output on the first tool call preserves the prompt's quiet note.
        h.quiet_prompt("turn", "SYNTHETIC-PROMPT", &check.path, 350);
        let noted = h.expect_act("thinking", Some(true));
        check.set("not an answer");
        let c4 = h.quiet_tool("call_4", "turn", &check.path, 360);
        assert_check(&c4, "skipped", InvalidOutput);
        assert_eq!(h.activity(), noted);
        check.expect_inputs(6);
    }
}

#[test]
fn a_lead_tool_call_held_by_a_waiting_child_runs_no_quiet_check() {
    let h = HoldHarness::new("claude");
    let check = h.logging();
    h.event("UserPromptSubmit", json!({}), 300);
    h.event("SubagentStart", json!({"agent_id":"child-a"}), 310);
    let ask = json!({"agent_id":"child-a","tool_name":"Bash","tool_use_id":"child_call"});
    h.event("PermissionRequest", ask, 320);
    h.expect_act("notify", None);
    let call = json!({"tool_name":"Bash","tool_use_id":"lead_call"});
    let outcome = h.quiet("PreToolUse", call, &check.path, 330);
    assert_eq!(disposition(&outcome), "ignored");
    assert_eq!(outcome.hold_checks[0].reason, Some(NotApplicable));
    assert!(check.inputs().is_empty());
    h.expect_act("notify", None);
}

#[test]
fn a_stop_the_user_has_not_seen_stays_under_an_applications_turn() {
    for provider in ["claude", "codex"] {
        let h = HoldHarness::new(provider);
        let check = h.logging();
        h.event("UserPromptSubmit", json!({"turn_id":"typed-turn"}), 300);
        h.event("Stop", json!({"turn_id":"typed-turn"}), 310);
        let typed = h.expect_act("stop", None);
        assert!(typed.get("unseen_stop").is_none());
        let typed_render = h.render("quiet_render");

        h.quiet_prompt("agent-turn", AGENT_PROMPT, &check.path, 320);
        let thinking = h.expect_act("thinking", Some(true));
        assert_eq!(thinking["unseen_stop"]["event_id"], typed["event_id"]);
        assert_eq!(thinking["unseen_stop"]["source"], provider);
        validate_record(&thinking, Some("activity")).unwrap();
        assert_eq!(h.render("quiet_render"), typed_render, "{provider}");

        h.quiet_tool("call_1", "agent-turn", &check.path, 330);
        assert_eq!(h.activity(), thinking);

        h.quiet("Stop", json!({"turn_id":"agent-turn"}), &check.path, 340);
        let ended = h.expect_act("stop", Some(true));
        assert_eq!(ended["unseen_stop"], thinking["unseen_stop"]);
        assert_eq!(h.render("quiet_render"), typed_render, "{provider}");

        assert_eq!(h.ack(&typed["event_id"]), "applied");
        let want = "raw=stop shown=stop thinking_quiet=false turn_end_quiet=true";
        assert!(h.render("quiet_render").starts_with(want), "{provider}");
        assert_eq!(h.ack(&ended["event_id"]), "applied");
        assert_eq!(h.render("activity"), "activity=none source=none");

        h.quiet_prompt("next-agent-turn", AGENT_PROMPT, &check.path, 350);
        let next = h.expect_act("thinking", Some(true));
        assert!(next.get("unseen_stop").is_none());
    }
}

// An unclaimed prompt holds unseen_stop until its first tool call (when Claude
// quiet checks can prove ownership); held stops and other publishers' stops are never carried.
#[test]
fn only_an_applications_turn_keeps_the_unseen_stop() {
    let h = HoldHarness::new("claude");
    let check = h.logging();
    let assert_no_unseen = |h: &HoldHarness, q| {
        assert!(h.expect_act("thinking", q).get("unseen_stop").is_none());
    };
    h.event("Stop", json!({"turn_id":"t1"}), 300);
    let first = h.activity();
    check.set("");
    h.quiet_prompt("t2", PEER_PROMPT, &check.path, 310);
    let unclaimed = h.expect_act("thinking", Some(false));
    assert_eq!(unclaimed["unseen_stop"]["event_id"], first["event_id"]);
    validate_record(&unclaimed, Some("activity")).unwrap();
    assert!(h.render("quiet_render").starts_with("raw=stop shown=stop "));
    h.quiet_tool("call_1", "t2", &check.path, 315);
    let person = h.activity();
    assert!(person.get("unseen_stop").is_none() && person["event_id"] == unclaimed["event_id"]);
    assert!(
        h.render("quiet_render")
            .starts_with("raw=thinking shown=thinking ")
    );
    assert_eq!(h.ack(&first["event_id"]), "ignored");

    h.event("Stop", json!({"turn_id":"t2"}), 320);
    h.event("UserPromptSubmit", json!({"turn_id":"t3"}), 330);
    assert_no_unseen(&h, None);

    h.run_hold(&stop_payload(), &h.hold_script(), &[]);
    assert_eq!(h.activity()["hold_notes"]["jev"]["hold"], true);
    check.set(QUIET_LINE);
    h.quiet_prompt("t4", AGENT_PROMPT, &check.path, LATE);
    assert_no_unseen(&h, Some(true));

    let unix = "00000000012345678900";
    apply_mark_activity(
        &h.setup.env,
        "stop",
        "build",
        None,
        None,
        None,
        &mono_ns(LATE + 1),
        unix,
    )
    .unwrap();
    h.quiet_prompt("t5", AGENT_PROMPT, &check.path, LATE + 2);
    assert_no_unseen(&h, Some(true));

    // A prompt whose check failed keeps the unseen_stop until its first tool call claims it.
    let h = HoldHarness::new("claude");
    let check = h.logging();
    let failing = h.script("/bin/cat > /dev/null\nexit 3");
    h.event("Stop", json!({"turn_id":"t1"}), 300);
    let first = h.activity();
    let out = h.quiet_prompt("t2", PEER_PROMPT, &failing, 310);
    assert_ne!(out.hold_checks[0].stage, Completed);
    assert_eq!(
        h.expect_act("thinking", Some(false))["unseen_stop"]["event_id"],
        first["event_id"]
    );
    h.quiet_tool("call_1", "t2", &check.path, 315);
    assert_eq!(
        h.expect_act("thinking", Some(true))["unseen_stop"]["event_id"],
        first["event_id"]
    );
}

#[test]
fn checks_json_dispatch_ordering_and_hold_checks() {
    for (provider, other) in [("claude", "codex"), ("codex", "claude")] {
        let h = HoldHarness::new(provider);
        let check = h.logging();
        let order = h.scratch("order");
        let elsewhere = h.ordered(&order, "elsewhere");
        h.write_checks(&json!([
            quiet_entry(provider, "UserPromptSubmit", "wezpup", &check.path),
            quiet_entry(provider, "Stop", "elsewhere", &elsewhere),
            quiet_entry(other, "UserPromptSubmit", "elsewhere", &elsewhere),
        ]));
        let output = h.prompt_hook(&[]);
        assert_ok(&output);
        assert!(output.stderr.is_empty(), "{provider}");
        let i0 = &check.expect_inputs(1)[0];
        let want = json!({"phase": "before_thinking", "check_name": "wezpup", "prompt": {"text": AGENT_PROMPT}});
        assert_fields(i0, want);
        h.expect_act("thinking", Some(true));
        assert!(!order.exists(), "{provider}: check for another hook ran");
    }

    // CLI line checks run before checks.json checks.
    let h = HoldHarness::new("codex");
    let order = h.scratch("order");
    let (first, later) = (h.ordered(&order, "line"), h.ordered(&order, "file"));
    h.write_checks(&json!([quiet_entry(
        "codex",
        "UserPromptSubmit",
        "later",
        &later
    )]));
    let flag = format!("first={}", first.display());
    assert_ok(&h.prompt_hook(&["--quiet-check", &flag]));
    assert_eq!(fs::read_to_string(&order).unwrap(), "line\nfile\n");
    assert_fields(
        &h.activity()["hold_notes"],
        json!({"first": {"quiet": true}, "later": {"quiet": true}}),
    );

    // Hold check registered in checks.json holds a Claude Stop.
    let h = HoldHarness::new("claude");
    let check = h.hold_script();
    let mut entry = quiet_entry("claude", "Stop", "jev", &check);
    entry["kind"] = json!("hold");
    h.write_checks(&json!([entry]));
    let budget = CHECK_BUDGET.as_millis().to_string();
    let out = h.cli(
        "Stop",
        &["--strict", "--check-budget-ms", &budget],
        &stop_payload(),
    );
    assert_ok(&out);
    let (activity, snapshot) = h.records();
    assert_eq!(activity["hold_notes"]["jev"]["hold"], true);
    assert_eq!(last_end(&snapshot)["turn_end"]["held"], true);
}

#[test]
fn checks_json_that_does_not_fit_beside_the_line_is_left_out_of_the_event() {
    let prefix = "attention: record_invalid: checks.json's checks for codex UserPromptSubmit were not run beside the hook line's: ";
    for (case, named, line_time, file_time) in [
        ("same name", "wezpup", "", None),
        // 20 s on the hook line plus two 10 s checks exceeds the 30 s budget.
        ("budget", "other", ":20000ms", Some(10000)),
    ] {
        let h = HoldHarness::new("codex");
        let order = h.scratch("order");
        let line = h.ordered(&order, "line");
        let file = h.ordered(&order, "file");
        let entries: Vec<Value> = [named, "later"]
            .into_iter()
            .map(|name| {
                let mut e = quiet_entry("codex", "UserPromptSubmit", name, &file);
                if let Some(ms) = file_time {
                    e["time_ms"] = json!(ms);
                }
                e
            })
            .collect();
        h.write_checks(&json!(entries));
        let flag = format!("wezpup{line_time}={}", line.display());
        let output = h.prompt_hook(&["--quiet-check", &flag]);
        assert_ok(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with(prefix), "{case}: {stderr}");
        assert_eq!(fs::read_to_string(&order).unwrap(), "line\n", "{case}");
        h.expect_act("thinking", Some(true));
    }
}

#[test]
fn a_checks_json_that_is_not_used_leaves_the_event_recorded_without_its_checks() {
    fn run(expected: &str, spoil: impl FnOnce(&Path, &Path)) {
        let h = HoldHarness::new("codex");
        let check = h.logging();
        let entry = quiet_entry("codex", "UserPromptSubmit", "wezpup", &check.path);
        let path = h.write_checks(&json!([entry]));
        spoil(&path, &check.path);
        let output = h.prompt_hook(&[]);
        assert_ok(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with(&format!("attention: {expected}")),
            "{stderr}"
        );
        assert!(check.inputs().is_empty(), "{expected}");
        h.expect_act("thinking", Some(false));
    }
    fn bad_entry(ev: &str, name: &str, exe: Option<&Path>, expected: &str) {
        run(expected, |p, c| {
            let e = quiet_entry("codex", ev, name, exe.unwrap_or(c));
            overwrite_check_file(p, &json!([e]));
        });
    }
    run("record_invalid: checks.json is invalid: ", |p, _| {
        fs::write(p, "{").unwrap()
    });
    let unk = "record_invalid: checks.json is invalid: unknown field `env`";
    run(unk, |p, c| {
        let mut e = quiet_entry("codex", "UserPromptSubmit", "wezpup", c);
        e["env"] = json!({});
        overwrite_check_file(p, &json!([e]));
    });
    let fut = "future_schema: checks.json has schema 2; this build reads schema 1";
    run(fut, |p, _| {
        let body = json!({"schema":2, "checks":[], "consumers":[]}).to_string();
        fs::write(p, body).unwrap();
    });
    // Rejects check names containing ':' or '=' that would misparse in CLI NAME[:MS]=PATH syntax.
    let colon = "record_invalid: checks.json names a check \"wezpup:100ms\"";
    bad_entry("UserPromptSubmit", "wezpup:100ms", None, colon);
    let eq = "record_invalid: checks.json names a check \"a=/x\"";
    bad_entry("UserPromptSubmit", "a=/x", Some(Path::new("/y")), eq);
    // A FIFO would block a plain open without O_NONBLOCK.
    let fifo_err = "record_invalid: checks.json is not a regular file";
    run(fifo_err, |p, _| {
        fs::remove_file(p).unwrap();
        assert!(
            Command::new("/usr/bin/mkfifo")
                .arg(p)
                .status()
                .unwrap()
                .success()
        );
    });
    let unreg = "record_invalid: checks.json names codex Notification, which is not a hook Attention registers";
    bad_entry("Notification", "wezpup", None, unreg);
    let rel = "record_invalid: checks.json registers checks for codex UserPromptSubmit that a hook line could not: --quiet-check requires a unique lowercase name and absolute executable path";
    bad_entry(
        "UserPromptSubmit",
        "wezpup",
        Some(Path::new("bin/check")),
        rel,
    );
    let perm_err = "state_permissions: checks.json must be owned by this user and not writable by group or others";
    run(perm_err, |p, _| {
        fs::set_permissions(p, fs::Permissions::from_mode(0o620)).unwrap()
    });
}
