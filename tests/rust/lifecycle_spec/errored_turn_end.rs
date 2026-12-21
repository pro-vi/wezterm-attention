//! As of Codex 0.162.0 a turn that ends on a model error runs no hook; its
//! end is only in the session rollout, as a `task_complete` that carries an
//! `error`. The turn follower a lead Codex hook starts reads the rollout from
//! that hook's turn through the lead turns after it, and records each end on a
//! model error.

use super::self_claim::{apply_as, records};
use super::turn_follower::{
    FOLLOW_CLOCK, POLL, apply_hook, apply_named, end_binding, expected_request, follow_every,
    follow_through, follower_lock, hold_follower_lock, last_request, observations_of_kind,
    recorded, replace_launch, reuse_host_pid, start_session,
};
use super::*;
use std::sync::atomic::Ordering;
use std::time::Instant;
use wezterm_attention::codex_rollout::Refusal::{
    NotOpened, NotRegularFile, OtherName, OtherSession, Replaced, Shrunk,
};
use wezterm_attention::codex_rollout::{Refusal, Rollout, TurnSignal};
use wezterm_attention::lifecycle::LifecycleResult;
use wezterm_attention::protocol::DiagnosticCode::ProbeUnavailable;
use wezterm_attention::turn_follower::Followed::{
    AlreadyFollowed, BindingChanged, HostGone, Recorded, RolloutRefused,
};
use wezterm_attention::turn_follower::{
    CodexTurn, FollowRequest, Followed, FollowedTurn, FollowerLock,
};
use wezterm_attention::wezterm::ProcessRead::{Gone, Unknown as ProcUnknown};

const SESSION: &str = "s";
const TURN: &str = "turn-1";
const NEXT_TURN: &str = "turn-2";
const OVERLOADED: &str = "server_overloaded";
const MESSAGE: &str = "Selected model is at capacity. Please try a different model.";

fn rollout_path(setup: &Setup) -> PathBuf {
    let name = format!("rollout-2026-10-12T00-00-00-{SESSION}.jsonl");
    setup._scratch.0.join(name)
}

fn line(kind: &str, payload: Value) -> String {
    let row = json!({
        "timestamp": "2026-10-12T00:00:00.000Z",
        "type": kind,
        "payload": payload,
    });
    format!("{row}\n")
}

fn ev(payload: Value) -> String {
    line("event_msg", payload)
}

fn header(session: &str) -> String {
    let meta = json!({
        "id": session,
        "cli_version": "0.162.0",
        "cwd": "/tmp/project",
    });
    line("session_meta", meta)
}

fn started(turn: &str) -> String {
    ev(json!({"type": "task_started", "turn_id": turn, "root_turn_id": turn}))
}

/// The start of `turn` with trigger, parent, and root as Codex 0.163.0 attributes it.
fn started_by(turn: &str, trigger: &str, parent: Option<&str>, root: &str) -> String {
    let attr = json!({
        "turn_id": turn,
        "turn_trigger": trigger,
        "parent_turn_id": parent,
        "initiating_agent_path": null,
        "root_turn_id": root,
    });
    ev(json!({
        "type": "task_started",
        "turn_id": turn,
        "root_turn_id": root,
        "turn_attribution": attr,
    }))
}

fn failed_in(turn: &str, root: &str, info: Value) -> String {
    let err = json!({"message": MESSAGE, "codex_error_info": info});
    let body = json!({
        "type": "task_complete",
        "turn_id": turn,
        "root_turn_id": root,
        "last_agent_message": null,
        "error": err,
    });
    ev(body)
}

fn failed(turn: &str, info: Value) -> String {
    failed_in(turn, turn, info)
}

fn overloaded(turn: &str) -> String {
    failed(turn, json!(OVERLOADED))
}

fn finished_in(turn: &str, root: &str) -> String {
    let body = json!({
        "type": "task_complete",
        "turn_id": turn,
        "root_turn_id": root,
        "last_agent_message": "done",
    });
    ev(body)
}

fn finished(turn: &str) -> String {
    finished_in(turn, turn)
}

fn filler() -> String {
    ev(json!({"type":"thread_goal_updated"}))
}

fn append(path: &Path, lines: &[String]) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("rollout");
    for text in lines {
        file.write_all(text.as_bytes()).expect("append to rollout");
    }
}

fn prompt_fields(setup: &Setup, turn: &str, text: &str) -> Value {
    json!({"prompt":text,"turn_id":turn,"transcript_path":rollout_path(setup)})
}

fn prompt(setup: &Setup, turn: &str, at: u128) -> LifecycleResult {
    let rollout = rollout_path(setup);
    if !rollout.exists() {
        append(&rollout, &[header(SESSION)]);
    }
    append(&rollout, &[started(turn)]);
    let fields = prompt_fields(setup, turn, "go");
    apply_hook(
        setup,
        "codex",
        SESSION,
        "UserPromptSubmit",
        fields,
        &mono_ns(at),
    )
}

fn codex_turn(request: &mut FollowRequest) -> &mut CodexTurn {
    match &mut request.turn {
        FollowedTurn::Codex(turn) => turn,
        other @ (FollowedTurn::Claude(_) | FollowedTurn::Agy(_)) => {
            panic!("not a Codex turn: {other:?}")
        }
    }
}

fn attempt_outcomes_in(binding: &Path) -> Vec<Value> {
    observations_of_kind(binding, "attempt_outcome")
}

