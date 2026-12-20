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
use wezterm_attention::claude_status::Foreign;
use wezterm_attention::turn_follower::{ClaudeTurn, FollowRequest, Followed, FollowedTurn};

const SESSION: &str = "s";

/// One state of the status file a script sets, or no file.
#[derive(Clone, Debug)]
enum Status {
    File(Value),
    Text(&'static [u8]),
    Removed,
}

/// The status file of session "s" in the agent's process, in state `state`,
/// changed at `updated_at` on Claude Code's clock.
fn status(state: &str, updated_at: u64) -> Status {
    Status::File(status_fields(state, updated_at))
}

fn status_fields(state: &str, updated_at: u64) -> Value {
    json!({
        "pid":AGENT_PID,"sessionId":SESSION,"cwd":"/tmp/project","version":"2.1.300",
        "kind":"interactive","entrypoint":"cli","status":state,
        "statusUpdatedAt":updated_at
    })
}

fn waiting(waiting_for: &str, updated_at: u64) -> Status {
    let mut file = status_fields("waiting", updated_at);
    file["waitingFor"] = json!(waiting_for);
    Status::File(file)
}

fn busy_to_idle() -> [Status; 2] {
    [status("busy", 100), status("idle", 200)]
}

fn status_path(setup: &Setup) -> PathBuf {
    setup
        ._scratch
        .0
        .join(".claude/sessions")
        .join(format!("{AGENT_PID}.json"))
}

fn set_status(path: &std::path::Path, status: &Status) {
    match status {
        Status::File(file) => {
            fs::create_dir_all(path.parent().expect("sessions directory")).expect("sessions");
            // Replaced whole, as a reader sees a rewrite that completed.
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

fn hook(setup: &Setup, name: &str, payload: Value, observation: &str) {
    let result = apply_hook(setup, "claude", SESSION, name, payload, observation);
    serde_json::to_value(&result).expect("result JSON");
}

/// The lead's latest prompt as the prompt record names it.
fn latest_prompt(setup: &Setup) -> Value {
    let prompts: Value = serde_json::from_slice(
        &fs::read(setup.binding_dir("claude", SESSION).join("prompts.json")).expect("prompts"),
    )
    .expect("prompts JSON");
    prompts["latest"].clone()
}

/// A request to follow the lead's latest prompt, as the prompt hook makes it.
fn request_for_latest(setup: &Setup) -> FollowRequest {
    let latest = latest_prompt(setup);
    expected_request(
        setup,
        SESSION,
        FollowedTurn::Claude(ClaudeTurn {
            prompt_observation_id: latest["observation_id"].as_str().unwrap().to_owned(),
            prompt_observed_mono_ns: latest["observed_mono_ns"].as_str().unwrap().to_owned(),
            status_file: status_path(setup).display().to_string(),
        }),
    )
}

/// A pane its shell claimed, where Claude Code session "s" started and a
/// prompt was admitted at 300 from a hook that names its agent, and the
/// request to follow that prompt. The clock then reads later than every hook.
fn prompted() -> (Setup, FollowRequest) {
    let mut setup = Setup::new();
    let result = start_session(&setup, "claude", SESSION);
    assert_eq!(result.disposition, "applied", "{result:?}");
    hook(
        &setup,
        "UserPromptSubmit",
        json!({"prompt":"go"}),
        "00000000000000000300",
    );
    setup.clock = FOLLOW_CLOCK;
    let request = request_for_latest(&setup);
    (setup, request)
}

/// Run the follower, with the status file set to `script[i]` as poll `i`
/// begins. Once the script has run out the agent exits, so a follower still
/// following then leaves as `HostGone`.
fn follow_script(setup: &Setup, request: &FollowRequest, script: &[Status]) -> Followed {
    follow_script_then(setup, request, script, || None)
}

fn follow_to_idle(setup: &Setup, request: &FollowRequest) -> Followed {
    follow_script(setup, request, &busy_to_idle())
}

/// [`follow_script`], where `at_write` answers the agent's process read that
/// follows the last poll of the script: the one a write takes under the locks.
fn follow_script_then(
    setup: &Setup,
    request: &FollowRequest,
    script: &[Status],
    at_write: impl Fn() -> Option<ProcessRead> + Send + Sync + 'static,
) -> Followed {
    let path = status_path(setup);
    if let Some(first) = script.first() {
        set_status(&path, first);
    }
    let polls = AtomicUsize::new(0);
    let script = script.to_vec();
    *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
        if pid != AGENT_PID {
            return None;
        }
        let poll = polls.fetch_add(1, Ordering::SeqCst);
        match script.get(poll) {
            Some(status) => {
                set_status(&path, status);
                None
            }
            // The read after the script's last poll is a write's, under its
            // locks, or the next poll's, which reads the last state again;
            // the read after that finds the agent gone.
            None if poll == script.len() => at_write(),
            None => Some(ProcessRead::Gone),
        }
    }));
    let followed = follow_every(setup, request, POLL);
    *setup.processes.on_read.lock().unwrap() = None;
    followed
}

fn interrupts_in(binding: &std::path::Path) -> Vec<Value> {
    observations_of_kind(binding, "user_interrupt")
}

fn interrupts(setup: &Setup) -> Vec<Value> {
    interrupts_in(&setup.binding_dir("claude", SESSION))
}

fn read_json(path: PathBuf) -> Option<Value> {
    fs::read(path)
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("record JSON"))
}

/// The activity the tab shows: the binding's activity when it is newer than
/// the activity-clear watermark.
fn shown_activity(setup: &Setup) -> Option<String> {
    let binding = setup.binding_dir("claude", SESSION);
    let activity = read_json(binding.join("activity.json"))?;
    let clear = read_json(binding.join("activity-clear.json"));
    let order = activity["observed_mono_ns"].as_str().unwrap_or("");
    if clear.is_some_and(|clear| order <= clear["observed_mono_ns"].as_str().unwrap_or("")) {
        return None;
    }
    activity["type"].as_str().map(str::to_owned)
}

