//! As of Claude Code 2.1.300 a turn the user stops with Esc runs no hook; the
//! session's status file shows its end, going from working to no turn. The
//! turn follower reads that file for the end and for permission waits.

use super::self_claim::{apply_as, records};
use super::turn_endings::{delay_history, history_opened};
use super::turn_follower::{
    FOLLOW_CLOCK, POLL, apply_hook, apply_named, end_binding, expected_request, follow_every,
    follower_lock, hold_follower_lock, last_request, observations_of_kind, recorded,
    replace_launch, reuse_host_pid, start_session,
};
use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use wezterm_attention::claude_status::Foreign::OtherSession;
use wezterm_attention::lifecycle::{LifecycleResult, acknowledge_activity};
use wezterm_attention::protocol::DiagnosticCode::ProbeUnavailable;
use wezterm_attention::turn_follower::Followed::{
    AlreadyFollowed, BindingChanged, HostGone, PromptReplaced, Recorded, StatusForeign, StatusGone,
};
use wezterm_attention::turn_follower::{ClaudeTurn, FollowRequest, Followed, FollowedTurn};
use wezterm_attention::wezterm::ProcessRead::Gone;

const SESSION: &str = "s";

/// One state of the status file a script sets, or no file.
#[derive(Clone, Debug)]
enum Status {
    File(Value),
    Text(&'static [u8]),
    Removed,
}

fn status_fields(state: &str, updated_at: u64) -> Value {
    json!({
        "pid": AGENT_PID,
        "sessionId": SESSION,
        "cwd": "/tmp/project",
        "version": "2.1.300",
        "kind": "interactive",
        "entrypoint": "cli",
        "status": state,
        "statusUpdatedAt": updated_at,
    })
}

fn status(state: &str, t: u64) -> Status {
    Status::File(status_fields(state, t))
}

fn waiting(what: &str, t: u64) -> Status {
    let mut file = status_fields("waiting", t);
    file["waitingFor"] = json!(what);
    Status::File(file)
}

fn busy(t: u64) -> Status {
    status("busy", t)
}

fn idle(t: u64) -> Status {
    status("idle", t)
}

fn perm(t: u64) -> Status {
    waiting("permission prompt", t)
}

fn busy_to_idle() -> [Status; 2] {
    [busy(100), idle(200)]
}

fn perm_to_busy() -> [Status; 2] {
    [perm(200), busy(300)]
}

fn notice(kind: &str) -> Value {
    json!({"notification_type": kind})
}

fn status_path(setup: &Setup) -> PathBuf {
    setup
        ._scratch
        .0
        .join(".claude/sessions")
        .join(format!("{AGENT_PID}.json"))
}

fn set_status(path: &Path, status: &Status) {
    match status {
        Status::File(file) => {
            // Atomic rename matches a completed Claude Code 2.1.300 status-file rewrite.
            fs::create_dir_all(path.parent().expect("sessions dir")).expect("sessions");
            let next = path.with_extension("tmp");
            fs::write(&next, serde_json::to_vec(file).expect("status JSON")).expect("status");
            fs::rename(&next, path).expect("status in place");
        }
        Status::Text(text) => fs::write(path, text).expect("status text"),
        Status::Removed => {
            let _ = fs::remove_file(path);
        }
    }
}

fn read_opt_json(path: &Path) -> Option<Value> {
    fs::read(path)
        .ok()
        .map(|b| serde_json::from_slice(&b).expect("record JSON"))
}

fn interrupts_in(binding: &Path) -> Vec<Value> {
    observations_of_kind(binding, "user_interrupt")
}

/// The activity the tab shows: the binding's activity when newer than activity-clear.
fn shown_in(binding: &Path) -> Option<String> {
    let activity = read_opt_json(&binding.join("activity.json"))?;
    let clear = read_opt_json(&binding.join("activity-clear.json"));
    let order = activity["observed_mono_ns"].as_str().unwrap_or("");
    if clear.is_some_and(|c| order <= c["observed_mono_ns"].as_str().unwrap_or("")) {
        return None;
    }
    activity["type"].as_str().map(str::to_owned)
}

fn lead_prompt(env: &BTreeMap<String, String>) -> ProviderEvent {
    let patch = json!({"prompt":"go"});
    let body = payload("claude", "UserPromptSubmit", SESSION, patch);
    parse_provider_event("claude", "UserPromptSubmit", &body, env)
}

fn request_for_latest(setup: &Setup) -> FollowRequest {
    let path = setup.binding_dir("claude", SESSION).join("prompts.json");
    let latest = read_json_file::<Value>(path)["latest"].clone();
    let turn = ClaudeTurn {
        prompt_observation_id: latest["observation_id"].as_str().unwrap().to_owned(),
        prompt_observed_mono_ns: latest["observed_mono_ns"].as_str().unwrap().to_owned(),
        status_file: status_path(setup).display().to_string(),
    };
    expected_request(setup, SESSION, FollowedTurn::Claude(turn))
}

struct ClaudeEscHarness {
    setup: Setup,
    request: FollowRequest,
}

impl ClaudeEscHarness {
    /// Claimed pane with Claude session "s" started, prompt at 300, clock at FOLLOW_CLOCK.
    fn prompted() -> Self {
        let mut setup = Setup::new();
        let started = start_session(&setup, "claude", SESSION);
        assert_eq!(started.disposition, "applied");
        let patch = json!({"prompt":"go"});
        apply_hook(
            &setup,
            "claude",
            SESSION,
            "UserPromptSubmit",
            patch,
            &mono_ns(300),
        );
        setup.clock = FOLLOW_CLOCK;
        let request = request_for_latest(&setup);
        Self { setup, request }
    }

    fn at_permission() -> Self {
        let h = Self::prompted();
        h.permission(400);
        h
    }

