//! Antigravity CLI (`agy`) lifecycle, subagent lineage, quiet checks,
//! transient prompt/reply delivery, `--resume` lazy binding, clear replay
//! guard, and Esc status-database turn follower integration tests.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(target_os = "macos")]
use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};

use super::self_claim::{AGENT_LAUNCH, apply_as, install, self_owned_claim, stored_claim};
use super::turn_follower::observations_of_kind;
#[cfg(target_os = "macos")]
use super::turn_follower::{
    FOLLOW_CLOCK, follow_every, follower_lock, hold_follower_lock, last_request, recorded,
};
use super::*;
#[cfg(target_os = "macos")]
use wezterm_attention::agy_status::Unreadable;
use wezterm_attention::consumer::{NotDispatchedReason, delivery_bytes};
use wezterm_attention::hook_content::HookContent;
use wezterm_attention::lifecycle::outcome::Persistence;
use wezterm_attention::lifecycle::{
    HookOutcome, LifecycleResult, acknowledge_activity, apply_provider_event_with_outcome,
};
#[cfg(target_os = "macos")]
use wezterm_attention::turn_follower::{AgyTurn, Followed, FollowedTurn, follow_turn};

const LEAD: &str = "agy-lead-1";

#[cfg(target_os = "macos")]
fn parse_u128(value: &Value) -> u128 {
    value.as_str().unwrap().parse().unwrap()
}

fn done_step(index: u64, step_type: &str, content: &str) -> Value {
    json!({"step_index": index, "type": step_type, "status": "DONE", "content": content})
}

fn write_jsonl(path: &Path, rows: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body: Vec<String> = rows
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .collect();
    fs::write(path, format!("{}\n", body.join("\n"))).unwrap();
}

fn write_steps(path: &Path, steps: &[(&str, &str)]) {
    let rows: Vec<Value> = steps
        .iter()
        .enumerate()
        .map(|(idx, (kind, content))| done_step(idx as u64, kind, content))
        .collect();
    write_jsonl(path, &rows);
}

#[track_caller]
fn write_corrupt_user_input(transcript: &Path, previous_prompt: &str) {
    fs::write(
        transcript,
        format!(
            "{}\n{}\n{{\"step_index\":2,\"type\":\"USER_INPUT\",CORRUPT\n{}\n",
            done_step(0, "USER_INPUT", previous_prompt),
            done_step(1, "PLANNER_RESPONSE", "PRIOR_REPLY"),
            done_step(3, "PLANNER_RESPONSE", "")
        ),
    )
    .expect("write corrupt transcript");
}

fn agy_brain_dir(setup: &Setup, conv_id: &str) -> (PathBuf, PathBuf) {
    let artifact = setup
        ._scratch
        .0
        .join("app_data")
        .join("brain")
        .join(conv_id);
    let tx = artifact
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl");
    (artifact, tx)
}

fn tool_call(name: &str, id: &str) -> Value {
    json!({"toolCall": {"name": name, "id": id}})
}

fn post_tool(name: &str, id: &str) -> Value {
    json!({"toolCall": {"name": name, "id": id}, "error": ""})
}

fn kill_payload(call_id: &str, children: Option<&[&str]>) -> Value {
    let args = match children {
        Some(ids) => json!({"Action": "kill", "ConversationIds": ids}),
        None => json!({"Action": "kill_all"}),
    };
    json!({"toolCall": {"name": "manage_subagents", "id": call_id, "args": args}, "error": ""})
}

fn conv_payload(
    name: &str,
    conv_id: &str,
    transcript: &Path,
    prompt: &str,
    mut fields: Value,
) -> Value {
    fields["hookEventName"] = json!(name);
    fields["conversationId"] = json!(conv_id);
    fields["transcriptPath"] = json!(transcript.to_string_lossy());
    fields["cwd"] = json!("/tmp/project");
    fields["lastUserInput"] = json!(prompt);
    fields
}

#[track_caller]
fn apply_agy_payload(
    setup: &Setup,
    env: &BTreeMap<String, String>,
    payload: &Value,
    ts: u128,
) -> LifecycleResult {
    let name = payload["hookEventName"].as_str().unwrap();
    let ev = parse_provider_event("agy", name, payload, env);
    apply_as(setup, env, &ev, &mono_ns(ts))
}

fn available(text: &str) -> Value {
    json!({"availability": "available", "text": text})
}

fn absent() -> Value {
    json!({"availability": "absent"})
}

fn unsupported() -> Value {
    json!({"availability": "unsupported"})
}

#[track_caller]
fn assert_json_subset(actual: &Value, expected: &Value) {
    fn check(actual: &Value, expected: &Value, path: &str) {
        if let (Value::Object(a), Value::Object(e)) = (actual, expected) {
            for (k, ev) in e {
                let next = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                let av = a
                    .get(k)
                    .unwrap_or_else(|| panic!("missing key `{next}` in {actual}"));
                check(av, ev, &next);
            }
        } else {
            assert_eq!(actual, expected, "mismatch at `{path}` in {actual}");
        }
    }
    check(actual, expected, "");
}

fn read_json(path: PathBuf) -> Option<Value> {
    fs::read(path)
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("record JSON"))
}

fn shown_activity(binding_dir: &Path) -> Option<Value> {
    let activity = read_json(binding_dir.join("activity.json"))?;
    let clear = read_json(binding_dir.join("activity-clear.json"));
    let order = activity["observed_mono_ns"].as_str().unwrap_or("");
    if clear.is_some_and(|clear| order <= clear["observed_mono_ns"].as_str().unwrap_or("")) {
        return None;
    }
    Some(activity)
}

#[track_caller]
fn live_children_in(binding_dir: &Path) -> Vec<Value> {
    read_json_file::<Value>(binding_dir.join("children.json"))["live"]
        .as_array()
        .unwrap()
        .clone()
}

struct DeliveryProbe {
    sink: PathBuf,
    consumer: PathBuf,
    include: &'static str,
    strict: bool,
}

impl DeliveryProbe {
    fn flags(&self) -> Vec<&str> {
        let mut flags = vec![
            "--consumer",
            self.consumer.to_str().unwrap(),
            "--consumer-timeout-ms",
            "5000",
            self.include,
        ];
        if self.strict {
            flags.push("--strict");
        }
        flags
    }

    #[track_caller]
    fn deliver(&self, fx: &AgyFixture, payload: &Value) -> Value {
        let _ = fs::remove_file(&self.sink);
        fx.hook(payload, &self.flags());
        read_json_file(&self.sink)
    }

    #[track_caller]
    fn reject(&self, fx: &AgyFixture, payload: &Value) -> Output {
        let _ = fs::remove_file(&self.sink);
        let out = fx.raw_hook(payload, &self.flags());
        assert!(!out.status.success(), "hook unexpectedly succeeded");
        assert!(!self.sink.exists(), "hook unexpectedly wrote delivery");
        out
    }
}

struct AgyFixture {
    setup: Setup,
    artifact: PathBuf,
    tx: PathBuf,
    binding_dir: PathBuf,
}

struct AgyChild<'a> {
    fx: &'a AgyFixture,
    id: &'a str,
    dir: String,
}

impl AgyChild<'_> {
    fn event(&self, name: &str, mut fields: Value) -> ProviderEvent {
        fields["artifactDirectoryPath"] = json!(self.dir);
        fields["lastUserInput"] = json!("");
        event("agy", name, self.id, fields)
    }

    #[track_caller]
    fn apply(&self, name: &str, fields: Value, ts: u128) -> LifecycleResult {
        self.fx.setup.apply(&self.event(name, fields), &mono_ns(ts))
    }

    #[track_caller]
    fn start(&self, ts: u128) {
        assert_eq!(
            self.apply("SessionStart", json!({}), ts).disposition,
            "applied"
        );
    }

    #[track_caller]
    fn ask(&self, call_id: &str, ts: u128) -> LifecycleResult {
        self.apply("PreToolUse", tool_call("ask_question", call_id), ts)
    }

    #[track_caller]
    fn assert_ask(&self, call_id: &str, ts: u128, disp: &str) {
        assert_eq!(
            self.ask(call_id, ts).disposition,
            disp,
            "{} {call_id}",
            self.id
        );
    }

    #[track_caller]
    fn kill(&self, call_id: &str, targets: &[&str], ts: u128) -> LifecycleResult {
        self.apply("PostToolUse", kill_payload(call_id, Some(targets)), ts)
    }

    #[track_caller]
    fn assert_kill(&self, call_id: &str, targets: &[&str], ts: u128, disp: &str) {
        assert_eq!(
            self.kill(call_id, targets, ts).disposition,
            disp,
            "{call_id}"
        );
    }
}

impl AgyFixture {
    fn claimed() -> Self {
        let setup = Setup::claimed();
        let (artifact, tx) = agy_brain_dir(&setup, LEAD);
        let binding_dir = setup.binding_dir("agy", LEAD);
        Self {
            setup,
            artifact,
            tx,
            binding_dir,
        }
    }

    fn bound() -> Self {
        let fx = Self::claimed();
        fx.apply("SessionStart", json!({}), 200);
        fx
    }

    fn make_exe(&self, name: &str, body: &str) -> PathBuf {
        let path = self.setup._scratch.0.join(name);
        write_script(&path, body)
    }

    fn write_steps(&self, steps: &[(&str, &str)]) {
        write_steps(&self.tx, steps);
    }

    fn link_child(&self, parent: &str, child: &str, role: &str) -> String {
        let brain = self.setup._scratch.0.join("app_data").join("brain");
        write_agy_child_link(&brain, parent, child, role, "self")
            .to_string_lossy()
            .into_owned()
    }

    fn child<'a>(&'a self, id: &'a str, role: &str) -> AgyChild<'a> {
        let dir = self.link_child(LEAD, id, role);
        AgyChild { fx: self, id, dir }
    }

    fn lead(&self, name: &str, prompt: &str, fields: Value) -> Value {
        conv_payload(name, LEAD, &self.tx, prompt, fields)
    }

    fn pre(&self, prompt: &str, inv: u64, steps: u64, mut fields: Value) -> Value {
        fields["invocationNum"] = json!(inv);
        fields["initialNumSteps"] = json!(steps);
        self.lead("PreInvocation", prompt, fields)
    }

    fn stop(&self, prompt: &str, exec_num: u64, mut fields: Value) -> Value {
        fields["terminationReason"] = json!("NO_TOOL_CALL");
        fields["fullyIdle"] = json!(true);
        fields["continuationActive"] = json!(false);
        fields["executionNum"] = json!(exec_num);
        self.lead("Stop", prompt, fields)
    }

    #[track_caller]
    fn apply(&self, name: &str, fields: Value, ts: u64) -> LifecycleResult {
        self.setup.apply_hook("agy", name, LEAD, fields, ts)
    }

    fn raw_hook(&self, payload: &Value, flags: &[&str]) -> Output {
        let name = payload["hookEventName"].as_str().unwrap();
        event_hook(&self.setup, "agy", name, flags, payload)
    }

    #[track_caller]
    fn hook(&self, payload: &Value, flags: &[&str]) -> Output {
        let out = self.raw_hook(payload, flags);
        assert!(
            out.status.success(),
            "{} exited with {}: {}",
            payload["hookEventName"],
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    #[track_caller]
    fn strict(&self, payload: &Value) -> Output {
        self.hook(payload, &["--strict"])
    }

    fn probe(&self, name: &str, include: &'static str, strict: bool) -> DeliveryProbe {
        let sink = self.setup._scratch.0.join(format!("{name}-delivery.json"));
        let consumer = self.make_exe(
            &format!("{name}-consumer"),
            &format!("/bin/cat > '{}'", sink.display()),
        );
        DeliveryProbe {
            sink,
            consumer,
            include,
            strict,
        }
    }

    fn activity(&self) -> Option<Value> {
        shown_activity(&self.binding_dir)
    }

    #[track_caller]
    fn assert_type(&self, expected: &str) {
        let act = self
            .activity()
            .unwrap_or_else(|| panic!("expected activity `{expected}`, found none"));
        assert_eq!(act["type"], expected, "{act}");
    }

    #[track_caller]
    fn live_children(&self) -> Vec<Value> {
        live_children_in(&self.binding_dir)
    }

    #[track_caller]
    fn live_ids(&self) -> Vec<String> {
        self.live_children()
            .into_iter()
            .map(|e| e["agent_id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[track_caller]
    fn kill(&self, call_id: &str, targets: Option<&[&str]>, ts: u64) -> LifecycleResult {
        self.apply("PostToolUse", kill_payload(call_id, targets), ts)
    }

    #[track_caller]
    fn assert_kill(&self, call_id: &str, targets: Option<&[&str]>, ts: u64, disp: &str) {
        assert_eq!(
            self.kill(call_id, targets, ts).disposition,
            disp,
            "{call_id}"
        );
    }

    fn quiet_checker(&self, name: &str, extra: &str) -> PathBuf {
        let reply = "printf '{\"quiet\":true,\"answer\":\"controller_submitted\"}\\n'";
        let body = if extra.is_empty() {
            format!("/bin/cat >/dev/null\n{reply}")
        } else {
            format!("{extra}\n{reply}")
        };
        self.make_exe(name, &body)
    }

    fn write_checks(&self, events: &[&str], checker: &Path) {
        let path = PathBuf::from(&self.setup.env["WEZTERM_ATTENTION_DIR"]).join("checks.json");
        let checks: Vec<Value> = events
            .iter()
            .map(|ev| json!({"provider":"agy","event":ev,"kind":"quiet","name":"wezpup","executable":checker.to_string_lossy()}))
            .collect();
        fs::write(
            &path,
            serde_json::to_vec(&json!({"schema": 1, "checks": checks})).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[track_caller]
    fn assert_native_rejected(
        &self,
        case: &str,
        ev: &ProviderEvent,
        ts: u128,
        disp: &str,
        diag: Option<&str>,
        act_pers: Persistence,
    ) {
        let out = self.apply_outcome(ev, ts);
        let res = out.result.as_ref().expect("result");
        assert_eq!(res.disposition, disp, "{case}: {res:?}");
        assert_eq!(
            res.diagnostic.as_ref().map(|d| d.code.as_str()),
            diag,
            "{case}: {res:?}"
        );
        assert_eq!(out.persistence.activity, act_pers, "{case}");
        assert_eq!(
            out.persistence.native_state,
            Persistence::Rejected,
            "{case}"
        );
        let deliv = delivery_bytes(&out, HookContent::NotRequested, HookContent::NotRequested);
        assert_eq!(
            deliv,
            Err(NotDispatchedReason::NativeStateRejected),
            "{case}"
        );
    }

    fn apply_outcome(&self, ev: &ProviderEvent, ts: u128) -> HookOutcome {
        apply_provider_event_with_outcome(ev, &self.setup.env, &mono_ns(ts), &self.setup.ports())
    }

    fn edit_prompts(&self, edit: impl FnOnce(&mut Value)) {
        let path = self.binding_dir.join("prompts.json");
        let mut prompts: Value = read_json_file(&path);
        edit(&mut prompts);
        fs::write(&path, serde_json::to_vec(&prompts).unwrap()).unwrap();
    }

    #[track_caller]
    fn ack(&self, event_id: &str) {
        let (address, _) = pane_address(&self.setup.env).unwrap();
        let ack = acknowledge_activity(
            &state_root(&self.setup.env).unwrap(),
            &address,
            &self.setup.env["WEZTERM_ATTENTION_LAUNCH_ID"],
            event_id,
            "00000000020000000000",
        )
        .unwrap();
        assert_eq!(ack.disposition.as_str(), "applied");
    }

    /// Apply enough tool receipts to evict older entries from the general pool.
    /// Return the prior high-water stamp so a test can replay older work.
    #[track_caller]
    fn evict(&self, prompt: &str, execution_id: Option<&str>, call_prefix: &str) -> u128 {
        let snapshot: LifecycleSnapshot = read_json_file(self.binding_dir.join("lifecycle.json"));
        let latest_stamp = snapshot
            .pools
            .general
            .observations
            .iter()
            .map(|item| item.observed_mono_ns.parse::<u128>().unwrap())
            .max()
            .unwrap();
        for step in 0..33u128 {
            let call_id = format!("{call_prefix}-{step}");
            for (name, offset) in [("PreToolUse", step * 2 + 1), ("PostToolUse", step * 2 + 2)] {
                let mut payload = self.lead(name, prompt, post_tool("run_command", &call_id));
                if let Some(execution_id) = execution_id {
                    payload["executionId"] = json!(execution_id);
                }
                apply_agy_payload(
                    &self.setup,
                    &self.setup.env,
                    &payload,
                    latest_stamp + offset,
                );
            }
        }
        latest_stamp
    }
}

// --- macOS turn follower fixture and SQLite helpers ---

/// A `CortexStep` payload whose `requested_interaction` (field 56) holds a
/// `permission` member (field 21), as a step held at a command permission
/// prompt carries it as of `agy` 1.5.25.
#[cfg(target_os = "macos")]
const WAITING_PAYLOAD: &str = "0801C20305AA01020801E00800";
/// The same step once its prompt was approved: field 56 is gone.
#[cfg(target_os = "macos")]
const ANSWERED_PAYLOAD: &str = "0801E00800";

#[cfg(target_os = "macos")]
#[track_caller]
fn run_sqlite(db: &Path, sql: &str) {
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let out = Command::new("/usr/bin/sqlite3")
        .arg(db)
        .arg(sql)
        .output()
        .expect("run sqlite3");
    assert!(
        out.status.success(),
        "sqlite3 failed on {} with {sql}: {}",
        db.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "macos")]
#[track_caller]
fn set_step(db: &Path, idx: i64, status: i64, payload: Option<&str>) {
    let sql = match payload {
        Some(hex) => {
            format!(
                "UPDATE steps SET status = {status}, step_payload = X'{hex}' WHERE idx = {idx};"
            )
        }
        None => format!("UPDATE steps SET status = {status} WHERE idx = {idx};"),
    };
    run_sqlite(db, &sql);
}

#[cfg(target_os = "macos")]
#[track_caller]
fn open_next_permission_prompt(db: &Path, finished_index: i64) {
    let next = finished_index + 1;
    run_sqlite(
        db,
        &format!(
            "UPDATE steps SET status = 3, step_payload = X'{ANSWERED_PAYLOAD}' WHERE idx = {finished_index};
             INSERT INTO steps VALUES ({next}, 9, X'{WAITING_PAYLOAD}');"
        ),
    );
}

#[cfg(target_os = "macos")]
#[track_caller]
fn set_summary(db: &Path, conv_id: Option<&str>, idle: bool) {
    let (status, busy) = if idle {
        ("CASCADE_RUN_STATUS_IDLE", 0)
    } else {
        ("CASCADE_RUN_STATUS_RUNNING", 1)
    };
    let sql = match conv_id {
        Some(id) => format!(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT, not_fully_idle INTEGER);
             INSERT OR REPLACE INTO conversation_summaries VALUES ('{id}', '{status}', {busy});"
        ),
        None => format!(
            "UPDATE conversation_summaries SET status = '{status}', not_fully_idle = {busy};"
        ),
    };
    run_sqlite(db, &sql);
}

#[cfg(target_os = "macos")]
#[track_caller]
fn create_steps(db: &Path, insert_values: &str) {
    let sql = if insert_values.is_empty() {
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);".to_owned()
    } else {
        format!(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);\
             INSERT INTO steps VALUES {insert_values};"
        )
    };
    run_sqlite(db, &sql);
}

#[cfg(target_os = "macos")]
#[track_caller]
fn create_steps_with_payload(db: &Path, status: i64, payload: &str) {
    run_sqlite(
        db,
        &format!(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER, step_payload BLOB);
             INSERT INTO steps VALUES (0, 3, NULL), (1, {status}, X'{payload}');"
        ),
    );
}

#[cfg(target_os = "macos")]
#[track_caller]
fn follower_turn(request: &FollowRequest) -> &AgyTurn {
    let FollowedTurn::Agy(turn) = &request.turn else {
        panic!("expected AgyTurn follower request: {request:?}");
    };
    turn
}

#[cfg(target_os = "macos")]
struct ModeGuard(PathBuf);

#[cfg(target_os = "macos")]
impl ModeGuard {
    fn set(&self, mode: u32) {
        fs::set_permissions(&self.0, fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[cfg(target_os = "macos")]
impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o600));
    }
}

#[cfg(target_os = "macos")]
struct OnReadReset<'a>(&'a Setup);

#[cfg(target_os = "macos")]
impl Drop for OnReadReset<'_> {
    fn drop(&mut self) {
        *self.0.processes.on_read.lock().unwrap() = None;
    }
}

/// A monotonic clock each reading of which is later than the last, as the
/// real one is between polls.
#[cfg(target_os = "macos")]
struct Ticking(AtomicU64);

#[cfg(target_os = "macos")]
impl Clock for Ticking {
    fn monotonic_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(mono_ns(u128::from(self.0.fetch_add(10, Ordering::SeqCst))))
    }

    fn unix_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok("00000000099999999900".to_owned())
    }
}