#[test]
fn claude_idle_after_busy_records_user_interrupt_clear() {
    let (setup, request) = prompted();
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
    assert_eq!(recorded(&follow_to_idle(&setup, &request)), "applied");
    let ends = interrupts(&setup);
    assert_eq!(ends.len(), 1, "{ends:?}");
    let end = &ends[0];
    assert_eq!(end["source_event"], "session_status");
    assert_eq!(end["source_version"], "2.1.300");
    assert_eq!(end["actor"]["kind"], "lead");
    assert!(end.get("correlation").is_none(), "{end}");
    assert_eq!(end["turn_end"]["status"], "recorded");
    assert_eq!(end["turn_end"]["held"], false);
    assert_eq!(end["turn_end"]["hold_checks"], json!([]));
    // Just after the prompt and its thinking, not at the follower's reading.
    assert_eq!(end["observed_mono_ns"], "00000000000000000301");
    assert_eq!(shown_activity(&setup), None);
    let clear = read_json(
        setup
            .binding_dir("claude", SESSION)
            .join("activity-clear.json"),
    )
    .expect("clear");
    assert_eq!(clear["observed_mono_ns"], "00000000000000000301");
}

#[test]
fn every_change_from_working_to_no_turn_records_the_interrupt() {
    for (name, script) in [
        (
            "shell after busy",
            [status("busy", 100), status("shell", 200)],
        ),
        (
            "idle after a permission prompt",
            [waiting("permission prompt", 100), status("idle", 200)],
        ),
    ] {
        let (setup, request) = prompted();
        assert_eq!(
            recorded(&follow_script(&setup, &request, &script)),
            "applied",
            "{name}"
        );
        assert_eq!(interrupts(&setup).len(), 1, "{name}");
        assert_eq!(shown_activity(&setup), None, "{name}");
    }
}

#[test]
fn esc_at_an_approval_prompt_clears_its_notify() {
    let (setup, request) = prompted();
    permission_request(&setup);
    assert_eq!(
        recorded(&follow_script(
            &setup,
            &request,
            &[waiting("permission prompt", 100), status("idle", 200)]
        )),
        "applied"
    );
    assert_eq!(
        interrupts(&setup)[0]["observed_mono_ns"],
        "00000000000000000401"
    );
    assert_eq!(shown_activity(&setup), None);
}

fn permission_request(setup: &Setup) {
    hook(
        setup,
        "PermissionRequest",
        json!({"tool_name":"Bash"}),
        "00000000000000000400",
    );
    assert_eq!(shown_activity(setup).as_deref(), Some("notify"));
}

fn permission_to_busy() -> [Status; 2] {
    [waiting("permission prompt", 200), status("busy", 300)]
}

fn assert_no_resume(setup: &Setup, request: &FollowRequest, case: &str) {
    let before = records(setup);
    follow_script(setup, request, &permission_to_busy());
    assert!(records(setup) == before, "{case}");
}

#[test]
fn a_permission_wait_returning_to_busy_changes_only_the_lead_activity() {
    let (setup, request) = prompted();
    permission_request(&setup);
    let activity = setup.binding_dir("claude", SESSION).join("activity.json");
    let mut before = records(&setup);
    let previous = before.remove(&activity).unwrap();
    let script = [
        status("busy", 100),
        waiting("permission prompt", 200),
        waiting("permission prompt", 200),
        status("busy", 300),
    ];
    assert!(matches!(
        follow_script(&setup, &request, &script),
        Followed::HostGone
    ));
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
    let mut after = records(&setup);
    let resumed: Value = serde_json::from_str(&after.remove(&activity).unwrap()).unwrap();
    assert_eq!(resumed["source"], "claude");
    assert_eq!(resumed["observed_mono_ns"], "00000000000000000401");
    assert_ne!(
        resumed["event_id"],
        serde_json::from_str::<Value>(&previous).unwrap()["event_id"]
    );
    assert_eq!(before, after);
}

#[test]
fn a_permission_wait_does_not_resume_on_ambiguous_status() {
    let mut foreign = status_fields("busy", 300);
    foreign["sessionId"] = json!("someone-else");
    let [wait, busy] = permission_to_busy();
    for script in [
        vec![status("busy", 100), busy.clone()],
        vec![waiting("dialog open", 100), busy.clone()],
        vec![status("waiting", 100), busy.clone()],
        vec![wait.clone(), status("busy", 200)],
        vec![wait.clone(), status("busy", 100)],
        vec![wait.clone(), status("waiting", 300)],
        vec![wait.clone(), Status::Removed],
        vec![wait.clone(), Status::File(foreign)],
        vec![wait.clone(), waiting("dialog open", 250), busy.clone()],
        vec![status("busy", 250), wait.clone(), busy.clone()],
        vec![wait, Status::Text(b"{"), busy],
    ] {
        let (setup, request) = prompted();
        permission_request(&setup);
        let before = records(&setup);
        follow_script(&setup, &request, &script);
        assert!(records(&setup) == before, "{script:?}");
    }
}

#[test]
fn a_permission_wait_cannot_replace_another_notification_or_a_failure() {
    for (name, payload) in [
        ("StopFailure", json!({"error":"server_error"})),
        (
            "Notification",
            json!({"notification_type":"elicitation_dialog"}),
        ),
        ("Notification", json!({"notification_type":"auth_success"})),
        ("PermissionRequest", json!({"tool_name":"Read"})),
        (
            "PermissionDenied",
            json!({"tool_name":"Bash","permission_mode":"auto"}),
        ),
        (
            "PostToolUseFailure",
            json!({"tool_name":"Bash","tool_use_id":"call"}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"Bash","tool_use_id":"call","is_interrupt":true}),
        ),
        (
            "PermissionRequest",
            json!({"tool_name":"Bash","agent_id":"child","agent_type":"Explore"}),
        ),
    ] {
        let (setup, request) = prompted();
        permission_request(&setup);
        hook(&setup, name, payload, "00000000000000000500");
        assert_eq!(shown_activity(&setup).as_deref(), Some("notify"));
        assert_no_resume(&setup, &request, name);
    }
}

#[test]
fn a_permission_wait_shared_with_a_child_still_holds_after_an_untracked_notice() {
    let (setup, _) = prompted();
    permission_request(&setup);
    hook(
        &setup,
        "PermissionRequest",
        json!({"tool_name":"Bash","agent_id":"child","agent_type":"Explore"}),
        "00000000000000000500",
    );
    hook(
        &setup,
        "Notification",
        json!({"notification_type":"auth_success"}),
        "00000000000000000600",
    );
    let call = event("claude", "PreToolUse", SESSION, json!({"tool_name":"Bash"}));
    let result = apply_named(&setup, &call, "00000000000000000700");
    assert_eq!(shown_activity(&setup).as_deref(), Some("notify"));
    assert_eq!(result.disposition, "ignored");
}

