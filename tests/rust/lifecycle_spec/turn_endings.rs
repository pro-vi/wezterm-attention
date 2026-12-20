use super::child_presence::{
    SESSION, apply_child, child, diagnostic_code, lead, mono, set_path, shown, shown_for,
};
use super::*;
use wezterm_attention::lifecycle::LifecycleResult;

fn prompted_session(provider: &str, session: &str) -> Setup {
    let setup = Setup::started(provider, session);
    setup.apply(
        &event(provider, "UserPromptSubmit", session, json!({})),
        &mono(300),
    );
    setup
}

// Claude sends StopFailure instead of Stop when an API error (rate limit,
// overload, billing) ends the turn. No Stop follows, so the prompt's thinking
// would otherwise stay on the tab; the user has to act, which is notify.
#[test]
fn a_failed_claude_turn_asks_for_the_user_and_keeps_its_observation() {
    let setup = prompted_session("claude", "failed");
    let failure = event(
        "claude",
        "StopFailure",
        "failed",
        json!({"error":"rate_limit"}),
    );
    assert_eq!(failure.action, ProviderAction::Activity);
    assert_eq!(setup.apply(&failure, &mono(400)).disposition, "applied");
    let directory = setup.binding_dir("claude", "failed");
    assert_eq!(
        json_record(&directory.join("activity.json"))["type"],
        "notify"
    );
    let raw = fs::read_to_string(directory.join("lifecycle.json")).unwrap();
    assert!(raw.contains("attempt_outcome"), "{raw}");

    let child = event(
        "claude",
        "StopFailure",
        "failed",
        json!({"error":"overloaded","agent_id":"child-a","agent_type":"Explore"}),
    );
    assert_eq!(child.action, ProviderAction::Observation);
}

// Codex runs no Stop after an interrupted turn. The user interrupted it, so
// there is nothing left to report: the lead activity is cleared.
#[test]
fn an_interrupted_codex_turn_clears_its_activity_and_keeps_its_observation() {
    let setup = prompted_session("codex", "interrupted");
    apply_mark_review(&setup.env, "pi-bus").expect("review from another writer");
    let interrupt = event(
        "codex",
        "Interrupt",
        "interrupted",
        json!({"turn_id":"turn-1"}),
    );
    assert_eq!(interrupt.action, ProviderAction::Clear);
    assert_eq!(setup.apply(&interrupt, &mono(400)).disposition, "applied");
    let directory = setup.binding_dir("codex", "interrupted");
    let activity = json_record(&directory.join("activity.json"));
    let clear = json_record(&directory.join("activity-clear.json"));
    assert!(
        activity["observed_mono_ns"].as_str() <= clear["observed_mono_ns"].as_str(),
        "the prompt's thinking is hidden"
    );
    let raw = fs::read_to_string(directory.join("lifecycle.json")).unwrap();
    assert!(raw.contains("user_interrupt"), "{raw}");
    let (address, _) = pane_address(&setup.env).unwrap();
    let review = pane_dir(&state_root(&setup.env).unwrap(), &address)
        .join("reviews")
        .join(format!(
            "{}.json",
            wezterm_attention::protocol::sha256_hex(b"pi-bus")
        ));
    assert!(
        review.exists(),
        "a Codex interrupt leaves Pi's review alone"
    );

    let next = event("codex", "UserPromptSubmit", "interrupted", json!({}));
    setup.apply(&next, &mono(500));
    assert_eq!(
        json_record(&directory.join("activity.json"))["type"],
        "thinking"
    );
}

