use super::child_presence::{SESSION, child, lead, mono};
use super::*;
use wezterm_attention::lifecycle::LifecycleResult;

const CHILD_PROVIDERS: [(&str, &str, &str); 2] = [
    ("claude", "Explore", "Task"),
    ("codex", "worker", "wait_agent"),
];

const TURN_PROVIDERS: [(&str, &str, &str); 2] = [
    ("codex", "turn_id", "shell"),
    ("claude", "prompt_id", "Bash"),
];

fn prompted_session(provider: &str, session: &str) -> Fixture {
    let fx = Fixture::started(provider, session);
    fx.plain("UserPromptSubmit", 300);
    fx
}

// Claude sends StopFailure instead of Stop when an API error (rate limit,
// overload, billing) ends the turn. No Stop follows, so the prompt's thinking
// would otherwise stay on the tab; the user has to act, which is notify.
#[test]
fn a_failed_claude_turn_asks_for_the_user_and_keeps_its_observation() {
    let fx = prompted_session("claude", "failed");
    let failure = fx.ev("StopFailure", json!({"error": "rate_limit"}));
    assert_eq!(failure.action, ProviderAction::Activity);
    assert_eq!(fx.apply_at(&failure, 400).disposition, "applied");
    assert_eq!(fx.shown(), "notify");
    assert!(fx.text("lifecycle.json").contains("attempt_outcome"));
    let child_ev = fx.ev(
        "StopFailure",
        json!({"error": "overloaded", "agent_id": "child-a", "agent_type": "Explore"}),
    );
    assert_eq!(child_ev.action, ProviderAction::Observation);
}

// Codex runs no Stop after an interrupted turn. The user interrupted it, so
// there is nothing left to report: the lead activity is cleared.
#[test]
fn an_interrupted_codex_turn_clears_its_activity_and_keeps_its_observation() {
    let fx = prompted_session("codex", "interrupted");
    apply_mark_review(&fx.env, "pi-bus").expect("review from another writer");
    let interrupt = fx.ev("Interrupt", json!({"turn_id": "turn-1"}));
    assert_eq!(interrupt.action, ProviderAction::Clear);
    assert_eq!(fx.apply_at(&interrupt, 400).disposition, "applied");
    assert!(
        fx.json("activity.json")["observed_mono_ns"].as_str()
            <= fx.json("activity-clear.json")["observed_mono_ns"].as_str(),
        "the prompt's thinking is hidden"
    );
    assert!(fx.text("lifecycle.json").contains("user_interrupt"));
    assert!(
        fx.review_path("pi-bus").exists(),
        "a Codex interrupt leaves Pi's review alone"
    );
    fx.plain("UserPromptSubmit", 500);
    assert_eq!(fx.shown(), "thinking");
}