#[cfg(target_os = "macos")]
type HookRequest = (Value, String, SyncSender<String>);

#[cfg(target_os = "macos")]
struct PollObs<'a> {
    binding_dir: &'a Path,
    conv: &'a Path,
    summaries: &'a Path,
    hooks: Option<&'a Sender<HookRequest>>,
    override_read: &'a mut Option<ProcessRead>,
}

#[cfg(target_os = "macos")]
impl PollObs<'_> {
    fn activity(&self) -> Option<Value> {
        shown_activity(self.binding_dir)
    }

    fn activity_type(&self) -> Option<String> {
        self.activity()
            .and_then(|a| a["type"].as_str().map(str::to_owned))
    }

    fn is_type(&self, kind: &str) -> bool {
        self.activity_type().as_deref() == Some(kind)
    }

    fn event_id(&self) -> Option<String> {
        self.activity()
            .and_then(|a| a["event_id"].as_str().map(str::to_owned))
    }

    fn first_child(&self) -> Option<Value> {
        read_json(self.binding_dir.join("children.json"))
            .and_then(|v| v["live"].as_array().and_then(|live| live.first().cloned()))
    }

    fn child_is(&self, status: &str, event: &str) -> bool {
        self.first_child()
            .is_some_and(|c| c["status"] == status && c["last_event"] == event)
    }

    fn waiting_child_notify(&self) -> bool {
        self.is_type("notify") && self.first_child().is_some_and(|c| c["status"] == "waiting")
    }

    fn child_resumed(&self) -> bool {
        self.is_type("thinking") && self.child_is("running", "tool")
    }

    #[track_caller]
    fn apply_hook(&self, payload: &Value, ts: u128) -> String {
        let hooks = self.hooks.expect("follow_ticking provides hook channel");
        let (done, applied) = sync_channel(0);
        hooks.send((payload.clone(), mono_ns(ts), done)).unwrap();
        applied.recv().unwrap()
    }

    fn settle_child(&self, child_db: &Path, child_idx: i64) {
        set_step(child_db, child_idx, 3, None);
        set_step(self.conv, 1, 3, None);
        set_summary(self.summaries, None, true);
    }

    fn agent_gone(&mut self) {
        *self.override_read = Some(ProcessRead::Gone);
    }
}

#[cfg(target_os = "macos")]
struct StageDriver<F> {
    stage: usize,
    stage_polls: usize,
    calls: usize,
    f: F,
}

#[cfg(target_os = "macos")]
impl<F> StageDriver<F> {
    fn finish(&self, followed: Followed) -> FollowRun {
        FollowRun {
            followed,
            stage: self.stage,
            calls: self.calls,
        }
    }
}

#[cfg(target_os = "macos")]
struct FollowRun {
    followed: Followed,
    stage: usize,
    calls: usize,
}

#[cfg(target_os = "macos")]
struct AgyFollowerFixture {
    fx: AgyFixture,
    req: FollowRequest,
    summaries: PathBuf,
    conv: PathBuf,
}

#[cfg(target_os = "macos")]
impl AgyFollowerFixture {
    #[track_caller]
    fn new(prompt_index: u64, prompt: &str, mut invocation_fields: Value) -> Self {
        let fx = AgyFixture::claimed();
        write_jsonl(&fx.tx, &[done_step(prompt_index, "USER_INPUT", prompt)]);
        let env = fx.setup.naming(AGENT_PID);
        let dir = fx.artifact.to_string_lossy().into_owned();
        invocation_fields["artifactDirectoryPath"] = json!(dir);
        invocation_fields["invocationNum"] = json!(0);
        let start = fx.lead(
            "SessionStart",
            prompt,
            json!({"artifactDirectoryPath": dir}),
        );
        let pre = fx.lead("PreInvocation", prompt, invocation_fields);
        for (payload, ts) in [(start, 200), (pre, 300)] {
            let res = apply_agy_payload(&fx.setup, &env, &payload, ts);
            assert_eq!(res.disposition, "applied", "{res:?}");
        }
        let req = last_request(&fx.setup);
        let turn = follower_turn(&req);
        let summaries = PathBuf::from(&turn.summaries_db);
        let conv = turn
            .conv_db
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                fx.setup
                    ._scratch
                    .0
                    .join("app_data")
                    .join("conversations")
                    .join(format!("{LEAD}.db"))
            });
        Self {
            fx,
            req,
            summaries,
            conv,
        }
    }

    #[track_caller]
    fn with_step(status: i64, payload: &str) -> Self {
        let f = Self::new(0, "hi", json!({"initialNumSteps": 1}));
        set_summary(&f.summaries, Some(LEAD), false);
        create_steps_with_payload(&f.conv, status, payload);
        f
    }

    #[track_caller]
    fn add_child(&self, child: &str, status: i64, payload: &str, ts: u128) -> PathBuf {
        let env = self.fx.setup.naming(AGENT_PID);
        let child_dir = self.fx.link_child(LEAD, child, "Worker");
        let (_, child_tx) = agy_brain_dir(&self.fx.setup, child);
        let start = conv_payload(
            "SessionStart",
            child,
            &child_tx,
            "",
            json!({"artifactDirectoryPath": child_dir}),
        );
        let parsed = parse_provider_event("agy", "SessionStart", &start, &env);
        assert_eq!(parsed.agent_id.as_deref(), Some(child));
        assert_eq!(
            apply_as(&self.fx.setup, &env, &parsed, &mono_ns(ts)).disposition,
            "applied"
        );
        let child_db = self.conv.with_file_name(format!("{child}.db"));
        create_steps_with_payload(&child_db, status, payload);
        child_db
    }

    fn lead_tool_payload(&self, tool_name: &str, call_id: &str) -> Value {
        self.fx.lead(
            "PreToolUse",
            "hi",
            json!({
                "artifactDirectoryPath": self.fx.artifact.to_string_lossy(),
                "toolCall": {"name": tool_name, "id": call_id}
            }),
        )
    }

    #[track_caller]
    fn ack_lead_ask(&self, call_id: &str) -> String {
        let env = self.fx.setup.naming(AGENT_PID);
        let ask = self.lead_tool_payload("ask_question", call_id);
        assert_eq!(
            apply_agy_payload(&self.fx.setup, &env, &ask, 400).disposition,
            "applied"
        );
        let hook_notify = self.fx.activity().unwrap();
        assert_eq!(hook_notify["type"], "notify");
        let id = hook_notify["event_id"].as_str().unwrap().to_owned();
        self.fx.ack(&id);
        id
    }

    #[track_caller]
    fn assert_sole_child_running(&self, context: &str) {
        let live = self.fx.live_children();
        assert_eq!(live.len(), 1, "{context}");
        assert_eq!(
            (live[0]["status"].clone(), live[0]["last_event"].clone()),
            (json!("running"), json!("tool")),
            "{context}"
        );
    }

    #[track_caller]
    fn assert_ended_idle(&self, case: &str, run: &FollowRun) {
        assert_eq!(recorded(&run.followed), "applied", "{case}");
        assert!(self.fx.activity().is_none(), "{case}");
    }

    fn install_stages<F>(
        &self,
        hooks: Option<Sender<HookRequest>>,
        f: F,
    ) -> (OnReadReset<'_>, Arc<Mutex<StageDriver<F>>>)
    where
        F: FnMut(&mut usize, usize, &mut PollObs<'_>) + Send + 'static,
    {
        let binding_dir = self.fx.binding_dir.clone();
        let conv = self.conv.clone();
        let summaries = self.summaries.clone();
        let state = Arc::new(Mutex::new(StageDriver {
            stage: 0,
            stage_polls: 0,
            calls: 0,
            f,
        }));
        let watch = Arc::clone(&state);
        *self.fx.setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
            if pid != AGENT_PID {
                return None;
            }
            // Applying a hook reads the agent's process too, from the test
            // thread, while this call waits for that hook with state held.
            let Ok(mut driver) = watch.try_lock() else {
                return None;
            };
            let prev_stage = driver.stage;
            let polls = driver.stage_polls;
            let mut override_read = None;
            let mut obs = PollObs {
                binding_dir: &binding_dir,
                conv: &conv,
                summaries: &summaries,
                hooks: hooks.as_ref(),
                override_read: &mut override_read,
            };
            let d = &mut *driver;
            (d.f)(&mut d.stage, polls, &mut obs);
            d.calls += 1;
            d.stage_polls = if d.stage != prev_stage {
                0
            } else {
                d.stage_polls + 1
            };
            override_read
        }));
        (OnReadReset(&self.fx.setup), state)
    }

    fn follow_fixed<F>(&mut self, poll: Duration, f: F) -> FollowRun
    where
        F: FnMut(&mut usize, usize, &mut PollObs<'_>) + Send + 'static,
    {
        self.fx.setup.clock = FOLLOW_CLOCK;
        let (reset, state) = self.install_stages(None, f);
        let followed = follow_every(&self.fx.setup, &self.req, poll);
        drop(reset);
        state.lock().unwrap().finish(followed)
    }

    /// Run the follower with a ticking clock, applying hooks sent over `hooks`
    /// on the test thread. Because `on_read` fires both at poll top (unlocked)
    /// and inside locked writes, callbacks must request hooks only when unlocked.
    fn follow_ticking<F>(&self, f: F) -> FollowRun
    where
        F: FnMut(&mut usize, usize, &mut PollObs<'_>) + Send + 'static,
    {
        let clock = Ticking(AtomicU64::new(900));
        let (sender, hooks) = channel();
        let env = self.fx.setup.naming(AGENT_PID);
        let (reset, state) = self.install_stages(Some(sender), f);
        let followed = thread::scope(|scope| {
            let follower = scope.spawn(|| {
                follow_turn(
                    &self.req,
                    &self.fx.setup.env,
                    &RuntimePorts {
                        clock: &clock,
                        ..self.fx.setup.ports()
                    },
                    Duration::from_millis(5),
                    &mut || std::ops::ControlFlow::Break(()),
                )
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !follower.is_finished() {
                if std::time::Instant::now() > deadline {
                    self.fx.setup.processes.set(AGENT_PID, ProcessRead::Gone);
                }
                if let Ok((payload, stamp, done)) = hooks.recv_timeout(Duration::from_millis(5)) {
                    let name = payload["hookEventName"].as_str().unwrap().to_owned();
                    let event = parse_provider_event("agy", &name, &payload, &env);
                    let res = apply_as(&self.fx.setup, &env, &event, &stamp);
                    done.send(res.disposition.as_str().to_owned()).unwrap();
                }
            }
            follower.join().unwrap().expect("the follower runs")
        });
        drop(reset);
        state.lock().unwrap().finish(followed)
    }

    fn deny_waiting_child(
        &self,
        child_db: PathBuf,
        child_status: i64,
        lead_status: i64,
    ) -> FollowRun {
        self.follow_ticking(move |stage, _polls, obs| {
            if *stage == 0 && obs.waiting_child_notify() {
                set_step(&child_db, 1, child_status, Some(ANSWERED_PAYLOAD));
                set_step(obs.conv, 1, lead_status, None);
                set_summary(obs.summaries, None, true);
                *stage = 1;
            }
        })
    }
}

#[test]
fn agy_lead_turn_prompt_reply_observation_kind_and_wakeup_separation() {
    let fx = AgyFixture::claimed();
    let artifact_str = fx.artifact.to_string_lossy().into_owned();
    let prompts_path = fx.binding_dir.join("prompts.json");
    let lifecycle_path = fx.binding_dir.join("lifecycle.json");
    let with_meta = |exec_id: Option<&str>| {
        let mut fields = json!({
            "artifactDirectoryPath": artifact_str,
            "modelName": "gemini-3.8-flash-medium",
        });
        if let Some(id) = exec_id {
            fields["executionId"] = json!(id);
        }
        fields
    };

    // SessionStart binds the conversation.
    let start_out = fx.strict(&fx.lead("SessionStart", "Summarize the tests", with_meta(None)));
    assert!(start_out.stdout.is_empty());

    // Transcript ends on USER_INPUT -> real user prompt.
    fx.write_steps(&[("USER_INPUT", "Summarize the tests")]);
    let prompt_probe = fx.probe("prompt", "--include-prompt", true);
    let pre_inv = fx.pre("Summarize the tests", 0, 1, with_meta(Some("exec-1")));
    let prompt_delivery = prompt_probe.deliver(&fx, &pre_inv);
    let want_prompt = json!({"provider": "agy", "source_event": "PreInvocation", "observation_kind": "prompt_submitted"});
    assert_json_subset(&prompt_delivery, &want_prompt);
    assert!(prompt_delivery["observation_id"].is_string());
    assert_eq!(prompt_delivery["prompt"], available("Summarize the tests"));

    // Background subagent wakeup: PLANNER_RESPONSE followed by SYSTEM_MESSAGE
    // still sends invocationNum=0 and stale lastUserInput, but must NOT emit
    // PromptSubmitted or deliver --include-prompt.
    fx.write_steps(&[
        ("USER_INPUT", "Summarize the tests"),
        ("PLANNER_RESPONSE", "LAUNCHED"),
        ("SYSTEM_MESSAGE", "subagent done"),
    ]);
    let wakeup_delivery = prompt_probe.deliver(&fx, &pre_inv);
    assert!(
        wakeup_delivery.get("observation_id").is_none()
            && wakeup_delivery.get("observation_kind").is_none()
    );
    assert_eq!(wakeup_delivery["prompt"], unsupported());

    // Normal Stop with empty finalModelOutput falls back to transcript tail.
    fx.write_steps(&[
        ("USER_INPUT", "Summarize the tests"),
        ("PLANNER_RESPONSE", ""),
        ("PLANNER_RESPONSE", "All 67 tests pass."),
    ]);
    let stop_probe = fx.probe("stop", "--include-reply", true);
    let stop_payload = fx.stop("Summarize the tests", 1, with_meta(Some("exec-1")));
    let stop_delivery = stop_probe.deliver(&fx, &stop_payload);
    assert_eq!(stop_delivery["observation_kind"], "response_finished");
    assert_eq!(stop_delivery["reply"], available("All 67 tests pass."));
    // executionNum: 1 with continuationActive: false sets stop_hook_active: true.
    assert_eq!(
        observations_of_kind(&fx.binding_dir, "response_finished")[0]["stop_hook_active"],
        json!(true)
    );

    // After a newer turn writes a newer reply, replaying Turn 1's Stop keeps
    // its original observation_id and suppresses transcript fallback (while
    // populated finalModelOutput still delivers); a late Stop for an earlier
    // executionId also reports absent.
    let turn1_stop_id = stop_delivery["observation_id"].as_str().unwrap().to_owned();
    fx.write_steps(&[
        ("USER_INPUT", "Summarize the tests"),
        ("PLANNER_RESPONSE", "All 67 tests pass."),
        ("USER_INPUT", "Next turn"),
    ]);
    let turn1_prompts_bytes = fs::read(&prompts_path).unwrap();
    fx.strict(&fx.pre("Next turn", 0, 3, with_meta(Some("exec-2"))));
    // Simulate Turn 2's prompts.json write failing (leaving Turn 1 in
    // prompts.json while Turn 2 reached lifecycle.json): subsequent writes must
    // heal Turn 2 into prompts.json before tool traffic can evict Turn 2's
    // prompt from lifecycle.json.
    fs::write(&prompts_path, &turn1_prompts_bytes).unwrap();
    fx.write_steps(&[
        ("USER_INPUT", "Summarize the tests"),
        ("PLANNER_RESPONSE", "All 67 tests pass."),
        ("USER_INPUT", "Next turn"),
        ("PLANNER_RESPONSE", "Next turn reply."),
    ]);
    let replay_delivery = stop_probe.deliver(&fx, &stop_payload);
    assert_eq!(
        (
            &replay_delivery["observation_id"],
            &replay_delivery["reply"]
        ),
        (&json!(turn1_stop_id), &absent())
    );

    let mut fwd_stop = stop_payload.clone();
    fwd_stop["finalModelOutput"] = json!("Direct payload reply");
    let fwd_delivery = stop_probe.deliver(&fx, &fwd_stop);
    assert_eq!(
        (&fwd_delivery["observation_id"], &fwd_delivery["reply"]),
        (&json!(turn1_stop_id), &available("Direct payload reply"))
    );

    let reject_thinking = |payload: &Value| {
        let out = stop_probe.reject(&fx, payload);
        fx.assert_type("thinking");
        out
    };

    // A delayed PostToolUse for Turn 1 arriving after Turn 2's prompt must not
    // let Turn 1's Stop or an anonymous Stop claim Turn 2, flip thinking to
    // stop, or forward Turn 2's reply.
    let mut delayed_turn1_tool = fx.lead(
        "PostToolUse",
        "Summarize the tests",
        post_tool("run_command", "delayed-t1"),
    );
    delayed_turn1_tool["executionId"] = json!("exec-1");
    fx.strict(&delayed_turn1_tool);

    let stale_out =
        reject_thinking(&fx.stop("Summarize the tests", 0, with_meta(Some("exec-stale"))));
    assert!(
        String::from_utf8_lossy(&stale_out.stderr)
            .contains("turn end was superseded by newer native state")
    );
    reject_thinking(&fx.stop("Summarize the tests", 0, with_meta(None)));

    // Evict Turn 1's Stop and Turn 2's PromptSubmitted from the 64-entry
    // general pool with Turn 2 tool traffic: even after a delayed Turn 1
    // PostToolUse, replaying Turn 1's Stop is superseded, keeps Turn 2
    // thinking, and suppresses consumer delivery while real Turn 2's Stop
    // positively matches Turn 2's prompt record; after removing lifecycle.json,
    // replaying Turn 1 also stays superseded and suppresses delivery.
    fx.evict("Next turn", Some("exec-2"), "evict");
    delayed_turn1_tool["toolCall"]["id"] = json!("delayed-t1-after-evict");
    fx.strict(&delayed_turn1_tool);
    reject_thinking(&stop_payload);

    let turn2_stop = fx.stop("Next turn", 0, with_meta(Some("exec-2")));
    let turn2_delivery = stop_probe.deliver(&fx, &turn2_stop);
    fx.assert_type("stop");
    assert_eq!(turn2_delivery["reply"], available("Next turn reply."));

    // Same-execution continuation after evicting Turn 2's Stop(0), even if a
    // prior partial write had left prompts.json without last_execution_num:
    // the tool traffic heals last_execution_num into prompts.json before
    // Stop(0) is evicted, so replaying Stop(0) stays superseded and leaves
    // continuation 1 thinking without leaking its reply, while genuine Stop(1)
    // completes and delivers it.
    let strip_last_execution_num = || {
        fx.edit_prompts(|p| {
            assert_eq!(p["last_execution_num"], json!(0));
            p.as_object_mut().unwrap().remove("last_execution_num");
        });
    };
    strip_last_execution_num();
    fx.strict(&fx.pre("Next turn", 1, 4, with_meta(Some("exec-2"))));
    // PreInvocation continuation heals last_execution_num from lifecycle.json;
    // strip it again to also prove subsequent tool writes heal it before
    // evicting Stop(0) from the bounded pool.
    strip_last_execution_num();
    fx.evict("Next turn", Some("exec-2"), "cont-evict");
    fx.write_steps(&[
        ("USER_INPUT", "Summarize the tests"),
        ("PLANNER_RESPONSE", "All 67 tests pass."),
        ("USER_INPUT", "Next turn"),
        ("PLANNER_RESPONSE", "Next turn reply."),
        ("PLANNER_RESPONSE", "Continuation 1 reply."),
    ]);
    reject_thinking(&turn2_stop);

    let turn2_stop_cont1 = fx.stop("Next turn", 1, with_meta(Some("exec-2")));
    let cont1_delivery = stop_probe.deliver(&fx, &turn2_stop_cont1);
    fx.assert_type("stop");
    assert_eq!(cont1_delivery["reply"], available("Continuation 1 reply."));

    fs::remove_file(&lifecycle_path).unwrap();
    stop_probe.reject(&fx, &stop_payload);
    stop_probe.reject(&fx, &turn2_stop_cont1);

    // Even if last_execution_num was also lost before lifecycle.json was
    // deleted, replaying a numbered Stop without invocation evidence stays
    // superseded across repeated deliveries.
    fx.edit_prompts(|p| {
        p.as_object_mut().unwrap().remove("last_execution_num");
    });
    let _ = fs::remove_file(&lifecycle_path);
    stop_probe.reject(&fx, &turn2_stop_cont1);
    // Replaying the same Stop deduplicates to the Superseded record with
    // absent reply, and a higher executionNum on the rebuilt snapshot still
    // lacks live turn evidence and stays superseded.
    let lost_replay = stop_probe.deliver(&fx, &turn2_stop_cont1);
    assert_eq!(
        (&lost_replay["turn_end"]["status"], &lost_replay["reply"]),
        (&json!("superseded"), &absent())
    );
    stop_probe.reject(&fx, &fx.stop("Next turn", 2, with_meta(Some("exec-2"))));

    // Regression: after losing lifecycle.json while prompts.json holds an older
    // last_execution_num (0), a replayed Stop(1) (> 0) stays superseded BOTH as
    // the very first event after loss AND after a continuation PreToolUse
    // rebuilds lifecycle.json under the same executionId.
    let reset_lost_state = || {
        fx.edit_prompts(|p| {
            p["last_execution_num"] = json!(0);
            p.as_object_mut().unwrap().remove("execution_history_lost");
        });
        let _ = fs::remove_file(&lifecycle_path);
    };
    reset_lost_state();
    fx.strict(&fx.pre("Next turn", 2, 5, with_meta(Some("exec-2"))));
    reject_thinking(&turn2_stop_cont1);

    reset_lost_state();
    let rebuilt_tool = fx.lead("PreToolUse", "Next turn", json!({"executionId": "exec-2", "toolCall": {"name": "run_command", "id": "rebuilt-tool-1"}}));
    fx.strict(&rebuilt_tool);
    assert_eq!(
        read_json_file::<Value>(&prompts_path)["execution_history_lost"],
        json!(true)
    );
    reject_thinking(&turn2_stop_cont1);

    // Error Stop (ERROR) produces attempt_outcome, notify with
    // label, and unsupported reply (never leaks the prior turn's reply).
    let err_stop = fx.lead("Stop", "Next turn", json!({"executionId":"exec-2","terminationReason":"ERROR","fullyIdle":true,"continuationActive":false,"executionNum":0}));
    let err_delivery = stop_probe.deliver(&fx, &err_stop);
    assert_eq!(
        (&err_delivery["observation_kind"], &err_delivery["reply"]),
        (&json!("attempt_outcome"), &unsupported())
    );
    assert_json_subset(
        &fx.activity().unwrap(),
        &json!({"type": "notify", "label": "ERROR"}),
    );
}

#[test]
fn agy_transcript_parsing_and_hook_ended_stop_fail_closed() {
    let setup = Setup::new();
    let agent_env = setup.agent_env();
    let (_, tx) = agy_brain_dir(&setup, "hook-ended-conv");
    let stop_payload = conv_payload(
        "Stop",
        "hook-ended-conv",
        &tx,
        "/compact",
        json!({"executionId":"exec-1","terminationReason":"TERMINAL_CUSTOM_HOOK","error":"","fullyIdle":true,"continuationActive":false,"executionNum":0}),
    );
    // As of agy 1.6.0 a `/compact` that wrote its summary leaves a CHECKPOINT
    // step last and ends with TERMINAL_CUSTOM_HOOK; a hook that blocks with a
    // message leaves an ERROR_MESSAGE step last with an empty `error` (agy 1.5.16 probe).
    type HookCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str, Option<&'a str>);
    let hook_cases: [HookCase<'_>; 2] = [
        (
            "compact checkpoint",
            &[("USER_INPUT", "/compact"), ("CHECKPOINT", "summary")],
            "stop",
            None,
        ),
        (
            "blocked error message",
            &[("USER_INPUT", "go"), ("ERROR_MESSAGE", "blocked")],
            "notify",
            Some("TERMINAL_CUSTOM_HOOK"),
        ),
    ];
    for (name, steps, act_type, label) in hook_cases {
        write_steps(&tx, steps);
        let parsed = parse_provider_event("agy", "Stop", &stop_payload, &agent_env);
        assert_eq!(parsed.activity_type.as_deref(), Some(act_type), "{name}");
        assert_eq!(parsed.label.as_deref(), label, "{name}");
    }

    // Symlinked, relative, and empty transcriptPath on PreInvocation(inv=0) fail closed;
    // corrupt USER_INPUT boundary prevents leaking PRIOR_REPLY on Stop.
    let fx = AgyFixture::bound();
    fx.write_steps(&[
        ("USER_INPUT", "turn1"),
        ("PLANNER_RESPONSE", "PRIOR_REPLY"),
        ("SYSTEM_MESSAGE", "wakeup"),
    ]);
    let tx_link = fx.setup._scratch.0.join("tx-symlink.jsonl");
    symlink(&fx.tx, &tx_link).unwrap();
    let bad_probe = fx.probe("bad-tx", "--include-prompt", false);
    for (name, bad_path) in [
        ("symlink transcript", tx_link.as_path()),
        (
            "relative transcript",
            Path::new("relative/transcript.jsonl"),
        ),
    ] {
        let pre = conv_payload(
            "PreInvocation",
            LEAD,
            bad_path,
            "stale prompt",
            json!({"invocationNum": 0, "initialNumSteps": 3}),
        );
        let delivery = bad_probe.deliver(&fx, &pre);
        assert!(
            delivery.get("observation_id").is_none() && delivery.get("observation_kind").is_none(),
            "{name}"
        );
        assert_eq!(delivery["prompt"], unsupported(), "{name}");
    }
    let empty_pre = conv_payload(
        "PreInvocation",
        LEAD,
        Path::new(""),
        "stale prompt",
        json!({"invocationNum": 0}),
    );
    let parsed_empty = parse_provider_event("agy", "PreInvocation", &empty_pre, &fx.setup.env);
    assert!(parsed_empty.observation.is_none() && parsed_empty.diagnostic.is_some());

    write_corrupt_user_input(&fx.tx, "turn1");
    let stop_probe = fx.probe("corrupt-stop", "--include-reply", true);
    assert_eq!(
        stop_probe.deliver(&fx, &fx.stop("turn2", 0, json!({})))["reply"],
        absent()
    );
}

#[test]
fn agy_resume_self_claim_ownership_matrix() {
    let apply_resume = |s: &Setup,
                        env: &BTreeMap<String, String>,
                        conv: &str,
                        steps: &[(&str, &str)],
                        ts: u128| {
        let (_, tx) = agy_brain_dir(s, conv);
        write_steps(&tx, steps);
        let fields = json!({"invocationNum": 0, "initialNumSteps": steps.len()});
        let pre = conv_payload("PreInvocation", conv, &tx, steps.last().unwrap().1, fields);
        apply_agy_payload(s, env, &pre, ts)
    };
    let set_live_pid = |s: &Setup, pid: i32| {
        let tty = ControllingTerminal::Device(PANE_TTY_DEVICE);
        s.processes
            .set(pid, ProcessRead::Found(process_facts(pid, SHELL_PID, tty)));
    };

    // 1. Fresh pane lazily self-claims; same host `/new` replaces; live foreign host is blocked.
    let setup = Setup::new();
    let agent_env = setup.agent_env();
    let steps = [
        ("USER_INPUT", "old"),
        ("PLANNER_RESPONSE", "old"),
        ("USER_INPUT", "resumed prompt"),
    ];
    assert_eq!(
        apply_resume(&setup, &agent_env, "resumed-conv", &steps, 300).disposition,
        "applied"
    );
    let (_, tx2) = agy_brain_dir(&setup, "new-conv");
    let new_start = conv_payload(
        "SessionStart",
        "new-conv",
        &tx2,
        "brand new chat",
        json!({}),
    );
    assert_eq!(
        apply_agy_payload(&setup, &agent_env, &new_start, 400).disposition,
        "replaced"
    );
    let foreign_pid = AGENT_PID + 55;
    set_live_pid(&setup, foreign_pid);
    setup
        .processes
        .change(HOOK_PID, |facts| facts.parent_pid = foreign_pid);
    let mut foreign_env = agent_env;
    foreign_env.insert("WEZTERM_ATTENTION_HOST_PID".into(), foreign_pid.to_string());
    let foreign_pre = conv_payload(
        "PreInvocation",
        "hijack-conv",
        Path::new("/tmp/hijack.jsonl"),
        "hijack",
        json!({"invocationNum": 0}),
    );
    let refused = apply_agy_payload(&setup, &foreign_env, &foreign_pre, 500);
    assert_eq!(refused.disposition, "ignored", "{refused:?}");
    assert_eq!(
        refused.diagnostic.as_ref().map(|d| d.code.as_str()),
        Some("claim_stale")
    );

    // 2. Same-host self-owned claim reuses launch without mux; dead prior agent is replaced via mux;
    //    existing shell claim without launch id refuses without mux.
    for (name, kind, expected_disp, expect_mux_zero) in [
        ("same host reuses claim", "same", "applied", true),
        ("dead prior owner replaced", "dead", "applied", false),
        ("shell claim refused", "shell", "ignored", true),
    ] {
        let s = Setup::new();
        match kind {
            "same" => install(&s, &self_owned_claim(&s, AGENT_LAUNCH, AGENT_PID)),
            "dead" => {
                let dead_pid = AGENT_PID + 77;
                set_live_pid(&s, dead_pid);
                install(&s, &self_owned_claim(&s, AGENT_LAUNCH, dead_pid));
                s.processes.set(dead_pid, ProcessRead::Gone);
            }
            _ => s.claim(),
        }
        let mux_calls = expect_mux_zero.then(|| {
            let calls = Arc::new(AtomicUsize::new(0));
            let hook = Arc::clone(&calls);
            *s.panes.on_list.lock().unwrap() = Some(Arc::new(move || {
                hook.fetch_add(1, Ordering::SeqCst);
            }));
            s.panes.set(None);
            calls
        });
        let res = apply_resume(
            &s,
            &s.agent_env(),
            &format!("resume-{kind}"),
            &[("USER_INPUT", "hi")],
            300,
        );
        assert_eq!(res.disposition, expected_disp, "{name}: {res:?}");
        if let Some(calls) = mux_calls {
            assert_eq!(calls.load(Ordering::SeqCst), 0, "{name}");
        }
        match kind {
            "same" => assert_eq!(
                stored_claim(&s).unwrap()["launch_id"],
                json!(AGENT_LAUNCH),
                "{name}"
            ),
            "dead" => {
                let replaced = stored_claim(&s).unwrap();
                assert_ne!(replaced["launch_id"], json!(AGENT_LAUNCH), "{name}");
                assert_eq!(
                    replaced["owner_pid"],
                    json!(AGENT_PID.to_string()),
                    "{name}"
                );
            }
            _ => {}
        }
    }
}

#[test]
fn agy_quiet_checks_run_on_prompt_first_tool_and_normal_stop_only() {
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "auto prompt")]);
    fx.strict(&fx.lead("SessionStart", "auto prompt", json!({})));

    let log_file = fx.setup._scratch.0.join("quiet-inputs.ndjson");
    let log_cmd = format!(
        "line=$(/bin/cat)\nprintf '%s\\n' \"$line\" >> '{}'",
        log_file.display()
    );
    let checker = fx.quiet_checker("quiet-check", &log_cmd);
    let check_arg = format!("wezpup={}", checker.display());
    let quiet_flags = ["--quiet-check", &check_arg, "--strict"];

    // 1. PreInvocation(inv=0) runs before_thinking quiet check with prompt.
    // 2. First PreToolUse re-runs before_thinking; a second skips while keeping the note.
    // 3. Intra-turn PreInvocation(inv=1) and Stop(fullyIdle: false) keep the note.
    let quiet_thinking = json!({"type": "thinking", "hold_notes": {"wezpup": {"quiet": true}}});
    for payload in [
        fx.pre("auto prompt", 0, 1, json!({})),
        fx.lead(
            "PreToolUse",
            "auto prompt",
            tool_call("run_command", "call-tool-1"),
        ),
        fx.lead(
            "PreToolUse",
            "auto prompt",
            tool_call("run_command", "call-tool-2"),
        ),
        fx.pre("auto prompt", 1, 3, json!({})),
        fx.lead(
            "Stop",
            "auto prompt",
            json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
        ),
    ] {
        fx.hook(&payload, &quiet_flags);
        assert_json_subset(&fx.activity().unwrap(), &quiet_thinking);
    }

    // 4. Error Stop must NOT run quiet check (`not_applicable`).
    let err_stop = fx.lead(
        "Stop",
        "auto prompt",
        json!({"terminationReason": "ERROR", "fullyIdle": true}),
    );
    let err_out = fx.hook(
        &err_stop,
        &["--quiet-check", &check_arg, "--debug", "--strict"],
    );
    let err_env: Value = serde_json::from_slice(&err_out.stderr).unwrap();
    assert_eq!(
        err_env["result"]["hold_checks"][0]["reason"],
        "not_applicable"
    );

    // 5. Normal ResponseFinished Stop runs before_turn_end quiet check.
    fx.hook(&fx.stop("auto prompt", 0, json!({})), &quiet_flags);
    assert_json_subset(
        &fx.activity().unwrap(),
        &json!({"type": "stop", "hold_notes": {"wezpup": {"quiet": true}}}),
    );

    // Exactly 3 invocations: PreInvocation(0), first PreToolUse, and normal Stop.
    let logged: Vec<Value> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(logged.len(), 3, "{logged:?}");
    assert_eq!(logged[0]["prompt"], available("auto prompt"));
    for (i, (phase, src)) in [
        ("before_thinking", "PreInvocation"),
        ("before_thinking", "PreToolUse"),
        ("before_turn_end", "Stop"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_json_subset(&logged[i], &json!({"phase": phase, "source_event": src}));
    }
}

#[test]
fn agy_ask_question_surfaces_notify_request_and_answer_and_replayed_clear_does_not_wipe_new_turn() {
    let fx = AgyFixture::bound();
    let (address, _) = pane_address(&fx.setup.env).unwrap();
    let launch_id = &fx.setup.env["WEZTERM_ATTENTION_LAUNCH_ID"];
    let scope = json!({"address": address, "launch_id": launch_id, "binding_id": binding_id("agy", LEAD, launch_id)});
    let observe = |cursor: Option<&str>| -> Value {
        let mut args = vec!["observe", "--scope", "-"];
        if let Some(c) = cursor {
            args.extend(["--since", c]);
        }
        args.extend(["--for", "request", "--for", "answer", "--for", "turn_end"]);
        serde_json::from_slice(&run_hook(&fx.setup, &args, &scope).stdout).unwrap()
    };
    let cursor = observe(None)["result"]["cursor"]
        .as_str()
        .unwrap()
        .to_owned();

    // Blocking ask_question sets notify and emits request; PostToolUse restores thinking and emits answer.
    fx.apply("PreToolUse", tool_call("ask_question", "call-ask-1"), 300);
    fx.assert_type("notify");
    fx.apply("PostToolUse", post_tool("ask_question", "call-ask-1"), 400);
    fx.assert_type("thinking");

    let obs = observe(Some(&cursor));
    let events = obs["result"]["events"].as_array().unwrap();
    assert!(events.iter().any(|e| {
        e["event"] == "request"
            && e["request_kind"] == "question"
            && e["question_mode"] == "blocking"
            && e["tool_call_id"] == "call-ask-1"
    }));
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "answer" && e["tool_call_id"] == "call-ask-1")
    );

    // USER_CANCELED Stop clears activity with executionId=turn-1.
    let cancel_ev = event(
        "agy",
        "Stop",
        LEAD,
        json!({"terminationReason": "USER_CANCELED", "fullyIdle": true, "executionId": "turn-1"}),
    );
    assert_eq!(
        fx.setup.apply(&cancel_ev, &mono_ns(500)).disposition,
        "applied"
    );
    assert!(fx.activity().is_none());

    // New turn starts (turn-2) -> thinking; late replay of turn-1's cancel is skipped and keeps thinking.
    fx.apply(
        "PreInvocation",
        json!({"invocationNum": 0, "executionId": "turn-2"}),
        600,
    );
    fx.assert_type("thinking");
    let replay_res = fx.setup.apply(&cancel_ev, &mono_ns(700));
    assert_eq!(replay_res.disposition, "skipped", "{replay_res:?}");
    fx.assert_type("thinking");
}