#[test]
fn a_permission_wait_can_end_after_a_notice_or_a_successful_tool_result() {
    for (name, payload) in [
        (
            "Notification",
            json!({"notification_type":"permission_prompt"}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"Bash","tool_use_id":"call"}),
        ),
    ] {
        let (setup, request) = prompted();
        permission_request(&setup);
        hook(&setup, name, payload, "00000000000000000500");
        assert_eq!(shown_activity(&setup).as_deref(), Some("notify"));
        follow_script(&setup, &request, &permission_to_busy());
        assert_eq!(
            shown_activity(&setup).as_deref(),
            Some("thinking"),
            "{name}"
        );
    }
}

fn assert_child_request_stands(setup: &Setup, request: &FollowRequest, id: &str) {
    let dir = setup.binding_dir("claude", SESSION);
    let history: Value = read_json_file(dir.join("children-lifecycle.json"));
    let asks = history["pools"]["requests"]["observations"]
        .as_array()
        .unwrap();
    assert!(asks.iter().any(|ask| ask["kind"] == "approval_requested"
        && ask["actor"]["kind"] == "child"
        && ask["actor"]["agent_id"] == id));
    assert_eq!(shown_activity(setup).as_deref(), Some("notify"));
    assert_no_resume(setup, request, "uncounted child permission");
}

#[test]
fn a_permission_wait_preserves_a_child_without_a_type_or_start() {
    let (setup, request) = prompted();
    permission_request(&setup);
    hook(
        &setup,
        "PermissionRequest",
        json!({"agent_id":"child","tool_name":"Bash"}),
        "00000000000000000500",
    );
    let set = read_json(setup.binding_dir("claude", SESSION).join("children.json"));
    assert!(set.is_none_or(|s| s["live"] == json!([])));
    assert_child_request_stands(&setup, &request, "child");
}

#[test]
fn a_permission_wait_preserves_an_uncounted_child_when_the_set_is_restarted() {
    let (setup, request) = prompted();
    permission_request(&setup);
    let file = setup.binding_dir("claude", SESSION).join("children.json");
    fs::write(&file, b"{").unwrap();
    hook(
        &setup,
        "PermissionRequest",
        json!({"agent_id":"child","tool_name":"Bash"}),
        "00000000000000000500",
    );
    let repaired: Value = read_json_file(file);
    assert_eq!(repaired["live"], json!([]));
    assert_child_request_stands(&setup, &request, "child");
}

#[test]
fn a_permission_wait_checks_child_history_even_when_the_activity_id_is_unchanged() {
    let (setup, request) = prompted();
    permission_request(&setup);
    let activity = setup.binding_dir("claude", SESSION).join("activity.json");
    let shared = fs::read(&activity).unwrap();
    hook(
        &setup,
        "PermissionRequest",
        json!({"agent_id":"child","tool_name":"Bash"}),
        "00000000000000000500",
    );
    // The two requests can be on disk under a single visible notify.
    fs::write(activity, shared).unwrap();
    assert_child_request_stands(&setup, &request, "child");
}

#[test]
fn a_permission_wait_preserves_a_child_that_would_exceed_the_record_limit() {
    let (setup, request) = prompted();
    permission_request(&setup);
    hook(
        &setup,
        "SubagentStart",
        json!({"agent_id":"seed","agent_type":"Explore"}),
        "00000000000000000450",
    );
    let path = setup.binding_dir("claude", SESSION).join("children.json");
    let full = super::child_presence::fill_child_set(&path);
    let id = "n".repeat(200);
    let child = event(
        "claude",
        "PermissionRequest",
        SESSION,
        json!({"agent_id":id,"agent_type":"Explore","tool_name":"Bash"}),
    );
    let result = apply_named(&setup, &child, "00000000000000000500");
    assert_eq!(result.disposition, "partial");
    assert!(fs::read(path).unwrap() == full);
    assert_child_request_stands(&setup, &request, &id);
}

// The activity is published before the separate lifecycle replacement.
fn failed_alert_history(name: &str, patch: Value) {
    let (setup, request) = prompted();
    permission_request(&setup);
    let dir = setup.binding_dir("claude", SESSION);
    let activity = dir.join("activity.json");
    let prior: Value = read_json_file(&activity);
    let history = dir.join("lifecycle.json");
    let saved = fs::read(&history).unwrap();
    hook(&setup, name, patch, "00000000000000000500");
    assert_ne!(fs::read(&history).unwrap(), saved);
    fs::write(history, saved).unwrap();
    let newer: Value = read_json_file(activity);
    assert_eq!(newer["type"], "notify");
    assert_no_resume(&setup, &request, name);
    assert_ne!(prior["event_id"], newer["event_id"]);
    assert_eq!(newer["observed_mono_ns"], "00000000000000000500");
    let ack = wezterm_attention::lifecycle::acknowledge_activity(
        &setup.state_root(),
        &request.address,
        &request.launch_id,
        prior["event_id"].as_str().unwrap(),
        FOLLOW_CLOCK.unix,
    )
    .unwrap();
    assert_eq!(ack.disposition, "ignored");
}

#[test]
fn a_permission_wait_preserves_an_elicitation_when_history_fails() {
    failed_alert_history(
        "Notification",
        json!({"notification_type":"elicitation_dialog"}),
    );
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
    let (setup, request) = prompted();
    permission_request(&setup);
    let dir = setup.binding_dir("claude", SESSION);
    let history = dir.join("lifecycle.json");
    let saved = dir.join("saved");
    fs::rename(&history, &saved).unwrap();
    fs::create_dir(&history).unwrap();
    let failure = event(
        "claude",
        "StopFailure",
        SESSION,
        json!({"error":"server_error"}),
    );
    let result = apply_named(&setup, &failure, "00000000000000000500");
    assert_eq!(result.disposition, "partial");
    assert_eq!(
        result.diagnostic.unwrap().code,
        DiagnosticCode::ProbeUnavailable
    );
    fs::remove_dir(&history).unwrap();
    fs::rename(saved, history).unwrap();
    assert_no_resume(&setup, &request, "history unavailable during the alert");
}