    /// A prompt reaches lifecycle history before the latest-prompt record.
    fn stale_prompt() -> Self {
        let h = Self::prompted();
        let prompts = h.file("prompts.json");
        let prior = fs::read(&prompts).unwrap();
        let patch = json!({"prompt":"next","prompt_id":"another"});
        h.hook("UserPromptSubmit", patch, 310);
        assert_ne!(fs::read(&prompts).unwrap(), prior);
        fs::write(prompts, prior).unwrap();
        let submitted = observations_of_kind(&h.dir(), "prompt_submitted");
        assert_eq!(submitted.len(), 2);
        let latest = h.latest_prompt();
        assert_eq!(latest["observation_id"], submitted[0]["observation_id"]);
        assert_eq!(submitted[1]["observed_mono_ns"], mono_ns(310));
        h
    }

    fn dir(&self) -> PathBuf {
        self.setup.binding_dir("claude", SESSION)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }

    fn hook(&self, name: &str, patch: Value, at: u128) {
        let result = apply_hook(&self.setup, "claude", SESSION, name, patch, &mono_ns(at));
        serde_json::to_value(&result).expect("result JSON");
    }

    fn named(&self, name: &str, patch: Value, at: u128) -> LifecycleResult {
        apply_named(
            &self.setup,
            &event("claude", name, SESSION, patch),
            &mono_ns(at),
        )
    }

    fn pre_tool(&self, tool: &str, id: &str, at: u128) {
        self.hook("PreToolUse", json!({"tool_name":tool,"tool_use_id":id}), at);
    }

    #[track_caller]
    fn permission(&self, at: u128) {
        self.hook("PermissionRequest", json!({"tool_name":"Bash"}), at);
        self.assert_shown(Some("notify"));
    }

    fn child_perm(&self, id: &str, at: u128) {
        let patch = json!({"agent_id":id,"tool_name":"Bash"});
        self.hook("PermissionRequest", patch, at);
    }

    fn latest_prompt(&self) -> Value {
        read_json_file::<Value>(self.file("prompts.json"))["latest"].clone()
    }

    fn follow(&self, script: &[Status]) -> Followed {
        self.follow_then(script, || None)
    }

    /// Run the follower, setting status to `script[i]` at poll `i`, and calling
    /// `at_write` on the host read that follows the script's last poll.
    fn follow_then(
        &self,
        script: &[Status],
        at_write: impl Fn() -> Option<ProcessRead> + Send + Sync + 'static,
    ) -> Followed {
        let path = status_path(&self.setup);
        if let Some(first) = script.first() {
            set_status(&path, first);
        }
        let polls = AtomicUsize::new(0);
        let script = script.to_vec();
        *self.setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
            if pid != AGENT_PID {
                return None;
            }
            let poll = polls.fetch_add(1, Ordering::SeqCst);
            // The read after the last script poll is the write's locked host check;
            // the following read reports the agent gone so still-following runs exit.
            match script.get(poll) {
                Some(status) => {
                    set_status(&path, status);
                    None
                }
                None if poll == script.len() => at_write(),
                None => Some(Gone),
            }
        }));
        let followed = follow_every(&self.setup, &self.request, POLL);
        *self.setup.processes.on_read.lock().unwrap() = None;
        followed
    }

    fn interrupts(&self) -> Vec<Value> {
        interrupts_in(&self.dir())
    }

    #[track_caller]
    fn assert_shown(&self, expected: Option<&str>) {
        assert_eq!(shown_in(&self.dir()).as_deref(), expected);
    }

    #[track_caller]
    fn assert_unchanged(&self, script: &[Status], case: &str) -> Followed {
        let before = records(&self.setup);
        let followed = self.follow(script);
        assert!(records(&self.setup) == before, "{case}");
        followed
    }

    #[track_caller]
    fn assert_no_resume(&self, case: &str) {
        self.assert_unchanged(&perm_to_busy(), case);
    }

    #[track_caller]
    fn assert_resumes(&self) {
        self.follow(&perm_to_busy());
        self.assert_shown(Some("thinking"));
    }

    #[track_caller]
    fn assert_child_request_stands(&self, id: &str) {
        let history: Value = read_json_file(self.file("children-lifecycle.json"));
        let asks = history["pools"]["requests"]["observations"]
            .as_array()
            .unwrap();
        assert!(asks.iter().any(|a| {
            a["kind"] == "approval_requested"
                && a["actor"]["kind"] == "child"
                && a["actor"]["agent_id"] == id
        }));
        self.assert_shown(Some("notify"));
        self.assert_no_resume("uncounted child permission");
    }

    fn ack(&self, event_id: &Value) -> String {
        let (root, id) = (self.setup.state_root(), event_id.as_str().unwrap());
        let (addr, launch) = (&self.request.address, &self.request.launch_id);
        let res = acknowledge_activity(&root, addr, launch, id, FOLLOW_CLOCK.unix).unwrap();
        res.disposition.as_str().to_owned()
    }
}

#[test]
fn claude_idle_after_busy_records_user_interrupt_clear() {
    let h = ClaudeEscHarness::prompted();
    h.assert_shown(Some("thinking"));
    assert_eq!(recorded(&h.follow(&busy_to_idle())), "applied");
    let ends = h.interrupts();
    assert_eq!(ends.len(), 1, "{ends:?}");
    let end = &ends[0];
    assert_eq!(end["source_event"], "session_status");
    assert_eq!(end["source_version"], "2.1.300");
    assert_eq!(end["actor"]["kind"], "lead");
    assert!(end.get("correlation").is_none(), "{end}");
    assert_eq!(end["turn_end"]["status"], "recorded");
    assert_eq!(end["turn_end"]["held"], false);
    assert_eq!(end["turn_end"]["hold_checks"], json!([]));
    // Ordered at 301 just after the prompt, not at the follower's later reading.
    assert_eq!(end["observed_mono_ns"], mono_ns(301));
    h.assert_shown(None);
    let clear: Value = read_json_file(h.file("activity-clear.json"));
    assert_eq!(clear["observed_mono_ns"], mono_ns(301));
}