#[test]
fn agy_subagents_walk_grandchild_messages_and_handle_kill_and_reconcile() {
    let fx = AgyFixture::claimed();
    let (child_dir, child_tx) = agy_brain_dir(&fx.setup, "child-1");
    let (grand_dir, grand_tx) = agy_brain_dir(&fx.setup, "grand-1");

    // Write invoke_subagent message JSON for child -> lead and grandchild -> child.
    let brain = fx.setup._scratch.0.join("app_data").join("brain");
    write_agy_child_link(&brain, LEAD, "child-1", "Worker", "self");
    write_agy_child_link(&brain, "child-1", "grand-1", "Leaf", "research");

    // Lead binds.
    let lead_start = fx.lead(
        "SessionStart",
        "spawn tree",
        json!({"artifactDirectoryPath": fx.artifact.to_string_lossy()}),
    );
    apply_agy_payload(&fx.setup, &fx.setup.env, &lead_start, 200);

    // Unlinked event with empty lastUserInput is skipped, never hijacks lead.
    let orphan = json!({"hookEventName":"SessionStart","conversationId":"orphan-1","cwd":"/tmp/project","lastUserInput":""});
    let skip_res = apply_agy_payload(&fx.setup, &fx.setup.env, &orphan, 250);
    assert!(skip_res.disposition == "skipped" && skip_res.diagnostic.is_none());

    // Child and grandchild SessionStart both link onto root lead's children.json.
    for (cid, dir, tx, ts) in [
        ("child-1", &child_dir, &child_tx, 300),
        ("grand-1", &grand_dir, &grand_tx, 310),
    ] {
        let p = conv_payload(
            "SessionStart",
            cid,
            tx,
            "",
            json!({"artifactDirectoryPath": dir.to_string_lossy()}),
        );
        let ev = parse_provider_event("agy", "SessionStart", &p, &fx.setup.env);
        assert_eq!(
            (ev.provider_session_id.as_deref(), ev.agent_id.as_deref()),
            (Some(LEAD), Some(cid)),
            "{cid}"
        );
        assert_eq!(
            fx.setup.apply(&ev, &mono_ns(ts)).disposition,
            "applied",
            "{cid}"
        );
    }
    assert_eq!(fx.live_children().len(), 2);

    // Child Stop with fullyIdle=false keeps child live while grandchild runs.
    let c1 = AgyChild {
        fx: &fx,
        id: "child-1",
        dir: child_dir.to_string_lossy().into_owned(),
    };
    c1.apply(
        "Stop",
        json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
        320,
    );
    assert_eq!(fx.live_children().len(), 2);

    // Child asks a question -> pane shows notify; lead kill stops child-1 and resumes thinking.
    c1.ask("child-q1", 330);
    fx.assert_type("notify");
    fx.kill("call-kill", Some(&["child-1"]), 350);
    assert_eq!(fx.live_ids(), ["grand-1"]);
    fx.assert_type("thinking");

    // Lead terminal Stop(fullyIdle=true) reconciles any remaining grandchild.
    fx.apply("Stop", json!({"terminationReason":"NO_TOOL_CALL","fullyIdle":true,"continuationActive":false,"executionNum":0}), 400);
    assert!(fx.live_children().is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_idle_canceled_and_guard_matrix() {
    let poll10 = Duration::from_millis(10);
    let poll5 = Duration::from_millis(5);
    // 1. Working -> Idle clears thinking and records agy_status user_interrupt.
    let mut f = AgyFollowerFixture::new(0, "hi", json!({"initialNumSteps": 1}));
    assert_eq!(follower_turn(&f.req).initial_step_count, 1);
    set_summary(&f.summaries, Some(LEAD), false);
    create_steps(&f.conv, "");
    let run = f.follow_fixed(poll10, |_s, polls, obs| {
        if polls == 1 {
            set_summary(obs.summaries, Some(LEAD), true);
        } else if polls > 4 {
            obs.agent_gone();
        }
    });
    f.assert_ended_idle("working to idle", &run);
    let intr = &observations_of_kind(&f.fx.binding_dir, "user_interrupt")[0];
    assert_eq!(intr["source_event"], "agy_status");

    // 2. Canceled step at idx >= initial_step_count fires even when summaries stay IDLE;
    //    older canceled step (< initial_step_count) and WAITING (9) without payload stay working.
    let mut f = AgyFollowerFixture::new(3, "turn 2", json!({"initialNumSteps": 4}));
    set_summary(&f.summaries, Some(LEAD), true);
    create_steps(&f.conv, "(2, 6), (4, 9)");
    let run = f.follow_fixed(poll10, |_s, polls, obs| {
        if polls == 2 {
            set_step(obs.conv, 4, 6, None);
        } else if polls > 5 {
            obs.agent_gone();
        }
    });
    f.assert_ended_idle("canceled step", &run);

    // 3. One idle reading does not end the turn until two consecutive readings agree.
    let mut f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let shown = Arc::new(Mutex::new(Vec::new()));
    let watch = Arc::clone(&shown);
    let run = f.follow_fixed(poll5, move |_s, polls, obs| {
        watch.lock().unwrap().push(obs.activity_type());
        match polls {
            2 | 8 => {
                set_step(obs.conv, 1, 3, None);
                set_summary(obs.summaries, Some(LEAD), true);
            }
            3 => {
                set_step(obs.conv, 1, 2, None);
                set_summary(obs.summaries, Some(LEAD), false);
            }
            _ => {}
        }
    });
    let shown = shown.lock().unwrap();
    assert!(
        shown.len() > 9 && shown[..10].iter().all(|a| a.as_deref() == Some("thinking")),
        "one idle: {shown:?}"
    );
    f.assert_ended_idle("one idle reading", &run);

    // 4. Corrupt child db, invalid children.json, or idle old PENDING step do not block lead idle.
    for name in [
        "garbage_child_db",
        "invalid_children_json",
        "old_pending_child_step",
    ] {
        let mut f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
        let child_db = f.add_child("agy-child-non-blocking", 2, ANSWERED_PAYLOAD, 350);
        let children_path = f.fx.binding_dir.join("children.json");
        let run = f.follow_fixed(poll5, move |_s, polls, obs| {
            if polls == 2 {
                match name {
                    "garbage_child_db" => fs::write(&child_db, b"not a sqlite database").unwrap(),
                    "invalid_children_json" => fs::write(&children_path, b"{not json").unwrap(),
                    _ => {
                        set_step(&child_db, 1, 1, None);
                        set_summary(obs.summaries, Some("agy-child-non-blocking"), true);
                    }
                }
                set_step(obs.conv, 1, 3, None);
                set_summary(obs.summaries, Some(LEAD), true);
            }
        });
        f.assert_ended_idle(name, &run);
    }

    // 5. Under execution_history_lost, suppressed Idle does not arm the two-reading Canceled gate.
    let mut f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    f.fx.edit_prompts(|p| p["execution_history_lost"] = json!(true));
    let run = f.follow_fixed(poll5, |stage, polls, obs| {
        if *stage != 0 {
            return;
        }
        match polls {
            2 => {
                set_step(obs.conv, 1, 3, None);
                set_summary(obs.summaries, None, true);
            }
            4 => set_step(obs.conv, 1, 6, None),
            5 => {
                set_step(obs.conv, 1, 2, None);
                set_summary(obs.summaries, Some(LEAD), false);
            }
            7 => {
                *stage = if obs.is_type("thinking") { 1 } else { 2 };
                set_step(obs.conv, 1, 6, None);
                set_summary(obs.summaries, None, true);
            }
            _ => {}
        }
    });
    assert_eq!(run.stage, 1, "history_lost single Canceled ended early");
    f.assert_ended_idle("history_lost", &run);

    // 6. Active killed step + malformed TEXT/NUL summary rows fail closed until valid IDLE arrives.
    let mut f = AgyFollowerFixture::new(0, "work", json!({"initialNumSteps": 1}));
    run_sqlite(
        &f.summaries,
        "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT, not_fully_idle);\
         INSERT INTO conversation_summaries VALUES ('agy-lead-1', 'CASCADE_RUN_STATUS_IDLE', 1);",
    );
    create_steps(&f.conv, "(1, 6), (2, 3)");
    let run = f.follow_fixed(poll10, |_s, polls, obs| match polls {
        2 => {
            assert!(obs.is_type("thinking"));
            run_sqlite(obs.conv, "DELETE FROM steps; INSERT INTO steps VALUES (1, 3), (2, 3);");
            run_sqlite(obs.summaries, "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle='true' WHERE conversation_id='agy-lead-1';");
        }
        4 => {
            assert!(obs.is_type("thinking"));
            run_sqlite(obs.summaries, "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE' || char(0) || 'INVALID', not_fully_idle=0 WHERE conversation_id='agy-lead-1';");
        }
        7 => {
            assert!(obs.is_type("thinking"));
            set_summary(obs.summaries, Some(LEAD), true);
        }
        _ => {}
    });
    f.assert_ended_idle("malformed summary", &run);
    assert!(run.calls >= 8, "malformed summary");

    // 7. Guards that keep thinking without ending: missing initialNumSteps (omits conv_db),
    //    and corrupt conv_db mid-wait (must not fall through to IDLE summary).
    for (name, missing_steps) in [
        ("missing initialNumSteps", true),
        ("corrupt conv_db mid-wait", false),
    ] {
        let mut f = if missing_steps {
            AgyFollowerFixture::new(3, "turn2", json!({}))
        } else {
            AgyFollowerFixture::new(0, "ask", json!({"initialNumSteps": 1}))
        };
        assert_eq!(
            follower_turn(&f.req).conv_db.is_none(),
            missing_steps,
            "{name}"
        );
        set_summary(&f.summaries, Some(LEAD), !missing_steps);
        create_steps(&f.conv, if missing_steps { "(1, 6)" } else { "(1, 9)" });
        let run = f.follow_fixed(poll10, move |_s, polls, obs| {
            if !missing_steps && polls == 1 {
                fs::write(obs.conv, b"corrupt-sqlite").unwrap();
            } else if polls >= 4 {
                obs.agent_gone();
            }
        });
        assert!(matches!(run.followed, Followed::HostGone), "{name}");
        f.fx.assert_type("thinking");
    }

    // 8. Symlinked summaries_db exits immediately with AgyStatusRefused(Foreign).
    let f = AgyFollowerFixture::new(0, "hi", json!({}));
    fs::create_dir_all(f.summaries.parent().unwrap()).unwrap();
    let real = f.fx.setup._scratch.0.join("real-summaries.db");
    fs::write(&real, b"").unwrap();
    symlink(&real, &f.summaries).unwrap();
    let got = follow_every(&f.fx.setup, &f.req, poll10);
    assert!(matches!(
        got,
        Followed::AgyStatusRefused(Unreadable::Foreign)
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_shows_a_permission_prompt_as_notify_and_takes_it_back_on_approval() {
    // As of agy 1.5.25 a command permission prompt runs no hook: the step
    // waits (status 9) with a requested interaction, runs again (status 2) on
    // approval, and ends in ERROR (7) with the summary settled when the user
    // refuses it from the menu, which runs no Stop either. Three prompts
    // follow one another here with no running reading between them: the
    // second after the next command's PreToolUse wrote thinking, the third
    // after the person saw the second's notify.
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let run_command = f.lead_tool_payload("run_command", "call-run-2");
    let root = state_root(&f.fx.setup.env).unwrap();
    let (address, _) = pane_address(&f.fx.setup.env).unwrap();
    let launch_id = f.fx.setup.env["WEZTERM_ATTENTION_LAUNCH_ID"].clone();
    let ack = move |id: &str| {
        let r =
            acknowledge_activity(&root, &address, &launch_id, id, "00000000020000000000").unwrap();
        assert_eq!(r.disposition.as_str(), "applied");
    };
    let seen = Arc::new(Mutex::new((Vec::<String>::new(), None::<String>)));
    let watch = Arc::clone(&seen);
    let mut sightings = 0usize;
    let run = f.follow_ticking(move |stage, polls, obs| {
        let shown = obs.activity();
        let shown_type = shown.as_ref().and_then(|a| a["type"].as_str());
        let shown_id = shown
            .as_ref()
            .and_then(|a| a["event_id"].as_str())
            .map(str::to_owned);
        let mut guard = watch.lock().unwrap();
        let new_notify = shown_type == Some("notify")
            && shown_id.as_ref().is_some_and(|id| !guard.0.contains(id));
        match *stage {
            // The follower has read the step running; the first prompt opens.
            0 if polls >= 2 => {
                set_step(obs.conv, 1, 9, Some(WAITING_PAYLOAD));
                *stage = 1;
            }
            1 if new_notify => {
                assert_eq!(shown.as_ref().unwrap()["source"], "agy");
                guard.0.push(shown_id.unwrap());
            }
            // The first notify stays one notify over several readings. Then
            // the first command is approved and ends, and the next one's
            // PreToolUse writes thinking before its prompt opens.
            1 if shown_type == Some("notify") => {
                sightings += 1;
                if sightings == 4 {
                    open_next_permission_prompt(obs.conv, 1);
                    let after_notify = parse_u128(&shown.as_ref().unwrap()["observed_mono_ns"]) + 1;
                    drop(guard);
                    assert_eq!(obs.apply_hook(&run_command, after_notify), "applied");
                    assert!(obs.is_type("thinking"));
                    *stage = 2;
                }
            }
            // The second prompt is called although no reading saw a step
            // running. The person sees it; it is approved, and the third
            // prompt opens at once.
            2 if new_notify => {
                let id = shown_id.unwrap();
                ack(&id);
                guard.0.push(id);
                open_next_permission_prompt(obs.conv, 2);
                *stage = 3;
            }
            // The third prompt is called again; it is approved.
            3 if new_notify => {
                guard.0.push(shown_id.unwrap());
                set_step(obs.conv, 3, 2, Some(ANSWERED_PAYLOAD));
                *stage = 4;
            }
            // The tab shows thinking again. The turn then ends as a refusal
            // from the menu leaves it: the step in ERROR, the summary
            // settled, and no Stop.
            4 if shown_type == Some("thinking") => {
                guard.1 = shown_id;
                set_step(obs.conv, 3, 7, None);
                set_summary(obs.summaries, None, true);
                *stage = 5;
            }
            _ => {}
        }
    });
    let (notify_ids, thinking_id) = &*seen.lock().unwrap();
    assert_eq!(run.stage, 5, "the follower did not show each step");
    // One notify for each prompt, however many readings found it open.
    assert_eq!(notify_ids.len(), 3);
    assert!(
        thinking_id
            .as_ref()
            .is_some_and(|id| !notify_ids.contains(id))
    );
    assert_eq!(recorded(&run.followed), "applied");
    assert!(f.fx.activity().is_none());
    // The prompts are shown, not recorded: only the interrupt comes from the
    // status databases.
    let snapshot: Value = read_json_file(f.fx.binding_dir.join("lifecycle.json"));
    let from_status: Vec<_> = snapshot["pools"]["general"]["observations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["source_event"] == "agy_status")
        .map(|item| item["kind"].clone())
        .collect();
    assert_eq!(from_status, vec![json!("user_interrupt")]);
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_leaves_hook_notify_standing_through_lead_and_child_waits() {
    // While a hook's notify stands (such as the lead's ask_question), neither a
    // lead waiting step nor a sub-agent's waiting step overwrites it or takes
    // it back when the step resumes: the child mark still updates independently.
    let mut f = AgyFollowerFixture::with_step(9, WAITING_PAYLOAD);
    let lead_id = f.ack_lead_ask("call-ask-1");
    let standing = Arc::new(Mutex::new(Vec::new()));
    let watch = Arc::clone(&standing);
    let run = f.follow_fixed(Duration::from_millis(5), move |_s, polls, obs| {
        watch.lock().unwrap().push(obs.event_id());
        match polls {
            4 => set_step(obs.conv, 1, 2, Some(ANSWERED_PAYLOAD)),
            10 => {
                set_step(obs.conv, 1, 3, None);
                set_summary(obs.summaries, None, true);
            }
            _ => {}
        }
    });
    let standing = standing.lock().unwrap();
    assert!(
        standing.len() > 10
            && standing[..10]
                .iter()
                .all(|id| id.as_deref() == Some(lead_id.as_str())),
        "lead wait: {standing:?}"
    );
    assert_eq!(recorded(&run.followed), "applied", "lead wait");

    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let child_db = f.add_child("agy-child-under-hook-notify", 2, ANSWERED_PAYLOAD, 350);
    let child_id = f.ack_lead_ask("lead-ask-child-wait");
    let mut sightings = 0usize;
    let run = f.follow_ticking(move |stage, polls, obs| {
        if *stage < 3 {
            assert_eq!(
                obs.event_id().as_deref(),
                Some(child_id.as_str()),
                "child wait stage={stage}"
            );
        }
        match *stage {
            0 if polls >= 2 => {
                set_step(&child_db, 1, 9, Some(WAITING_PAYLOAD));
                *stage = 1;
            }
            1 if obs.child_is("waiting", "permission") => {
                sightings += 1;
                if sightings >= 3 {
                    set_step(&child_db, 1, 2, Some(ANSWERED_PAYLOAD));
                    sightings = 0;
                    *stage = 2;
                }
            }
            2 if obs.child_is("running", "tool") => {
                sightings += 1;
                if sightings >= 3 {
                    obs.settle_child(&child_db, 1);
                    *stage = 3;
                }
            }
            _ => {}
        }
    });
    assert_eq!(run.stage, 3, "child wait");
    assert_eq!(recorded(&run.followed), "applied", "child wait");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_shows_a_sub_agents_permission_prompt_held_against_the_lead() {
    // As of agy 1.5.25 a sub-agent's command permission prompt runs no hook
    // either, and the lead's database shows nothing of it: only the child's
    // own database, beside the lead's, holds the waiting step. The prompt
    // marks the child waiting and the tab red, held against the lead's tool
    // calls as a Claude child's PermissionRequest is. A reading that cannot
    // read the child set, and the child's next prompt opening before the
    // next reading, keep both; approving the last prompt takes both back.
    const CHILD: &str = "agy-child-1";
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let child_db = f.add_child(CHILD, 2, ANSWERED_PAYLOAD, 350);
    let lead_tool = f.lead_tool_payload("run_command", "call-lead-2");
    let children_mode = ModeGuard(f.fx.binding_dir.join("children.json"));
    let held = Arc::new(Mutex::new(None::<String>));
    let held_w = Arc::clone(&held);
    let mut notify_id = None::<String>;
    let run = f.follow_ticking(move |stage, polls, obs| match *stage {
        // The follower has read the lead working; the child's command
        // stops at its prompt.
        0 if polls >= 2 => {
            set_step(&child_db, 1, 9, Some(WAITING_PAYLOAD));
            *stage = 1;
        }
        // The tab is red and the child waits. The lead calls a tool,
        // which leaves the notify standing.
        1 if obs.is_type("notify") => {
            let notify = obs.activity().unwrap();
            assert_eq!(notify["source"], "agy");
            assert_eq!(live_children_in(obs.binding_dir).len(), 1);
            assert!(obs.child_is("waiting", "permission"));
            *held_w.lock().unwrap() =
                Some(obs.apply_hook(&lead_tool, parse_u128(&notify["observed_mono_ns"]) + 1));
            assert_eq!(obs.event_id().as_deref(), notify["event_id"].as_str());
            notify_id = notify["event_id"].as_str().map(str::to_owned);
            *stage = 2;
        }
        // The notify stays one notify over several readings. Then one
        // reading cannot read the child set.
        2 => {
            assert_eq!(obs.event_id(), notify_id);
            if polls == 3 {
                children_mode.set(0o000);
                *stage = 3;
            }
        }
        3 => {
            children_mode.set(0o600);
            *stage = 4;
        }
        // The child's first command is approved and its next one stops at
        // its prompt before the next reading. The child never reads
        // running, and the notify stands for both prompts.
        4 | 5 => {
            assert_eq!(obs.event_id(), notify_id);
            let live = live_children_in(obs.binding_dir);
            assert_eq!(live.len(), 1);
            assert_eq!(live[0]["status"], "waiting");
            if *stage == 4 && polls == 2 {
                open_next_permission_prompt(&child_db, 1);
                *stage = 5;
            } else if *stage == 5 && polls == 3 {
                set_step(&child_db, 2, 2, Some(ANSWERED_PAYLOAD));
                *stage = 6;
            }
        }
        // The tab shows thinking again and the child runs. The child and
        // lead then finish.
        6 if obs.is_type("thinking") => {
            assert_eq!(live_children_in(obs.binding_dir).len(), 1);
            assert!(obs.child_is("running", "tool"));
            obs.settle_child(&child_db, 2);
            *stage = 7;
        }
        _ => {}
    });
    assert_eq!(run.stage, 7, "the follower did not show each step");
    assert_eq!(held.lock().unwrap().as_deref(), Some("ignored"));
    assert_eq!(recorded(&run.followed), "applied");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_child_resume_keeps_a_newer_child_hook() {
    // The follower stamps a sub-agent's resume just after its own mark, so a
    // child hook observed after that mark survives even when the polled step
    // later stops waiting.
    const CHILD: &str = "agy-child-hook-wins";
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let child_db = f.add_child(CHILD, 9, WAITING_PAYLOAD, 350);
    let (child_dir, child_tx) = agy_brain_dir(&f.fx.setup, CHILD);
    let child_ask = conv_payload(
        "PreToolUse",
        CHILD,
        &child_tx,
        "",
        json!({
            "artifactDirectoryPath": child_dir.to_string_lossy(),
            "toolCall": {"name": "ask_question", "id": "child-ask-1"}
        }),
    );
    let mut hook_stamp = None::<String>;
    let mut hook_notify_id = None::<String>;
    let run = f.follow_ticking(move |stage, polls, obs| match *stage {
        0 => {
            if let Some(child_entry) = obs.first_child()
                && child_entry["status"] == "waiting"
                && child_entry["last_event"] == "permission"
            {
                let marked = parse_u128(&child_entry["last_mono_ns"]);
                let stamp = mono_ns(marked + 5);
                let disp = obs.apply_hook(&child_ask, marked + 5);
                assert!(disp == "applied" || disp == "skipped", "{disp}");
                let updated = obs.first_child().unwrap();
                assert_eq!(updated["last_mono_ns"], stamp);
                assert_eq!(updated["status"], "waiting");
                let hook_notify = obs.activity().unwrap();
                assert_eq!(hook_notify["type"], "notify");
                hook_stamp = Some(stamp);
                hook_notify_id = hook_notify["event_id"].as_str().map(str::to_owned);
                set_step(&child_db, 1, 2, Some(ANSWERED_PAYLOAD));
                *stage = 1;
            }
        }
        1 => {
            let entry = obs.first_child().expect("child remains counted");
            assert_eq!(entry["status"], "waiting");
            assert_eq!(entry["last_event"], "permission");
            assert_eq!(entry["last_mono_ns"].as_str(), hook_stamp.as_deref());
            assert_eq!(obs.event_id(), hook_notify_id);
            if polls >= 3 {
                obs.settle_child(&child_db, 1);
                *stage = 2;
            }
        }
        _ => {}
    });
    assert_eq!(run.stage, 2);
    assert_eq!(recorded(&run.followed), "applied");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_follower_kept_out_of_the_lock_writes_nothing() {
    // An Agy turn end needs two readings, so a follower kept out of the lock
    // reads once and writes no record even when the database already shows a
    // canceled turn.
    let f = AgyFollowerFixture::with_step(6, ANSWERED_PAYLOAD);
    set_summary(&f.summaries, None, true);
    let _other = hold_follower_lock(&follower_lock(&f.fx.setup, "agy", LEAD), "another-prompt");
    let snapshot_dir = || -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(&f.fx.binding_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    fs::read(e.path()).unwrap(),
                )
            })
            .collect()
    };
    let before = snapshot_dir();
    let followed = follow_every(&f.fx.setup, &f.req, Duration::from_millis(5));
    assert!(
        matches!(followed, Followed::AlreadyFollowed),
        "{followed:?}"
    );
    assert_eq!(snapshot_dir(), before);
    f.fx.assert_type("thinking");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_does_not_readd_a_child_stopped_before_its_mark() {
    // A sub-agent that stops between the follower's unlocked read of the child
    // set and its locked mark write must not be added back or raise notify.
    const CHILD: &str = "agy-child-stopped-mid-poll";
    let mut f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let child_db = f.add_child(CHILD, 9, WAITING_PAYLOAD, 350);
    let children_path = f.fx.binding_dir.join("children.json");
    let observed = Arc::new(Mutex::new(Vec::<(Value, Option<String>)>::new()));
    let watch = Arc::clone(&observed);
    let run = f.follow_fixed(Duration::from_millis(5), move |stage, polls, obs| {
        match (*stage, polls) {
            // Poll 1 top read: leave CHILD counted so counted_child_ids sees it.
            (0, 0) => {}
            // Inside record_agy_user_wait's lock (after counted_child_ids,
            // before mark_child reads children.json): remove CHILD as if its
            // Stop hook committed first.
            (0, 1) => {
                let mut record = read_json(children_path.clone()).unwrap();
                record["live"] = json!([]);
                fs::write(&children_path, serde_json::to_vec(&record).unwrap()).unwrap();
                *stage = 1;
            }
            // Subsequent polls: record live children and shown activity.
            (1, 0..=2) => {
                let record = read_json(children_path.clone()).unwrap();
                watch
                    .lock()
                    .unwrap()
                    .push((record["live"].clone(), obs.activity_type()));
            }
            (1, 3) => {
                obs.settle_child(&child_db, 1);
                *stage = 2;
            }
            _ => {}
        }
    });
    assert!(run.stage >= 1);
    let observed = observed.lock().unwrap();
    assert!(!observed.is_empty());
    for (live, shown_type) in observed.iter() {
        assert_eq!(live, &json!([]), "stopped child was re-added: {live}");
        assert_eq!(
            shown_type.as_deref(),
            Some("thinking"),
            "stopped child raised activity: {shown_type:?}"
        );
    }
    assert_eq!(recorded(&run.followed), "applied");
    assert!(f.fx.live_children().is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_keeps_an_idle_lead_open_while_a_counted_child_runs_or_waits() {
    // Even if the lead's own summary reads idle with not_fully_idle = 0 across
    // multiple polls, a counted sub-agent that still runs or waits in agy's
    // databases keeps the turn open and still surfaces its permission prompt;
    // once the child also settles idle (including after denial without a Stop
    // hook), the turn ends and clears the child's waiting mark.
    const CHILD: &str = "agy-child-keeps-lead-open";
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let child_db = f.add_child(CHILD, 2, ANSWERED_PAYLOAD, 350);
    set_summary(&f.summaries, Some(CHILD), false);
    let mut wait_polls = 0usize;
    let run = f.follow_ticking(move |stage, polls, obs| match *stage {
        // After seeing the lead working, flip only the lead idle while the
        // child keeps running.
        0 if polls >= 2 => {
            set_step(obs.conv, 1, 3, None);
            set_summary(obs.summaries, Some(LEAD), true);
            *stage = 1;
        }
        // Across more than two polls of an idle lead, the turn stays open.
        // Then the child hits a command permission prompt while the lead is
        // still idle.
        1 => {
            assert!(obs.is_type("thinking"));
            if polls >= 4 {
                set_step(&child_db, 1, 9, Some(WAITING_PAYLOAD));
                *stage = 2;
            }
        }
        // The child's prompt still turns the tab red and marks the child
        // waiting even though the lead reads idle.
        2 if obs.is_type("notify") => {
            assert!(obs.child_is("waiting", "permission"));
            wait_polls += 1;
            if wait_polls >= 4 {
                // Deny the child prompt: step becomes ERROR (7) and child
                // summary settles idle with no Stop hook.
                set_step(&child_db, 1, 7, Some(ANSWERED_PAYLOAD));
                set_summary(obs.summaries, Some(CHILD), true);
                *stage = 3;
            }
        }
        _ => {}
    });
    assert_eq!(
        run.stage, 3,
        "follower ended before the child finished (stage {})",
        run.stage
    );
    assert_eq!(recorded(&run.followed), "applied");
    assert!(f.fx.activity().is_none());
    f.assert_sole_child_running("idle lead with counted child");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_clears_a_marked_child_when_denial_and_lead_idle_land_together() {
    // When a sub-agent's permission prompt is denied and both child and lead
    // settle idle (or the lead cancels) before the next poll — including inside
    // a continuation invocation where notify replaced thinking with no new lead
    // observation after an earlier Stop — the follower clears the child's
    // waiting mark and tab notify before exiting.
    for (name, continuation, lead_step, child_step) in [
        ("lead done + child error", false, 3, 7),
        ("lead + child canceled", false, 6, 6),
        ("continuation deny", true, 3, 7),
    ] {
        let mut f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
        let child_id = if continuation {
            "agy-child-continuation-deny"
        } else {
            "agy-child-denied-with-lead"
        };
        let child_ts = if continuation {
            let env = f.fx.setup.naming(AGENT_PID);
            let dir = json!({"artifactDirectoryPath": f.fx.artifact.to_string_lossy()});
            assert_eq!(
                apply_agy_payload(&f.fx.setup, &env, &f.fx.stop("hi", 0, dir.clone()), 400)
                    .disposition,
                "applied",
                "{name}"
            );
            assert_eq!(
                apply_agy_payload(&f.fx.setup, &env, &f.fx.pre("hi", 1, 1, dir), 500).disposition,
                "applied",
                "{name}"
            );
            f.req = last_request(&f.fx.setup);
            550
        } else {
            350
        };
        let child_db = f.add_child(child_id, 9, WAITING_PAYLOAD, child_ts);
        set_summary(&f.summaries, Some(child_id), false);
        let run = f.deny_waiting_child(child_db, child_step, lead_step);
        assert_eq!(run.stage, 1, "{name}");
        f.assert_ended_idle(name, &run);
        f.assert_sole_child_running(name);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_retains_mark_and_ours_after_transient_remark_failure() {
    // Transient remark failures (blocked activity.json write or transient
    // prompts.json read failure inside the lock returning Skipped with
    // event_id None) must retain both the earlier child mark and self.ours so
    // prompt 2's approval still clears the child mark and notify.
    for (name, child_id, file, delay_chmod) in [
        (
            "remark write fails",
            "agy-child-remark-fail",
            "activity.json",
            false,
        ),
        (
            "skipped without event_id",
            "agy-child-skipped-no-id",
            "prompts.json",
            true,
        ),
    ] {
        let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
        let child_db = f.add_child(child_id, 9, WAITING_PAYLOAD, 350);
        let guard = ModeGuard(f.fx.binding_dir.join(file));
        let run = f.follow_ticking(move |stage, polls, obs| match *stage {
            0 if obs.waiting_child_notify() => {
                open_next_permission_prompt(&child_db, 1);
                if delay_chmod {
                    *stage = 1;
                } else {
                    guard.set(0o000);
                    *stage = 2;
                }
            }
            1 => {
                guard.set(0o000);
                *stage = 2;
            }
            2 if delay_chmod || polls >= 1 => {
                guard.set(0o600);
                set_step(&child_db, 2, 2, Some(ANSWERED_PAYLOAD));
                *stage = 3;
            }
            3 => {
                let cleared = obs.child_resumed();
                // Settle early on failure instead of waiting for the 10 s timeout.
                if cleared || polls >= 19 {
                    obs.settle_child(&child_db, 2);
                    *stage = if cleared { 4 } else { 5 };
                }
            }
            _ => {}
        });
        assert_eq!(run.stage, 4, "{name}: mark or notify stayed stuck");
        assert_eq!(recorded(&run.followed), "applied", "{name}");
    }
}

#[test]
fn agy_subagent_kill_atomicity_waiting_semantics_and_delayed_kills() {
    // 1. Hook outcome reports observation_kind on Stop.
    let fx = AgyFixture::bound();
    let stop = event(
        "agy",
        "Stop",
        LEAD,
        json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
    );
    let out = fx.apply_outcome(&stop, 300);
    assert!(out.observation_id.is_some());
    assert_eq!(out.observation_kind.as_deref(), Some("response_finished"));

    // 2. Multi-id StopIds conflict is atomic; child StopIds conflict commits neither;
    //    delayed child kill still removes older target; self-kill works; delayed self-kill ignores.
    let fx = AgyFixture::bound();
    let (c1, c2) = (fx.child("c1", "worker"), fx.child("c2", "worker"));
    c1.start(300);
    c2.start(350);
    let children_path = fx.binding_dir.join("children.json");
    let before = fs::read_to_string(&children_path).unwrap();
    fx.assert_kill("call-k-conflict", Some(&["c1", "c2"]), 350, "partial");
    assert_eq!(before, fs::read_to_string(&children_path).unwrap());
    c1.assert_kill("child-k-conflict", &["c2"], 350, "conflict");
    assert_eq!(before, fs::read_to_string(&children_path).unwrap());
    c1.assert_kill("c1-old-self", &["c1"], 250, "ignored");
    assert_eq!(
        c1.apply("PreToolUse", tool_call("run_command", "c1-run"), 400)
            .disposition,
        "applied"
    );
    c1.assert_kill("c1-kill-c2", &["c2"], 380, "applied");
    assert_eq!(fx.live_ids(), ["c1"]);
    c1.assert_kill("c1-self-kill", &["c1"], 450, "applied");
    assert!(fx.live_children().is_empty());

    // 3. Sequential waiting child kills preserve notify until last waiting child is killed;
    //    newer waiting child survives delayed kill and kill_all.
    let fx = AgyFixture::bound();
    fx.child("w1", "worker").assert_ask("q-w1", 310, "applied");
    fx.child("w2", "worker").assert_ask("q-w2", 320, "skipped");
    assert_eq!(fx.live_ids(), ["w1", "w2"]);
    fx.assert_type("notify");
    fx.assert_kill("kill-w1", Some(&["w1"]), 350, "applied");
    assert_eq!(fx.live_ids(), ["w2"]);
    fx.assert_type("notify");
    fx.assert_kill("kill-w2", Some(&["w2"]), 360, "applied");
    assert!(fx.live_children().is_empty());
    fx.assert_type("thinking");

    fx.child("w3", "worker").assert_ask("q-w3", 460, "applied");
    for (id, targets) in [
        ("delayed-kill-w3", Some(&["w3"][..])),
        ("delayed-kill-all", None),
    ] {
        fx.kill(id, targets, 450);
        fx.assert_type("notify");
        assert_eq!(fx.live_ids(), ["w3"], "{id}");
    }

    // 4. Delayed lead kill still removes A when B's newer notify was answered; USER_CANCELED
    //    reconciles live children; lazy binding under shell claim conflicts with active binding.
    let fx = AgyFixture::bound();
    let (child_a, child_b) = (fx.child("child-a", "worker"), fx.child("child-b", "worker"));
    child_a.start(350);
    child_b.assert_ask("q-b", 500, "applied");
    assert_eq!(
        child_b
            .apply("PostToolUse", post_tool("ask_question", "q-b"), 550)
            .disposition,
        "applied"
    );
    fx.assert_kill("kill-a-delayed", Some(&["child-a"]), 400, "applied");
    assert_eq!(fx.live_ids(), ["child-b"]);
    fx.assert_type("notify");

    let cancel =
        json!({"terminationReason": "USER_CANCELED", "fullyIdle": true, "executionId": "turn-c"});
    assert_eq!(fx.apply("Stop", cancel, 600).disposition, "applied");
    assert!(fx.activity().is_none() && fx.live_children().is_empty());

    let (_, other_tx) = agy_brain_dir(&fx.setup, "other-session");
    write_steps(&other_tx, &[("USER_INPUT", "other")]);
    let other_pre = conv_payload(
        "PreInvocation",
        "other-session",
        &other_tx,
        "other",
        json!({"invocationNum": 0}),
    );
    let refused = apply_agy_payload(&fx.setup, &fx.setup.env, &other_pre, 700);
    assert_eq!(refused.disposition, "conflict", "{refused:?}");
    assert_eq!(
        refused.diagnostic.as_ref().map(|d| d.code.as_str()),
        Some("binding_conflict")
    );
}

#[test]
fn agy_malformed_post_tool_error_generic_child_post_tool_and_grandchild_parent_id() {
    let fx = AgyFixture::bound();

    // 1. Malformed non-string PostToolUse.error fails closed without killing subagents.
    let c1 = fx.child("c1", "worker");
    c1.assert_ask("q-1", 300, "applied");
    for args in [
        json!({"Action": "kill", "ConversationIds": ["c1"]}),
        json!({"Action": "kill_all"}),
    ] {
        let p = json!({"toolCall": {"name": "manage_subagents", "id": "bad-err", "args": args}, "error": 123});
        let bad_kill = event("agy", "PostToolUse", LEAD, p);
        assert!(bad_kill.stopped_child_ids.is_empty() && bad_kill.in_flight_task_ids.is_none());
        assert_eq!(bad_kill.action, ProviderAction::Observation);
        fx.setup.apply(&bad_kill, &mono_ns(320));
    }
    assert_eq!(fx.live_children().len(), 1);

    // 2. Generic child PostToolUse (e.g. run_command) stays Observation and
    // preserves child Waiting state so lead PreToolUse cannot clear notify.
    let generic_child_post = c1.event("PostToolUse", post_tool("run_command", "run-1"));
    assert_eq!(generic_child_post.action, ProviderAction::Observation);
    fx.setup.apply(&generic_child_post, &mono_ns(340));
    fx.apply("PreToolUse", tool_call("run_command", "lead-run"), 350);
    fx.assert_type("notify");

    // 3. Grandchild walks messages/*.json upward through mid-child to the root lead session id.
    let _mid_dir = fx.link_child(LEAD, "mid-child", "Worker");
    let grand_dir = fx.link_child("mid-child", "leaf-grand", "Worker");
    let body = json!({"hookEventName":"SessionStart","conversationId":"leaf-grand","artifactDirectoryPath":grand_dir,"lastUserInput":""});
    let grand_ev = parse_provider_event("agy", "SessionStart", &body, &fx.setup.env);
    assert_eq!(
        (
            grand_ev.provider_session_id.as_deref(),
            grand_ev.agent_id.as_deref()
        ),
        (Some(LEAD), Some("leaf-grand"))
    );
}

#[test]
fn claude_stop_hold_check_still_runs_when_optional_observation_field_is_malformed() {
    let fx = AgyFixture::claimed();
    fx.setup.apply_hook(
        "claude",
        "SessionStart",
        "c-hold",
        json!({"source": "startup"}),
        200,
    );
    let checker = fx.make_exe(
        "claude-hold-check",
        "/bin/cat >/dev/null\nprintf '{\"hold\":true,\"answer\":\"still_waiting\"}\\n'",
    );
    let check_arg = format!("jev={}", checker.display());
    // Malformed stop_hook_active (non-bool) causes observation parsing to fail
    // (event.observation = None), while activity_type is still "stop".
    let stop_payload = json!({
        "hook_event_name": "Stop", "session_id": "c-hold", "transcript_path": "/tmp/c-hold.jsonl",
        "cwd": "/tmp/project", "last_assistant_message": "Waiting for background job",
        "background_tasks": [{"id": "bg-1", "type": "shell", "status": "running", "description": "bg task"}],
        "stop_hook_active": "not-a-bool",
    });
    let out = event_hook(
        &fx.setup,
        "claude",
        "Stop",
        &["--hold-check", &check_arg, "--debug"],
        &stop_payload,
    );
    assert_output_ok(&out);
    let act = shown_activity(&fx.setup.binding_dir("claude", "c-hold")).unwrap();
    assert_json_subset(
        &act,
        &json!({"type": "stop", "hold_notes": {"jev": {"hold": true}}}),
    );
}

#[cfg(target_os = "macos")]
#[test]
fn agy_follower_clears_esc_during_stop_hook_continuation_without_new_observation() {
    let mut f = AgyFollowerFixture::new(
        0,
        "cont",
        json!({"executionId": "exec-cont", "initialNumSteps": 1}),
    );
    let env = f.fx.setup.naming(AGENT_PID);
    let dir_field = json!({"artifactDirectoryPath": f.fx.artifact.to_string_lossy()});
    let apply = |p: &Value, ts| apply_agy_payload(&f.fx.setup, &env, p, ts);
    let started = || f.fx.setup.followers.started.lock().unwrap().len();
    let poll = Duration::from_millis(10);

    // Normal Stop ends attempt 1 (ResponseFinished at t=400); follower #1 sees it ended and exits Skipped.
    apply(
        &f.fx.stop("cont", 0, json!({"executionId": "exec-cont"})),
        400,
    );
    set_summary(&f.summaries, Some(LEAD), false);
    create_steps(&f.conv, "");
    assert_eq!(
        recorded(&follow_every(&f.fx.setup, &f.req, poll)),
        "skipped"
    );

    // Stop hook continuation resumes the same turn with PreInvocation(inv=1),
    // writing thinking at t=500 with NO lead observation and spawning a new
    // invocation-scoped follower even while follower #1's lock is still held.
    let lock_path = follower_lock(&f.fx.setup, "agy", LEAD);
    let held_old = hold_follower_lock(&lock_path, &f.req.turn.key());
    let started_before = started();
    let pre1 = parse_provider_event(
        "agy",
        "PreInvocation",
        &f.fx.pre("cont", 1, 2, dir_field.clone()),
        &env,
    );
    assert!(pre1.observation.is_none());
    apply_as(&f.fx.setup, &env, &pre1, &mono_ns(500));
    drop(held_old);
    f.fx.assert_type("thinking");
    assert_eq!(started(), started_before + 1);
    let req2 = last_request(&f.fx.setup);
    assert_ne!(req2.turn.key(), f.req.turn.key());
    assert_eq!(follower_turn(&req2).initial_step_count, 2);

    // A tool-loop PreInvocation while follower #2 holds the lock does not spawn a duplicate follower.
    let held_new = hold_follower_lock(&lock_path, &req2.turn.key());
    let before_loop = started();
    apply(&f.fx.pre("cont", 2, 3, dir_field), 550);
    assert_eq!(started(), before_loop);
    drop(held_new);

    // A superseded Stop from an older execution persisted during continuation 1
    // must keep thinking and must NOT retire follower #2.
    let stale_res = apply(
        &f.fx.stop("old", 0, json!({"executionId": "exec-stale"})),
        600,
    );
    assert_eq!(stale_res.disposition, "ignored", "{stale_res:?}");
    f.fx.assert_type("thinking");

    // An old follower from invocation 0 cannot clear continuation 1's thinking
    // even if it already sees IDLE / canceled state; after execution_history_lost,
    // follower #2 must keep polling across an ambiguous Working -> Idle
    // transition without recording false Esc, and the SAME follower must still
    // catch a canceled step written later in conv_db.
    f.fx.edit_prompts(|p| p["execution_history_lost"] = json!(true));
    f.fx.setup.clock = FOLLOW_CLOCK;
    assert_eq!(
        recorded(&follow_every(&f.fx.setup, &f.req, poll)),
        "skipped"
    );
    f.fx.assert_type("thinking");

    let summaries_for_thread = f.summaries.clone();
    let conv_for_thread = f.conv.clone();
    let binding_dir_for_thread = f.fx.binding_dir.clone();
    let driver = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        set_summary(&summaries_for_thread, Some(LEAD), true);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            shown_activity(&binding_dir_for_thread).unwrap()["type"],
            "thinking"
        );
        run_sqlite(&conv_for_thread, "INSERT INTO steps VALUES (2, 6);");
    });
    let followed = follow_every(&f.fx.setup, &req2, Duration::from_millis(10));
    driver.join().unwrap();
    assert_eq!(recorded(&followed), "applied");
    assert!(f.fx.activity().is_none());
}

#[test]
fn agy_partial_and_covered_child_cleanup_rejects_native_state_delivery() {
    // Delayed manage_subagents kill covered by a newer activity-clear applies
    // child cleanup without stale binding_conflict while rejecting delivery.
    let fx = AgyFixture::bound();
    fx.child("child-a", "worker").start(300);
    let intr = ProviderEvent::agy_turn_interrupt(LEAD);
    assert_eq!(fx.setup.apply(&intr, &mono_ns(500)).disposition, "applied");
    let delayed = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_payload("kill-a-covered", Some(&["child-a"])),
    );
    fx.assert_native_rejected(
        "delayed kill over clear",
        &delayed,
        400,
        "applied",
        None,
        Persistence::Rejected,
    );
    assert!(fx.live_children().is_empty());

    // USER_CANCELED Stop beside future-schema children.json commits clear, marks
    // partial with future_schema, and suppresses consumer delivery.
    let fx = AgyFixture::bound();
    fx.apply("PreInvocation", json!({"invocationNum": 1}), 300);
    fx.assert_type("thinking");
    let launch_id = fx.setup.env["WEZTERM_ATTENTION_LAUNCH_ID"].as_str();
    let future = json!({"kind": "children", "schema": 999, "binding_id": binding_id("agy", LEAD, launch_id), "live": []});
    fs::write(
        fx.binding_dir.join("children.json"),
        serde_json::to_vec(&future).unwrap(),
    )
    .unwrap();
    let cancel = event(
        "agy",
        "Stop",
        LEAD,
        json!({"terminationReason": "USER_CANCELED", "fullyIdle": true}),
    );
    fx.assert_native_rejected(
        "cancel with future children",
        &cancel,
        400,
        "partial",
        Some("future_schema"),
        Persistence::Confirmed,
    );
    assert!(fx.activity().is_none());
}

#[test]
fn agy_quiet_continuation_wakeup_and_unseen_stop_with_checks_json() {
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "human prompt")]);

    // 1. Human turn ends with an unread stop.
    fx.strict(&fx.lead("SessionStart", "human prompt", json!({})));
    fx.strict(&fx.stop("human prompt", 0, json!({})));
    let human_stop = fx.activity().unwrap();
    let human_stop_id = human_stop["event_id"].as_str().unwrap().to_owned();
    assert_eq!(human_stop["type"], "stop");

    // 2. Register quiet checks for agy via checks.json (no CLI --quiet-check flag).
    let check_log = fx.setup._scratch.0.join("agy-checks-json-calls.log");
    let quoted = format!(
        "'{}'",
        check_log.display().to_string().replace('\'', "'\\''")
    );
    let checker = fx.quiet_checker(
        "agy-checks-json-quiet",
        &format!("/bin/cat >/dev/null\nprintf 'called\\n' >> {quoted}"),
    );
    fx.write_checks(&["PreInvocation", "PreToolUse", "Stop"], &checker);
    let check_calls = || fs::read_to_string(&check_log).map_or(0, |t| t.lines().count());
    let latest_stop_id = || {
        observations_of_kind(&fx.binding_dir, "response_finished")
            .last()
            .unwrap()["observation_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let assert_quiet_with_unseen = |expected_type: &str, ctx: &str| {
        let act = fx.activity().unwrap();
        assert_eq!(act["type"], expected_type, "{ctx}: {act}");
        let want = json!({"hold_notes": {"wezpup": {"quiet": true}}, "unseen_stop": {"event_id": human_stop_id}});
        assert_json_subset(&act, &want);
    };

    // 3. Application turn runs PreInvocation(0) -> PreToolUse -> Stop(exec=0)
    // -> Stop-hook continuation PreInvocation(inv=1) -> PreToolUse -> Stop(exec=1)
    // -> tool-free continuation PreInvocation(inv=2) -> Stop(exec=2);
    // every step lands in its expected activity, stays quiet, and keeps the
    // unread human unseen_stop, and each continuation Stop records its own end.
    let auto_stop = |n| fx.stop("auto prompt", n, json!({"executionId": "exec-auto"}));
    let auto_inv = |n, steps| fx.pre("auto prompt", n, steps, json!({"executionId": "exec-auto"}));
    let auto_tool = |id| {
        fx.lead(
            "PreToolUse",
            "auto prompt",
            json!({"executionId": "exec-auto", "toolCall": {"name": "run_command", "id": id}}),
        )
    };
    let mut stop_ids = Vec::new();
    let (stop_exec1, stop_exec2) = (auto_stop(1), auto_stop(2));
    for (expected_type, payload) in [
        ("thinking", auto_inv(0, 1)),
        ("thinking", auto_tool("call-1")),
        ("stop", auto_stop(0)),
        ("thinking", auto_inv(1, 2)),
        ("thinking", auto_tool("call-2")),
        ("stop", stop_exec1.clone()),
        ("thinking", auto_inv(2, 3)),
        // Delayed replay of Stop(exec=1) during continuation 2 must not close
        // continuation 2 or replace Stop(exec=1)'s observation id.
        ("thinking", stop_exec1),
        ("stop", stop_exec2.clone()),
    ] {
        let name = payload["hookEventName"].as_str().unwrap();
        fx.strict(&payload);
        assert_quiet_with_unseen(expected_type, name);
        if name == "Stop" {
            stop_ids.push(latest_stop_id());
        }
    }
    assert_eq!(stop_ids.len(), 4);
    assert!(stop_ids[0] != stop_ids[1] && stop_ids[2] == stop_ids[1] && stop_ids[3] != stop_ids[1]);
    // Immediate replay of Stop(exec=2) still deduplicates to the stored end.
    fx.strict(&stop_exec2);
    assert_eq!(latest_stop_id(), stop_ids[3]);

    // 4. Confirmed background wakeup (invocationNum=0, transcript ending in SYSTEM_MESSAGE
    // after a completed PLANNER_RESPONSE) over the quiet stop preserves quiet note and
    // unseen_stop via continues_turn without running before_thinking or appending a prompt.
    fx.write_steps(&[
        ("USER_INPUT", "auto prompt"),
        ("PLANNER_RESPONSE", "working"),
        ("SYSTEM_MESSAGE", "subagent done"),
    ]);
    let wakeup_payload = fx.pre("auto prompt", 0, 3, json!({}));
    let parsed_wakeup =
        parse_provider_event("agy", "PreInvocation", &wakeup_payload, &fx.setup.env);
    assert!(
        parsed_wakeup.continues_turn
            && !parsed_wakeup.is_lead_prompt
            && parsed_wakeup.observation.is_none()
    );

    let calls_before_wakeup = check_calls();
    let prompts_before_wakeup = observations_of_kind(&fx.binding_dir, "prompt_submitted").len();
    fx.strict(&wakeup_payload);
    assert_eq!(check_calls(), calls_before_wakeup);
    assert_eq!(
        observations_of_kind(&fx.binding_dir, "prompt_submitted").len(),
        prompts_before_wakeup
    );
    assert_quiet_with_unseen("thinking", "wakeup");

    // 4b. Lead PostToolUse for manage_subagents kill and kill_all during a quiet
    // turn preserves quiet hold_notes and unseen_stop while stopping the children.
    for (child_id, role) in [("quiet-w1", "worker-1"), ("quiet-w2", "worker-2")] {
        let dir = fx.link_child(LEAD, child_id, role);
        fx.strict(&json!({"hookEventName":"SessionStart","conversationId":child_id,"artifactDirectoryPath":dir,"cwd":"/tmp/project"}));
    }
    assert_eq!(fx.live_children().len(), 2);

    let kill_one = fx.lead(
        "PostToolUse",
        "auto prompt",
        kill_payload("call-kill-1", Some(&["quiet-w1"])),
    );
    let kill_all = fx.lead(
        "PostToolUse",
        "auto prompt",
        kill_payload("call-kill-all", None),
    );
    let ask_done = fx.lead("PostToolUse", "auto prompt", json!({"toolCall":{"name":"ask_question","id":"call-ask-done","args":{"questions":[]}},"error":""}));
    assert!(parse_provider_event("agy", "PostToolUse", &kill_one, &fx.setup.env).continues_turn);
    assert!(parse_provider_event("agy", "PostToolUse", &kill_all, &fx.setup.env).continues_turn);
    assert!(!parse_provider_event("agy", "PostToolUse", &ask_done, &fx.setup.env).continues_turn);

    fx.strict(&kill_one);
    assert_eq!(check_calls(), calls_before_wakeup);
    assert_quiet_with_unseen("thinking", "kill_one");
    assert_eq!(fx.live_ids(), ["quiet-w2"]);

    fx.strict(&kill_all);
    assert_eq!(check_calls(), calls_before_wakeup);
    assert_quiet_with_unseen("thinking", "kill_all");
    assert!(fx.live_children().is_empty());

    // Acknowledging the unseen_stop event_id succeeds while carried under quiet thinking.
    fx.ack(&human_stop_id);

    // 5. Fail-closed invocationNum=0 with an unreadable/missing transcriptPath must
    // NOT inherit quiet notes from a prior quiet stop.
    fx.strict(&auto_stop(3));
    let missing_tx = Path::new("/nonexistent/agy/transcript_full.jsonl");
    let bad_pre = conv_payload(
        "PreInvocation",
        LEAD,
        missing_tx,
        "new human prompt",
        json!({"invocationNum": 0, "initialNumSteps": 3}),
    );
    fx.strict(&bad_pre);
    let act = fx.activity().unwrap();
    assert_eq!(act["type"], "thinking");
    assert!(
        act.get("hold_notes").is_none() && act.get("unseen_stop").is_none(),
        "{act}"
    );

    // Genuine no-ID turn (PreInvocation(0) with valid USER_INPUT transcript and
    // no executionId) still transitions from thinking to stop on its no-ID Stop.
    fx.write_steps(&[("USER_INPUT", "anonymous prompt")]);
    fx.strict(&fx.pre("anonymous prompt", 0, 1, json!({})));
    fx.strict(&fx.stop("anonymous prompt", 0, json!({})));
    fx.assert_type("stop");

    // 6. Omitted-executionNum replay (continuationActive: true) must not reopen
    // on PreInvocation or a delayed PostToolUse, and a stale-execution Stop must
    // not run checks.json Stop checks.
    let no_ord_exec = json!({"executionId": "exec-no-ord"});
    fx.strict(&fx.pre("auto prompt", 0, 1, no_ord_exec.clone()));
    let no_ord_stop = fx.lead("Stop", "auto prompt", json!({"executionId":"exec-no-ord","terminationReason":"NO_TOOL_CALL","fullyIdle":true,"continuationActive":true}));
    fx.strict(&no_ord_stop);
    let no_ord_id = latest_stop_id();
    fx.strict(&fx.pre("auto prompt", 1, 2, no_ord_exec));
    let mut delayed_post = fx.lead(
        "PostToolUse",
        "auto prompt",
        post_tool("run_command", "delayed-no-ord"),
    );
    delayed_post["executionId"] = json!("exec-no-ord");
    fx.strict(&delayed_post);
    let calls_before_stale = check_calls();
    fx.strict(&no_ord_stop);
    assert_eq!(latest_stop_id(), no_ord_id);
    fx.assert_type("thinking");
    assert_eq!(check_calls(), calls_before_stale);

    let stale_stop = fx.stop("auto prompt", 0, json!({"executionId": "exec-old-checked"}));
    assert!(!fx.raw_hook(&stale_stop, &["--strict"]).status.success());
    assert_eq!(check_calls(), calls_before_stale);
    fx.assert_type("thinking");
}

#[test]
fn agy_unclaimed_prompt_holds_unseen_stop_until_first_tool_and_malformed_execution_id_keeps_lead_prompt()
 {
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "human turn")]);
    fx.strict(&fx.lead("SessionStart", "human turn", json!({})));
    fx.strict(&fx.lead(
        "Stop",
        "human turn",
        json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
    ));
    let unseen_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Unclaiming quiet check: PreInvocation(0) tentatively holds unseen_stop until
    // the turn's unclaimed first PreToolUse strips it.
    let unclaiming = fx.make_exe("agy-unclaiming-check", "/bin/cat >/dev/null");
    let check_arg = format!("wezpup={}", unclaiming.display());
    let unclaim_flags = ["--quiet-check", &check_arg, "--strict"];
    fx.hook(
        &fx.pre("second human turn", 0, 1, json!({})),
        &unclaim_flags,
    );
    assert_json_subset(
        &fx.activity().unwrap(),
        &json!({"type": "thinking", "unseen_stop": {"event_id": unseen_id}}),
    );
    let first_tool = fx.lead(
        "PreToolUse",
        "second human turn",
        tool_call("run_command", "call-unclaimed-1"),
    );
    fx.hook(&first_tool, &unclaim_flags);
    let after_tool = fx.activity().unwrap();
    assert_eq!(after_tool["type"], "thinking");
    assert!(after_tool.get("unseen_stop").is_none(), "{after_tool}");

    // Confirmed lead PreInvocation(0) with a malformed optional executionId must
    // still act as a lead prompt: it does not inherit prior quiet thinking notes,
    // still replaces a waiting child's notify, and enters Phase::BeforeThinking
    // (where Purpose::Quiet checks bypass with HistoryUnavailable because
    // observation is None).
    let claiming = fx.quiet_checker("agy-claiming-check", "");
    let claim_arg = format!("wezpup={}", claiming.display());
    fx.hook(
        &fx.pre("quiet turn", 0, 2, json!({})),
        &["--quiet-check", &claim_arg, "--strict"],
    );
    assert_eq!(
        fx.activity().unwrap()["hold_notes"]["wezpup"]["quiet"],
        json!(true)
    );

    let bad_exec_payload = fx.pre(
        "fresh prompt with bad exec id",
        0,
        3,
        json!({"executionId": "bad\nexec"}),
    );
    let parsed_bad = parse_provider_event("agy", "PreInvocation", &bad_exec_payload, &fx.setup.env);
    assert!(
        parsed_bad.is_lead_prompt
            && !parsed_bad.continues_turn
            && parsed_bad.observation.is_none()
            && parsed_bad.observation_diagnostic.is_some()
    );

    // Over quiet thinking with a claiming check: enters Phase::BeforeThinking,
    // bypasses Purpose::Quiet with history_unavailable because observation is None,
    // and does NOT inherit the prior turn's quiet note.
    let bad_exec_out = fx.hook(&bad_exec_payload, &["--quiet-check", &claim_arg, "--debug"]);
    let bad_exec_env: Value = serde_json::from_slice(&bad_exec_out.stderr).unwrap();
    assert_eq!(
        bad_exec_env["result"]["hold_checks"][0]["reason"],
        "history_unavailable"
    );
    let after_bad_exec = fx.activity().unwrap();
    assert_eq!(after_bad_exec["type"], "thinking");
    assert!(
        after_bad_exec.get("hold_notes").is_none(),
        "{after_bad_exec}"
    );

    // Over a waiting child's notify: replaces notify immediately instead of holding.
    let child_dir = fx.link_child(LEAD, "waiting-child", "worker");
    fx.strict(&json!({"hookEventName":"PreToolUse","conversationId":"waiting-child","artifactDirectoryPath":child_dir,"lastUserInput":"","toolCall":{"name":"ask_question","id":"q-wait"}}));
    fx.assert_type("notify");
    fx.hook(&bad_exec_payload, &[]);
    fx.assert_type("thinking");
}

#[test]
fn agy_anonymous_stop_reads_transcript_reply_and_keeps_guards() {
    let fx = AgyFixture::claimed();
    let artifact_str = fx.artifact.to_string_lossy().into_owned();
    let meta =
        || json!({"artifactDirectoryPath": artifact_str, "modelName": "gemini-4-neon-xhigh"});
    fx.strict(&fx.lead("SessionStart", "Turn 1", meta()));
    let stop_probe = fx.probe("anon-stop", "--include-reply", true);
    let start_turn = |label: &str| {
        fx.write_steps(&[("USER_INPUT", label)]);
        fx.strict(&fx.pre(label, 0, 1, meta()));
    };

    // 1. Short turn without executionId or finalModelOutput (as agy 1.5.16 and 1.5.25 emit).
    start_turn("Turn 1");
    fx.write_steps(&[
        ("USER_INPUT", "Turn 1"),
        ("PLANNER_RESPONSE", "Anonymous turn 1 reply."),
    ]);
    let stop_turn1 = fx.stop("Turn 1", 0, meta());
    let delivery = stop_probe.deliver(&fx, &stop_turn1);
    assert_eq!(delivery["turn_end"]["status"], "recorded");
    assert_eq!(delivery["reply"], available("Anonymous turn 1 reply."));

    // 2. Stop-hook continuation without executionId reads the continuation reply.
    fx.strict(&fx.pre("Turn 1", 1, 2, meta()));
    fx.write_steps(&[
        ("USER_INPUT", "Turn 1"),
        ("PLANNER_RESPONSE", "Anonymous turn 1 reply."),
        ("PLANNER_RESPONSE", "Anonymous continuation reply."),
    ]);
    assert_eq!(
        stop_probe.deliver(&fx, &fx.stop("Turn 1", 1, meta()))["reply"],
        available("Anonymous continuation reply.")
    );

    // 3. Long anonymous turn evicting prompt_submitted from the 64-entry general pool.
    start_turn("Turn 2");
    let base_mono = fx.evict("Turn 2", None, "anon-evict");
    let after_evict: LifecycleSnapshot = read_json_file(fx.binding_dir.join("lifecycle.json"));
    assert!(after_evict.pools.general.retention_floor_mono_ns.is_some());
    fx.write_steps(&[
        ("USER_INPUT", "Turn 2"),
        ("PLANNER_RESPONSE", "Anonymous long turn reply."),
    ]);
    assert_eq!(
        stop_probe.deliver(&fx, &fx.stop("Turn 2", 0, meta()))["reply"],
        available("Anonymous long turn reply.")
    );

    // 4. Corrupt USER_INPUT boundary after an active anonymous prompt still fails closed.
    start_turn("Turn 3");
    write_corrupt_user_input(&fx.tx, "Turn 2");
    assert_eq!(
        stop_probe.deliver(&fx, &fx.stop("Turn 3", 0, meta()))["reply"],
        absent()
    );

    // 5. Delayed anonymous Stop observed before a newer turn's PreInvocation is superseded
    //    and does not fall back to the newer turn's transcript tail.
    start_turn("Turn 4");
    fx.write_steps(&[
        ("USER_INPUT", "Turn 4"),
        ("PLANNER_RESPONSE", "Turn 4 reply."),
    ]);
    let delayed_ev = parse_provider_event("agy", "Stop", &stop_turn1, &fx.setup.env);
    let delayed_out = fx.apply_outcome(&delayed_ev, base_mono);
    assert!(!delayed_out.reply_transcript_attributable);
    let reply = wezterm_attention::providers::reply_content_for_outcome(
        &delayed_ev,
        &stop_turn1,
        true,
        &delayed_out,
    );
    assert!(matches!(reply, HookContent::Absent));

    // 6. Lost lifecycle.json stays fail-closed (Unknown ownership, no reply fallback).
    fs::remove_file(fx.binding_dir.join("lifecycle.json")).unwrap();
    stop_probe.reject(&fx, &stop_turn1);
}

#[test]
fn agy_background_pause_stays_nonterminal_and_clears_on_lead_wakeup() {
    let observe = |fx: &AgyFixture, cursor: Option<&str>| -> Value {
        let (address, _) = pane_address(&fx.setup.env).unwrap();
        let launch_id = &fx.setup.env["WEZTERM_ATTENTION_LAUNCH_ID"];
        let scope = json!({
            "address": address,
            "launch_id": launch_id,
            "binding_id": binding_id("agy", LEAD, launch_id),
        });
        let mut args = vec!["observe", "--scope", "-"];
        if let Some(c) = cursor {
            args.extend(["--since", c]);
        }
        args.extend(["--for", "turn_end"]);
        let out = run_hook(&fx.setup, &args, &scope);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let start_cursor = |fx: &AgyFixture| -> String {
        observe(fx, None)["result"]["cursor"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let observe_turn_ends = |fx: &AgyFixture, cursor: &str| -> Vec<Value> {
        observe(fx, Some(cursor))["result"]["events"]
            .as_array()
            .unwrap()
            .clone()
    };

    // 1. Equal (0 -> 0) and higher (0 -> 1) executionNum: Stop(fullyIdle: false)
    //    records a lead pause with zero turn ends, zero deliveries, and no
    //    observe --for turn_end event; continuation PreInvocation clears pause;
    //    terminal Stop(fullyIdle: true) delivers exactly one turn end with the
    //    final reply and leaves activity at stop.
    for final_num in [0u64, 1u64] {
        let fx = AgyFixture::claimed();
        fx.write_steps(&[("USER_INPUT", "run build")]);
        fx.strict(&fx.lead("SessionStart", "run build", json!({})));
        let cursor = start_cursor(&fx);
        let stop_probe = fx.probe(&format!("pause-end-{final_num}"), "--include-reply", true);

        fx.strict(&fx.pre("run build", 0, 1, json!({"executionId": "exec-a"})));
        assert_eq!(fx.activity().unwrap()["type"], "thinking");
        assert!(fx.activity().unwrap().get("label").is_none());

        let pause_stop = fx.lead(
            "Stop",
            "run build",
            json!({
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false,
                "continuationActive": false,
                "executionId": "exec-a",
                "executionNum": 0,
                "finalModelOutput": "early answer"
            }),
        );
        let pause_delivery = stop_probe.deliver(&fx, &pause_stop);
        assert!(
            pause_delivery.get("observation_kind").is_none()
                && pause_delivery.get("turn_end").is_none(),
            "nonterminal pause must not emit a turn-end delivery: {pause_delivery}"
        );
        assert_eq!(pause_delivery["reply"], unsupported());
        assert_json_subset(
            &fx.activity().unwrap(),
            &json!({"type": "thinking", "source": "agy", "label": "paused"}),
        );
        assert_eq!(
            observations_of_kind(&fx.binding_dir, "prompt_submitted").len(),
            1
        );
        assert!(observations_of_kind(&fx.binding_dir, "response_finished").is_empty());
        assert!(observe_turn_ends(&fx, &cursor).is_empty());

        // Background command finishes and wakes the lead via PreInvocation(1).
        fx.strict(&fx.pre("run build", 1, 3, json!({"executionId": "exec-a"})));
        let resumed = fx.activity().unwrap();
        assert_eq!(resumed["type"], "thinking");
        assert!(
            resumed.get("label").is_none(),
            "wakeup clears pause: {resumed}"
        );
        assert_eq!(
            observations_of_kind(&fx.binding_dir, "prompt_submitted").len(),
            1
        );

        let final_stop = fx.stop(
            "run build",
            final_num,
            json!({"executionId": "exec-a", "finalModelOutput": "final answer"}),
        );
        let delivery = stop_probe.deliver(&fx, &final_stop);
        assert_eq!(delivery["observation_kind"], "response_finished");
        assert_eq!(delivery["reply"], available("final answer"));
        let ends = observations_of_kind(&fx.binding_dir, "response_finished");
        assert_eq!(ends.len(), 1, "final_num={final_num}: {ends:?}");
        assert_eq!(delivery["observation_id"], ends[0]["observation_id"]);
        assert_eq!(observe_turn_ends(&fx, &cursor).len(), 1);
        fx.assert_type("stop");
    }

    // 2. Missing executionNum and anonymous turn (no executionId): pause works,
    //    ordinary PostToolUse keeps pause, lead PreToolUse clears pause, and a
    //    confirmed SYSTEM_MESSAGE wakeup clears pause without adding a prompt.
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "anon build")]);
    fx.strict(&fx.lead("SessionStart", "anon build", json!({})));
    let cursor = start_cursor(&fx);
    fx.strict(&fx.pre("anon build", 0, 1, json!({})));
    let anon_pause = fx.lead(
        "Stop",
        "anon build",
        json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
    );
    fx.strict(&anon_pause);
    assert_eq!(fx.activity().unwrap()["label"], "paused");
    fx.strict(&fx.lead(
        "PostToolUse",
        "anon build",
        post_tool("run_command", "bg-1"),
    ));
    assert_eq!(
        fx.activity().unwrap()["label"],
        "paused",
        "generic PostToolUse must keep pause"
    );
    fx.strict(&fx.lead("PreToolUse", "anon build", tool_call("run_command", "fg-2")));
    assert!(
        fx.activity().unwrap().get("label").is_none(),
        "lead PreToolUse must clear pause"
    );
    fx.strict(&anon_pause);
    assert_eq!(fx.activity().unwrap()["label"], "paused");
    fx.write_steps(&[
        ("USER_INPUT", "anon build"),
        ("PLANNER_RESPONSE", "started"),
        ("SYSTEM_MESSAGE", "command finished"),
    ]);
    fx.strict(&fx.pre("anon build", 0, 3, json!({})));
    assert!(fx.activity().unwrap().get("label").is_none());
    assert_eq!(
        observations_of_kind(&fx.binding_dir, "prompt_submitted").len(),
        1
    );
    fx.write_steps(&[
        ("USER_INPUT", "anon build"),
        ("PLANNER_RESPONSE", "all done"),
    ]);
    let probe = fx.probe("anon-final", "--include-reply", true);
    let delivery = probe.deliver(&fx, &fx.stop("anon build", 0, json!({})));
    assert_eq!(delivery["reply"], available("all done"));
    assert_eq!(observe_turn_ends(&fx, &cursor).len(), 1);
    fx.assert_type("stop");

    // 3. Non-NO_TOOL_CALL reasons on fullyIdle: false (ERROR, USER_CANCELED)
    //    must neither end the turn nor record a pause; a later terminal ERROR
    //    Stop records one attempt_outcome and notify(ERROR).
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "may fail")]);
    fx.strict(&fx.lead("SessionStart", "may fail", json!({})));
    let cursor = start_cursor(&fx);
    fx.strict(&fx.pre("may fail", 0, 1, json!({"executionId": "exec-err"})));
    for reason in ["ERROR", "USER_CANCELED"] {
        let non_pause = fx.lead(
            "Stop",
            "may fail",
            json!({
                "terminationReason": reason,
                "fullyIdle": false,
                "executionId": "exec-err",
                "executionNum": 0
            }),
        );
        fx.strict(&non_pause);
        let act = fx.activity().unwrap();
        assert_eq!(act["type"], "thinking", "{reason}: {act}");
        assert!(act.get("label").is_none(), "{reason} must not pause: {act}");
        assert!(observe_turn_ends(&fx, &cursor).is_empty(), "{reason}");
    }
    fx.strict(&fx.lead(
        "Stop",
        "may fail",
        json!({
            "terminationReason": "ERROR",
            "fullyIdle": true,
            "executionId": "exec-err",
            "executionNum": 0
        }),
    ));
    assert_json_subset(
        &fx.activity().unwrap(),
        &json!({"type": "notify", "label": "ERROR"}),
    );
    assert_eq!(
        observations_of_kind(&fx.binding_dir, "attempt_outcome").len(),
        1
    );
    assert_eq!(observe_turn_ends(&fx, &cursor).len(), 1);

    // 4. Children across pause (existing child kept, child arriving after pause,
    //    last child removed) verified through the real WezTerm Lua plugin reader,
    //    alongside quiet turns, user review, and unseen completions.
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "human turn")]);
    fx.strict(&fx.lead("SessionStart", "human turn", json!({})));
    fx.strict(&fx.pre("human turn", 0, 1, json!({"executionId": "exec-h"})));
    fx.strict(&fx.stop("human turn", 0, json!({"executionId": "exec-h"})));
    let unseen_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let checker = fx.quiet_checker("pause-quiet", "");
    let check_arg = format!("wezpup={}", checker.display());
    let quiet_flags = ["--quiet-check", &check_arg, "--strict"];
    fx.write_steps(&[("USER_INPUT", "quiet work")]);
    fx.hook(
        &fx.pre("quiet work", 0, 1, json!({"executionId": "exec-q"})),
        &quiet_flags,
    );
    let c1_dir = fx.link_child(LEAD, "child-1", "worker");
    let c2_dir = fx.link_child(LEAD, "child-2", "worker");
    fx.strict(&json!({
        "hookEventName": "SessionStart",
        "conversationId": "child-1",
        "artifactDirectoryPath": c1_dir,
        "lastUserInput": "",
        "cwd": "/tmp/project"
    }));
    let quiet_pause = fx.lead(
        "Stop",
        "quiet work",
        json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionId": "exec-q",
            "executionNum": 0
        }),
    );
    fx.hook(&quiet_pause, &quiet_flags);
    assert_json_subset(
        &fx.activity().unwrap(),
        &json!({
            "type": "thinking",
            "label": "paused",
            "hold_notes": {"wezpup": {"quiet": true}},
            "unseen_stop": {"event_id": unseen_id}
        }),
    );
    assert_eq!(fx.live_ids(), ["child-1"]);

    // While the earlier human completion is still unread, the Lua reader keeps showing stop.
    let lua = |q: &str| super::mark_clear::plugin_reader_answer(&fx.setup, q);
    assert!(
        lua("quiet_render").starts_with("raw=stop shown=stop "),
        "{}",
        lua("quiet_render")
    );

    // Acknowledge the unseen stop: with child-1 still alive, tab shows quiet working.
    fx.ack(&unseen_id);
    assert!(
        lua("quiet_render").starts_with("raw=thinking shown=thinking thinking_quiet=true "),
        "{}",
        lua("quiet_render")
    );

    // A second child arrives after pause; both stay counted beside the paused lead.
    fx.strict(&json!({
        "hookEventName": "SessionStart",
        "conversationId": "child-2",
        "artifactDirectoryPath": c2_dir,
        "lastUserInput": "",
        "cwd": "/tmp/project"
    }));
    assert_eq!(fx.live_ids(), ["child-1", "child-2"]);
    assert_eq!(fx.activity().unwrap()["label"], "paused");

    // Both children finish; count reaches 0 and Lua hides only the working mark.
    for (cid, cdir) in [("child-1", &c1_dir), ("child-2", &c2_dir)] {
        fx.strict(&json!({
            "hookEventName": "Stop",
            "conversationId": cid,
            "artifactDirectoryPath": cdir,
            "lastUserInput": "",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true,
            "cwd": "/tmp/project"
        }));
    }
    assert!(fx.live_children().is_empty());
    assert!(
        lua("quiet_render").starts_with("raw=thinking shown=nil thinking_quiet=false "),
        "{}",
        lua("quiet_render")
    );

    // User review flag still shows on a paused tab with zero children.
    let (addr, _) = pane_address(&fx.setup.env).unwrap();
    let root = state_root(&fx.setup.env).unwrap();
    wezterm_attention::lifecycle::set_user_review(
        &root,
        &addr,
        &fx.setup.env["WEZTERM_ATTENTION_LAUNCH_ID"],
    )
    .unwrap();
    assert!(
        lua("quiet_render").starts_with("raw=thinking shown=review "),
        "{}",
        lua("quiet_render")
    );
    wezterm_attention::lifecycle::clear_user_review(&root, &addr).unwrap();
    assert!(
        lua("quiet_render").starts_with("raw=thinking shown=nil "),
        "{}",
        lua("quiet_render")
    );

    // Lead wakes up via PreInvocation(1): working mark returns and quiet note stays.
    fx.hook(
        &fx.pre("quiet work", 1, 3, json!({"executionId": "exec-q"})),
        &quiet_flags,
    );
    assert!(fx.activity().unwrap().get("label").is_none());
    assert!(
        lua("quiet_render").starts_with("raw=thinking shown=thinking thinking_quiet=true "),
        "{}",
        lua("quiet_render")
    );
}