fn turn_end_opens_history(provider: &str, invalid: Option<&str>) -> bool {
    let fx = prompted_session(provider, SESSION);
    let (end, history) = match provider {
        "claude" => (lead(provider, "Stop"), "lifecycle.json"),
        "codex" => {
            // Without a snapshot, an interrupt can rule out a replay
            // without looking at prompts.
            fs::remove_file(fx.file("lifecycle.json")).unwrap();
            (
                fx.ev("Interrupt", json!({"turn_id": "turn-1"})),
                "prompts.json",
            )
        }
        _ => unreachable!(),
    };
    if let Some(name) = invalid {
        fx.write(name, br#"{"schema":99}"#);
    }
    let path = fx.file(history);
    let saved = delay_history(&path);
    let setup = fx.setup;
    let hook = thread::spawn(move || {
        let res = setup.apply_raw(&end, 400);
        (setup, res) // Keep the directory alive until the observer is done.
    });
    let opened = history_opened(&path, &saved, &hook);
    let (_setup, res) = hook.join().unwrap();
    if let Some(name) = invalid {
        assert_eq!(
            res.unwrap_err().diagnostic.code,
            DiagnosticCode::FutureSchema,
            "{name}"
        );
    } else {
        assert_eq!(res.unwrap().disposition, "applied");
    }
    opened
}

pub(super) fn delay_history(path: &Path) -> PathBuf {
    let saved = path.with_extension("saved");
    fs::rename(path, &saved).unwrap();
    let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    saved
}

// A nonblocking writer can open a FIFO only once a reader is waiting. Send
// the original bytes then, restoring the file first for any subsequent reads.
pub(super) fn history_opened<T>(path: &Path, saved: &Path, hook: &thread::JoinHandle<T>) -> bool {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let mut opened = false;
    let mut writer = fs::OpenOptions::new();
    writer.write(true).custom_flags(libc::O_NONBLOCK);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !hook.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "reader stalled at {}",
            path.display()
        );
        if !opened {
            match writer.open(path) {
                Ok(mut pipe) => {
                    assert!(pipe.metadata().unwrap().file_type().is_fifo());
                    fs::rename(saved, path).unwrap();
                    pipe.write_all(&fs::read(path).unwrap()).unwrap();
                    opened = true;
                }
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {}
                Err(e) => panic!("opening {}: {e}", path.display()),
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    if !opened {
        fs::rename(saved, path).unwrap();
    }
    opened
}

#[test]
fn a_stop_checks_activity_and_clear_before_opening_history() {
    let got = [None, Some("activity.json"), Some("activity-clear.json")]
        .map(|bad| turn_end_opens_history("claude", bad));
    assert_eq!(got, [true, false, false]);
}

#[test]
fn an_interrupt_without_a_snapshot_checks_activity_and_end_before_opening_prompts() {
    let got = [None, Some("activity.json"), Some("end.json")]
        .map(|bad| turn_end_opens_history("codex", bad));
    assert_eq!(got, [true, false, false]);
}

struct ChildTurn {
    fx: Fixture,
    agent_type: &'static str,
    tool: &'static str,
}

impl std::ops::Deref for ChildTurn {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.fx
    }
}

impl ChildTurn {
    fn child(&self, name: &str, agent: &str, at: u64) -> LifecycleResult {
        let ev = child(&self.provider, name, agent, Some(self.agent_type));
        self.apply_at(&ev, at)
    }
    fn ask(&self, agent: &str, at: u64) -> LifecycleResult {
        self.child("PermissionRequest", agent, at)
    }
    fn pre(&self, agent: &str, at: u64) -> LifecycleResult {
        self.child("PreToolUse", agent, at)
    }
    fn lead_tool(&self, at: u64) -> LifecycleResult {
        self.hook("PreToolUse", json!({"tool_name": self.tool}), at)
    }
}

fn for_child_providers(mut f: impl FnMut(&ChildTurn)) {
    for (provider, agent_type, tool) in CHILD_PROVIDERS {
        let c = ChildTurn {
            fx: prompted_session(provider, SESSION),
            agent_type,
            tool,
        };
        f(&c);
    }
}

fn for_waiting_child(mut f: impl FnMut(&ChildTurn)) {
    for_child_providers(|c| {
        c.ask("child-a", 400);
        f(c);
    });
}

// A sub-agent blocked on a permission prompt is waiting for the user just as
// the lead would be. Codex has no Notification hook, so this is the only
// signal that the tab needs attention.
#[test]
fn a_child_waiting_for_permission_asks_for_the_user() {
    for_child_providers(|c| {
        let req = child(
            &c.provider,
            "PermissionRequest",
            "child-a",
            Some(c.agent_type),
        );
        assert_eq!(req.action, ProviderAction::Activity, "{}", c.provider);
        assert_eq!(
            c.apply_at(&req, 400).disposition,
            "applied",
            "{}",
            c.provider
        );
        assert_eq!(c.shown(), "notify", "{}", c.provider);
        let raw = c.text("children-lifecycle.json");
        assert!(
            raw.contains("approval_requested") && raw.contains("child-a"),
            "{raw}"
        );
    });
}

// While a lead waits on a sub-agent it keeps calling tools (Codex polls
// wait_agent), and each call would repaint the tab as thinking. The child is
// still waiting for the user, so its notify stays until that child moves on.
#[test]
fn a_waiting_childs_notify_outlasts_the_leads_tool_calls() {
    for_waiting_child(|c| {
        c.pre("child-b", 450);
        assert_eq!(c.lead_tool(500).disposition, "ignored", "{}", c.provider);
        assert_eq!(c.shown(), "notify", "{}", c.provider);
        assert!(c.text("lifecycle.json").contains(c.tool), "{}", c.provider);
        c.pre("child-a", 600);
        c.lead_tool(700);
        assert_eq!(c.shown(), "thinking", "{}", c.provider);
    });
}

#[test]
fn a_waiting_childs_notify_ends_when_the_child_stops() {
    for_waiting_child(|c| {
        c.child("SubagentStop", "child-a", 500);
        c.lead_tool(600);
        assert_eq!(c.shown(), "thinking", "{}", c.provider);
    });
}

// A user prompt or the end of the lead's turn replaces the notify as it would
// replace any other: the user has acted, or the turn is over.
#[test]
fn a_prompt_or_a_turn_end_replaces_a_waiting_childs_notify() {
    for (name, expected) in [("UserPromptSubmit", "thinking"), ("Stop", "stop")] {
        for_waiting_child(|c| {
            c.apply_at(&lead(&c.provider, name), 500);
            assert_eq!(c.shown(), expected, "{} {name}", c.provider);
        });
    }
}

// Two children wait at once. The notify stays until neither is waiting,
// whichever of them is answered first.
#[test]
fn a_notify_stays_while_any_child_still_waits() {
    for_child_providers(|c| {
        c.ask("child-a", 400);
        c.ask("child-b", 450);
        c.pre("child-b", 500);
        c.lead_tool(550);
        assert_eq!(c.shown(), "notify", "{}", c.provider);
        c.pre("child-a", 600);
        c.lead_tool(650);
        assert_eq!(c.shown(), "thinking", "{}", c.provider);
    });
}

// The child set only holds the notify. A child set that cannot be
// read must not take the notify down with it: the request still shows, and
// the read failure is reported. A set that is present but invalid is moved
// aside and started again, so the request applies as usual.
#[test]
fn a_child_permission_request_shows_past_an_unreadable_child_set() {
    for_child_providers(|c| {
        make_dir_blocking_file(&c.file("children.json"));
        assert_diag(&c.ask("child-a", 400), "partial", "probe_unavailable");
        assert_eq!(c.shown(), "notify", "{}", c.provider);
        let raw = c.text("children-lifecycle.json");
        assert!(raw.contains("approval_requested"), "{raw}");
    });
    for_child_providers(|c| {
        c.write("children.json", b"{not json");
        assert_eq!(c.ask("child-a", 400).disposition, "applied");
        assert_eq!(c.shown(), "notify", "{}", c.provider);
    });
}

struct TurnCase {
    fx: Fixture,
    id_field: &'static str,
    tool: &'static str,
}

impl std::ops::Deref for TurnCase {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.fx
    }
}