fn activity_in(binding: &Path) -> Value {
    read_json_file(binding.join("activity.json"))
}

struct ErroredTurnHarness {
    setup: Setup,
    request: FollowRequest,
    rollout: PathBuf,
}

impl ErroredTurnHarness {
    /// Claimed pane with Codex session "s" started, `TURN` prompted at 300, clock at FOLLOW_CLOCK.
    fn prompted() -> Self {
        let mut setup = Setup::new();
        let started = start_session(&setup, "codex", SESSION);
        assert_eq!(started.disposition, "applied");
        prompt(&setup, TURN, 300);
        setup.clock = FOLLOW_CLOCK;
        let (request, rollout) = (last_request(&setup), rollout_path(&setup));
        Self {
            setup,
            request,
            rollout,
        }
    }

    fn append(&self, lines: &[String]) {
        append(&self.rollout, lines);
    }

    fn fail(&self, turn: &str) {
        self.append(&[overloaded(turn)]);
    }

    fn hook(&self, name: &str, payload: Value, at: u128) -> LifecycleResult {
        apply_hook(&self.setup, "codex", SESSION, name, payload, &mono_ns(at))
    }

    fn prompt(&self, turn: &str, at: u128) -> LifecycleResult {
        prompt(&self.setup, turn, at)
    }

    fn submit(&self, turn: &str, text: &str, at: u128) {
        let fields = prompt_fields(&self.setup, turn, text);
        self.hook("UserPromptSubmit", fields, at);
    }

    fn child_permission(&self, at: u128) {
        let fields = json!({"tool_name": "shell", "agent_id": "child-a", "agent_type": "worker"});
        self.hook("PermissionRequest", fields, at);
    }

    fn stop(&self, at: u128) {
        self.hook(
            "Stop",
            json!({"stop_hook_active": false, "turn_id": TURN}),
            at,
        );
    }

    fn follow(&self) -> Followed {
        follow_every(&self.setup, &self.request, POLL)
    }

    fn follow_req(&self, req: &FollowRequest) -> String {
        recorded(&follow_every(&self.setup, req, POLL)).to_owned()
    }

    fn started_followers(&self) -> usize {
        self.setup.followers.started.lock().unwrap().len()
    }

    fn outcomes(&self) -> Vec<Value> {
        attempt_outcomes_in(&self.setup.binding_dir("codex", SESSION))
    }

    #[track_caller]
    fn only_outcome(&self) -> Value {
        let outcomes = self.outcomes();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        outcomes.into_iter().next().expect("one attempt outcome")
    }

    #[track_caller]
    fn outcome_for(&self, turn: &str) -> Value {
        self.outcomes()
            .into_iter()
            .find(|end| end["correlation"]["turn_id"] == turn)
            .unwrap_or_else(|| panic!("missing outcome for {turn}"))
    }

    fn activity(&self) -> Value {
        activity_in(&self.setup.binding_dir("codex", SESSION))
    }

    fn lock_owner(&self) -> String {
        fs::read_to_string(follower_lock(&self.setup, "codex", SESSION)).unwrap()
    }

    #[track_caller]
    fn hold_lock(&self, turn: &str) -> FollowerLock {
        hold_follower_lock(&follower_lock(&self.setup, "codex", SESSION), turn)
    }

    #[track_caller]
    fn next_request(&self, expected_turn: &str) -> FollowRequest {
        let mut req = last_request(&self.setup);
        assert_eq!(codex_turn(&mut req).turn_id, expected_turn);
        req
    }

    #[track_caller]
    fn expect_applied(&self, turn: &str, end_at: Option<u128>, label: Option<&str>) -> Value {
        assert_eq!(recorded(&self.follow()), "applied");
        let end = self.only_outcome();
        assert_eq!(end["correlation"]["turn_id"], turn);
        assert_eq!(end["turn_end"]["status"], "recorded");
        if let Some(t) = end_at {
            assert_eq!(end["observed_mono_ns"], mono_ns(t));
        }
        let act = self.activity();
        assert_eq!(act["type"], "notify");
        if let Some(l) = label {
            assert_eq!(act["label"], l);
        }
        end
    }

    #[track_caller]
    fn expect_superseded(&self, turn: &str, at: Option<u128>) {
        assert_eq!(recorded(&self.follow()), "ignored");
        let end = self.only_outcome();
        assert_eq!(end["correlation"]["turn_id"], turn);
        assert_eq!(end["turn_end"]["status"], "superseded");
        if let Some(t) = at {
            assert_eq!(end["observed_mono_ns"], mono_ns(t));
        }
    }

    #[track_caller]
    fn expect_skipped_unchanged(&self) {
        let before = records(&self.setup);
        assert_eq!(recorded(&self.follow()), "skipped");
        assert!(records(&self.setup) == before);
    }
}

#[test]
fn errored_task_complete_records_codex_attempt_outcome_turn_end() {
    let h = ErroredTurnHarness::prompted();
    h.append(&[filler(), overloaded(TURN), filler()]);
    // Ordered just after the turn's prompt (300), not at the follower's later clock reading.
    let end = h.expect_applied(TURN, Some(301), Some(OVERLOADED));
    assert_eq!(end["source_event"], "task_complete");
    assert!(end.get("source_version").is_none(), "{end}");
    assert_eq!(end["outcome"], "failed");
    assert_eq!(end["error_code"], OVERLOADED);
    assert!(end.get("error_category").is_none(), "{end}");
    assert_eq!(end["actor"]["kind"], "lead");
    assert_eq!(end["turn_end"]["held"], false);
    let act = h.activity();
    assert_eq!(act["source"], "codex");
    assert_eq!(act["observed_mono_ns"], mono_ns(301));
}