#[test]
fn agy_delayed_or_uncertain_false_stop_never_displaces_ended_turn_or_question() {
    // 1. Delayed Stop(fullyIdle: false) after terminal Stop (identified and anonymous,
    //    with equal, higher, and missing executionNum) must not overwrite stop.
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "turn one")]);
    fx.strict(&fx.lead("SessionStart", "turn one", json!({})));
    fx.strict(&fx.pre("turn one", 0, 1, json!({"executionId": "exec-1"})));
    fx.strict(&fx.stop("turn one", 0, json!({"executionId": "exec-1"})));
    fx.assert_type("stop");
    let stop_event_id = fx.activity().unwrap()["event_id"].clone();

    for extra in [
        json!({"executionId": "exec-1", "executionNum": 0}),
        json!({"executionId": "exec-1", "executionNum": 1}),
        json!({"executionId": "exec-1"}),
        json!({}),
    ] {
        let mut fields = extra;
        fields["terminationReason"] = json!("NO_TOOL_CALL");
        fields["fullyIdle"] = json!(false);
        let delayed = fx.lead("Stop", "turn one", fields);
        let out = fx.raw_hook(&delayed, &["--strict"]);
        assert!(
            !out.status.success(),
            "delayed pause after stop must be ignored"
        );
        let act = fx.activity().unwrap();
        assert_eq!(act["type"], "stop");
        assert_eq!(act["event_id"], stop_event_id);
    }

    // 2. Delayed Stop(fullyIdle: false) from exec-1 after a newer prompt (exec-2)
    //    and its pending ask_question must not displace notify or record a pause.
    fx.write_steps(&[("USER_INPUT", "turn two")]);
    fx.strict(&fx.pre("turn two", 0, 1, json!({"executionId": "exec-2"})));
    fx.strict(&fx.lead(
        "PreToolUse",
        "turn two",
        json!({"executionId": "exec-2", "toolCall": {"name": "ask_question", "id": "ask-2"}}),
    ));
    let notify_id = fx.activity().unwrap()["event_id"].clone();
    fx.assert_type("notify");
    for extra in [
        json!({"executionId": "exec-1", "executionNum": 0}),
        json!({"executionId": "exec-1", "executionNum": 1}),
        json!({}),
    ] {
        let mut fields = extra;
        fields["terminationReason"] = json!("NO_TOOL_CALL");
        fields["fullyIdle"] = json!(false);
        let delayed = fx.lead("Stop", "turn two", fields);
        assert!(!fx.raw_hook(&delayed, &["--strict"]).status.success());
        let act = fx.activity().unwrap();
        assert_eq!(act["type"], "notify");
        assert_eq!(act["event_id"], notify_id);
    }
    // Answering ask-2 returns to plain thinking (stale pause did not stick).
    fx.strict(&fx.lead(
        "PostToolUse",
        "turn two",
        post_tool("ask_question", "ask-2"),
    ));
    let after_answer = fx.activity().unwrap();
    assert_eq!(after_answer["type"], "thinking");
    assert!(after_answer.get("label").is_none(), "{after_answer}");

    // 3. Stop-hook continuation after Stop(execNum: 0): equal (0) and missing
    //    executionNum are rejected, while higher (1) pauses the continuation.
    fx.strict(&fx.stop("turn two", 0, json!({"executionId": "exec-2"})));
    fx.strict(&fx.pre("turn two", 1, 2, json!({"executionId": "exec-2"})));
    for extra in [
        json!({"executionId": "exec-2", "executionNum": 0}),
        json!({"executionId": "exec-2"}),
    ] {
        let mut fields = extra;
        fields["terminationReason"] = json!("NO_TOOL_CALL");
        fields["fullyIdle"] = json!(false);
        assert!(
            !fx.raw_hook(&fx.lead("Stop", "turn two", fields), &["--strict"])
                .status
                .success()
        );
        assert!(fx.activity().unwrap().get("label").is_none());
    }
    fx.strict(&fx.lead(
        "Stop",
        "turn two",
        json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionId": "exec-2",
            "executionNum": 1
        }),
    ));
    assert_eq!(fx.activity().unwrap()["label"], "paused");

    // 4. Current-turn pending question (lead ask_question):
    //    (a) Pause -> lead PreToolUse(ask_question) clears pause -> PostToolUse restores plain thinking.
    fx.strict(&fx.lead(
        "PreToolUse",
        "turn two",
        json!({"executionId": "exec-2", "toolCall": {"name": "ask_question", "id": "ask-clear"}}),
    ));
    fx.assert_type("notify");
    fx.strict(&fx.lead(
        "PostToolUse",
        "turn two",
        post_tool("ask_question", "ask-clear"),
    ));
    assert_eq!(fx.activity().unwrap()["type"], "thinking");
    assert!(fx.activity().unwrap().get("label").is_none());

    //    (b) Lead ask_question stands (unseen) -> current-turn Stop(fullyIdle: false) keeps
    //        notify untouched (same event_id); PostToolUse returns plain thinking and a later
    //        Stop(fullyIdle: false) pauses again.
    fx.strict(&fx.lead(
        "PreToolUse",
        "turn two",
        json!({"executionId": "exec-2", "toolCall": {"name": "ask_question", "id": "ask-keep"}}),
    ));
    let keep_notify_id = fx.activity().unwrap()["event_id"].clone();
    fx.strict(&fx.lead(
        "Stop",
        "turn two",
        json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionId": "exec-2",
            "executionNum": 1
        }),
    ));
    let still_notify = fx.activity().unwrap();
    assert_eq!(still_notify["type"], "notify");
    assert_eq!(still_notify["event_id"], keep_notify_id);
    fx.strict(&fx.lead(
        "PostToolUse",
        "turn two",
        post_tool("ask_question", "ask-keep"),
    ));
    let resumed_after_ask = fx.activity().unwrap();
    assert_eq!(resumed_after_ask["type"], "thinking");
    assert!(
        resumed_after_ask.get("label").is_none(),
        "{resumed_after_ask}"
    );
    fx.strict(&fx.lead(
        "Stop",
        "turn two",
        json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionId": "exec-2",
            "executionNum": 1
        }),
    ));
    assert_json_subset(
        &fx.activity().unwrap(),
        &json!({"type": "thinking", "label": "paused"}),
    );

    //    (c) Child ask_question stands -> Stop(fullyIdle: false) never displaces notify.
    let child_dir = fx.link_child(LEAD, "q-child", "worker");
    fx.strict(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "q-child",
        "artifactDirectoryPath": child_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "child-q-1"},
        "cwd": "/tmp/project"
    }));
    let child_notify_id = fx.activity().unwrap()["event_id"].clone();
    fx.strict(&fx.lead(
        "Stop",
        "turn two",
        json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionId": "exec-2",
            "executionNum": 1
        }),
    ));
    let after_child_pause = fx.activity().unwrap();
    assert_eq!(after_child_pause["type"], "notify");
    assert_eq!(after_child_pause["event_id"], child_notify_id);

    // 5. Delayed Stop(fullyIdle: false) after terminal ERROR notify or USER_CANCELED clear
    //    must leave the ended state untouched; anonymous delayed Stop after anonymous Stop
    //    and lost lifecycle.json / execution_history_lost fail closed.
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "err turn")]);
    fx.strict(&fx.lead("SessionStart", "err turn", json!({})));
    fx.strict(&fx.pre("err turn", 0, 1, json!({"executionId": "exec-e"})));
    fx.strict(&fx.lead(
        "Stop",
        "err turn",
        json!({"terminationReason": "ERROR", "fullyIdle": true, "executionId": "exec-e", "executionNum": 0}),
    ));
    let err_notify_id = fx.activity().unwrap()["event_id"].clone();
    assert!(
        !fx.raw_hook(
            &fx.lead(
                "Stop",
                "err turn",
                json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false, "executionId": "exec-e", "executionNum": 0}),
            ),
            &["--strict"],
        )
        .status
        .success()
    );
    assert_eq!(fx.activity().unwrap()["type"], "notify");
    assert_eq!(fx.activity().unwrap()["event_id"], err_notify_id);

    fx.write_steps(&[("USER_INPUT", "cancel turn")]);
    fx.strict(&fx.pre("cancel turn", 0, 1, json!({})));
    fx.strict(&fx.lead(
        "Stop",
        "cancel turn",
        json!({"terminationReason": "USER_CANCELED", "fullyIdle": true}),
    ));
    assert!(fx.activity().is_none());
    assert!(
        !fx.raw_hook(
            &fx.lead(
                "Stop",
                "cancel turn",
                json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false})
            ),
            &["--strict"],
        )
        .status
        .success()
    );
    assert!(fx.activity().is_none());

    // Anonymous turn: delayed pause after anonymous Stop is rejected; lost lifecycle fails closed.
    fx.write_steps(&[("USER_INPUT", "anon turn")]);
    fx.strict(&fx.pre("anon turn", 0, 1, json!({})));
    fx.strict(&fx.stop("anon turn", 0, json!({})));
    assert!(
        !fx.raw_hook(
            &fx.lead(
                "Stop",
                "anon turn",
                json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false})
            ),
            &["--strict"],
        )
        .status
        .success()
    );
    fx.assert_type("stop");

    fx.write_steps(&[("USER_INPUT", "lost history")]);
    fx.strict(&fx.pre("lost history", 0, 1, json!({})));
    fs::remove_file(fx.binding_dir.join("lifecycle.json")).unwrap();
    assert!(
        !fx.raw_hook(
            &fx.lead(
                "Stop",
                "lost history",
                json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false})
            ),
            &["--strict"],
        )
        .status
        .success()
    );
    assert_eq!(fx.activity().unwrap()["type"], "thinking");
    assert!(fx.activity().unwrap().get("label").is_none());
}