impl TurnCase {
    fn on(&self, turn_id: &str, name: &str, mut patch: Value, at: u64) -> LifecycleResult {
        patch[self.id_field] = json!(turn_id);
        self.hook(name, patch, at)
    }
    fn prompt(&self, text: &str, at: u64) {
        self.on("turn-1", "UserPromptSubmit", json!({"prompt": text}), at);
    }
    fn stop_turn(&self, active: bool, at: u64) -> LifecycleResult {
        self.on("turn-1", "Stop", json!({"stop_hook_active": active}), at)
    }
    fn stop_after_first_prompt(&self) {
        self.prompt("start", 300);
        self.stop_turn(false, 400);
    }
    fn continuation_tool(&self) {
        self.on(
            "turn-1",
            "PreToolUse",
            json!({"tool_name": self.tool, "tool_use_id": "call-1"}),
            450,
        );
    }
    fn newest(&self) -> Value {
        let mut lc = self.json("lifecycle.json");
        lc["pools"]["general"]["observations"]
            .as_array_mut()
            .unwrap()
            .pop()
            .unwrap()
    }
    #[track_caller]
    fn assert_ended(&self, active: bool, at: u64) {
        assert_eq!(
            self.stop_turn(active, at).disposition,
            "applied",
            "{}",
            self.provider
        );
        assert_eq!(self.shown(), "stop", "{} at {at}", self.provider);
        let want = json!({"kind": "response_finished", "observed_mono_ns": mono(at)});
        assert_fields(&self.newest(), want);
    }
    #[track_caller]
    fn assert_superseded(&self, at: u64) {
        assert_eq!(self.shown(), "thinking", "{}", self.provider);
        let lc = self.json("lifecycle.json");
        let order = mono(at);
        let obs = lc["pools"]["general"]["observations"].as_array().unwrap();
        let end = obs
            .iter()
            .find(|i| i["observed_mono_ns"] == order)
            .expect("missing turn end");
        assert_eq!(end["turn_end"]["status"], "superseded", "{}", self.provider);
    }
}