fn turn_end_opens_history(provider: &str, invalid: Option<&str>) -> bool {
    let setup = prompted_session(provider, SESSION);
    let dir = setup.binding_dir(provider, SESSION);
    let (end, history) = match provider {
        "claude" => (lead(provider, "Stop"), "lifecycle.json"),
        "codex" => {
            // Without a snapshot, an interrupt can rule out a replay
            // without looking at prompts.
            fs::remove_file(dir.join("lifecycle.json")).unwrap();
            let interrupt = event(provider, "Interrupt", SESSION, json!({"turn_id":"turn-1"}));
            (interrupt, "prompts.json")
        }
        _ => unreachable!(),
    };
    if let Some(name) = invalid {
        fs::write(dir.join(name), br#"{"schema":99}"#).unwrap();
    }
    let path = dir.join(history);
    let saved = delay_history(&path);
    let hook = thread::spawn(move || {
        let result = apply_provider_event(&end, &setup.env, &mono(400), &setup.ports());
        (setup, result) // Keep the directory alive until the observer is done.
    });
    let opened = history_opened(&path, &saved, &hook);
    let (_setup, result) = hook.join().unwrap();
    if let Some(name) = invalid {
        assert_eq!(
            result.unwrap_err().diagnostic.code,
            DiagnosticCode::FutureSchema,
            "{name}"
        );
    } else {
        assert_eq!(result.unwrap().disposition, "applied");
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
    let invalid_records = [None, Some("activity.json"), Some("activity-clear.json")];
    assert_eq!(
        invalid_records.map(|bad| turn_end_opens_history("claude", bad)),
        [true, false, false]
    );
}

#[test]
fn an_interrupt_without_a_snapshot_checks_activity_and_end_before_opening_prompts() {
    let invalid_records = [None, Some("activity.json"), Some("end.json")];
    assert_eq!(
        invalid_records.map(|bad| turn_end_opens_history("codex", bad)),
        [true, false, false]
    );
}

// A sub-agent blocked on a permission prompt is waiting for the user just as
// the lead would be. Codex has no Notification hook, so this is the only
// signal that the tab needs attention.
#[test]
fn a_child_waiting_for_permission_asks_for_the_user() {
    for (provider, agent_type, _) in CHILD_PROVIDERS {
        let setup = prompted_session(provider, SESSION);
        let request = child(provider, "PermissionRequest", "child-a", Some(agent_type));
        assert_eq!(request.action, ProviderAction::Activity, "{provider}");
        assert_eq!(
            setup.apply(&request, &mono(400)).disposition,
            "applied",
            "{provider}"
        );
        let directory = setup.binding_dir(provider, SESSION);
        assert_eq!(
            json_record(&directory.join("activity.json"))["type"],
            "notify",
            "{provider}"
        );
        let raw = fs::read_to_string(directory.join("children-lifecycle.json")).unwrap();
        assert!(raw.contains("approval_requested"), "{provider}: {raw}");
        assert!(
            raw.contains("child-a"),
            "{provider}: the actor stays the child"
        );
    }
}

const CHILD_PROVIDERS: [(&str, &str, &str); 2] = [
    ("claude", "Explore", "Task"),
    ("codex", "worker", "wait_agent"),
];

fn lead_tool(provider: &str, tool: &str) -> ProviderEvent {
    event(provider, "PreToolUse", SESSION, json!({"tool_name":tool}))
}

fn request_child_permission(setup: &Setup, provider: &str, agent_type: &str) -> LifecycleResult {
    apply_child(
        setup,
        provider,
        "PermissionRequest",
        "child-a",
        agent_type,
        400,
    )
}

fn session_with_waiting_child(provider: &str, agent_type: &str) -> Setup {
    let setup = prompted_session(provider, SESSION);
    request_child_permission(&setup, provider, agent_type);
    setup
}

// While a lead waits on a sub-agent it keeps calling tools (Codex polls
// wait_agent), and each call would repaint the tab as thinking. The child is
// still waiting for the user, so its notify stays until that child moves on.
#[test]
fn a_waiting_childs_notify_outlasts_the_leads_tool_calls() {
    for (provider, agent_type, tool) in CHILD_PROVIDERS {
        let setup = session_with_waiting_child(provider, agent_type);
        apply_child(&setup, provider, "PreToolUse", "child-b", agent_type, 450);
        let held = setup.apply(&lead_tool(provider, tool), &mono(500));
        assert_eq!(held.disposition, "ignored", "{provider}");
        assert_eq!(shown(&setup, provider), "notify", "{provider}");
        let raw = fs::read_to_string(setup.binding_dir(provider, SESSION).join("lifecycle.json"))
            .unwrap();
        assert!(
            raw.contains(tool),
            "{provider}: the held call keeps its observation"
        );

        apply_child(&setup, provider, "PreToolUse", "child-a", agent_type, 600);
        setup.apply(&lead_tool(provider, tool), &mono(700));
        assert_eq!(
            shown(&setup, provider),
            "thinking",
            "{provider}: the child's next event says its request was answered"
        );
    }
}

#[test]
fn a_waiting_childs_notify_ends_when_the_child_stops() {
    for (provider, agent_type, tool) in CHILD_PROVIDERS {
        let setup = session_with_waiting_child(provider, agent_type);
        apply_child(&setup, provider, "SubagentStop", "child-a", agent_type, 500);
        setup.apply(&lead_tool(provider, tool), &mono(600));
        assert_eq!(shown(&setup, provider), "thinking", "{provider}");
    }
}

// A user prompt or the end of the lead's turn replaces the notify as it would
// replace any other: the user has acted, or the turn is over.
#[test]
fn a_prompt_or_a_turn_end_replaces_a_waiting_childs_notify() {
    for (provider, agent_type, _) in CHILD_PROVIDERS {
        for (name, expected) in [("UserPromptSubmit", "thinking"), ("Stop", "stop")] {
            let setup = session_with_waiting_child(provider, agent_type);
            setup.apply(&lead(provider, name), &mono(500));
            assert_eq!(shown(&setup, provider), expected, "{provider} {name}");
        }
    }
}

// Two children wait at once. The notify stays until neither is waiting,
// whichever of them is answered first.
#[test]
fn a_notify_stays_while_any_child_still_waits() {
    for (provider, agent_type, tool) in CHILD_PROVIDERS {
        let setup = prompted_session(provider, SESSION);
        for (agent, at) in [("child-a", 400), ("child-b", 450)] {
            apply_child(&setup, provider, "PermissionRequest", agent, agent_type, at);
        }
        apply_child(&setup, provider, "PreToolUse", "child-b", agent_type, 500);
        setup.apply(&lead_tool(provider, tool), &mono(550));
        assert_eq!(shown(&setup, provider), "notify", "{provider}");
        apply_child(&setup, provider, "PreToolUse", "child-a", agent_type, 600);
        setup.apply(&lead_tool(provider, tool), &mono(650));
        assert_eq!(shown(&setup, provider), "thinking", "{provider}");
    }
}

// The child set only holds the notify. A child set that cannot be
// read must not take the notify down with it: the request still shows, and
// the read failure is reported. A set that is present but invalid is moved
// aside and started again, so the request applies as usual.
#[test]
fn a_child_permission_request_shows_past_an_unreadable_child_set() {
    for (provider, agent_type, _) in CHILD_PROVIDERS {
        let setup = prompted_session(provider, SESSION);
        let directory = setup.binding_dir(provider, SESSION);
        fs::create_dir_all(set_path(&setup, provider)).unwrap();
        let result = request_child_permission(&setup, provider, agent_type);
        assert_eq!(result.disposition, "partial", "{provider}");
        assert_eq!(
            diagnostic_code(&result),
            Some("probe_unavailable"),
            "{provider}"
        );
        assert_eq!(shown(&setup, provider), "notify", "{provider}");
        let raw = fs::read_to_string(directory.join("children-lifecycle.json")).unwrap();
        assert!(raw.contains("approval_requested"), "{provider}: {raw}");

        let setup = prompted_session(provider, SESSION);
        fs::write(set_path(&setup, provider), b"{not json").unwrap();
        let result = request_child_permission(&setup, provider, agent_type);
        assert_eq!(result.disposition, "applied", "{provider}");
        assert_eq!(shown(&setup, provider), "notify", "{provider}");
    }
}

const TURN_PROVIDERS: [(&str, &str, &str); 2] = [
    ("codex", "turn_id", "shell"),
    ("claude", "prompt_id", "Bash"),
];

/// Events of one turn, named in the field the provider sends.
fn turn_events<'a>(
    setup: &'a Setup,
    provider: &'a str,
    id_field: &'a str,
    session: &'a str,
    turn_id: &'a str,
) -> impl Fn(&str, Value, u64) -> LifecycleResult + 'a {
    move |name, mut patch, at| {
        patch[id_field] = json!(turn_id);
        setup.apply(&event(provider, name, session, patch), &mono(at))
    }
}