fn assert_prompts_strict_1230(binding_dir: &Path) {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct PromptRef1230 {
        observation_id: String,
        observed_mono_ns: String,
        written_at_unix_ns: String,
        #[serde(default)]
        turn_id: Option<String>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct PromptAnswer1230 {
        tool_call_id: String,
        question_index: u64,
        observation_id: String,
        observed_mono_ns: String,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct LeadPrompts1230 {
        kind: String,
        schema: u64,
        address: Value,
        launch_id: String,
        binding_id: String,
        #[serde(default)]
        latest: Option<PromptRef1230>,
        #[serde(default)]
        last_execution_num: Option<u64>,
        #[serde(default)]
        execution_history_lost: bool,
        answers: Vec<PromptAnswer1230>,
    }
    let raw = fs::read_to_string(binding_dir.join("prompts.json"))
        .expect("prompts.json must exist after lead prompt and pause");
    let parsed: LeadPrompts1230 = serde_json::from_str(&raw).unwrap_or_else(|err| {
        panic!("prompts.json must parse with strict 1.23.0 schema: {err}\n{raw}")
    });
    assert_eq!(parsed.kind, "lead_prompts");
}

fn agy_pause_payload(fx: &AgyFixture, prompt: &str, extra: Value) -> Value {
    let mut fields = extra;
    fields["terminationReason"] = json!("NO_TOOL_CALL");
    fields["fullyIdle"] = json!(false);
    fx.lead("Stop", prompt, fields)
}

#[test]
fn agy_pause_prompts_json_stays_strict_1230_compatible() {
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "strict check")]);
    fx.strict(&fx.lead("SessionStart", "strict check", json!({})));
    fx.strict(&fx.pre("strict check", 0, 1, json!({"executionId": "exec-s"})));
    fx.strict(&agy_pause_payload(
        &fx,
        "strict check",
        json!({"executionId": "exec-s", "executionNum": 0}),
    ));
    assert_eq!(fx.activity().unwrap()["label"], "paused");
    assert_prompts_strict_1230(&fx.binding_dir);

    fx.write_steps(&[("USER_INPUT", "strict anon")]);
    fx.strict(&fx.pre("strict anon", 0, 1, json!({})));
    fx.strict(&agy_pause_payload(
        &fx,
        "strict anon",
        json!({"executionNum": 0}),
    ));
    assert_eq!(fx.activity().unwrap()["label"], "paused");
    assert_prompts_strict_1230(&fx.binding_dir);
}