#[test]
fn the_end_keeps_its_turn_s_order_when_a_later_record_holds_the_slot() {
    let h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    h.child_permission(860);
    // Turn end keeps turn order (301) while notify advances past the child permission (860).
    h.expect_applied(TURN, Some(301), Some(OVERLOADED));
    assert_eq!(h.activity()["observed_mono_ns"], mono_ns(861));
}

#[test]
fn the_end_follows_a_prompt_typed_while_the_turn_ran() {
    let h = ErroredTurnHarness::prompted();
    // As of Codex 0.162.0 a mid-turn prompt shares the turn id and updates only prompts.json.
    h.submit(TURN, "also", 600);
    h.fail(TURN);
    h.expect_applied(TURN, Some(601), None);
    assert_eq!(h.activity()["observed_mono_ns"], mono_ns(601));
}

#[test]
fn the_notify_takes_the_slot_after_a_later_clear() {
    let h = ErroredTurnHarness::prompted();
    apply_mark_clear(&h.setup.env, "codex", &mono_ns(700)).expect("clear");
    h.fail(TURN);
    h.expect_applied(TURN, None, None);
    assert_eq!(h.activity()["observed_mono_ns"], mono_ns(701));
}

#[test]
fn error_message_text_never_persisted() {
    let h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    assert_eq!(recorded(&h.follow()), "applied");
    for (path, text) in records(&h.setup) {
        assert!(
            !text.contains("at capacity"),
            "{} holds error text",
            path.display()
        );
    }
}

// Codex 0.162.0 names errors as a string or single-key object; unsafe or
// multi-key codes are dropped while keeping the turn end.
#[test]
fn the_error_code_is_codex_s_name_when_it_is_a_safe_label() {
    let cases = [
        (
            json!({"usage_limit_exceeded": {"resets_at": 1}}),
            Some("usage_limit_exceeded"),
        ),
        (json!("bad\u{7}code"), None),
        (json!({"a":1,"b":2}), None),
        (json!(7), None),
    ];
    for (info, code) in cases {
        let h = ErroredTurnHarness::prompted();
        h.append(&[failed(TURN, info.clone())]);
        let end = h.expect_applied(TURN, None, None);
        assert_eq!(end["error_code"].as_str(), code, "{info}: {end}");
        assert_eq!(h.activity()["label"].as_str(), code, "{info}");
    }
}

#[test]
fn an_end_without_an_error_records_nothing_and_the_follower_goes_on() {
    // As of Codex 0.163.0 a goal continuation runs no prompt hook and may fail
    // before any tool hook, so the follower carries forward into it at 301.
    let goal = || started_by(NEXT_TURN, "goal", Some(TURN), TURN);
    let check = |name: &str, mut lines: Vec<String>| {
        let h = ErroredTurnHarness::prompted();
        lines.push(overloaded(NEXT_TURN));
        h.append(&lines);
        h.expect_applied(NEXT_TURN, Some(301), Some(OVERLOADED));
        assert_eq!(h.lock_owner(), NEXT_TURN, "{name}");
    };
    let aborted = ev(json!({"type":"turn_aborted","turn_id":TURN,"reason":"interrupted"}));
    check("successful task_complete", vec![finished(TURN), goal()]);
    check("turn_aborted", vec![aborted, goal()]);
    check("another turn started", vec![started(NEXT_TURN)]);
    // As of Codex 0.163.0 `/review` writes its child session's turn start into
    // the lead rollout while the lead runs; a goal turn follows only after its parent ends.
    check(
        "child error then lead end",
        vec![
            started_by("child-turn", "user", Some(TURN), TURN),
            failed_in("child-turn", TURN, json!("other")),
            finished(TURN),
            goal(),
        ],
    );
}

#[test]
fn a_carried_turn_s_failure_after_a_later_turn_s_prompt_is_superseded() {
    let h = ErroredTurnHarness::prompted();
    h.append(&[finished(TURN), started(NEXT_TURN), overloaded(NEXT_TURN)]);
    h.prompt("turn-3", 400);
    h.expect_superseded(NEXT_TURN, None);
    assert_eq!(h.activity()["type"], "thinking");
}

#[test]
fn a_goal_turn_after_a_stop_and_a_turn_without_hooks_is_recorded() {
    let h = ErroredTurnHarness::prompted();
    h.stop(500);
    // Two hookless goal turns follow Stop (500); the second fails and orders at 501.
    h.append(&[
        finished(TURN),
        started(NEXT_TURN),
        finished(NEXT_TURN),
        started("turn-3"),
        overloaded("turn-3"),
    ]);
    h.expect_applied("turn-3", Some(501), None);
}

// As of Codex 0.163.0 `create_goal` chains each goal turn after the previous
// one ended, naming it as parent and the creating turn as root.
#[test]
fn the_turns_of_a_goal_the_model_created_are_followed() {
    let h = ErroredTurnHarness::prompted();
    h.append(&[
        finished(TURN),
        started_by(NEXT_TURN, "goal", Some(TURN), TURN),
        finished_in(NEXT_TURN, TURN),
        started_by("turn-3", "goal", Some(NEXT_TURN), TURN),
        failed_in("turn-3", TURN, json!(OVERLOADED)),
    ]);
    h.expect_applied("turn-3", None, None);
}