#[test]
fn every_change_from_working_to_no_turn_records_the_interrupt() {
    for (name, script) in [
        ("shell after busy", [busy(100), status("shell", 200)]),
        ("idle after permission", [perm(100), idle(200)]),
    ] {
        let h = ClaudeEscHarness::prompted();
        assert_eq!(recorded(&h.follow(&script)), "applied", "{name}");
        assert_eq!(h.interrupts().len(), 1, "{name}");
        h.assert_shown(None);
    }
}

#[test]
fn esc_at_an_approval_prompt_clears_its_notify() {
    let h = ClaudeEscHarness::at_permission();
    assert_eq!(recorded(&h.follow(&[perm(100), idle(200)])), "applied");
    assert_eq!(h.interrupts()[0]["observed_mono_ns"], mono_ns(401));
    h.assert_shown(None);
}

#[test]
fn a_permission_wait_returning_to_busy_changes_only_the_lead_activity() {
    let h = ClaudeEscHarness::at_permission();
    let activity = h.file("activity.json");
    let mut before = records(&h.setup);
    let previous = before.remove(&activity).unwrap();
    let script = [busy(100), perm(200), perm(200), busy(300)];
    assert!(matches!(h.follow(&script), HostGone));
    h.assert_shown(Some("thinking"));
    let mut after = records(&h.setup);
    let resumed: Value = serde_json::from_str(&after.remove(&activity).unwrap()).unwrap();
    assert_eq!(resumed["source"], "claude");
    assert_eq!(resumed["observed_mono_ns"], mono_ns(401));
    let prev_id = &serde_json::from_str::<Value>(&previous).unwrap()["event_id"];
    assert_ne!(&resumed["event_id"], prev_id);
    assert_eq!(before, after);
}

#[test]
fn a_permission_wait_does_not_resume_on_ambiguous_status() {
    let mut foreign = status_fields("busy", 300);
    foreign["sessionId"] = json!("someone-else");
    let [wait, go] = perm_to_busy();
    for script in [
        vec![busy(100), go.clone()],
        vec![waiting("dialog open", 100), go.clone()],
        vec![status("waiting", 100), go.clone()],
        vec![wait.clone(), busy(200)],
        vec![wait.clone(), busy(100)],
        vec![wait.clone(), status("waiting", 300)],
        vec![wait.clone(), Status::Removed],
        vec![wait.clone(), Status::File(foreign)],
        vec![wait.clone(), waiting("dialog open", 250), go.clone()],
        vec![busy(250), wait.clone(), go.clone()],
        vec![wait, Status::Text(b"{"), go],
    ] {
        ClaudeEscHarness::at_permission().assert_unchanged(&script, &format!("{script:?}"));
    }
}

#[test]
fn a_permission_wait_cannot_replace_another_notification_or_a_failure() {
    let check = |name: &str, patch: Value| {
        let h = ClaudeEscHarness::at_permission();
        h.hook(name, patch, 500);
        h.assert_shown(Some("notify"));
        h.assert_no_resume(name);
    };
    check("StopFailure", json!({"error":"server_error"}));
    check("Notification", notice("elicitation_dialog"));
    check("Notification", notice("auth_success"));
    check("PermissionRequest", json!({"tool_name":"Read"}));
    let auto = json!({"tool_name":"Bash","permission_mode":"auto"});
    check("PermissionDenied", auto);
    let call = json!({"tool_name":"Bash","tool_use_id":"call"});
    check("PostToolUseFailure", call);
    let intr = json!({"tool_name":"Bash","tool_use_id":"call","is_interrupt":true});
    check("PostToolUse", intr);
    let child = json!({"tool_name":"Bash","agent_id":"child","agent_type":"Explore"});
    check("PermissionRequest", child);
}

#[test]
fn a_permission_wait_shared_with_a_child_still_holds_after_an_untracked_notice() {
    let h = ClaudeEscHarness::at_permission();
    let child = json!({"tool_name":"Bash","agent_id":"child","agent_type":"Explore"});
    h.hook("PermissionRequest", child, 500);
    h.hook("Notification", notice("auth_success"), 600);
    let result = h.named("PreToolUse", json!({"tool_name":"Bash"}), 700);
    h.assert_shown(Some("notify"));
    assert_eq!(result.disposition, "ignored");
}

#[test]
fn a_permission_wait_can_end_after_a_notice_or_a_successful_tool_result() {
    let call = json!({"tool_name":"Bash","tool_use_id":"call"});
    for (name, patch) in [
        ("Notification", notice("permission_prompt")),
        ("PostToolUse", call),
    ] {
        let h = ClaudeEscHarness::at_permission();
        h.hook(name, patch, 500);
        h.assert_shown(Some("notify"));
        h.assert_resumes();
    }
}

#[test]
fn a_permission_wait_preserves_a_child_without_a_type_or_start() {
    let h = ClaudeEscHarness::at_permission();
    h.child_perm("child", 500);
    assert!(read_opt_json(&h.file("children.json")).is_none_or(|s| s["live"] == json!([])));
    h.assert_child_request_stands("child");
}

#[test]
fn a_permission_wait_preserves_an_uncounted_child_when_the_set_is_restarted() {
    let h = ClaudeEscHarness::at_permission();
    let file = h.file("children.json");
    fs::write(&file, b"{").unwrap();
    h.child_perm("child", 500);
    assert_eq!(read_json_file::<Value>(file)["live"], json!([]));
    h.assert_child_request_stands("child");
}

#[test]
fn a_permission_wait_checks_child_history_even_when_the_activity_id_is_unchanged() {
    // Lead and child permission requests can share one visible notify on disk.
    let h = ClaudeEscHarness::at_permission();
    let activity = h.file("activity.json");
    let shared = fs::read(&activity).unwrap();
    h.child_perm("child", 500);
    fs::write(activity, shared).unwrap();
    h.assert_child_request_stands("child");
}