#[test]
fn agy_pause_after_seen_open_child_question_keeps_question_visible() {
    // Sub-agent asks, user acknowledges the tab, lead pauses while question is still open:
    // must replace the acknowledged notify with paused thinking so the waiting child still
    // shows notify (never an empty tab), then working once answered, then nil once stopped.
    let fx = AgyFixture::claimed();
    let lua = |fx: &AgyFixture| super::mark_clear::plugin_reader_answer(&fx.setup, "quiet_render");
    fx.write_steps(&[("USER_INPUT", "child ask seen")]);
    fx.strict(&fx.lead("SessionStart", "child ask seen", json!({})));
    fx.strict(&fx.pre("child ask seen", 0, 1, json!({})));
    let c1_dir = fx.link_child(LEAD, "child-q1", "worker");
    fx.strict(&json!({
        "hookEventName": "SessionStart",
        "conversationId": "child-q1",
        "artifactDirectoryPath": c1_dir,
        "lastUserInput": "",
        "cwd": "/tmp/project"
    }));
    fx.strict(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "child-q1",
        "artifactDirectoryPath": c1_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-1"},
        "cwd": "/tmp/project"
    }));
    let q1_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        lua(&fx).starts_with("raw=notify shown=notify "),
        "{}",
        lua(&fx)
    );
    fx.ack(&q1_id);
    assert!(lua(&fx).starts_with("raw=nil shown=nil "), "{}", lua(&fx));

    fx.strict(&agy_pause_payload(
        &fx,
        "child ask seen",
        json!({"executionNum": 0}),
    ));
    let after_pause = fx.activity().unwrap();
    assert_json_subset(
        &after_pause,
        &json!({"type": "thinking", "label": "paused"}),
    );
    assert_ne!(after_pause["event_id"], q1_id);
    assert_prompts_strict_1230(&fx.binding_dir);
    assert!(
        lua(&fx).starts_with("raw=thinking shown=notify "),
        "seen child question still open must not leave an empty tab: {}",
        lua(&fx)
    );

    fx.strict(&json!({
        "hookEventName": "PostToolUse",
        "conversationId": "child-q1",
        "artifactDirectoryPath": c1_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-1"},
        "error": "",
        "cwd": "/tmp/project"
    }));
    assert!(
        lua(&fx).starts_with("raw=thinking shown=thinking "),
        "answered child still running must show working: {}",
        lua(&fx)
    );
    fx.strict(&json!({
        "hookEventName": "Stop",
        "conversationId": "child-q1",
        "artifactDirectoryPath": c1_dir,
        "lastUserInput": "",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "cwd": "/tmp/project"
    }));
    assert!(
        lua(&fx).starts_with("raw=thinking shown=nil "),
        "{}",
        lua(&fx)
    );
}