#[test]
fn a_permission_wait_keeps_the_same_badge_for_a_repeat_notice() {
    let (setup, request) = prompted();
    permission_request(&setup);
    let path = setup.binding_dir("claude", SESSION).join("activity.json");
    let original = fs::read(&path).unwrap();
    for stamp in ["00000000000000000500", "00000000000000000600"] {
        hook(
            &setup,
            "Notification",
            json!({"notification_type":"permission_prompt"}),
            stamp,
        );
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    follow_script(&setup, &request, &permission_to_busy());
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
}

#[test]
fn a_permission_wait_keeps_its_id_and_order_when_the_same_receipt_is_retried() {
    let (setup, request) = prompted();
    let ask = event(
        "claude",
        "PermissionRequest",
        SESSION,
        json!({"tool_name":"Bash"}),
    );
    let first = apply_named(&setup, &ask, "00000000000000000400");
    assert_eq!(first.disposition, "applied");
    let before = records(&setup);
    let retry = apply_named(&setup, &ask, "00000000000000000500");
    assert_eq!(retry.disposition, "skipped");
    assert_eq!(retry.event_id, first.event_id);
    assert!(records(&setup) == before);
    follow_script(&setup, &request, &permission_to_busy());
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
}

#[test]
fn a_permission_wait_can_follow_a_later_tool_in_the_same_prompt() {
    let (setup, request) = prompted();
    permission_request(&setup);
    hook(
        &setup,
        "PreToolUse",
        json!({"tool_name":"Read","tool_use_id":"next"}),
        "00000000000000000500",
    );
    hook(
        &setup,
        "PermissionRequest",
        json!({"tool_name":"Read"}),
        "00000000000000000600",
    );
    assert_eq!(shown_activity(&setup).as_deref(), Some("notify"));
    follow_script(&setup, &request, &permission_to_busy());
    let activity: Value =
        read_json_file(setup.binding_dir("claude", SESSION).join("activity.json"));
    assert_eq!(activity["type"], "thinking");
    assert_eq!(activity["observed_mono_ns"], "00000000000000000601");
}

#[test]
fn a_permission_wait_leaves_an_older_alert_behind_the_request() {
    let (setup, request) = prompted();
    permission_request(&setup);
    let activity = setup.binding_dir("claude", SESSION).join("activity.json");
    let before = fs::read(&activity).unwrap();
    hook(
        &setup,
        "Notification",
        json!({"notification_type":"elicitation_dialog"}),
        "00000000000000000350",
    );
    assert_eq!(fs::read(&activity).unwrap(), before);
    follow_script(&setup, &request, &permission_to_busy());
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
}

// A prompt reaches lifecycle history before the latest-prompt record.
fn stale_prompt_record() -> (Setup, FollowRequest) {
    let (setup, request) = prompted();
    let prompts = setup.binding_dir("claude", SESSION).join("prompts.json");
    let prior = fs::read(&prompts).unwrap();
    hook(
        &setup,
        "UserPromptSubmit",
        json!({"prompt":"next","prompt_id":"another"}),
        "00000000000000000310",
    );
    assert_ne!(fs::read(&prompts).unwrap(), prior);
    fs::write(prompts, prior).unwrap();
    let submitted = observations_of_kind(&setup.binding_dir("claude", SESSION), "prompt_submitted");
    assert_eq!(submitted.len(), 2);
    assert_eq!(
        latest_prompt(&setup)["observation_id"],
        submitted[0]["observation_id"]
    );
    assert_eq!(submitted[1]["observed_mono_ns"], "00000000000000000310");
    (setup, request)
}

#[test]
fn a_permission_wait_belongs_to_the_newer_prompt_even_if_its_record_failed() {
    let (setup, request) = stale_prompt_record();
    permission_request(&setup);
    assert_no_resume(&setup, &request, "newer lead prompt in history");
}

#[test]
fn a_permission_wait_rechecks_a_late_prompt_in_history_under_the_locks() {
    let (setup, request) = stale_prompt_record();
    permission_request(&setup);
    let history = setup.binding_dir("claude", SESSION).join("lifecycle.json");
    let expected = records(&setup);
    let later = fs::read(&history).unwrap();
    let mut earlier: Value = read_json_file(&history);
    let pool = earlier["pools"]["general"]["observations"]
        .as_array_mut()
        .unwrap();
    assert_eq!(
        pool.pop().unwrap()["observed_mono_ns"],
        "00000000000000000310"
    );
    fs::write(&history, serde_json::to_vec(&earlier).unwrap()).unwrap();
    follow_script_then(&setup, &request, &permission_to_busy(), move || {
        fs::write(&history, &later).unwrap();
        None
    });
    assert!(records(&setup) == expected);
}

#[test]
fn a_permission_wait_requires_prompt_evidence_after_history_is_lost() {
    let (setup, request) = stale_prompt_record();
    let dir = setup.binding_dir("claude", SESSION);
    fs::remove_file(dir.join("lifecycle.json")).unwrap();
    permission_request(&setup);
    assert!(observations_of_kind(&dir, "prompt_submitted").is_empty());
    assert_no_resume(&setup, &request, "missing lead history");
}

#[test]
fn a_permission_wait_cannot_cross_a_gap_that_may_hide_a_newer_prompt() {
    let (setup, request) = stale_prompt_record();
    let count = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .lifecycle_pool_max_count;
    for i in 0..count {
        hook(
            &setup,
            "PreToolUse",
            json!({"tool_name":"Bash","tool_use_id":format!("call-{i}")}),
            &format!("{:020}", 320 + i),
        );
    }
    let dir = setup.binding_dir("claude", SESSION);
    let snapshot: Value = read_json_file(dir.join("lifecycle.json"));
    assert_eq!(
        snapshot["pools"]["general"]["retention_floor_mono_ns"],
        "00000000000000000310"
    );
    assert!(observations_of_kind(&dir, "prompt_submitted").is_empty());
    permission_request(&setup);
    assert_no_resume(&setup, &request, "evicted lead prompt");
}

// Keep the second request and the lead prompt, evicting just the first
// request. The status file cannot identify which request the user saw.
fn evict_first_request(between: Option<(&str, Value)>) -> (Setup, FollowRequest) {
    let (setup, _) = prompted();
    permission_request(&setup);
    if let Some((name, payload)) = between {
        hook(&setup, name, payload, "00000000000000000450");
    }
    let request = request_for_latest(&setup);
    hook(
        &setup,
        "PermissionRequest",
        json!({"tool_name":"Read"}),
        "00000000000000000500",
    );
    let dir = setup.binding_dir("claude", SESSION);
    let activity = dir.join("activity.json");
    let second: Value = read_json_file(&activity);
    assert_eq!(second["observed_mono_ns"], "00000000000000000500");
    let history = dir.join("lifecycle.json");
    let before: Value = read_json_file(&history);
    let items = before["pools"]["requests"]["observations"]
        .as_array()
        .unwrap();
    assert_eq!(items[0]["kind"], "approval_requested");
    assert_eq!(items[0]["observed_mono_ns"], "00000000000000000400");
    let last = items.last().unwrap();
    assert_eq!(last["kind"], "approval_requested");
    assert_eq!(last["observed_mono_ns"], second["observed_mono_ns"]);
    let count = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .lifecycle_pool_max_count;
    for i in 0..count + 1 - items.len() {
        hook(
            &setup,
            "Notification",
            json!({"notification_type":"permission_prompt","message":format!("pending {i}")}),
            &format!("{:020}", 600 + i),
        );
    }
    let after: Value = read_json_file(&history);
    let requests = &after["pools"]["requests"];
    assert_eq!(requests["retention_floor_mono_ns"], "00000000000000000400");
    let kept = requests["observations"].as_array().unwrap();
    assert_eq!(kept.len(), count);
    assert_eq!(&kept[..items.len() - 1], &items[1..]);
    let prompts = observations_of_kind(&dir, "prompt_submitted");
    assert_eq!(
        prompts.last().unwrap()["observation_id"],
        latest_prompt(&setup)["observation_id"]
    );
    assert_eq!(read_json_file::<Value>(activity), second);
    assert_eq!(shown_activity(&setup).as_deref(), Some("notify"));
    (setup, request)
}

#[test]
fn a_permission_wait_cannot_cross_a_gap_that_may_hide_another_request() {
    let (setup, request) = evict_first_request(None);
    assert_no_resume(&setup, &request, "evicted overlapping request");
}

#[test]
fn a_permission_wait_after_a_new_tool_or_prompt_can_outlive_older_requests() {
    for between in [
        (
            "PreToolUse",
            json!({"tool_name":"Read","tool_use_id":"next"}),
        ),
        (
            "PreToolUse",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"next"}),
        ),
        (
            "UserPromptSubmit",
            json!({"prompt":"again","prompt_id":"next"}),
        ),
    ] {
        let (setup, request) = evict_first_request(Some(between));
        follow_script(&setup, &request, &permission_to_busy());
        assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
    }
}