#[test]
fn a_permission_wait_preserves_a_child_that_would_exceed_the_record_limit() {
    let h = ClaudeEscHarness::at_permission();
    let seed = json!({"agent_id":"seed","agent_type":"Explore"});
    h.hook("SubagentStart", seed, 450);
    let path = h.file("children.json");
    let full = super::child_presence::fill_child_set(&path);
    let id = "n".repeat(200);
    let patch = json!({"agent_id":id,"agent_type":"Explore","tool_name":"Bash"});
    assert_eq!(
        h.named("PermissionRequest", patch, 500).disposition,
        "partial"
    );
    assert!(fs::read(path).unwrap() == full);
    h.assert_child_request_stands(&id);
}

// The activity is published before the separate lifecycle replacement.
fn failed_alert_history(name: &str, patch: Value) {
    let h = ClaudeEscHarness::at_permission();
    let (activity, history) = (h.file("activity.json"), h.file("lifecycle.json"));
    let (prior, saved): (Value, Vec<u8>) = (read_json_file(&activity), fs::read(&history).unwrap());
    h.hook(name, patch, 500);
    assert_ne!(fs::read(&history).unwrap(), saved);
    fs::write(history, saved).unwrap();
    let newer: Value = read_json_file(activity);
    assert_eq!(newer["type"], "notify");
    h.assert_no_resume(name);
    assert_ne!(prior["event_id"], newer["event_id"]);
    assert_eq!(newer["observed_mono_ns"], mono_ns(500));
    assert_eq!(h.ack(&prior["event_id"]), "ignored");
}

#[test]
fn a_permission_wait_preserves_an_elicitation_when_history_fails() {
    failed_alert_history("Notification", notice("elicitation_dialog"));
}

#[test]
fn a_permission_wait_preserves_a_failed_turn_when_history_fails() {
    failed_alert_history("StopFailure", json!({"error":"server_error"}));
}

#[test]
fn a_permission_wait_preserves_another_request_when_history_fails() {
    failed_alert_history("PermissionRequest", json!({"tool_name":"Read"}));
}

#[test]
fn a_permission_wait_cannot_reclaim_an_alert_when_old_history_becomes_readable_again() {
    let h = ClaudeEscHarness::at_permission();
    let (history, saved) = (h.file("lifecycle.json"), h.file("saved"));
    fs::rename(&history, &saved).unwrap();
    fs::create_dir(&history).unwrap();
    let result = h.named("StopFailure", json!({"error":"server_error"}), 500);
    assert_eq!(result.disposition, "partial");
    assert_eq!(result.diagnostic.unwrap().code, ProbeUnavailable);
    fs::remove_dir(&history).unwrap();
    fs::rename(saved, history).unwrap();
    h.assert_no_resume("history unavailable during the alert");
}