fn for_turn_providers(session: &str, mut check: impl FnMut(&TurnCase)) {
    for (provider, id_field, tool) in TURN_PROVIDERS {
        let t = TurnCase {
            fx: Fixture::started(provider, session),
            id_field,
            tool,
        };
        check(&t);
    }
}

// A Stop hook that blocks lets the agent go on with the same turn, and the
// next Stop says so with `stop_hook_active`. Each of those Stops ends the turn
// again: the tab shows it finished, and the newest end follows the
// continuation's tool calls. The turn's id is the same on all of them.
#[test]
fn each_stop_after_a_blocked_stop_ends_the_turn_again() {
    for_turn_providers("blocked", |t| {
        t.on("turn-1", "UserPromptSubmit", json!({}), 300);
        for (i, active) in [false, true, true].into_iter().enumerate() {
            let at = 400 + 100 * i as u64;
            let p = json!({"tool_name": t.tool, "tool_use_id": format!("call-{at}")});
            t.on("turn-1", "PreToolUse", p, at);
            t.assert_ended(active, at + 50);
        }
    });
}

// A prompt typed while the turn runs is kept in the prompt record alone, and
// it shows the lead went on with the turn: after a second blocked Stop and
// such a prompt, the next Stop ends the turn though no tool ran between them.
#[test]
fn a_stop_after_a_prompt_typed_in_a_continuation_ends_the_turn_again() {
    for_turn_providers("typed", |t| {
        t.stop_after_first_prompt();
        t.stop_turn(true, 500);
        t.prompt("and this", 600);
        t.assert_ended(true, 700);
    });
}

// A turn end observed before a prompt of its own turn and written after it,
// as a Stop is when the prompt arrives while its checks run, does not end the
// turn: the prompt record alone holds that prompt, and it is newer.
#[test]
fn a_stop_older_than_a_prompt_typed_in_its_turn_leaves_the_turn_running() {
    for_turn_providers("raced", |t| {
        t.stop_after_first_prompt();
        t.continuation_tool();
        t.prompt("and this", 600);
        t.stop_turn(true, 500);
        t.assert_superseded(500);
    });
}