#[test]
fn a_permission_wait_needs_the_leads_current_uncleared_request() {
    for (name, payload) in [
        ("PreToolUse", json!({"tool_name":"Bash"})),
        ("StopFailure", json!({"error":"server_error"})),
        (
            "Notification",
            json!({"notification_type":"permission_prompt"}),
        ),
        ("Notification", json!({"notification_type":"auth_success"})),
        (
            "Notification",
            json!({"notification_type":"elicitation_dialog"}),
        ),
        (
            "PermissionRequest",
            json!({"agent_id":"child","agent_type":"Explore"}),
        ),
    ] {
        let (setup, request) = prompted();
        hook(&setup, name, payload, "00000000000000000400");
        assert_no_resume(&setup, &request, name);
    }

    let (setup, request) = prompted();
    permission_request(&setup);
    let clear = prompt_return(&setup.env, "00000000000000000500").unwrap();
    assert_eq!(clear.disposition, "applied");
    assert_no_resume(&setup, &request, "cleared");

    let (setup, request) = prompted();
    permission_request(&setup);
    let start = event(
        "claude",
        "SessionStart",
        SESSION,
        json!({"source":"resume"}),
    );
    let resumed = apply_named(&setup, &start, "00000000000000000500");
    assert_eq!(resumed.disposition, "confirmed");
    assert_no_resume(&setup, &request, "session resumed");

    let (setup, request) = prompted();
    permission_request(&setup);
    fs::write(setup.binding_dir("claude", SESSION).join("end.json"), b"{").unwrap();
    assert_no_resume(&setup, &request, "unreadable binding end");
}

#[test]
fn a_permission_wait_survives_focus_and_can_still_be_interrupted_after_resuming() {
    let (setup, request) = prompted();
    permission_request(&setup);
    let activity = setup.binding_dir("claude", SESSION).join("activity.json");
    let notify = read_json(activity.clone()).unwrap();
    let ack = wezterm_attention::lifecycle::acknowledge_activity(
        &setup.state_root(),
        &request.address,
        &request.launch_id,
        notify["event_id"].as_str().unwrap(),
        FOLLOW_CLOCK.unix,
    )
    .unwrap();
    assert_eq!(ack.disposition.as_str(), "applied");
    let seen = records(&setup);
    follow_script(&setup, &request, &[waiting("permission prompt", 200)]);
    assert!(records(&setup) == seen);
    let script = [
        waiting("permission prompt", 200),
        status("busy", 300),
        status("busy", 300), // the host check under the writer locks
        status("idle", 400),
    ];
    assert_eq!(
        recorded(&follow_script(&setup, &request, &script)),
        "applied"
    );
    assert_eq!(read_json(activity).unwrap()["type"], "thinking");
    assert_eq!(shown_activity(&setup), None);
    assert_eq!(interrupts(&setup).len(), 1);
}

#[test]
fn a_permission_wait_cannot_move_to_a_new_activity_on_the_next_poll() {
    let (setup, request) = prompted();
    let activity = setup.binding_dir("claude", SESSION).join("activity.json");
    let original = fs::read(&activity).unwrap();
    permission_request(&setup);
    let before = records(&setup);
    let notify = fs::read(&activity).unwrap();
    fs::write(&activity, original).unwrap();
    let path = status_path(&setup);
    let polls = AtomicUsize::new(0);
    *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |_| {
        match polls.fetch_add(1, Ordering::SeqCst) {
            0 => set_status(&path, &waiting("permission prompt", 200)),
            // The same status is still on disk when the hook publishes notify.
            1 => fs::write(&activity, &notify).unwrap(),
            2 => set_status(&path, &status("busy", 300)),
            3 => (),
            _ => return Some(ProcessRead::Gone),
        }
        None
    }));
    assert!(matches!(
        follow_every(&setup, &request, POLL),
        Followed::HostGone
    ));
    assert!(records(&setup) == before);
}