#[test]
fn a_permission_wait_keeps_the_same_badge_for_a_repeat_notice() {
    let h = ClaudeEscHarness::at_permission();
    let path = h.file("activity.json");
    let original = fs::read(&path).unwrap();
    for stamp in [500, 600] {
        h.hook("Notification", notice("permission_prompt"), stamp);
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    h.assert_resumes();
}

#[test]
fn a_permission_wait_keeps_its_id_and_order_when_the_same_receipt_is_retried() {
    let h = ClaudeEscHarness::prompted();
    let patch = json!({"tool_name":"Bash"});
    let ask = event("claude", "PermissionRequest", SESSION, patch);
    let first = apply_named(&h.setup, &ask, &mono_ns(400));
    assert_eq!(first.disposition, "applied");
    let before = records(&h.setup);
    let retry = apply_named(&h.setup, &ask, &mono_ns(500));
    assert_eq!(retry.disposition, "skipped");
    assert_eq!(retry.event_id, first.event_id);
    assert!(records(&h.setup) == before);
    h.assert_resumes();
}

#[test]
fn a_permission_wait_can_follow_a_later_tool_in_the_same_prompt() {
    let h = ClaudeEscHarness::at_permission();
    h.pre_tool("Read", "next", 500);
    h.hook("PermissionRequest", json!({"tool_name":"Read"}), 600);
    h.assert_shown(Some("notify"));
    h.follow(&perm_to_busy());
    let activity: Value = read_json_file(h.file("activity.json"));
    assert_eq!(activity["type"], "thinking");
    assert_eq!(activity["observed_mono_ns"], mono_ns(601));
}

#[test]
fn a_permission_wait_leaves_an_older_alert_behind_the_request() {
    let h = ClaudeEscHarness::at_permission();
    let activity = h.file("activity.json");
    let before = fs::read(&activity).unwrap();
    h.hook("Notification", notice("elicitation_dialog"), 350);
    assert_eq!(fs::read(&activity).unwrap(), before);
    h.assert_resumes();
}

#[test]
fn a_permission_wait_belongs_to_the_newer_prompt_even_if_its_record_failed() {
    let h = ClaudeEscHarness::stale_prompt();
    h.permission(400);
    h.assert_no_resume("newer lead prompt in history");
}

#[test]
fn a_permission_wait_rechecks_a_late_prompt_in_history_under_the_locks() {
    let h = ClaudeEscHarness::stale_prompt();
    h.permission(400);
    let history = h.file("lifecycle.json");
    let (expected, later) = (records(&h.setup), fs::read(&history).unwrap());
    let mut earlier: Value = read_json_file(&history);
    let pool = earlier["pools"]["general"]["observations"]
        .as_array_mut()
        .unwrap();
    assert_eq!(pool.pop().unwrap()["observed_mono_ns"], mono_ns(310));
    fs::write(&history, serde_json::to_vec(&earlier).unwrap()).unwrap();
    h.follow_then(&perm_to_busy(), move || {
        fs::write(&history, &later).unwrap();
        None
    });
    assert!(records(&h.setup) == expected);
}

#[test]
fn a_permission_wait_requires_prompt_evidence_after_history_is_lost() {
    let h = ClaudeEscHarness::stale_prompt();
    fs::remove_file(h.file("lifecycle.json")).unwrap();
    h.permission(400);
    assert!(observations_of_kind(&h.dir(), "prompt_submitted").is_empty());
    h.assert_no_resume("missing lead history");
}

#[test]
fn a_permission_wait_cannot_cross_a_gap_that_may_hide_a_newer_prompt() {
    let h = ClaudeEscHarness::stale_prompt();
    let count = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .lifecycle_pool_max_count;
    for i in 0..count {
        h.pre_tool("Bash", &format!("call-{i}"), 320 + i as u128);
    }
    let snapshot: Value = read_json_file(h.file("lifecycle.json"));
    let floor = &snapshot["pools"]["general"]["retention_floor_mono_ns"];
    assert_eq!(*floor, mono_ns(310));
    assert!(observations_of_kind(&h.dir(), "prompt_submitted").is_empty());
    h.permission(400);
    h.assert_no_resume("evicted lead prompt");
}

// Keep the second request and the lead prompt, evicting just the first request.
// Claude Code 2.1.300's status file cannot identify which request the user saw.
fn evict_first_request(between: Option<(&str, Value)>) -> ClaudeEscHarness {
    let mut h = ClaudeEscHarness::at_permission();
    if let Some((name, patch)) = between {
        h.hook(name, patch, 450);
    }
    h.request = request_for_latest(&h.setup);
    h.hook("PermissionRequest", json!({"tool_name":"Read"}), 500);
    let (activity, history) = (h.file("activity.json"), h.file("lifecycle.json"));
    let second: Value = read_json_file(&activity);
    assert_eq!(second["observed_mono_ns"], mono_ns(500));
    let before: Value = read_json_file(&history);
    let items = before["pools"]["requests"]["observations"]
        .as_array()
        .unwrap();
    assert_eq!(items[0]["kind"], "approval_requested");
    assert_eq!(items[0]["observed_mono_ns"], mono_ns(400));
    let last = items.last().unwrap();
    assert_eq!(last["kind"], "approval_requested");
    assert_eq!(last["observed_mono_ns"], second["observed_mono_ns"]);
    let count = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .lifecycle_pool_max_count;
    for i in 0..count + 1 - items.len() {
        let p = json!({
            "notification_type": "permission_prompt",
            "message": format!("pending {i}"),
        });
        h.hook("Notification", p, 600 + i as u128);
    }
    let after: Value = read_json_file(&history);
    let requests = &after["pools"]["requests"];
    assert_eq!(requests["retention_floor_mono_ns"], mono_ns(400));
    let kept = requests["observations"].as_array().unwrap();
    assert_eq!(kept.len(), count);
    assert_eq!(&kept[..items.len() - 1], &items[1..]);
    let prompts = observations_of_kind(&h.dir(), "prompt_submitted");
    let latest = h.latest_prompt();
    assert_eq!(
        prompts.last().unwrap()["observation_id"],
        latest["observation_id"]
    );
    assert_eq!(read_json_file::<Value>(activity), second);
    h.assert_shown(Some("notify"));
    h
}

#[test]
fn a_permission_wait_cannot_cross_a_gap_that_may_hide_another_request() {
    evict_first_request(None).assert_no_resume("evicted overlapping request");
}

#[test]
fn a_permission_wait_after_a_new_tool_or_prompt_can_outlive_older_requests() {
    let read = json!({"tool_name":"Read","tool_use_id":"next"});
    let ask = json!({"tool_name":"AskUserQuestion","tool_use_id":"next"});
    let again = json!({"prompt":"again","prompt_id":"next"});
    for between in [
        ("PreToolUse", read),
        ("PreToolUse", ask),
        ("UserPromptSubmit", again),
    ] {
        evict_first_request(Some(between)).assert_resumes();
    }
}

#[test]
fn a_permission_wait_needs_the_leads_current_uncleared_request() {
    let check = |name: &str, patch: Value| {
        let h = ClaudeEscHarness::prompted();
        h.hook(name, patch, 400);
        h.assert_no_resume(name);
    };
    check("PreToolUse", json!({"tool_name":"Bash"}));
    check("StopFailure", json!({"error":"server_error"}));
    check("Notification", notice("permission_prompt"));
    check("Notification", notice("auth_success"));
    check("Notification", notice("elicitation_dialog"));
    let child = json!({"agent_id":"child","agent_type":"Explore"});
    check("PermissionRequest", child);

    let h = ClaudeEscHarness::at_permission();
    let ret = prompt_return(&h.setup.env, &mono_ns(500)).unwrap();
    assert_eq!(ret.disposition, "applied");
    h.assert_no_resume("cleared");

    let h = ClaudeEscHarness::at_permission();
    let resumed = h.named("SessionStart", json!({"source":"resume"}), 500);
    assert_eq!(resumed.disposition, "confirmed");
    h.assert_no_resume("session resumed");

    let h = ClaudeEscHarness::at_permission();
    fs::write(h.file("end.json"), b"{").unwrap();
    h.assert_no_resume("unreadable binding end");
}

#[test]
fn a_permission_wait_survives_focus_and_can_still_be_interrupted_after_resuming() {
    let h = ClaudeEscHarness::at_permission();
    let activity = h.file("activity.json");
    let notify: Value = read_json_file(&activity);
    assert_eq!(h.ack(&notify["event_id"]), "applied");
    h.assert_unchanged(&[perm(200)], "stays waiting");
    let script = [perm(200), busy(300), busy(300), idle(400)];
    assert_eq!(recorded(&h.follow(&script)), "applied");
    assert_eq!(read_json_file::<Value>(activity)["type"], "thinking");
    h.assert_shown(None);
    assert_eq!(h.interrupts().len(), 1);
}

#[test]
fn a_permission_wait_cannot_move_to_a_new_activity_on_the_next_poll() {
    let h = ClaudeEscHarness::prompted();
    let activity = h.file("activity.json");
    let original = fs::read(&activity).unwrap();
    h.permission(400);
    let (before, notify) = (records(&h.setup), fs::read(&activity).unwrap());
    fs::write(&activity, original).unwrap();
    let path = status_path(&h.setup);
    let polls = AtomicUsize::new(0);
    // Models a poll reading `waiting` before the hook publishes `notify` under that same status.
    *h.setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |_| {
        match polls.fetch_add(1, Ordering::SeqCst) {
            0 => set_status(&path, &perm(200)),
            1 => fs::write(&activity, &notify).unwrap(),
            2 => set_status(&path, &busy(300)),
            3 => (),
            _ => return Some(Gone),
        }
        None
    }));
    assert!(matches!(follow_every(&h.setup, &h.request, POLL), HostGone));
    assert!(records(&h.setup) == before);
}