fn stop_after_first_prompt(turn: &impl Fn(&str, Value, u64) -> LifecycleResult) {
    turn("UserPromptSubmit", json!({"prompt":"start"}), 300);
    turn("Stop", json!({"stop_hook_active":false}), 400);
}

fn continuation_tool(turn: &impl Fn(&str, Value, u64) -> LifecycleResult, tool: &str) {
    turn(
        "PreToolUse",
        json!({"tool_name":tool,"tool_use_id":"call-1"}),
        450,
    );
}

#[track_caller]
fn assert_stop_superseded(setup: &Setup, provider: &str, session: &str, at: u64) {
    assert_eq!(
        shown_for(setup, provider, session),
        "thinking",
        "{provider}"
    );
    let lifecycle = json_record(&setup.binding_dir(provider, session).join("lifecycle.json"));
    let order = mono(at);
    let end = lifecycle["pools"]["general"]["observations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["observed_mono_ns"] == order)
        .unwrap_or_else(|| panic!("{provider} {session}: missing turn end at {at}"));
    assert_eq!(end["turn_end"]["status"], "superseded", "{provider}");
}

fn newest_pooled(setup: &Setup, provider: &str, session: &str) -> Value {
    let mut lifecycle = json_record(&setup.binding_dir(provider, session).join("lifecycle.json"));
    lifecycle["pools"]["general"]["observations"]
        .as_array_mut()
        .unwrap()
        .pop()
        .unwrap()
}

// A Stop hook that blocks lets the agent go on with the same turn, and the
// next Stop says so with `stop_hook_active`. Each of those Stops ends the turn
// again: the tab shows it finished, and the newest end follows the
// continuation's tool calls. The turn's id is the same on all of them.
#[test]
fn each_stop_after_a_blocked_stop_ends_the_turn_again() {
    for (provider, id_field, tool) in TURN_PROVIDERS {
        let setup = Setup::started(provider, "blocked");
        let turn = turn_events(&setup, provider, id_field, "blocked", "turn-1");
        turn("UserPromptSubmit", json!({}), 300);
        let mut at = 400;
        for active in [false, true, true] {
            turn(
                "PreToolUse",
                json!({"tool_name":tool,"tool_use_id":format!("call-{at}")}),
                at,
            );
            let stop = turn("Stop", json!({"stop_hook_active":active}), at + 50);
            assert_eq!(stop.disposition, "applied", "{provider} at {at}");
            assert_eq!(
                shown_for(&setup, provider, "blocked"),
                "stop",
                "{provider}: the Stop at {} shows the turn finished",
                at + 50
            );
            let newest = newest_pooled(&setup, provider, "blocked");
            assert_eq!(newest["kind"], "response_finished", "{provider} at {at}");
            assert_eq!(
                newest["observed_mono_ns"],
                mono(at + 50),
                "{provider}: the newest end is this Stop"
            );
            at += 100;
        }
    }
}

// A prompt typed while the turn runs is kept in the prompt record alone, and
// it shows the lead went on with the turn: after a second blocked Stop and
// such a prompt, the next Stop ends the turn though no tool ran between them.
#[test]
fn a_stop_after_a_prompt_typed_in_a_continuation_ends_the_turn_again() {
    for (provider, id_field, _) in TURN_PROVIDERS {
        let setup = Setup::started(provider, "typed");
        let turn = turn_events(&setup, provider, id_field, "typed", "turn-1");
        stop_after_first_prompt(&turn);
        turn("Stop", json!({"stop_hook_active":true}), 500);
        turn("UserPromptSubmit", json!({"prompt":"and this"}), 600);
        let stop = turn("Stop", json!({"stop_hook_active":true}), 700);
        assert_eq!(stop.disposition, "applied", "{provider}");
        assert_eq!(shown_for(&setup, provider, "typed"), "stop", "{provider}");
        let newest = newest_pooled(&setup, provider, "typed");
        assert_eq!(newest["kind"], "response_finished", "{provider}");
        assert_eq!(newest["observed_mono_ns"], mono(700), "{provider}");
    }
}

// A turn end observed before a prompt of its own turn and written after it,
// as a Stop is when the prompt arrives while its checks run, does not end the
// turn: the prompt record alone holds that prompt, and it is newer.
#[test]
fn a_stop_older_than_a_prompt_typed_in_its_turn_leaves_the_turn_running() {
    for (provider, id_field, tool) in TURN_PROVIDERS {
        let setup = Setup::started(provider, "raced");
        let turn = turn_events(&setup, provider, id_field, "raced", "turn-1");
        stop_after_first_prompt(&turn);
        continuation_tool(&turn, tool);
        turn("UserPromptSubmit", json!({"prompt":"and this"}), 600);
        turn("Stop", json!({"stop_hook_active":true}), 500);
        assert_stop_superseded(&setup, provider, "raced", 500);
    }
}

// Once a prompt of another turn was recorded, an end of the turn before it is
// that turn's end delivered again: after a blocked Stop's continuation ended
// and the next prompt began a new turn, the continuation's Stop delivered
// again leaves the new turn running.
#[test]
fn a_stop_of_a_turn_delivered_again_after_the_next_turn_began_is_a_repeat() {
    for (provider, id_field, tool) in TURN_PROVIDERS {
        let setup = Setup::started(provider, "replayed");
        let turn = turn_events(&setup, provider, id_field, "replayed", "turn-1");
        stop_after_first_prompt(&turn);
        continuation_tool(&turn, tool);
        turn("Stop", json!({"stop_hook_active":true}), 500);
        let next_turn = turn_events(&setup, provider, id_field, "replayed", "turn-2");
        next_turn("UserPromptSubmit", json!({"prompt":"next"}), 600);
        let replay = turn("Stop", json!({"stop_hook_active":true}), 700);
        assert_eq!(replay.disposition, "skipped", "{provider}");
        assert_eq!(
            shown_for(&setup, provider, "replayed"),
            "thinking",
            "{provider}"
        );
        assert_eq!(
            newest_pooled(&setup, provider, "replayed")["observed_mono_ns"],
            mono(600),
            "{provider}"
        );
    }
}

// A Stop observed before the next turn's prompt and written after it is that
// turn's last end, not a delivery of an earlier one: it is stored, superseded
// by the newer prompt, and leaves the new turn running.
#[test]
fn a_stop_observed_before_the_next_turns_prompt_is_stored_superseded() {
    for (provider, id_field, tool) in TURN_PROVIDERS {
        let setup = Setup::started(provider, "late");
        let turn = turn_events(&setup, provider, id_field, "late", "turn-1");
        stop_after_first_prompt(&turn);
        continuation_tool(&turn, tool);
        let next_turn = turn_events(&setup, provider, id_field, "late", "turn-2");
        next_turn("UserPromptSubmit", json!({"prompt":"next"}), 600);
        turn("Stop", json!({"stop_hook_active":true}), 500);
        assert_stop_superseded(&setup, provider, "late", 500);
    }
}

// A Stop of a turn the lead went on with is that turn's new end, whatever its
// `stop_hook_active`: Codex 0.163.0 runs a turn again under the same id for
// input queued while it ran, and each run's Stop starts the flag false.
#[test]
fn a_turns_second_unblocked_stop_after_a_typed_prompt_ends_it_again() {
    for (provider, id_field, _) in TURN_PROVIDERS {
        let setup = Setup::started(provider, "steered");
        let turn = turn_events(&setup, provider, id_field, "steered", "turn-1");
        stop_after_first_prompt(&turn);
        turn("UserPromptSubmit", json!({"prompt":"and this"}), 450);
        let stop = turn("Stop", json!({"stop_hook_active":false}), 500);
        assert_eq!(stop.disposition, "applied", "{provider}");
        assert_eq!(shown_for(&setup, provider, "steered"), "stop", "{provider}");
        assert_eq!(
            newest_pooled(&setup, provider, "steered")["observed_mono_ns"],
            mono(500),
            "{provider}"
        );
    }
}

// Claude Code's `prompt_id` is the turn id of the lead's prompts and turn
// ends. A tool call, a compaction and a sub-agent's events keep none: request
// groups, keyed by turn id too, stay as they were, and two compactions in one
// turn are not stored as one.
#[test]
fn a_claude_prompt_id_is_the_turn_id_of_lead_prompts_and_turn_ends() {
    let turn_id = |name: &str, mut patch: Value| {
        patch["prompt_id"] = json!("4d1f6c3e-0b5a-4f8e-9c2d-7a6b5e4d3c2b");
        event("claude", name, "turns", patch)
            .observation
            .and_then(|observation| observation.correlation)
            .and_then(|correlation| correlation.turn_id)
    };
    let id = Some("4d1f6c3e-0b5a-4f8e-9c2d-7a6b5e4d3c2b".to_owned());
    for (name, patch) in [
        ("UserPromptSubmit", json!({"prompt":"go"})),
        ("Stop", json!({"stop_hook_active":false})),
        ("StopFailure", json!({"error":"rate_limit"})),
    ] {
        assert_eq!(turn_id(name, patch), id, "{name}");
    }
    for (name, patch) in [
        (
            "PreToolUse",
            json!({"tool_name":"Bash","tool_use_id":"call-1"}),
        ),
        ("PreCompact", json!({"trigger":"auto"})),
        (
            "UserPromptSubmit",
            json!({"agent_id":"child-a","agent_type":"Explore"}),
        ),
        (
            "StopFailure",
            json!({"agent_id":"child-a","agent_type":"Explore","error":"overloaded"}),
        ),
    ] {
        assert_eq!(turn_id(name, patch), None, "{name}");
    }
}

// A Pi end has no turn id; its identity is the transport id of its delivery.
// The same delivery arriving again after newer records is still a repeat, and
// leaves the newer activity in place.
#[test]
fn a_pi_end_delivered_again_after_newer_records_is_still_a_repeat() {
    let setup = Setup::started("pi", "settled");
    let apply =
        |name: &str, patch: Value, at| setup.apply(&event("pi", name, "settled", patch), &mono(at));
    let settled = json!({"transport_id":"7b6e2c1a-4f3d-4e5a-9b8c-0d1e2f3a4b5c"});
    apply("agent_settled", settled.clone(), 300);
    apply(
        "tool_execution_start",
        json!({"tool_name":"bash","tool_use_id":"call-1"}),
        400,
    );
    let directory = setup.binding_dir("pi", "settled");
    assert_eq!(
        json_record(&directory.join("activity.json"))["type"],
        "thinking"
    );
    apply("agent_settled", settled, 500);
    assert_eq!(
        json_record(&directory.join("activity.json"))["type"],
        "thinking",
        "the repeated end does not overwrite the newer activity"
    );
}