// As of Codex 0.163.0 `/review` writes its child session's turn start into the
// lead rollout with the lead turn as parent while the lead still runs.
#[test]
fn a_turn_started_inside_the_followed_one_leaves_it_followed() {
    let h = ErroredTurnHarness::prompted();
    h.append(&[
        started_by("child-turn", "user", Some(TURN), TURN),
        overloaded(TURN),
    ]);
    h.expect_applied(TURN, None, None);
    assert_eq!(h.lock_owner(), TURN);
}

// As of Codex 0.163.0 a non-usage-limit error blocks a goal and `/goal resume`
// runs no hook, so the resumed turn can fail before any tool hook (ordered at 302).
#[test]
fn a_follower_goes_on_after_it_records_a_failure() {
    let h = ErroredTurnHarness::prompted();
    let lines = [
        overloaded(TURN),
        started_by(NEXT_TURN, "goal", None, NEXT_TURN),
        failed(NEXT_TURN, json!("other")),
    ];
    h.append(&lines);
    let got = follow_through(&h.setup, &h.request, POLL, 2);
    assert_eq!(recorded(&got), "applied");
    assert_eq!(h.outcomes().len(), 2);
    let end = h.outcome_for(NEXT_TURN);
    assert_eq!(end["turn_end"]["status"], "recorded");
    assert_eq!(end["observed_mono_ns"], mono_ns(302));
    let act = h.activity();
    assert_eq!(act["type"], "notify");
    assert_eq!(act["label"], "other");
    assert_eq!(h.lock_owner(), NEXT_TURN);
}

// A leaving follower holds the lock while Codex sends the next queued prompt;
// once it records the old end and exits, the new follower takes the lock.
#[test]
fn a_prompt_starts_a_follower_while_a_leaving_one_holds_the_lock() {
    let h = ErroredTurnHarness::prompted();
    let held = h.hold_lock(TURN);
    h.fail(TURN);
    h.prompt(NEXT_TURN, 400);
    let next = h.next_request(NEXT_TURN);
    drop(held);
    assert_eq!(recorded(&h.follow()), "ignored");
    h.fail(NEXT_TURN);
    assert_eq!(h.follow_req(&next), "applied");
    assert_eq!(h.activity()["type"], "notify");
}

// As of Codex 0.163.0 a goal continuation runs no prompt hook; its tool hook starts the follower.
#[test]
fn a_tool_hook_starts_the_follower_of_a_turn_that_ran_no_prompt_hook() {
    let setup = Setup::new();
    assert_eq!(
        start_session(&setup, "codex", SESSION).disposition,
        "applied"
    );
    let rollout = rollout_path(&setup);
    append(&rollout, &[header(SESSION), started(TURN)]);
    let tool = json!({
        "tool_name": "shell",
        "tool_use_id": "call-1",
        "turn_id": TURN,
        "transcript_path": rollout,
    });
    apply_hook(&setup, "codex", SESSION, "PreToolUse", tool, &mono_ns(300));
    let mut request = last_request(&setup);
    assert_eq!(codex_turn(&mut request).turn_id, TURN);
    let h = ErroredTurnHarness {
        setup,
        request,
        rollout,
    };
    assert_eq!(h.activity()["type"], "thinking");
    h.fail(TURN);
    let end = h.expect_applied(TURN, None, Some(OVERLOADED));
    assert_eq!(end["error_code"], OVERLOADED);
}

#[test]
fn a_hook_starts_no_follower_while_one_holds_the_lock_nor_for_a_child() {
    let h = ErroredTurnHarness::prompted();
    let tool = |call: &str, at| {
        let p = json!({
            "tool_name": "shell",
            "tool_use_id": call,
            "turn_id": TURN,
            "transcript_path": h.rollout,
        });
        h.hook("PreToolUse", p, at);
    };
    let held = h.hold_lock(TURN);
    tool("call-1", 400);
    assert_eq!(h.started_followers(), 1);
    drop(held);
    let child = json!({
        "tool_name": "shell",
        "tool_use_id": "call-2",
        "turn_id": "child-turn",
        "agent_id": "child-a",
        "agent_type": "worker",
        "transcript_path": h.rollout,
    });
    h.hook("PreToolUse", child, 500);
    assert_eq!(h.started_followers(), 1);
    tool("call-3", 600);
    assert_eq!(h.started_followers(), 2);
}

#[test]
fn stale_task_complete_never_overwrites_newer_turn() {
    let h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    h.prompt(NEXT_TURN, 400);
    h.expect_superseded(TURN, Some(301));
    let act = h.activity();
    assert_eq!(act["type"], "thinking");
    assert!(act.get("label").is_none(), "{act}");
}

#[test]
fn an_end_orders_before_a_prompt_that_began_after_it() {
    let h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    assert_eq!(recorded(&h.follow()), "applied");
    let before = h.started_followers();
    h.prompt(NEXT_TURN, 850);
    assert_eq!(h.activity()["type"], "thinking");
    assert_eq!(h.started_followers(), before + 1);
}