#[test]
fn a_permission_wait_checks_the_busy_sample_again_under_the_locks() {
    let h = ClaudeEscHarness::at_permission();
    let before = records(&h.setup);
    let path = status_path(&h.setup);
    let root = h.setup.state_root();
    let locks = [
        wezterm_attention::records::launch_lock(&root, &h.request.address, &h.request.launch_id),
        wezterm_attention::records::claim_lock(&root, &h.request.address),
    ];
    h.follow_then(&perm_to_busy(), move || {
        for lock in &locks {
            let err = fs::File::open(lock).unwrap().try_lock();
            assert!(matches!(err, Err(std::fs::TryLockError::WouldBlock)));
        }
        set_status(&path, &perm(400));
        None
    });
    assert!(records(&h.setup) == before);
}

#[test]
fn a_permission_wait_checks_the_pinned_activity_before_opening_history() {
    let opened = [false, true].map(|replace| {
        let h = ClaudeEscHarness::at_permission();
        let dir = h.dir();
        let history = dir.join("lifecycle.json");
        let (send, receive) = std::sync::mpsc::channel();
        let follower = thread::spawn(move || {
            // Delay only the locked read after the permission wait was pinned.
            let result = h.follow_then(&perm_to_busy(), move || {
                if replace {
                    let activity = dir.join("activity.json");
                    let mut next: Value = read_json_file(&activity);
                    next["event_id"] = json!(Uuid::new_v4().to_string());
                    fs::write(activity, next.to_string()).unwrap();
                }
                send.send(delay_history(&dir.join("lifecycle.json")))
                    .unwrap();
                None
            });
            (h, result)
        });
        let saved = receive.recv_timeout(Duration::from_secs(30)).unwrap();
        let opened = history_opened(&history, &saved, &follower);
        let (h, result) = follower.join().unwrap();
        assert!(matches!(result, HostGone));
        h.assert_shown(Some(if replace { "notify" } else { "thinking" }));
        opened
    });
    assert_eq!(opened, [true, false]);
}

#[test]
fn a_permission_wait_rechecks_the_notify_prompt_and_host_before_writing() {
    for name in [
        "activity.json",
        "prompts.json",
        "host",
        "lifecycle.json",
        "children.json",
    ] {
        let h = ClaudeEscHarness::at_permission();
        let mut expected = records(&h.setup);
        let path = h.file(name);
        let mut record = read_opt_json(&path).unwrap_or_default();
        match name {
            "activity.json" => record["event_id"] = json!(Uuid::new_v4().to_string()),
            "prompts.json" => {
                record["latest"]["observation_id"] = json!(Uuid::new_v4().to_string())
            }
            _ => record = Value::Null,
        }
        let bytes = record.to_string();
        if name != "host" {
            expected.insert(path.clone(), bytes.clone());
        }
        h.follow_then(&perm_to_busy(), move || {
            if name == "host" {
                return Some(Gone);
            }
            fs::write(&path, &bytes).unwrap();
            None
        });
        assert!(records(&h.setup) == expected, "{name}");
    }
}

// As of Claude Code 2.1.300 an Esc end requires a working reading before a
// strictly newer non-working status; dialogs and unknown states stay open.
#[test]
fn no_end_newer_than_a_working_reading_records_nothing() {
    for (name, script) in [
        ("idle from start", [idle(200), idle(300)]),
        ("idle not newer", [busy(200), idle(200)]),
        ("dialog wait", [busy(100), waiting("dialog open", 200)]),
        ("unknown state", [busy(100), status("paused", 200)]),
    ] {
        let h = ClaudeEscHarness::prompted();
        let got = h.assert_unchanged(&script, name);
        assert!(matches!(got, HostGone), "{name}");
        h.assert_shown(Some("thinking"));
    }
}

// A truncated read mid-rewrite of Claude Code 2.1.300's status file is skipped
// rather than ending the follow.
#[test]
fn a_reading_during_a_rewrite_is_skipped() {
    let h = ClaudeEscHarness::prompted();
    let script = [
        busy(100),
        Status::Text(b"{\"pid\":4000,\"sessionId\":\"s\",\"sta"),
        idle(200),
    ];
    assert_eq!(recorded(&h.follow(&script)), "applied");
    assert_eq!(h.interrupts().len(), 1);
}

#[test]
fn a_status_file_that_is_gone_or_another_s_ends_the_follow_with_no_write() {
    let mut other = status_fields("idle", 200);
    other["sessionId"] = json!("other");
    let cases = [
        (
            "other session",
            Status::File(other),
            StatusForeign(OtherSession),
        ),
        ("gone", Status::Removed, StatusGone),
    ];
    for (name, last, expected) in cases {
        let got = ClaudeEscHarness::prompted().assert_unchanged(&[busy(100), last], name);
        assert_eq!(format!("{got:?}"), format!("{expected:?}"), "{name}");
    }
}

#[test]
fn a_claude_turn_its_stop_ended_is_not_interrupted() {
    for (name, patch) in [
        ("Stop", json!({"stop_hook_active":false})),
        ("StopFailure", json!({"error":"server_error"})),
    ] {
        let h = ClaudeEscHarness::prompted();
        h.hook(name, patch, 500);
        let got = h.assert_unchanged(&busy_to_idle(), name);
        assert_eq!(recorded(&got), "skipped", "{name}");
        assert!(h.interrupts().is_empty(), "{name}");
    }
}