// Once a prompt of another turn was recorded, an end of the turn before it is
// that turn's end delivered again: after a blocked Stop's continuation ended
// and the next prompt began a new turn, the continuation's Stop delivered
// again leaves the new turn running.
#[test]
fn a_stop_of_a_turn_delivered_again_after_the_next_turn_began_is_a_repeat() {
    for_turn_providers("replayed", |t| {
        t.stop_after_first_prompt();
        t.continuation_tool();
        t.stop_turn(true, 500);
        t.on("turn-2", "UserPromptSubmit", json!({"prompt": "next"}), 600);
        assert_eq!(
            t.stop_turn(true, 700).disposition,
            "skipped",
            "{}",
            t.provider
        );
        assert_eq!(t.shown(), "thinking", "{}", t.provider);
        assert_eq!(t.newest()["observed_mono_ns"], mono(600), "{}", t.provider);
    });
}

// A Stop observed before the next turn's prompt and written after it is that
// turn's last end, not a delivery of an earlier one: it is stored, superseded
// by the newer prompt, and leaves the new turn running.
#[test]
fn a_stop_observed_before_the_next_turns_prompt_is_stored_superseded() {
    for_turn_providers("late", |t| {
        t.stop_after_first_prompt();
        t.continuation_tool();
        t.on("turn-2", "UserPromptSubmit", json!({"prompt": "next"}), 600);
        t.stop_turn(true, 500);
        t.assert_superseded(500);
    });
}

// A Stop of a turn the lead went on with is that turn's new end, whatever its
// `stop_hook_active`: Codex 0.163.0 runs a turn again under the same id for
// input queued while it ran, and each run's Stop starts the flag false.
#[test]
fn a_turns_second_unblocked_stop_after_a_typed_prompt_ends_it_again() {
    for_turn_providers("steered", |t| {
        t.stop_after_first_prompt();
        t.prompt("and this", 450);
        t.assert_ended(false, 500);
    });
}

// Claude Code's `prompt_id` is the turn id of the lead's prompts and turn
// ends. A tool call, a compaction and a sub-agent's events keep none: request
// groups, keyed by turn id too, stay as they were, and two compactions in one
// turn are not stored as one.
#[test]
fn a_claude_prompt_id_is_the_turn_id_of_lead_prompts_and_turn_ends() {
    let pid = "4d1f6c3e-0b5a-4f8e-9c2d-7a6b5e4d3c2b";
    let cases = json!([
        ["UserPromptSubmit", {"prompt": "go"}, pid],
        ["Stop", {"stop_hook_active": false}, pid],
        ["StopFailure", {"error": "rate_limit"}, pid],
        ["PreToolUse", {"tool_name": "Bash", "tool_use_id": "call-1"}, null],
        ["PreCompact", {"trigger": "auto"}, null],
        ["UserPromptSubmit", {"agent_id": "child-a", "agent_type": "Explore"}, null],
        ["StopFailure", {"agent_id": "child-a", "agent_type": "Explore", "error": "overloaded"}, null],
    ]);
    for row in cases.as_array().unwrap() {
        let name = row[0].as_str().unwrap();
        let mut patch = row[1].clone();
        patch["prompt_id"] = json!(pid);
        let got = event("claude", name, "turns", patch)
            .observation
            .and_then(|o| o.correlation)
            .and_then(|c| c.turn_id);
        assert_eq!(got.as_deref(), row[2].as_str(), "{name}");
    }
}

// A Pi end has no turn id; its identity is the transport id of its delivery.
// The same delivery arriving again after newer records is still a repeat, and
// leaves the newer activity in place.
#[test]
fn a_pi_end_delivered_again_after_newer_records_is_still_a_repeat() {
    let fx = Fixture::started("pi", "settled");
    let settled = json!({"transport_id": "7b6e2c1a-4f3d-4e5a-9b8c-0d1e2f3a4b5c"});
    fx.hook("agent_settled", settled.clone(), 300);
    let tool = json!({"tool_name": "bash", "tool_use_id": "call-1"});
    fx.hook("tool_execution_start", tool, 400);
    assert_eq!(fx.shown(), "thinking");
    fx.hook("agent_settled", settled, 500);
    assert_eq!(fx.shown(), "thinking", "repeated end keeps newer activity");
}