#[test]
fn a_prompt_whose_thinking_loses_the_slot_is_still_followed() {
    let h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    // Child permission at 860 pushes the first turn's notify to 861; the next
    // prompt stamped at 850 loses the activity slot yet still spawns a follower.
    h.child_permission(860);
    assert_eq!(recorded(&h.follow()), "applied");
    h.append(&[started(NEXT_TURN)]);
    let fields = prompt_fields(&h.setup, NEXT_TURN, "go");
    let ev = event("codex", "UserPromptSubmit", SESSION, fields);
    assert_eq!(
        apply_named(&h.setup, &ev, &mono_ns(850)).disposition,
        "ignored"
    );
    let next = h.next_request(NEXT_TURN);
    h.fail(NEXT_TURN);
    // Identical notify already stands, so activity publication is skipped.
    assert_eq!(h.follow_req(&next), "skipped");
    assert_eq!(h.outcome_for(NEXT_TURN)["turn_end"]["status"], "recorded");
    assert_eq!(h.activity()["type"], "notify");
}

#[test]
fn a_turn_failing_after_a_superseded_failure_is_recorded() {
    let h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    h.prompt(NEXT_TURN, 400);
    assert_eq!(recorded(&h.follow()), "ignored");
    let next = h.next_request(NEXT_TURN);
    h.fail(NEXT_TURN);
    assert_eq!(h.follow_req(&next), "applied");
    assert_eq!(h.outcome_for(NEXT_TURN)["turn_end"]["status"], "recorded");
    let act = h.activity();
    assert_eq!(act["type"], "notify");
    assert_eq!(act["label"], OVERLOADED);
}

#[test]
fn replayed_task_complete_is_idempotent_by_turn_id() {
    let mut h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    assert_eq!(recorded(&h.follow()), "applied");
    h.setup.clock = FixedClock {
        monotonic: "00000000000000000950",
        unix: "00000000099999999950",
    };
    h.expect_skipped_unchanged();
}

#[test]
fn a_turn_its_own_hook_ended_is_not_recorded_again() {
    let h = ErroredTurnHarness::prompted();
    h.stop(500);
    h.fail(TURN);
    h.expect_skipped_unchanged();
    assert!(h.outcomes().is_empty());
}

// As of Codex 0.162.0 a blocking Stop continues the same turn, and a mid-turn
// prompt shares its turn id (kept only in prompts.json).
#[test]
fn a_prompt_typed_into_a_turn_after_its_stop_lets_its_failure_be_recorded() {
    let h = ErroredTurnHarness::prompted();
    h.stop(500);
    h.submit(TURN, "and this", 600);
    h.fail(TURN);
    h.expect_applied(TURN, Some(601), None);
}

// As of Codex 0.163.0 post-turn compaction hitting a usage limit writes an
// errored `task_complete` after an unblocked Stop; a newer turn's mid-turn prompt must not reopen TURN.
#[test]
fn a_later_turn_s_prompt_after_a_stop_does_not_reopen_the_turn() {
    let h = ErroredTurnHarness::prompted();
    h.stop(500);
    h.append(&[failed(TURN, json!("usage_limit_exceeded"))]);
    h.prompt(NEXT_TURN, 600);
    h.submit(NEXT_TURN, "and this", 700);
    h.expect_skipped_unchanged();
    assert!(h.outcomes().is_empty());
}

// As of Codex 0.162.0 a blocking Stop hook lets Codex continue the same turn.
#[test]
fn a_turn_that_went_on_after_its_stop_and_failed_is_recorded() {
    let h = ErroredTurnHarness::prompted();
    h.stop(500);
    let p = json!({"tool_name":"shell","tool_use_id":"call-1","turn_id":TURN});
    h.hook("PreToolUse", p, 600);
    h.fail(TURN);
    h.expect_applied(TURN, Some(601), None);
}

#[test]
fn the_follower_writes_nothing_once_its_host_or_binding_is_gone() {
    let check = |name: &str, host_gone: bool, arrange: fn(&Setup)| {
        let h = ErroredTurnHarness::prompted();
        arrange(&h.setup);
        let before = records(&h.setup);
        h.fail(TURN);
        let got = h.follow();
        let ok = if host_gone {
            matches!(got, HostGone)
        } else {
            matches!(got, BindingChanged)
        };
        assert!(ok && records(&h.setup) == before, "{name}: {got:?}");
    };
    check("host exited", true, |s| s.processes.set(AGENT_PID, Gone));
    check("host unreadable", true, |s| {
        s.processes.set(AGENT_PID, ProcUnknown)
    });
    check("pid reused", true, reuse_host_pid);
    check("binding ended", false, |s| end_binding(s, "codex", SESSION));
    check("session replaced", false, |s| {
        let r = event("codex", "SessionStart", "other", json!({"source":"resume"}));
        assert_eq!(apply_named(s, &r, &mono_ns(500)).disposition, "replaced");
    });
    check("launch replaced", false, replace_launch);
}

#[test]
fn one_follower_follows_a_turn_and_the_next_turn_waits_for_it() {
    let h = ErroredTurnHarness::prompted();
    let held = h.hold_lock(TURN);
    assert!(matches!(h.follow(), AlreadyFollowed));

    let mut next = h.request.clone();
    codex_turn(&mut next).turn_id = NEXT_TURN.to_owned();
    codex_turn(&mut next).offset = fs::metadata(&h.rollout).unwrap().len();
    h.append(&[started(NEXT_TURN), failed(NEXT_TURN, json!("other"))]);
    // Wait window (100 ms polls) outlasts the 300 ms lock hold before acquiring.
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    let got = follow_every(&h.setup, &next, Duration::from_millis(100));
    assert!(matches!(got, Recorded(_)));
    releaser.join().unwrap();
    assert_eq!(h.lock_owner(), NEXT_TURN);
}