// As of Claude Code 2.1.300 a blocking Stop hook continues the same turn, so a
// later Esc ends it at 601.
#[test]
fn an_esc_after_a_blocked_stop_is_recorded() {
    let h = ClaudeEscHarness::prompted();
    h.hook("Stop", json!({"stop_hook_active":false}), 500);
    h.pre_tool("Bash", "call-1", 600);
    h.assert_shown(Some("thinking"));
    assert_eq!(recorded(&h.follow(&busy_to_idle())), "applied");
    let ends = h.interrupts();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0]["observed_mono_ns"], mono_ns(601));
    h.assert_shown(None);
}

// Next prompt took its stamp (850) before the follower wrote and commits after it.
#[test]
fn next_prompt_after_esc_still_shows() {
    let h = ClaudeEscHarness::prompted();
    assert_eq!(recorded(&h.follow(&busy_to_idle())), "applied");
    h.hook("UserPromptSubmit", json!({"prompt":"again"}), 850);
    h.assert_shown(Some("thinking"));
    assert!(h.interrupts()[0]["observed_mono_ns"].as_str().unwrap() < mono_ns(850).as_str());
}

#[test]
fn a_newer_prompt_ends_the_follow_with_no_write() {
    let h = ClaudeEscHarness::prompted();
    h.hook("UserPromptSubmit", json!({"prompt":"again"}), 400);
    let got = h.assert_unchanged(&busy_to_idle(), "prompt replaced");
    assert!(matches!(got, PromptReplaced));
}

#[test]
fn two_followers_of_one_prompt_record_one_interrupt() {
    let h = ClaudeEscHarness::prompted();
    assert_eq!(recorded(&h.follow(&busy_to_idle())), "applied");
    let got = h.assert_unchanged(&busy_to_idle(), "second");
    assert_eq!(recorded(&got), "skipped");
    assert_eq!(h.interrupts().len(), 1);
}

#[test]
fn the_follower_writes_nothing_once_its_host_or_binding_is_gone() {
    let check = |name: &str, arrange: fn(&Setup)| {
        let h = ClaudeEscHarness::prompted();
        arrange(&h.setup);
        let got = h.assert_unchanged(&busy_to_idle(), name);
        assert!(matches!(got, HostGone | BindingChanged), "{name}: {got:?}");
    };
    check("pid reused", reuse_host_pid);
    check("binding ended", |s| end_binding(s, "claude", SESSION));
    check("launch replaced", replace_launch);
}

#[test]
fn follow_request_binding_id_derives_from_provider() {
    let h = ClaudeEscHarness::prompted();
    let launch = h.setup.launch_id();
    let claude = binding_id("claude", SESSION, launch);
    assert_eq!(h.request.binding_id(), claude);
    assert_ne!(h.request.binding_id(), binding_id("codex", SESSION, launch));
}

#[test]
fn an_admitted_claude_prompt_asks_for_one_follower_of_it() {
    let h = ClaudeEscHarness::prompted();
    assert_eq!(h.setup.followers.started.lock().unwrap().len(), 1);
    let request = last_request(&h.setup);
    // Request carries the stored prompt identity, not the hook's draft.
    assert_eq!(request, h.request);
    let FollowedTurn::Claude(turn) = &request.turn else {
        panic!("not Claude: {request:?}")
    };
    assert_eq!(turn.prompt_observed_mono_ns, mono_ns(300));
    let expected = h.setup._scratch.0.join(".claude/sessions/4000.json");
    assert_eq!(PathBuf::from(&turn.status_file), expected);
}

#[test]
fn a_claude_prompt_follows_the_status_file_in_its_configuration_directory() {
    let setup = Setup::new();
    start_session(&setup, "claude", SESSION);
    let config = setup._scratch.0.join("claude-config");
    let env = BTreeMap::from([("CLAUDE_CONFIG_DIR".to_owned(), config.display().to_string())]);
    let res = apply_named(&setup, &lead_prompt(&env), &mono_ns(300));
    assert_eq!(res.disposition, "applied");
    let FollowedTurn::Claude(turn) = last_request(&setup).turn else {
        panic!("not Claude")
    };
    assert_eq!(
        PathBuf::from(turn.status_file),
        config.join("sessions/4000.json")
    );
}

#[test]
fn a_claude_prompt_with_nothing_to_follow_asks_for_no_follower() {
    let check = |name: &str, arrange: fn(&Setup) -> (BTreeMap<String, String>, ProviderEvent)| {
        let setup = Setup::new();
        start_session(&setup, "claude", SESSION);
        let (env, prompt) = arrange(&setup);
        let res = apply_as(&setup, &env, &prompt, &mono_ns(300));
        assert!(
            matches!(res.disposition.as_str(), "applied" | "skipped"),
            "{name}: {res:?}"
        );
        assert!(setup.followers.started.lock().unwrap().is_empty(), "{name}");
    };
    check("no host", |s| {
        (s.env.clone(), lead_prompt(&BTreeMap::new()))
    });
    check("sub-agent", |s| {
        let patch = json!({"prompt":"go","agent_id":"child-a","agent_type":"worker"});
        let ev = event("claude", "UserPromptSubmit", SESSION, patch);
        (s.naming(AGENT_PID), ev)
    });
    check("relative config", |s| {
        let mut env = s.naming(AGENT_PID);
        env.insert("CLAUDE_CONFIG_DIR".to_owned(), "relative/claude".to_owned());
        let prompt = lead_prompt(&env);
        (env, prompt)
    });
    check("no home", |s| {
        let mut env = s.naming(AGENT_PID);
        env.remove("HOME");
        (env, lead_prompt(&BTreeMap::new()))
    });
}