#[test]
fn agy_pause_after_seen_answered_child_question_shows_running_child() {
    // Sub-agent asks, user acknowledges the tab, sub-agent is answered, lead pauses,
    // sub-agent keeps working: must replace acknowledged notify with paused thinking so
    // the running sub-agent shows working (never an empty tab).
    let fx = AgyFixture::claimed();
    let lua = |fx: &AgyFixture| super::mark_clear::plugin_reader_answer(&fx.setup, "quiet_render");
    fx.write_steps(&[("USER_INPUT", "child answered seen")]);
    fx.strict(&fx.lead("SessionStart", "child answered seen", json!({})));
    fx.strict(&fx.pre("child answered seen", 0, 1, json!({})));
    let c2_dir = fx.link_child(LEAD, "child-q2", "worker");
    fx.strict(&json!({
        "hookEventName": "SessionStart",
        "conversationId": "child-q2",
        "artifactDirectoryPath": c2_dir,
        "lastUserInput": "",
        "cwd": "/tmp/project"
    }));
    fx.strict(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "child-q2",
        "artifactDirectoryPath": c2_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-2"},
        "cwd": "/tmp/project"
    }));
    let q2_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fx.ack(&q2_id);
    fx.strict(&json!({
        "hookEventName": "PostToolUse",
        "conversationId": "child-q2",
        "artifactDirectoryPath": c2_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-2"},
        "error": "",
        "cwd": "/tmp/project"
    }));
    fx.strict(&agy_pause_payload(
        &fx,
        "child answered seen",
        json!({"executionNum": 0}),
    ));
    fx.strict(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "child-q2",
        "artifactDirectoryPath": c2_dir,
        "lastUserInput": "",
        "toolCall": {"name": "run_command", "id": "c-work"},
        "cwd": "/tmp/project"
    }));
    let after_work = fx.activity().unwrap();
    assert_json_subset(&after_work, &json!({"type": "thinking", "label": "paused"}));
    assert_ne!(after_work["event_id"], q2_id);
    assert!(
        lua(&fx).starts_with("raw=thinking shown=thinking "),
        "running child after acknowledged answered question must show working: {}",
        lua(&fx)
    );
}