#[test]
fn a_follower_kept_out_by_a_later_turn_s_still_records_its_end() {
    let h = ErroredTurnHarness::prompted();
    h.fail(TURN);
    h.prompt(NEXT_TURN, 400);
    let _later = h.hold_lock(NEXT_TURN);
    h.expect_superseded(TURN, None);
}

#[test]
fn a_rollout_that_is_not_the_session_s_is_refused() {
    let setup = Setup::new();
    let dir = &setup._scratch.0;
    let check = |p: &Path, r: Refusal| {
        assert_eq!(
            Rollout::open(p, SESSION, 0).err(),
            Some(r),
            "{}",
            p.display()
        );
    };
    let write = |name: &str, body: String| {
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        p
    };
    let check_file = |name, body, r| check(&write(name, body), r);
    check_file(
        "rollout-2026-10-12T00-00-00-other.jsonl",
        header(SESSION),
        OtherName,
    );
    check_file(
        "rollout-2026-10-12T00-00-00-other_01a27792-5a52-7191-af6c-af7e46085b80.jsonl",
        header(SESSION),
        OtherName,
    );
    check_file(
        "rollout-2026-10-12T00-00-00-other_s.jsonl",
        header(SESSION),
        OtherName,
    );
    check_file(
        "rollout-2026-10-12T00-00-00-s_.jsonl",
        header(SESSION),
        OtherName,
    );
    check_file(
        "rollout-2026-10-12T00-00-00-s_not-a-uuid.jsonl",
        header(SESSION),
        OtherName,
    );
    check_file(
        "rollout-2026-10-12T00-00-00-s_{01a27792-5a52-7191-af6c-af7e46085b80}.jsonl",
        header(SESSION),
        OtherName,
    );
    check_file(
        "rollout-2026-10-12T00-00-01-s.jsonl",
        header("other"),
        OtherSession,
    );
    check_file(
        "rollout-2026-10-12T00-00-02-s.jsonl",
        started(TURN),
        OtherSession,
    );
    let real = write("real-rollout-s.jsonl", header(SESSION));
    let link = dir.join("rollout-2026-10-12T00-00-03-s.jsonl");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    check(&link, NotOpened);
    let not_a_file = dir.join("rollout-2026-10-12T00-00-04-s.jsonl");
    fs::create_dir(&not_a_file).unwrap();
    check(&not_a_file, NotRegularFile);

    // A FIFO with no writer is refused at once, not held open until one comes.
    let fifo = dir.join("rollout-2026-10-12T00-00-05-s.jsonl");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is a live NUL-terminated path for the call to read.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (sent, received) = std::sync::mpsc::channel();
    let reader = fifo.clone();
    thread::spawn(move || sent.send(Rollout::open(&reader, SESSION, 0).err()));
    let refused = received.recv_timeout(Duration::from_secs(5));
    if refused.is_err() {
        // Unblock the reader thread before failing the assertion.
        let _ = fs::OpenOptions::new().write(true).open(&fifo);
    }
    assert_eq!(refused.ok().flatten(), Some(NotRegularFile));
}

#[test]
fn a_reverted_rollout_records_its_usage_limit_end() {
    let mut setup = Setup::new();
    let reverted = setup._scratch.0.join(format!(
        "rollout-2026-12-14T18-40-09-{SESSION}_01a27792-5a52-7191-af6c-af7e46085b80.jsonl"
    ));
    append(&reverted, &[header(SESSION), started(TURN)]);
    setup.claim();
    let start_ev = event(
        "codex",
        "SessionStart",
        SESSION,
        json!({"source":"resume","transcript_path":reverted}),
    );
    assert_eq!(
        apply_named(&setup, &start_ev, &mono_ns(200)).disposition,
        "applied"
    );
    let prompt_ev = json!({"prompt":"go","turn_id":TURN,"transcript_path":reverted});
    apply_hook(
        &setup,
        "codex",
        SESSION,
        "UserPromptSubmit",
        prompt_ev,
        &mono_ns(300),
    );
    setup.clock = FOLLOW_CLOCK;
    let request = last_request(&setup);
    append(&reverted, &[failed(TURN, json!("usage_limit_exceeded"))]);
    assert_eq!(recorded(&follow_every(&setup, &request, POLL)), "applied");

    let binding = setup.binding_dir("codex", SESSION);
    let outcomes = attempt_outcomes_in(&binding);
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0]["error_code"], "usage_limit_exceeded");
    let act = activity_in(&binding);
    assert_eq!(act["type"], "notify");
    assert_eq!(act["label"], "usage_limit_exceeded");
}