#[test]
fn a_claude_follower_that_cannot_start_leaves_the_prompt_recorded() {
    let setup = Setup::new();
    start_session(&setup, "claude", SESSION);
    setup.followers.refuses.store(true, Ordering::SeqCst);
    let res = apply_named(&setup, &lead_prompt(&BTreeMap::new()), &mono_ns(300));
    assert_eq!(res.disposition, "applied", "{res:?}");
    let code = res.diagnostic.as_ref().map(|d| d.code);
    assert_eq!(code, Some(ProbeUnavailable), "{res:?}");
    let dir = setup.binding_dir("claude", SESSION);
    assert_eq!(shown_in(&dir).as_deref(), Some("thinking"));
}

// Swap in a newer prompt during the write's locked host check to verify
// re-validation under the launch and claim locks.
#[test]
fn the_write_checks_the_prompt_again_under_its_locks() {
    let h = ClaudeEscHarness::prompted();
    let prompts = h.file("prompts.json");
    let mut record: Value = read_json_file(&prompts);
    record["latest"]["observation_id"] = json!(Uuid::new_v4().to_string());
    record["latest"]["observed_mono_ns"] = json!(mono_ns(400));
    let newer = serde_json::to_vec(&record).unwrap();
    let followed = h.follow_then(&busy_to_idle(), move || {
        fs::write(&prompts, &newer).expect("newer prompt");
        None
    });
    assert_eq!(recorded(&followed), "skipped");
    assert!(h.interrupts().is_empty());
    h.assert_shown(Some("thinking"));
}

#[test]
fn the_write_checks_the_host_again_under_its_locks() {
    let h = ClaudeEscHarness::prompted();
    let before = records(&h.setup);
    let followed = h.follow_then(&busy_to_idle(), || Some(Gone));
    let Recorded(res) = &followed else {
        panic!("{followed:?}")
    };
    assert_eq!(res.disposition.as_str(), "ignored", "{res:?}");
    let msg = res.diagnostic.as_ref().map(|d| d.message.as_str());
    assert_eq!(msg, Some("the turn's agent process is gone"));
    assert!(records(&h.setup) == before);
}

// Pool eviction drops the prompt observation, but prompts.json still anchors
// the open turn (ordered at 465 after the last tool call).
#[test]
fn a_turn_whose_prompt_left_the_pool_is_still_interrupted() {
    let h = ClaudeEscHarness::prompted();
    for call in 0..65 {
        h.pre_tool("Bash", &format!("call-{call}"), 400 + call);
    }
    let snapshot: Value = read_json_file(h.file("lifecycle.json"));
    let obs = snapshot["pools"]["general"]["observations"]
        .as_array()
        .unwrap();
    assert!(!obs.iter().any(|i| i["kind"] == "prompt_submitted"));
    assert_eq!(recorded(&h.follow(&busy_to_idle())), "applied");
    assert_eq!(h.interrupts()[0]["observed_mono_ns"], mono_ns(465));
    h.assert_shown(None);
}

// A Claude end needs two status readings (working then idle), so lock
// contention exits after the first read without writing.
#[test]
fn a_claude_follower_kept_out_of_the_lock_writes_nothing() {
    let h = ClaudeEscHarness::prompted();
    let lock = follower_lock(&h.setup, "claude", SESSION);
    let _other = hold_follower_lock(&lock, "another-prompt");
    let got = h.assert_unchanged(&busy_to_idle(), "locked");
    assert!(matches!(got, AlreadyFollowed));
}

#[cfg(target_os = "macos")]
mod real_follower {
    use super::super::host_facet::real_processes::{Pane, followers, wait_for};
    use super::super::turn_follower::real::{binding_in, start_follower};
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_real_prompt_hook_leaves_a_follower_that_records_the_interrupt() {
        let mut pane = Pane::new();
        let dir = pane.dir().to_owned();
        let write_ev = |file: &str, name: &str, patch: Value| {
            let body = payload("claude", name, "real", patch);
            fs::write(dir.join(file), serde_json::to_vec(&body).unwrap()).unwrap();
        };
        write_ev(
            "claude-start.json",
            "SessionStart",
            json!({"source":"startup"}),
        );
        write_ev(
            "claude-prompt.json",
            "UserPromptSubmit",
            json!({"prompt":"go"}),
        );
        // As of Claude Code 2.1.300 the status file reads busy before a prompt's hooks run,
        // and prompt hook stdout is piped so the agent proceeds only once the follower closes it.
        let before_hooks = concat!(
            "mkdir -p \"$HOME/.claude/sessions\"\n",
            "printf '{\"pid\":%s,\"sessionId\":\"real\",\"status\":\"busy\",",
            "\"statusUpdatedAt\":100,\"version\":\"2.1.300\"}' $$ ",
            "> \"$HOME/.claude/sessions/$$.json\"\n",
        );
        let agent = start_follower(
            &mut pane,
            "claude",
            "claude-start.json",
            "claude-prompt.json",
            before_hooks,
        );
        let binding = binding_in(&pane, "claude");
        let status = dir.join(format!(".claude/sessions/{agent}.json"));
        let next = status.with_extension("tmp");
        let idle_json = format!(
            "{{\"pid\":{agent},\"sessionId\":\"real\",\"status\":\"idle\",\"statusUpdatedAt\":200,\"version\":\"2.1.300\"}}"
        );
        fs::write(&next, idle_json).unwrap();
        let written = Instant::now();
        // Esc rewrites the status file to idle; the follower should record within two 1 s polls.
        fs::rename(&next, &status).unwrap();
        let interrupts = || interrupts_in(&binding);
        wait_for("the follower to record the interrupt", || {
            !interrupts().is_empty()
        });
        assert!(written.elapsed() < Duration::from_secs(2));
        let end = &interrupts()[0];
        assert_eq!(end["source_event"], "session_status");
        assert_eq!(end["turn_end"]["status"], "recorded");
        let activity: Value = read_json_file(binding.join("activity.json"));
        let clear: Value = read_json_file(binding.join("activity-clear.json"));
        assert!(activity["observed_mono_ns"].as_str() <= clear["observed_mono_ns"].as_str());
        wait_for("the follower to leave", || followers(&dir).is_empty());
        pane.kill_shell();
    }
}