#[test]
fn agy_pause_after_unseen_answered_child_question_replaces_stale_notify() {
    // Sub-agent asks, sub-agent is answered without the tab being seen, lead pauses:
    // must replace the stale unseen notify with paused thinking (showing working while
    // the child runs and nil once the child stops, never a stale notify).
    let fx = AgyFixture::claimed();
    let lua = |fx: &AgyFixture| super::mark_clear::plugin_reader_answer(&fx.setup, "quiet_render");
    fx.write_steps(&[("USER_INPUT", "child answered unseen")]);
    fx.strict(&fx.lead("SessionStart", "child answered unseen", json!({})));
    fx.strict(&fx.pre("child answered unseen", 0, 1, json!({})));
    let c3_dir = fx.link_child(LEAD, "child-q3", "worker");
    fx.strict(&json!({
        "hookEventName": "SessionStart",
        "conversationId": "child-q3",
        "artifactDirectoryPath": c3_dir,
        "lastUserInput": "",
        "cwd": "/tmp/project"
    }));
    fx.strict(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "child-q3",
        "artifactDirectoryPath": c3_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-3"},
        "cwd": "/tmp/project"
    }));
    let q3_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fx.strict(&json!({
        "hookEventName": "PostToolUse",
        "conversationId": "child-q3",
        "artifactDirectoryPath": c3_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-3"},
        "error": "",
        "cwd": "/tmp/project"
    }));
    fx.strict(&agy_pause_payload(
        &fx,
        "child answered unseen",
        json!({"executionNum": 0}),
    ));
    let after_stale = fx.activity().unwrap();
    assert_json_subset(
        &after_stale,
        &json!({"type": "thinking", "label": "paused"}),
    );
    assert_ne!(after_stale["event_id"], q3_id);
    assert!(
        lua(&fx).starts_with("raw=thinking shown=thinking "),
        "answered unseen child question must not leave stale notify: {}",
        lua(&fx)
    );
    fx.strict(&json!({
        "hookEventName": "Stop",
        "conversationId": "child-q3",
        "artifactDirectoryPath": c3_dir,
        "lastUserInput": "",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "cwd": "/tmp/project"
    }));
    assert!(
        lua(&fx).starts_with("raw=thinking shown=nil "),
        "{}",
        lua(&fx)
    );

    // Positive controls: unseen waiting child question and unseen lead question stay notify.
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "unseen open")]);
    fx.strict(&fx.lead("SessionStart", "unseen open", json!({})));
    fx.strict(&fx.pre("unseen open", 0, 1, json!({})));
    let c4_dir = fx.link_child(LEAD, "child-q4", "worker");
    fx.strict(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "child-q4",
        "artifactDirectoryPath": c4_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-4"},
        "cwd": "/tmp/project"
    }));
    let q4_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fx.strict(&agy_pause_payload(
        &fx,
        "unseen open",
        json!({"executionNum": 0}),
    ));
    assert_eq!(fx.activity().unwrap()["event_id"], q4_id);
    assert!(
        lua(&fx).starts_with("raw=notify shown=notify "),
        "{}",
        lua(&fx)
    );
    assert_prompts_strict_1230(&fx.binding_dir);

    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "lead open")]);
    fx.strict(&fx.lead("SessionStart", "lead open", json!({})));
    fx.strict(&fx.pre("lead open", 0, 1, json!({})));
    fx.strict(&fx.lead(
        "PreToolUse",
        "lead open",
        json!({"toolCall": {"name": "ask_question", "id": "lq-1"}}),
    ));
    let lq_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fx.strict(&agy_pause_payload(
        &fx,
        "lead open",
        json!({"executionNum": 0}),
    ));
    assert_eq!(fx.activity().unwrap()["event_id"], lq_id);
    assert!(
        lua(&fx).starts_with("raw=notify shown=notify "),
        "{}",
        lua(&fx)
    );
    assert_prompts_strict_1230(&fx.binding_dir);
}

#[cfg(target_os = "macos")]
#[test]
fn agy_pause_with_permission_wait_and_esc_follower() {
    // 1. Pause -> lead permission prompt -> approve -> Esc:
    //    After a permission prompt comes and goes, the follower restores plain
    //    thinking (no extra prompts.json field) and stays alive to catch Esc.
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let pause_payload = f.fx.lead(
        "Stop",
        "hi",
        json!({
            "artifactDirectoryPath": f.fx.artifact.to_string_lossy(),
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionNum": 0
        }),
    );
    let run = f.follow_ticking(move |stage, _polls, obs| match *stage {
        0 => {
            assert_eq!(obs.apply_hook(&pause_payload, 400), "applied");
            assert_eq!(obs.activity().unwrap()["label"], "paused");
            set_step(obs.conv, 1, 9, Some(WAITING_PAYLOAD));
            *stage = 1;
        }
        1 if obs.is_type("notify") => {
            // Approve the permission prompt; command keeps running.
            set_step(obs.conv, 1, 2, Some(ANSWERED_PAYLOAD));
            *stage = 2;
        }
        2 if obs.is_type("thinking") => {
            assert!(
                obs.activity().unwrap().get("label").is_none(),
                "resuming lead permission restores plain thinking"
            );
            // User presses Esc: step becomes canceled and summary goes idle.
            set_step(obs.conv, 1, 6, Some(ANSWERED_PAYLOAD));
            set_summary(obs.summaries, None, true);
            *stage = 3;
        }
        _ => {}
    });
    assert_eq!(run.stage, 3);
    f.assert_ended_idle("pause -> permission -> Esc", &run);
    assert_prompts_strict_1230(&f.fx.binding_dir);
    assert_eq!(
        observations_of_kind(&f.fx.binding_dir, "user_interrupt").len(),
        1
    );

    // 2. Child permission wait with pause:
    //    (a) Pause with running child -> child permission -> approve -> plain thinking
    //        -> child stops -> Esc clears the turn.
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let child_db = f.add_child("child-p", 2, ANSWERED_PAYLOAD, 350);
    let child_dir = f.fx.link_child(LEAD, "child-p", "Worker");
    let pause_payload = f.fx.lead(
        "Stop",
        "hi",
        json!({
            "artifactDirectoryPath": f.fx.artifact.to_string_lossy(),
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionNum": 0
        }),
    );
    let child_stop = json!({
        "hookEventName": "Stop",
        "conversationId": "child-p",
        "artifactDirectoryPath": child_dir,
        "lastUserInput": "",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "cwd": "/tmp/project"
    });
    let run = f.follow_ticking(move |stage, _polls, obs| match *stage {
        0 => {
            assert_eq!(obs.apply_hook(&pause_payload, 400), "applied");
            assert_eq!(obs.activity().unwrap()["label"], "paused");
            set_step(&child_db, 1, 9, Some(WAITING_PAYLOAD));
            *stage = 1;
        }
        1 if obs.waiting_child_notify() => {
            set_step(&child_db, 1, 2, Some(ANSWERED_PAYLOAD));
            *stage = 2;
        }
        2 if obs.child_resumed() => {
            assert!(
                obs.activity().unwrap().get("label").is_none(),
                "resuming child permission restores plain thinking"
            );
            assert_eq!(obs.apply_hook(&child_stop, 1200), "applied");
            assert!(obs.first_child().is_none());
            set_step(obs.conv, 1, 6, Some(ANSWERED_PAYLOAD));
            set_summary(obs.summaries, None, true);
            *stage = 3;
        }
        _ => {}
    });
    assert_eq!(run.stage, 3);
    f.assert_ended_idle("pause -> child permission -> child stop -> Esc", &run);
    assert_prompts_strict_1230(&f.fx.binding_dir);

    //    (b) Unseen child waits on permission -> lead pauses (notify untouched, skipped)
    //        -> child approved -> plain thinking.
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let child_db = f.add_child("child-w", 9, WAITING_PAYLOAD, 350);
    let pause_payload = f.fx.lead(
        "Stop",
        "hi",
        json!({
            "artifactDirectoryPath": f.fx.artifact.to_string_lossy(),
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "executionNum": 0
        }),
    );
    let run = f.follow_ticking(move |stage, _polls, obs| match *stage {
        0 if obs.waiting_child_notify() => {
            let notify_id = obs.event_id().unwrap();
            assert_eq!(obs.apply_hook(&pause_payload, 1000), "skipped");
            assert_eq!(obs.event_id().as_deref(), Some(notify_id.as_str()));
            set_step(&child_db, 1, 2, Some(ANSWERED_PAYLOAD));
            *stage = 1;
        }
        1 if obs.child_resumed() => {
            assert!(
                obs.activity().unwrap().get("label").is_none(),
                "child approval restores plain thinking: {:?}",
                obs.activity()
            );
            obs.agent_gone();
            *stage = 2;
        }
        _ => {}
    });
    assert_eq!(run.stage, 2);
    assert!(matches!(run.followed, Followed::HostGone));
    assert_prompts_strict_1230(&f.fx.binding_dir);
}

#[cfg(target_os = "macos")]
#[test]
fn agy_pause_before_while_and_after_lead_permission_prompt() {
    let lua = |fx: &AgyFixture| super::mark_clear::plugin_reader_answer(&fx.setup, "quiet_render");
    let make_pause = |fx: &AgyFixture| {
        fx.lead(
            "Stop",
            "hi",
            json!({
                "artifactDirectoryPath": fx.artifact.to_string_lossy(),
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false,
                "executionNum": 0
            }),
        )
    };

    // 1. False Stop BEFORE the lead permission prompt opens:
    //    pause writes thinking(paused), follower replaces it with notify once
    //    the prompt opens, approval restores plain thinking, Esc clears the turn.
    let f = AgyFollowerFixture::with_step(2, ANSWERED_PAYLOAD);
    let pause_payload = make_pause(&f.fx);
    let run = f.follow_ticking(move |stage, _polls, obs| match *stage {
        0 => {
            assert_eq!(obs.apply_hook(&pause_payload, 400), "applied");
            assert_eq!(obs.activity().unwrap()["label"], "paused");
            set_step(obs.conv, 1, 9, Some(WAITING_PAYLOAD));
            *stage = 1;
        }
        1 if obs.is_type("notify") => {
            set_step(obs.conv, 1, 2, Some(ANSWERED_PAYLOAD));
            *stage = 2;
        }
        2 if obs.is_type("thinking") => {
            assert!(obs.activity().unwrap().get("label").is_none());
            set_step(obs.conv, 1, 6, Some(ANSWERED_PAYLOAD));
            set_summary(obs.summaries, None, true);
            *stage = 3;
        }
        _ => {}
    });
    assert_eq!(run.stage, 3);
    f.assert_ended_idle("pause before lead permission -> approve -> Esc", &run);

    // 2. False Stop WHILE the lead permission prompt is open (written by the real
    //    follower): must keep the standing notify and its exact event_id across
    //    subsequent follower polls so the tab keeps showing notify while open.
    let f = AgyFollowerFixture::with_step(9, WAITING_PAYLOAD);
    let pause_payload = make_pause(&f.fx);
    let saved_id = Arc::new(std::sync::Mutex::new(None::<String>));
    let saved_id_c = Arc::clone(&saved_id);
    let run = f.follow_ticking(move |stage, stage_polls, obs| match *stage {
        0 if obs.is_type("notify") => {
            let notify_id = obs.event_id().unwrap();
            *saved_id_c.lock().unwrap() = Some(notify_id.clone());
            assert_eq!(obs.apply_hook(&pause_payload, 1000), "skipped");
            assert_eq!(obs.activity_type().as_deref(), Some("notify"));
            assert_eq!(obs.event_id().as_deref(), Some(notify_id.as_str()));
            *stage = 1;
        }
        1 if stage_polls >= 3 => {
            let expected = saved_id_c.lock().unwrap().clone();
            assert_eq!(obs.activity_type().as_deref(), Some("notify"));
            assert_eq!(obs.event_id(), expected);
            obs.agent_gone();
            *stage = 2;
        }
        _ => {}
    });
    assert_eq!(run.stage, 2);
    assert!(matches!(run.followed, Followed::HostGone));
    assert_eq!(
        f.fx.activity().unwrap()["event_id"].as_str(),
        saved_id.lock().unwrap().as_deref()
    );
    assert!(
        lua(&f.fx).starts_with("raw=notify shown=notify "),
        "lead permission prompt must stay visible after false Stop: {}",
        lua(&f.fx)
    );

    // 3. False Stop WHILE open, then approved, then false Stop AFTER it closes:
    //    keeping the follower's notify intact lets approval restore plain thinking,
    //    and a later false Stop hides the working mark cleanly.
    let f = AgyFollowerFixture::with_step(9, WAITING_PAYLOAD);
    let pause_payload = make_pause(&f.fx);
    let run = f.follow_ticking(move |stage, _polls, obs| match *stage {
        0 if obs.is_type("notify") => {
            let notify_id = obs.event_id().unwrap();
            assert_eq!(obs.apply_hook(&pause_payload, 1000), "skipped");
            assert_eq!(obs.event_id().as_deref(), Some(notify_id.as_str()));
            set_step(obs.conv, 1, 2, Some(ANSWERED_PAYLOAD));
            *stage = 1;
        }
        1 if obs.is_type("thinking") => {
            assert!(obs.activity().unwrap().get("label").is_none());
            assert_eq!(obs.apply_hook(&pause_payload, 1500), "applied");
            assert_json_subset(
                &obs.activity().unwrap(),
                &json!({"type": "thinking", "label": "paused"}),
            );
            obs.agent_gone();
            *stage = 2;
        }
        _ => {}
    });
    assert_eq!(run.stage, 2);
    assert!(matches!(run.followed, Followed::HostGone));
    assert!(
        lua(&f.fx).starts_with("raw=thinking shown=nil "),
        "pause after approved lead permission must hide working mark: {}",
        lua(&f.fx)
    );
    assert_prompts_strict_1230(&f.fx.binding_dir);
}

#[test]
fn agy_pause_keeps_lead_question_after_subagent_question_settles() {
    let lua = |fx: &AgyFixture| super::mark_clear::plugin_reader_answer(&fx.setup, "quiet_render");

    // 1. Sub-agent asks (writes notify at child timestamp), lead asks too (deduplicated onto
    //    that same notify while recording the lead's blocking preflight in lifecycle.json),
    //    sub-agent is answered and ends, then lead sends Stop(fullyIdle: false):
    //    lead's question is still open, so notify must stay untouched.
    let fx = AgyFixture::claimed();
    fx.write_steps(&[("USER_INPUT", "both ask")]);
    fx.strict(&fx.lead("SessionStart", "both ask", json!({})));
    fx.strict(&fx.pre("both ask", 0, 1, json!({})));
    let c_dir = fx.link_child(LEAD, "child-both", "worker");
    fx.strict(&json!({
        "hookEventName": "SessionStart",
        "conversationId": "child-both",
        "artifactDirectoryPath": c_dir,
        "lastUserInput": "",
        "cwd": "/tmp/project"
    }));
    fx.strict(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "child-both",
        "artifactDirectoryPath": c_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-both"},
        "cwd": "/tmp/project"
    }));
    let shared_notify_id = fx.activity().unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fx.strict(&fx.lead(
        "PreToolUse",
        "both ask",
        json!({"toolCall": {"name": "ask_question", "id": "lq-both"}}),
    ));
    assert_eq!(fx.activity().unwrap()["event_id"], shared_notify_id);

    fx.strict(&json!({
        "hookEventName": "PostToolUse",
        "conversationId": "child-both",
        "artifactDirectoryPath": c_dir,
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "cq-both"},
        "error": "",
        "cwd": "/tmp/project"
    }));
    fx.strict(&json!({
        "hookEventName": "Stop",
        "conversationId": "child-both",
        "artifactDirectoryPath": c_dir,
        "lastUserInput": "",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "cwd": "/tmp/project"
    }));
    assert!(fx.live_children().is_empty());

    fx.strict(&agy_pause_payload(
        &fx,
        "both ask",
        json!({"executionNum": 0}),
    ));
    let after = fx.activity().unwrap();
    assert_eq!(after["type"], "notify");
    assert_eq!(after["event_id"], shared_notify_id);
    assert!(
        lua(&fx).starts_with("raw=notify shown=notify "),
        "open lead question sharing child notify stamp must stay visible: {}",
        lua(&fx)
    );

    // 2. Fail closed: when children.json or children-lifecycle.json cannot be read,
    //    Stop(fullyIdle: false) keeps the standing notify rather than hiding it.
    for corrupt_file in ["children.json", "children-lifecycle.json"] {
        let fx = AgyFixture::claimed();
        fx.write_steps(&[("USER_INPUT", "corrupt keep")]);
        fx.strict(&fx.lead("SessionStart", "corrupt keep", json!({})));
        fx.strict(&fx.pre("corrupt keep", 0, 1, json!({})));
        let c_dir = fx.link_child(LEAD, "child-c", "worker");
        fx.strict(&json!({
            "hookEventName": "PreToolUse",
            "conversationId": "child-c",
            "artifactDirectoryPath": c_dir,
            "lastUserInput": "",
            "toolCall": {"name": "ask_question", "id": "cq-c"},
            "cwd": "/tmp/project"
        }));
        let notify_id = fx.activity().unwrap()["event_id"]
            .as_str()
            .unwrap()
            .to_owned();
        fx.strict(&json!({
            "hookEventName": "PostToolUse",
            "conversationId": "child-c",
            "artifactDirectoryPath": c_dir,
            "lastUserInput": "",
            "toolCall": {"name": "ask_question", "id": "cq-c"},
            "error": "",
            "cwd": "/tmp/project"
        }));
        fs::write(fx.binding_dir.join(corrupt_file), "{not-valid-json").unwrap();
        fx.strict(&agy_pause_payload(
            &fx,
            "corrupt keep",
            json!({"executionNum": 0}),
        ));
        assert_eq!(
            fx.activity().unwrap()["type"],
            "notify",
            "corrupt {corrupt_file} must keep standing notify"
        );
        assert_eq!(fx.activity().unwrap()["event_id"], notify_id);
    }
}