#[test]
fn a_mid_session_revert_switches_the_binding_and_releases_the_old_follower() {
    let mut setup = Setup::new();
    let original = rollout_path(&setup);
    let reverted = setup._scratch.0.join(format!(
        "rollout-2026-12-14T18-40-09-{SESSION}_01a27792-5a52-7191-af6c-af7e46085b80.jsonl"
    ));
    append(&original, &[header(SESSION), started(TURN)]);
    setup.claim();
    let initial_start = event(
        "codex",
        "SessionStart",
        SESSION,
        json!({"source":"startup","transcript_path":original}),
    );
    assert_eq!(
        apply_named(&setup, &initial_start, &mono_ns(200)).disposition,
        "applied"
    );
    let first_prompt = json!({"prompt":"go","turn_id":TURN,"transcript_path":original});
    apply_hook(
        &setup,
        "codex",
        SESSION,
        "UserPromptSubmit",
        first_prompt,
        &mono_ns(300),
    );
    setup.clock = FOLLOW_CLOCK;
    let first_request = last_request(&setup);
    let lock_path = follower_lock(&setup, "codex", SESSION);

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let ended = follow_every(&setup, &first_request, POLL);
            let _ = done_tx.send(ended);
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !wezterm_attention::turn_follower::is_followed(&lock_path) {
            assert!(Instant::now() < deadline, "first follower never took lock");
            thread::sleep(POLL);
        }

        // A compact confirmation naming the same rollout leaves the follower running.
        let compact = event(
            "codex",
            "SessionStart",
            SESSION,
            json!({"source":"compact","transcript_path":original}),
        );
        assert_eq!(
            apply_named(&setup, &compact, &mono_ns(350)).disposition,
            "confirmed"
        );
        assert!(
            done_rx.recv_timeout(POLL * 5).is_err(),
            "same rollout confirmation must not stop the follower"
        );

        // thread/revert reloads the session on a new rollout file; confirming the binding
        // updates transcript_path and releases the old rollout's follower.
        append(&reverted, &[header(SESSION), started(NEXT_TURN)]);
        let revert = event(
            "codex",
            "SessionStart",
            SESSION,
            json!({"source":"resume","transcript_path":reverted}),
        );
        assert_eq!(
            apply_named(&setup, &revert, &mono_ns(400)).disposition,
            "confirmed"
        );
        let binding_record: Value =
            read_json_file(setup.binding_dir("codex", SESSION).join("binding.json"));
        assert_eq!(
            binding_record["transcript_path"],
            reverted.display().to_string()
        );
        let ended = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("old follower should leave after rollout switch");
        assert!(matches!(ended, BindingChanged), "{ended:?}");
    });

    // The next prompt on the reverted rollout takes over and records its model error.
    let second_prompt = json!({"prompt":"again","turn_id":NEXT_TURN,"transcript_path":reverted});
    apply_hook(
        &setup,
        "codex",
        SESSION,
        "UserPromptSubmit",
        second_prompt,
        &mono_ns(500),
    );
    let second_request = last_request(&setup);
    append(
        &reverted,
        &[failed(NEXT_TURN, json!("usage_limit_exceeded"))],
    );
    assert_eq!(
        recorded(&follow_every(&setup, &second_request, POLL)),
        "applied"
    );
    let act = activity_in(&setup.binding_dir("codex", SESSION));
    assert_eq!(act["type"], "notify");
    assert_eq!(act["label"], "usage_limit_exceeded");
}

#[test]
fn a_follower_handed_another_session_s_rollout_writes_nothing() {
    let mut h = ErroredTurnHarness::prompted();
    let other = h
        .setup
        ._scratch
        .0
        .join("rollout-2026-10-12T00-00-09-s.jsonl");
    let body = format!("{}{}", header("other"), failed(TURN, json!("other")));
    fs::write(&other, body).unwrap();
    codex_turn(&mut h.request).rollout = other.display().to_string();
    codex_turn(&mut h.request).offset = 0;
    let before = records(&h.setup);
    assert!(matches!(h.follow(), RolloutRefused(OtherSession)));
    assert!(records(&h.setup) == before);
}

#[test]
fn a_rollout_that_shrinks_or_is_replaced_is_left() {
    let setup = Setup::new();
    let path = rollout_path(&setup);
    append(&path, &[header(SESSION), started(TURN), filler()]);
    let length = fs::metadata(&path).unwrap().len();
    let mut rollout = Rollout::open(&path, SESSION, length).expect("open");
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(length - 4).unwrap();
    assert_eq!(rollout.next_signal(TURN), Err(Shrunk));

    let mut rollout = Rollout::open(&path, SESSION, 0).expect("open");
    let replacement = setup._scratch.0.join("replacement.jsonl");
    fs::write(&replacement, header(SESSION)).unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(rollout.next_signal(TURN), Err(Replaced));
}

#[test]
fn a_line_is_read_only_once_complete_and_an_overlong_one_is_skipped() {
    let setup = Setup::new();
    let path = rollout_path(&setup);
    append(&path, &[header(SESSION)]);
    let mut rollout = Rollout::open(&path, SESSION, 0).expect("open");
    assert_eq!(rollout.next_signal(TURN), Ok(None));

    let mut overlong = failed(TURN, json!("other"));
    overlong.pop();
    overlong.push_str(&" ".repeat(4 << 20));
    overlong.push('\n');
    append(&path, &[overlong]);
    assert_eq!(
        rollout.next_signal(TURN),
        Ok(None),
        "overlong line is skipped"
    );

    let mut partial = overloaded(TURN);
    partial.pop();
    append(&path, &[partial]);
    assert_eq!(rollout.next_signal(TURN), Ok(None), "no newline yet");
    append(&path, &["\n".to_owned()]);
    let expected = TurnSignal::Failed {
        error_code: Some(OVERLOADED.to_owned()),
    };
    assert_eq!(rollout.next_signal(TURN), Ok(Some(expected)));
}