#[test]
fn a_permission_wait_checks_the_busy_sample_again_under_the_locks() {
    let (setup, request) = prompted();
    permission_request(&setup);
    let before = records(&setup);
    let path = status_path(&setup);
    let root = setup.state_root();
    let locks = [
        wezterm_attention::records::launch_lock(&root, &request.address, &request.launch_id),
        wezterm_attention::records::claim_lock(&root, &request.address),
    ];
    follow_script_then(&setup, &request, &permission_to_busy(), move || {
        for lock in &locks {
            assert!(matches!(
                fs::File::open(lock).unwrap().try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }
        set_status(&path, &waiting("permission prompt", 400));
        None
    });
    assert!(records(&setup) == before);
}

#[test]
fn a_permission_wait_checks_the_pinned_activity_before_opening_history() {
    let opened = [false, true].map(|replace| {
        let (setup, request) = prompted();
        permission_request(&setup);
        let dir = setup.binding_dir("claude", SESSION);
        let history = dir.join("lifecycle.json");
        let (send, receive) = std::sync::mpsc::channel();
        let follower = thread::spawn(move || {
            let result = follow_script_then(&setup, &request, &permission_to_busy(), move || {
                if replace {
                    let activity = dir.join("activity.json");
                    let mut next: Value = read_json_file(&activity);
                    next["event_id"] = json!(Uuid::new_v4().to_string());
                    fs::write(activity, next.to_string()).unwrap();
                }
                // Only delay the read under the locks, after the wait was pinned.
                send.send(delay_history(&dir.join("lifecycle.json")))
                    .unwrap();
                None
            });
            (setup, result)
        });
        let saved = receive.recv_timeout(Duration::from_secs(30)).unwrap();
        let opened = history_opened(&history, &saved, &follower);
        let (setup, result) = follower.join().unwrap();
        assert!(matches!(result, Followed::HostGone));
        let expected = if replace { "notify" } else { "thinking" };
        assert_eq!(shown_activity(&setup).as_deref(), Some(expected));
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
        let (setup, request) = prompted();
        permission_request(&setup);
        let mut expected = records(&setup);
        let path = setup.binding_dir("claude", SESSION).join(name);
        let mut record = read_json(path.clone()).unwrap_or_default();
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
        follow_script_then(&setup, &request, &permission_to_busy(), move || {
            if name == "host" {
                return Some(ProcessRead::Gone);
            }
            fs::write(&path, &bytes).unwrap();
            None
        });
        assert!(records(&setup) == expected, "{name}");
    }
}

/// A follower that never reads an end newer than a working reading records
/// nothing, and keeps following until its agent exits: an end with no working
/// reading before it, an end no newer than it, a dialog, or a status it does
/// not know.
#[test]
fn no_end_newer_than_a_working_reading_records_nothing() {
    let cases = [
        (
            "idle from the start",
            [status("idle", 200), status("idle", 300)],
        ),
        (
            "idle no newer than the working reading",
            [status("busy", 200), status("idle", 200)],
        ),
        (
            "waiting at a dialog",
            [status("busy", 100), waiting("dialog open", 200)],
        ),
        (
            "an unknown state",
            [status("busy", 100), status("paused", 200)],
        ),
    ];
    for (name, script) in cases {
        let (setup, request) = prompted();
        let before = records(&setup);
        let followed = follow_script(&setup, &request, &script);
        assert!(
            matches!(followed, Followed::HostGone),
            "{name}: {followed:?}"
        );
        assert!(records(&setup) == before, "{name}");
        assert_eq!(
            shown_activity(&setup).as_deref(),
            Some("thinking"),
            "{name}"
        );
    }
}

/// A read that lands while Claude Code rewrites the file is skipped, not
/// taken as the end of the follow.
#[test]
fn a_reading_during_a_rewrite_is_skipped() {
    let (setup, request) = prompted();
    assert_eq!(
        recorded(&follow_script(
            &setup,
            &request,
            &[
                status("busy", 100),
                Status::Text(b"{\"pid\":4000,\"sessionId\":\"s\",\"sta"),
                status("idle", 200)
            ]
        )),
        "applied"
    );
    assert_eq!(interrupts(&setup).len(), 1);
}

#[test]
fn a_status_file_that_is_gone_or_another_s_ends_the_follow_with_no_write() {
    let mut other = status_fields("idle", 200);
    other["sessionId"] = json!("other");
    for (name, last_reading, expected) in [
        (
            "another session's file",
            Status::File(other),
            Followed::StatusForeign(Foreign::OtherSession),
        ),
        ("the file is gone", Status::Removed, Followed::StatusGone),
    ] {
        let (setup, request) = prompted();
        let before = records(&setup);
        let followed = follow_script(&setup, &request, &[status("busy", 100), last_reading]);
        assert_eq!(format!("{followed:?}"), format!("{expected:?}"), "{name}");
        assert!(records(&setup) == before, "{name}");
    }
}

/// A turn whose `Stop` or `StopFailure` was recorded first keeps that end.
#[test]
fn a_claude_turn_its_stop_ended_is_not_interrupted() {
    for (name, payload) in [
        ("Stop", json!({"stop_hook_active":false})),
        ("StopFailure", json!({"error":"server_error"})),
    ] {
        let (setup, request) = prompted();
        hook(&setup, name, payload, "00000000000000000500");
        let before = records(&setup);
        assert_eq!(
            recorded(&follow_to_idle(&setup, &request)),
            "skipped",
            "{name}"
        );
        assert!(records(&setup) == before, "{name}");
        assert!(interrupts(&setup).is_empty(), "{name}");
    }
}

/// A `Stop` hook that blocks lets Claude Code go on with the same turn, so an
/// Esc later in it ends the turn there.
#[test]
fn an_esc_after_a_blocked_stop_is_recorded() {
    let (setup, request) = prompted();
    hook(
        &setup,
        "Stop",
        json!({"stop_hook_active":false}),
        "00000000000000000500",
    );
    hook(
        &setup,
        "PreToolUse",
        json!({"tool_name":"Bash","tool_use_id":"call-1"}),
        "00000000000000000600",
    );
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
    assert_eq!(recorded(&follow_to_idle(&setup, &request)), "applied");
    let ends = interrupts(&setup);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0]["observed_mono_ns"], "00000000000000000601");
    assert_eq!(shown_activity(&setup), None);
}

/// The next prompt's hook took its stamp before the follower wrote, and
/// reaches the writer after it.
#[test]
fn next_prompt_after_esc_still_shows() {
    let (setup, request) = prompted();
    assert_eq!(recorded(&follow_to_idle(&setup, &request)), "applied");
    hook(
        &setup,
        "UserPromptSubmit",
        json!({"prompt":"again"}),
        "00000000000000000850",
    );
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
    let ends = interrupts(&setup);
    assert!(
        ends[0]["observed_mono_ns"].as_str().unwrap() < "00000000000000000850",
        "{ends:?}"
    );
}

#[test]
fn a_newer_prompt_ends_the_follow_with_no_write() {
    let (setup, request) = prompted();
    hook(
        &setup,
        "UserPromptSubmit",
        json!({"prompt":"again"}),
        "00000000000000000400",
    );
    let before = records(&setup);
    let followed = follow_to_idle(&setup, &request);
    assert!(matches!(followed, Followed::PromptReplaced), "{followed:?}");
    assert!(records(&setup) == before);
}

#[test]
fn two_followers_of_one_prompt_record_one_interrupt() {
    let (setup, request) = prompted();
    assert_eq!(recorded(&follow_to_idle(&setup, &request)), "applied");
    let before = records(&setup);
    assert_eq!(recorded(&follow_to_idle(&setup, &request)), "skipped");
    assert!(records(&setup) == before);
    assert_eq!(interrupts(&setup).len(), 1);
}

#[test]
fn the_follower_writes_nothing_once_its_host_or_binding_is_gone() {
    type Arrange = fn(&Setup);
    let cases: [(&str, Arrange); 3] = [
        ("another process holds the host's pid", reuse_host_pid),
        ("the binding ended", |setup| {
            end_binding(setup, "claude", SESSION)
        }),
        ("the pane was claimed for another launch", replace_launch),
    ];
    for (name, arrange) in cases {
        let (setup, request) = prompted();
        arrange(&setup);
        let before = records(&setup);
        let followed = follow_to_idle(&setup, &request);
        assert!(
            matches!(followed, Followed::HostGone | Followed::BindingChanged),
            "{name}: {followed:?}"
        );
        assert!(records(&setup) == before, "{name}");
    }
}

#[test]
fn follow_request_binding_id_derives_from_provider() {
    let (setup, request) = prompted();
    let launch = &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"];
    assert_eq!(request.binding_id(), binding_id("claude", SESSION, launch));
    assert_ne!(request.binding_id(), binding_id("codex", SESSION, launch));
}

#[test]
fn an_admitted_claude_prompt_asks_for_one_follower_of_it() {
    let (setup, expected) = prompted();
    assert_eq!(setup.followers.started.lock().unwrap().len(), 1);
    // The prompt as the writer stored it, not the hook's draft of it.
    let request = last_request(&setup);
    assert_eq!(request, expected);
    let FollowedTurn::Claude(turn) = &request.turn else {
        panic!("not a Claude turn: {request:?}");
    };
    assert_eq!(turn.prompt_observed_mono_ns, "00000000000000000300");
    assert_eq!(
        PathBuf::from(&turn.status_file),
        setup._scratch.0.join(".claude/sessions/4000.json")
    );
}

fn lead_prompt(env: &BTreeMap<String, String>) -> ProviderEvent {
    parse_provider_event(
        "claude",
        "UserPromptSubmit",
        &payload(
            "claude",
            "UserPromptSubmit",
            SESSION,
            json!({"prompt":"go"}),
        ),
        env,
    )
}

#[test]
fn a_claude_prompt_follows_the_status_file_in_its_configuration_directory() {
    let setup = Setup::new();
    start_session(&setup, "claude", SESSION);
    let config = setup._scratch.0.join("claude-config");
    let config_env =
        BTreeMap::from([("CLAUDE_CONFIG_DIR".to_owned(), config.display().to_string())]);
    let result = apply_named(&setup, &lead_prompt(&config_env), "00000000000000000300");
    assert_eq!(result.disposition, "applied", "{result:?}");
    let FollowedTurn::Claude(turn) = last_request(&setup).turn else {
        panic!("not a Claude turn");
    };
    assert_eq!(
        PathBuf::from(turn.status_file),
        config.join("sessions/4000.json")
    );
}

#[test]
fn a_claude_prompt_with_nothing_to_follow_asks_for_no_follower() {
    type Arrange = fn(&Setup) -> (BTreeMap<String, String>, ProviderEvent);
    let cases: [(&str, Arrange); 4] = [
        ("a hook that names no agent", |setup| {
            (setup.env.clone(), lead_prompt(&BTreeMap::new()))
        }),
        ("a sub-agent's prompt", |setup| {
            let prompt = event(
                "claude",
                "UserPromptSubmit",
                SESSION,
                json!({"prompt":"go","agent_id":"child-a","agent_type":"worker"}),
            );
            (setup.naming(AGENT_PID), prompt)
        }),
        ("a CLAUDE_CONFIG_DIR the hook could not keep", |setup| {
            let mut env = setup.naming(AGENT_PID);
            env.insert("CLAUDE_CONFIG_DIR".to_owned(), "relative/claude".to_owned());
            let prompt = lead_prompt(&env);
            (env, prompt)
        }),
        (
            "a hook with no home and no configuration directory",
            |setup| {
                let mut env = setup.naming(AGENT_PID);
                env.remove("HOME");
                (env, lead_prompt(&BTreeMap::new()))
            },
        ),
    ];
    for (name, arrange) in cases {
        let setup = Setup::new();
        start_session(&setup, "claude", SESSION);
        let (env, prompt) = arrange(&setup);
        let result = apply_as(&setup, &env, &prompt, "00000000000000000300");
        assert!(
            ["applied", "skipped"].contains(&result.disposition.as_str()),
            "{name}: {result:?}"
        );
        assert!(setup.followers.started.lock().unwrap().is_empty(), "{name}");
    }
}

#[test]
fn a_claude_follower_that_cannot_start_leaves_the_prompt_recorded() {
    let setup = Setup::new();
    start_session(&setup, "claude", SESSION);
    setup.followers.refuses.store(true, Ordering::SeqCst);
    let result = apply_named(
        &setup,
        &lead_prompt(&BTreeMap::new()),
        "00000000000000000300",
    );
    assert_eq!(result.disposition, "applied", "{result:?}");
    assert_eq!(
        result.diagnostic.as_ref().map(|found| found.code),
        Some(DiagnosticCode::ProbeUnavailable),
        "{result:?}"
    );
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
}

/// The write checks again under the launch and claim locks that the prompt
/// it follows is still the lead's latest, so a prompt recorded after the
/// follower's last reading leaves nothing written. The newer prompt is put in
/// place at the host read the write makes under its locks, before that check.
#[test]
fn the_write_checks_the_prompt_again_under_its_locks() {
    let (setup, request) = prompted();
    let prompts = setup.binding_dir("claude", SESSION).join("prompts.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&prompts).unwrap()).unwrap();
    record["latest"]["observation_id"] = json!(Uuid::new_v4().to_string());
    record["latest"]["observed_mono_ns"] = json!("00000000000000000400");
    let newer = serde_json::to_vec(&record).unwrap();
    let followed = follow_script_then(&setup, &request, &busy_to_idle(), move || {
        fs::write(&prompts, &newer).expect("a newer prompt");
        None
    });
    assert_eq!(recorded(&followed), "skipped");
    assert!(interrupts(&setup).is_empty());
    assert_eq!(shown_activity(&setup).as_deref(), Some("thinking"));
}

/// The write checks again under its locks that the follower's host still
/// runs, so a host that exited after the follower's last reading leaves
/// nothing written.
#[test]
fn the_write_checks_the_host_again_under_its_locks() {
    let (setup, request) = prompted();
    let before = records(&setup);
    let followed = follow_script_then(&setup, &request, &busy_to_idle(), || {
        Some(ProcessRead::Gone)
    });
    let Followed::Recorded(result) = &followed else {
        panic!("{followed:?}");
    };
    assert_eq!(result.disposition.as_str(), "ignored", "{result:?}");
    assert_eq!(
        result
            .diagnostic
            .as_ref()
            .map(|found| found.message.as_str()),
        Some("the turn's agent process is gone")
    );
    assert!(records(&setup) == before);
}

/// Tool traffic can evict the prompt's own observation from the pool while
/// its turn runs; the prompt record's stamp still says the turn is open.
#[test]
fn a_turn_whose_prompt_left_the_pool_is_still_interrupted() {
    let (setup, request) = prompted();
    for call in 0..65 {
        hook(
            &setup,
            "PreToolUse",
            json!({"tool_name":"Bash","tool_use_id":format!("call-{call}")}),
            &format!("{:020}", 400 + call),
        );
    }
    let snapshot: Value = serde_json::from_slice(
        &fs::read(setup.binding_dir("claude", SESSION).join("lifecycle.json")).unwrap(),
    )
    .unwrap();
    assert!(
        !snapshot["pools"]["general"]["observations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "prompt_submitted"),
        "the prompt is still in the pool"
    );
    assert_eq!(recorded(&follow_to_idle(&setup, &request)), "applied");
    // Just after the turn's newest record.
    assert_eq!(
        interrupts(&setup)[0]["observed_mono_ns"],
        "00000000000000000465"
    );
    assert_eq!(shown_activity(&setup), None);
}

/// A Claude end needs two readings, so a follower that another prompt's
/// follower keeps out of the lock reads once and writes nothing.
#[test]
fn a_claude_follower_kept_out_of_the_lock_writes_nothing() {
    let (setup, request) = prompted();
    let lock = follower_lock(&setup, "claude", SESSION);
    let _other = hold_follower_lock(&lock, "another-prompt");
    let before = records(&setup);
    let followed = follow_to_idle(&setup, &request);
    assert!(
        matches!(followed, Followed::AlreadyFollowed),
        "{followed:?}"
    );
    assert!(records(&setup) == before);
}

/// A real agent in a real pseudo-terminal runs Claude Code's session-start
/// and prompt hooks as Attention registers them, so the follower the prompt
/// hook leaves is a real process reading a real status file.
#[cfg(target_os = "macos")]
mod real_follower {
    use super::super::host_facet::real_processes::{Pane, followers, wait_for};
    use super::super::turn_follower::real::{binding_in, start_follower};
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_real_prompt_hook_leaves_a_follower_that_records_the_interrupt() {
        let mut pane = Pane::new();
        let directory = pane.dir().to_owned();
        for (name, event, patch) in [
            (
                "claude-start.json",
                "SessionStart",
                json!({"source":"startup"}),
            ),
            (
                "claude-prompt.json",
                "UserPromptSubmit",
                json!({"prompt":"go"}),
            ),
        ] {
            fs::write(
                directory.join(name),
                serde_json::to_vec(&payload("claude", event, "real", patch)).unwrap(),
            )
            .unwrap();
        }
        // As of Claude Code 2.1.300 the status file reads busy before a
        // prompt's hooks run.
        // The prompt hook's output goes through a pipe, so the agent goes on
        // only once every writer of that pipe has closed it.
        let agent = start_follower(
            &mut pane,
            "claude",
            "claude-start.json",
            "claude-prompt.json",
            concat!(
                "mkdir -p \"$HOME/.claude/sessions\"\n",
                "printf '{\"pid\":%s,\"sessionId\":\"real\",\"status\":\"busy\",",
                "\"statusUpdatedAt\":100,\"version\":\"2.1.300\"}' $$ ",
                "> \"$HOME/.claude/sessions/$$.json\"\n",
            ),
        );
        let binding = binding_in(&pane, "claude");
        // Esc: Claude Code rewrites the file to say no turn is working.
        let status = directory.join(format!(".claude/sessions/{agent}.json"));
        let next = status.with_extension("tmp");
        fs::write(
            &next,
            format!(
                "{{\"pid\":{agent},\"sessionId\":\"real\",\"status\":\"idle\",\
                 \"statusUpdatedAt\":200,\"version\":\"2.1.300\"}}"
            ),
        )
        .unwrap();
        let written = Instant::now();
        fs::rename(&next, &status).unwrap();
        let interrupts = || interrupts_in(&binding);
        wait_for("the follower to record the interrupt", || {
            !interrupts().is_empty()
        });
        // Within two of its one-second polls.
        assert!(
            written.elapsed() < Duration::from_secs(2),
            "{:?}",
            written.elapsed()
        );
        let end = &interrupts()[0];
        assert_eq!(end["source_event"], "session_status");
        assert_eq!(end["turn_end"]["status"], "recorded");
        let activity: Value =
            serde_json::from_slice(&fs::read(binding.join("activity.json")).unwrap()).unwrap();
        let clear: Value =
            serde_json::from_slice(&fs::read(binding.join("activity-clear.json")).unwrap())
                .unwrap();
        assert!(
            activity["observed_mono_ns"].as_str() <= clear["observed_mono_ns"].as_str(),
            "{activity} {clear}"
        );
        wait_for("the follower to leave", || followers(&directory).is_empty());
        pane.kill_shell();
    }
}