// `task_complete` is undeclared in `native_hooks`, so only the turn follower can record it.
#[test]
fn hook_channel_refuses_task_complete_source_event() {
    let patch = json!({"turn_id":TURN,"error":{"codex_error_info":"other"}});
    let parsed = event("codex", "task_complete", SESSION, patch);
    assert_eq!(parsed.action, ProviderAction::Ignored, "{parsed:?}");
    assert!(parsed.observation.is_none());
}

#[test]
fn an_admitted_codex_prompt_asks_for_one_follower_of_its_turn() {
    let h = ErroredTurnHarness::prompted();
    assert_eq!(h.started_followers(), 1);
    let turn = CodexTurn {
        turn_id: TURN.to_owned(),
        rollout: h.rollout.display().to_string(),
        offset: fs::metadata(&h.rollout).unwrap().len(),
    };
    let expected = expected_request(&h.setup, SESSION, FollowedTurn::Codex(turn));
    assert_eq!(h.request, expected);
}

#[test]
fn a_prompt_with_nothing_to_follow_asks_for_no_follower() {
    fn mk(path: Value) -> ProviderEvent {
        let fields = json!({"prompt":"go","turn_id":TURN,"transcript_path":path});
        event("codex", "UserPromptSubmit", SESSION, fields)
    }
    let check = |name: &str, arrange: fn(&Setup) -> (BTreeMap<String, String>, ProviderEvent)| {
        let setup = Setup::new();
        start_session(&setup, "codex", SESSION);
        append(&rollout_path(&setup), &[header(SESSION)]);
        let (env, ev) = arrange(&setup);
        let disp = apply_as(&setup, &env, &ev, &mono_ns(300)).disposition;
        assert_eq!(disp, "applied", "{name}");
        assert!(setup.followers.started.lock().unwrap().is_empty(), "{name}");
    };
    check("no host", |s| (s.env.clone(), mk(json!(rollout_path(s)))));
    check("no turn id", |s| {
        let mut p = mk(json!(rollout_path(s)));
        if let Some(d) = p.observation.as_mut() {
            d.correlation = None;
        }
        (s.naming(AGENT_PID), p)
    });
    check("no transcript", |s| (s.naming(AGENT_PID), mk(Value::Null)));
    check("missing transcript", |s| {
        (
            s.naming(AGENT_PID),
            mk(json!("/nonexistent/rollout-s.jsonl")),
        )
    });
}

#[test]
fn a_follower_that_cannot_start_leaves_the_prompt_recorded() {
    let setup = Setup::new();
    start_session(&setup, "codex", SESSION);
    setup.followers.refuses.store(true, Ordering::SeqCst);
    let result = prompt(&setup, TURN, 300);
    assert_eq!(result.disposition, "applied", "{result:?}");
    let code = result.diagnostic.as_ref().map(|d| d.code);
    assert_eq!(code, Some(ProbeUnavailable), "{result:?}");
    let act = activity_in(&setup.binding_dir("codex", SESSION));
    assert_eq!(act["type"], "thinking");
}

/// Runs Codex 0.162.0 session-start and prompt hooks in a real PTY so a real
/// follower watches the kernel process table.
#[cfg(target_os = "macos")]
mod real_follower {
    use super::super::host_facet::real_processes::{Pane, followers, wait_for};
    use super::super::turn_follower::real::{binding_in, start_follower};
    use super::*;

    #[test]
    fn a_real_prompt_hook_leaves_a_follower_that_records_the_errored_end_and_stays() {
        let mut pane = Pane::new();
        let dir = pane.dir().to_owned();
        let rollout = dir.join("rollout-2026-10-12T00-00-00-real.jsonl");
        fs::write(&rollout, format!("{}{}", header("real"), started(TURN))).unwrap();
        let patch = json!({"prompt":"go","turn_id":TURN,"transcript_path":rollout});
        let body = payload("codex", "UserPromptSubmit", "real", patch);
        fs::write(dir.join("prompt.json"), serde_json::to_vec(&body).unwrap()).unwrap();
        // Prompt hook stdout is piped, so Codex proceeds only once the follower closes it.
        start_follower(&mut pane, "codex", "payload.json", "prompt.json", "");
        append(&rollout, &[filler(), overloaded(TURN)]);
        let binding = binding_in(&pane, "codex");
        wait_for("the follower to record the errored end", || {
            !attempt_outcomes_in(&binding).is_empty()
        });
        let end = &attempt_outcomes_in(&binding)[0];
        assert_eq!(end["error_code"], OVERLOADED);
        assert_eq!(end["turn_end"]["status"], "recorded");
        let act = activity_in(&binding);
        assert_eq!(act["type"], "notify");
        assert_eq!(act["label"], OVERLOADED);
        // Follower stays alive across subsequent hookless turns (e.g. `/goal resume`) until its host exits.
        let next = [started(NEXT_TURN), failed(NEXT_TURN, json!("other"))];
        append(&rollout, &next);
        wait_for("the follower to record the next turn's end", || {
            attempt_outcomes_in(&binding)
                .iter()
                .any(|e| e["correlation"]["turn_id"] == NEXT_TURN)
        });
        assert_eq!(activity_in(&binding)["label"], "other");
        pane.kill_shell();
        wait_for("the follower to leave after its host", || {
            followers(&dir).is_empty()
        });
    }
}
