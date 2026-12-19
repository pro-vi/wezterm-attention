use super::*;
use wezterm_attention::observations::{
    Actor, AttemptOutcome, LeadPrompts, LifecycleObservation, NativeCorrelation, ObservationBody,
    PromptReference,
};
use wezterm_attention::observe::{
    ObserveAnswer, ObserveCursor, ObserveFilters, ObserveOutcome, observe,
};

const SESSION: &str = "waiter";

fn filters() -> ObserveFilters {
    ObserveFilters {
        prompt: true,
        answer: true,
        turn_end: true,
        request: false,
        call: None,
    }
}

fn setup() -> Setup {
    Setup::started("codex", SESSION)
}

fn submit_prompt(setup: &Setup, prompt: &str, observed: u64) {
    setup.apply_hook(
        "codex",
        "UserPromptSubmit",
        SESSION,
        json!({"prompt":prompt}),
        observed,
    );
}

fn finish_turn(setup: &Setup, observed: u64) {
    setup.apply_hook(
        "codex",
        "Stop",
        SESSION,
        json!({"stop_hook_active":false}),
        observed,
    );
}

fn baseline(setup: &Setup) -> (PaneScope, ObserveCursor, String) {
    baseline_for(setup, &filters())
}

#[track_caller]
fn baseline_for(setup: &Setup, filters: &ObserveFilters) -> (PaneScope, ObserveCursor, String) {
    let answer = observe_now(setup, &setup.scope(None), filters, None);
    assert_eq!(answer.outcome, ObserveOutcome::Baseline);
    assert!(answer.events.is_empty());
    let encoded = answer.cursor.expect("baseline cursor");
    let cursor = ObserveCursor::parse(&encoded, &answer.scope, filters).unwrap();
    (answer.scope, cursor, encoded)
}

#[track_caller]
fn observe_now(
    setup: &Setup,
    scope: &PaneScope,
    filters: &ObserveFilters,
    cursor: Option<&ObserveCursor>,
) -> ObserveAnswer {
    observe(&setup.state_root(), scope, filters, cursor, Duration::ZERO).unwrap()
}

#[track_caller]
fn run_cli(setup: &Setup, args: &[&str], scope: &Value) -> Output {
    run_with_json(
        rust_command(setup)
            .args(["observe", "--scope", "-"])
            .args(args),
        scope,
    )
}

#[track_caller]
fn cli_baseline(setup: &Setup, scope: &Value) -> Value {
    let output = run_cli(setup, &[], scope);
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[track_caller]
fn assert_unavailable_with_baseline(output: &Output, baseline: &Value) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["result"]["outcome"], "unavailable");
    assert_eq!(answer["result"]["cursor"], baseline["result"]["cursor"]);
    assert_eq!(answer["result"]["provider"], "codex");
    assert_eq!(answer["result"]["scope"], baseline["result"]["scope"]);
}

#[test]
fn baseline_then_prompt_and_turn_end_arrive_once_in_a_chain() {
    let setup = setup();
    let (scope, cursor, _) = baseline(&setup);
    submit_prompt(&setup, "go", 300);
    finish_turn(&setup, 400);
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    let kinds: Vec<(&str, &str)> = answer
        .events
        .iter()
        .map(|event| (event.event.as_str(), event.kind.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("prompt", "prompt_submitted"),
            ("turn_end", "response_finished")
        ]
    );
    assert_eq!(answer.events[1].source_event.as_deref(), Some("Stop"));
    // The chain advances: the same events are not reported twice.
    let next = ObserveCursor::parse(answer.cursor.as_deref().unwrap(), &scope, &filters()).unwrap();
    let quiet = observe_now(&setup, &scope, &filters(), Some(&next));
    assert_eq!(quiet.outcome, ObserveOutcome::Timeout);
    assert!(quiet.events.is_empty());
    // A cursor belongs to its filter set.
    let other = ObserveFilters {
        turn_end: true,
        ..ObserveFilters::default()
    };
    assert!(
        ObserveCursor::parse(answer.cursor.as_deref().unwrap(), &scope, &other).is_err(),
        "a cursor reused under other filters must be refused"
    );
    assert!(
        ObserveCursor::parse("!!!", &scope, &filters()).is_err(),
        "a malformed cursor must be refused"
    );
}

#[test]
fn a_follower_produced_end_is_a_turn_end_like_any_other() {
    let setup = setup();
    let (scope, cursor, _) = baseline(&setup);
    submit_prompt(&setup, "go", 300);
    // What the turn follower writes for an errored Codex end: an
    // attempt_outcome whose source is the rollout, stamped just after the
    // turn's last record rather than when it was published.
    let dir = setup.binding_dir("codex", SESSION);
    let mut snapshot: LifecycleSnapshot = read_json_file(dir.join("lifecycle.json"));
    snapshot
        .reduce(
            LifecycleObservation {
                observation_id: Uuid::new_v4().to_string(),
                source_event: "task_complete".into(),
                source_version: None,
                observed_mono_ns: "00000000000000000301".into(),
                written_at_unix_ns: "00000000000000000900".into(),
                actor: Actor::Lead,
                correlation: Some(NativeCorrelation {
                    turn_id: Some("turn-a".into()),
                    ..Default::default()
                }),
                turn_end: None,
                body: ObservationBody::AttemptOutcome {
                    outcome: AttemptOutcome::Failed,
                    error_category: None,
                    error_code: Some("server_overloaded".into()),
                },
            },
            None,
        )
        .unwrap();
    atomic_replace(&dir.join("lifecycle.json"), &json!(snapshot)).unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    let end = answer
        .events
        .iter()
        .find(|event| event.event == "turn_end")
        .expect("follower end reported");
    assert_eq!(end.kind, "attempt_outcome");
    assert_eq!(end.source_event.as_deref(), Some("task_complete"));
    assert_eq!(end.error_code.as_deref(), Some("server_overloaded"));
}

fn async_question_hooks(call: &str) -> [(&'static str, Value); 2] {
    let request = json!({
        "tool_name":"request_user_input_async",
        "tool_use_id":call,
        "turn_id":"turn-a",
    });
    let mut accepted = request.clone();
    accepted["tool_response"] = json!("{\"accepted\":true}");
    [("PreToolUse", request), ("PostToolUse", accepted)]
}

fn submit_async_answer(setup: &Setup, call: &str, observed: u64) {
    let id = json!(["request_user_input_async", call, 0]).to_string();
    let items = json!([{"answer":"yes","question":"Which one?","questionItemId":id}]);
    let prompt =
        format!("<send_user_message_question_reply>\n{items}\n</send_user_message_question_reply>");
    setup.apply_hook(
        "codex",
        "UserPromptSubmit",
        SESSION,
        json!({"prompt":prompt,"turn_id":"turn-a"}),
        observed,
    );
}

#[test]
fn an_answer_names_its_call_and_answers_the_call_filter() {
    let setup = setup();
    let (scope, cursor, _) = baseline(&setup);
    replay(&setup, "codex", async_question_hooks("call_q"));
    submit_async_answer(&setup, "call_q", 400);
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    let answered = answer
        .events
        .iter()
        .find(|event| event.event == "answer")
        .expect("answer reported");
    assert_eq!(answered.tool_call_id.as_deref(), Some("call_q"));
    assert_eq!(answered.question_index, Some(0));
}

#[test]
fn an_answer_to_another_call_does_not_match_the_call_filter() {
    let setup = setup();
    let scope = setup.scope(None);
    let other = ObserveFilters {
        call: Some("call_other".into()),
        ..filters()
    };
    let baseline = observe_now(&setup, &scope, &other, None);
    let cursor = ObserveCursor::parse(baseline.cursor.as_deref().unwrap(), &scope, &other).unwrap();
    submit_async_answer(&setup, "call_q", 300);
    let quiet = observe_now(&setup, &scope, &other, Some(&cursor));
    assert!(
        quiet.events.iter().all(|event| event.event != "answer"),
        "an answer to another call must not match"
    );
}

#[test]
fn retention_past_the_cursor_is_a_gap_not_the_survivors() {
    let setup = setup();
    submit_prompt(&setup, "go", 300);
    let (scope, cursor, _) = baseline(&setup);
    let dir = setup.binding_dir("codex", SESSION);
    let mut snapshot: LifecycleSnapshot = read_json_file(dir.join("lifecycle.json"));
    snapshot.pools.general.observations.clear();
    snapshot.pools.general.retention_floor_mono_ns = Some("00000000000000000999".into());
    atomic_replace(&dir.join("lifecycle.json"), &json!(snapshot)).unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Gap);
    assert!(answer.cursor.is_none(), "a gap ends the cursor chain");
    assert!(!answer.outcome.complete());
}

#[test]
fn a_floor_that_moved_below_the_highest_stamp_is_still_a_gap() {
    // A late observation stamped below the cursor's newest can arrive
    // and be evicted while a newer one stays: the floor moved, so the
    // chain ends instead of returning the survivors as if complete.
    let setup = setup();
    submit_prompt(&setup, "go", 300);
    let (scope, cursor, _) = baseline(&setup);
    let dir = setup.binding_dir("codex", SESSION);
    let mut snapshot: LifecycleSnapshot = read_json_file(dir.join("lifecycle.json"));
    snapshot.pools.general.retention_floor_mono_ns = Some("00000000000000000200".into());
    atomic_replace(&dir.join("lifecycle.json"), &json!(snapshot)).unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Gap);
    assert!(answer.cursor.is_none());
}

#[test]
fn a_prompt_seen_only_in_the_prompt_record_is_not_reported_twice() {
    // lifecycle.json and prompts.json are not a transaction: one read can
    // see the prompt record name a prompt no pool holds yet, and a later
    // read finds it pooled. It is one prompt, reported once.
    let setup = setup();
    submit_prompt(&setup, "first", 250);
    let (scope, cursor, _) = baseline(&setup);
    let dir = setup.binding_dir("codex", SESSION);
    let observation_id = Uuid::new_v4().to_string();
    let mut prompts: LeadPrompts = read_json_file(dir.join("prompts.json"));
    prompts.latest = Some(PromptReference {
        observation_id: observation_id.clone(),
        observed_mono_ns: "00000000000000000300".into(),
        written_at_unix_ns: "00000000000000000300".into(),
        turn_id: None,
    });
    atomic_replace(&dir.join("prompts.json"), &json!(prompts)).unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(
        answer
            .events
            .iter()
            .filter(|event| event.observation_id == observation_id)
            .count(),
        1
    );
    // Now the pool holds it too.
    let mut snapshot: LifecycleSnapshot = read_json_file(dir.join("lifecycle.json"));
    snapshot
        .reduce(
            LifecycleObservation {
                observation_id: observation_id.clone(),
                source_event: "UserPromptSubmit".into(),
                source_version: None,
                observed_mono_ns: "00000000000000000300".into(),
                written_at_unix_ns: "00000000000000000300".into(),
                actor: Actor::Lead,
                correlation: Some(NativeCorrelation {
                    turn_id: Some("turn-a".into()),
                    ..Default::default()
                }),
                turn_end: None,
                body: ObservationBody::PromptSubmitted { input_source: None },
            },
            None,
        )
        .unwrap();
    atomic_replace(&dir.join("lifecycle.json"), &json!(snapshot)).unwrap();
    let next = ObserveCursor::parse(answer.cursor.as_deref().unwrap(), &scope, &filters()).unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&next));
    assert!(
        answer
            .events
            .iter()
            .all(|event| event.observation_id != observation_id),
        "the pooled prompt must not be reported a second time"
    );
}

#[test]
fn a_replaced_binding_and_an_unreadable_lifecycle_are_their_own_outcomes() {
    let setup = setup();
    // A scope naming a binding that is not the current one.
    let wrong = setup.scope(Some("d".repeat(64)));
    let answer = observe_now(&setup, &wrong, &filters(), None);
    assert_eq!(answer.outcome, ObserveOutcome::BindingReplaced);
    assert_eq!(answer.scope_relation.as_deref(), Some("binding_changed"));
    assert_eq!(
        answer.current_binding_id.as_deref(),
        Some(binding_id("codex", SESSION, setup.launch_id()).as_str())
    );
    // A lifecycle file that cannot be used: unavailable, and the caller's
    // cursor is handed back unchanged to retry from.
    let (scope, cursor, encoded) = baseline(&setup);
    let dir = setup.binding_dir("codex", SESSION);
    fs::write(dir.join("lifecycle.json"), "invalid").unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Unavailable);
    assert_eq!(answer.cursor.as_deref(), Some(encoded.as_str()));
}

#[test]
fn observe_cli_baseline_events_and_usage_errors() {
    let setup = setup();
    let scope = serde_json::to_value(setup.scope(None)).unwrap();
    let run = |args: &[&str], scope: &Value| run_cli(&setup, args, scope);
    let output = run(&["--for", "turn_end"], &scope);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let baseline: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(baseline["command"], "observe");
    assert_eq!(baseline["result"]["outcome"], "baseline");
    let cursor = baseline["result"]["cursor"].as_str().unwrap().to_owned();
    finish_turn(&setup, 300);
    let output = run(&["--for", "turn_end", "--since", &cursor], &scope);
    assert!(output.status.success());
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["result"]["outcome"], "events");
    assert_eq!(answer["result"]["events"][0]["kind"], "response_finished");
    let invalid_options: [&[&str]; 4] = [
        // A turn_end cursor cannot be reused under all filters.
        &["--since", &cursor],
        &["--for", "turn_end", "--since", "!!!"],
        // --call requires answer among --for.
        &["--for", "prompt", "--call", "call_q"],
        &["--timeout-ms", "86400001"],
    ];
    for options in invalid_options {
        let output = run(options, &scope);
        assert_eq!(output.status.code(), Some(2), "{options:?}: {output:?}");
    }
}

#[test]
fn an_unavailable_resume_keeps_its_cursor_pinned_scope() {
    let setup = setup();
    let scope = serde_json::to_value(setup.scope(None)).unwrap();
    let baseline = cli_baseline(&setup, &scope);
    let cursor = baseline["result"]["cursor"].as_str().unwrap();
    let dir = setup.binding_dir("codex", SESSION);
    fs::write(dir.join("lifecycle.json"), "invalid").unwrap();

    let output = run_cli(&setup, &["--since", cursor], &scope);
    assert_unavailable_with_baseline(&output, &baseline);
}

#[test]
fn an_unavailable_blocking_call_keeps_its_baseline_scope() {
    let setup = setup();
    let scope = serde_json::to_value(setup.scope(None)).unwrap();
    let baseline = cli_baseline(&setup, &scope);
    let dir = setup.binding_dir("codex", SESSION);
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        fs::write(dir.join("lifecycle.json"), "invalid").unwrap();
    });

    let output = run_cli(&setup, &["--timeout-ms", "5000"], &scope);
    writer.join().unwrap();
    assert_unavailable_with_baseline(&output, &baseline);
}

#[test]
fn a_floor_moving_between_polls_is_a_gap_not_a_timeout() {
    let setup = setup();
    submit_prompt(&setup, "go", 300);
    let (scope, cursor, _) = baseline(&setup);
    let root = setup.state_root();
    let dir = setup.binding_dir("codex", SESSION);
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let mut snapshot: LifecycleSnapshot = read_json_file(dir.join("lifecycle.json"));
        snapshot.pools.general.retention_floor_mono_ns = Some("00000000000000000200".into());
        atomic_replace(&dir.join("lifecycle.json"), &json!(snapshot)).unwrap();
    });
    let answer = observe(
        &root,
        &scope,
        &filters(),
        Some(&cursor),
        Duration::from_secs(3),
    )
    .unwrap();
    writer.join().unwrap();
    assert_eq!(answer.outcome, ObserveOutcome::Gap);
}

#[test]
fn an_absent_prompt_record_is_not_a_gap_when_it_never_existed() {
    let setup = setup();
    submit_prompt(&setup, "go", 300);
    let dir = setup.binding_dir("codex", SESSION);
    fs::remove_file(dir.join("prompts.json")).unwrap();
    let (scope, cursor, _) = baseline(&setup);
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Timeout);
}

#[test]
fn answers_missing_from_a_small_replacement_record_are_a_gap() {
    let setup = setup();
    let (scope, cursor, _) = baseline(&setup);
    replay(&setup, "codex", async_question_hooks("call_q"));
    submit_async_answer(&setup, "call_q", 400);
    let answered = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answered.outcome, ObserveOutcome::Events);
    let next =
        ObserveCursor::parse(answered.cursor.as_deref().unwrap(), &scope, &filters()).unwrap();
    // The prompt record is replaced by one that no longer holds the
    // answer the chain already reported, at well under 64 answers.
    let dir = setup.binding_dir("codex", SESSION);
    let mut prompts: LeadPrompts = read_json_file(dir.join("prompts.json"));
    prompts.answers.clear();
    atomic_replace(&dir.join("prompts.json"), &json!(prompts)).unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&next));
    assert_eq!(answer.outcome, ObserveOutcome::Gap);
}

#[test]
fn a_replacement_is_named_even_when_its_records_are_unreadable() {
    let setup = setup();
    let (_, cursor, _) = baseline(&setup);
    // The caller resumes with the scope it originally asked with —
    // unpinned — plus the cursor; the binding comes from the cursor.
    let scope = setup.scope(None);
    // The launch's pointer now selects another binding, whose records
    // cannot be read: that must not hide the replacement.
    let dir = setup.binding_dir("codex", SESSION);
    let pointer_path = setup.launch_dir().join("current-binding.json");
    let mut pointer: Value = read_json_file(&pointer_path);
    pointer["binding_id"] = json!("d".repeat(64));
    atomic_replace(&pointer_path, &pointer).unwrap();
    let other = dir.parent().unwrap().join("d".repeat(64));
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("lifecycle.json"), "invalid").unwrap();
    let answer = observe_now(&setup, &scope, &filters(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::BindingReplaced);
    assert_eq!(
        answer.current_binding_id.as_deref(),
        Some("d".repeat(64).as_str())
    );
}

#[test]
fn a_blocking_observe_returns_the_event_it_waited_for() {
    let setup = setup();
    let (scope, cursor, _) = baseline(&setup);
    let root = setup.state_root();
    finish_turn(&setup, 300);
    let answer = observe(
        &root,
        &scope,
        &filters(),
        Some(&cursor),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    assert_eq!(answer.events.len(), 1);
    // And an empty wait times out as a complete answer.
    let next = ObserveCursor::parse(answer.cursor.as_deref().unwrap(), &scope, &filters()).unwrap();
    let started = std::time::Instant::now();
    let answer = observe(
        &root,
        &scope,
        &filters(),
        Some(&next),
        Duration::from_millis(250),
    )
    .unwrap();
    assert_eq!(answer.outcome, ObserveOutcome::Timeout);
    assert!(answer.outcome.complete());
    assert!(started.elapsed() >= Duration::from_millis(250));
}

/// Applies the hook events in order, as observations 300 and up.
fn replay(setup: &Setup, provider: &str, events: impl IntoIterator<Item = (&'static str, Value)>) {
    for (observed, (name, patch)) in (300..).zip(events) {
        setup.apply_hook(provider, name, SESSION, patch, observed);
    }
}

fn requests() -> ObserveFilters {
    ObserveFilters {
        request: true,
        ..ObserveFilters::default()
    }
}

fn request_events(answer: &ObserveAnswer) -> Vec<Value> {
    answer
        .events
        .iter()
        .map(|event| {
            json!({
                "event": event.event,
                "kind": event.kind,
                "request_kind": event.request_kind,
                "question_mode": event.question_mode,
                "tool_call_id": event.tool_call_id,
                "tool_name": event.tool_name,
                "question_index": event.question_index,
            })
        })
        .collect()
}

#[test]
fn each_request_for_the_user_is_a_request_event_and_nothing_else_is() {
    let setup = Setup::started("claude", SESSION);
    let (pinned, cursor, _) = baseline_for(&setup, &requests());
    let hooks = [
        ("UserPromptSubmit", json!({"prompt":"go"})),
        // A generic tool's call opens no request.
        (
            "PreToolUse",
            json!({"tool_name":"Bash","tool_use_id":"call_bash"}),
        ),
        (
            "PermissionRequest",
            json!({"tool_name":"Bash","tool_use_id":"call_bash"}),
        ),
        // An automatic denial answers for the user; it asks nothing.
        (
            "PermissionDenied",
            json!({"tool_name":"Bash","tool_use_id":"denied-1","permission_mode":"auto"}),
        ),
        (
            "PreToolUse",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"call_q"}),
        ),
        // The question's own result answers it; it asks nothing.
        (
            "PostToolUse",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"call_q","tool_response":"Blue"}),
        ),
        (
            "Notification",
            json!({"notification_type":"permission_prompt","message":"needs permission"}),
        ),
        (
            "Elicitation",
            json!({"mcp_server_name":"server-a","elicitation_id":"form-1","mode":"form"}),
        ),
        // The user's selection answers the elicitation; it asks nothing.
        (
            "ElicitationResult",
            json!({"mcp_server_name":"server-a","elicitation_id":"form-1","action":"accept"}),
        ),
    ];
    replay(&setup, "claude", hooks);
    // Every observation that must not be a request is stored, so its absence
    // below is the rule's doing, not a missing observation.
    let raw =
        fs::read_to_string(setup.binding_dir("claude", SESSION).join("lifecycle.json")).unwrap();
    let stored: Value = serde_json::from_str(&raw).unwrap();
    let kinds: Vec<(&str, &str)> = ["general", "requests"]
        .iter()
        .flat_map(|pool| stored["pools"][pool]["observations"].as_array().unwrap())
        .map(|item| {
            (
                item["kind"].as_str().unwrap(),
                item["tool_name"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    for expected in [
        ("tool_preflight", "Bash"),
        ("automatic_denial", "Bash"),
        ("tool_result", "AskUserQuestion"),
        ("elicitation_action_selected", ""),
    ] {
        assert!(
            kinds.contains(&expected),
            "{expected:?} not stored: {kinds:?}"
        );
    }
    let answer = observe_now(&setup, &pinned, &requests(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    let events = request_events(&answer);
    assert_eq!(
        events.iter().map(|e| e["kind"].clone()).collect::<Vec<_>>(),
        [
            "approval_requested",
            "tool_preflight",
            "notice",
            "elicitation_requested"
        ],
        "{events:#?}"
    );
    assert!(
        events.iter().all(|e| e["event"] == "request"),
        "{events:#?}"
    );
    assert_eq!(
        events
            .iter()
            .map(|e| e["request_kind"].clone())
            .collect::<Vec<_>>(),
        ["approval", "question", "notice", "elicitation"]
    );
    assert_eq!(events[1]["question_mode"], "blocking");
    assert_eq!(events[1]["tool_call_id"], "call_q");
    assert_eq!(
        events
            .iter()
            .map(|e| e["tool_name"].clone())
            .collect::<Vec<_>>(),
        [
            json!("Bash"),
            json!("AskUserQuestion"),
            Value::Null,
            Value::Null
        ]
    );
    assert_eq!(events[0]["question_mode"], Value::Null);
    // Only a tool call's own hooks name the call; the permission hook, the
    // notice and the elicitation do not, though this one was given an id.
    for index in [0, 2, 3] {
        assert_eq!(events[index]["tool_call_id"], Value::Null, "{events:#?}");
    }
    // The chain advances past them.
    let next =
        ObserveCursor::parse(answer.cursor.as_deref().unwrap(), &pinned, &requests()).unwrap();
    let quiet = observe_now(&setup, &pinned, &requests(), Some(&next));
    assert_eq!(quiet.outcome, ObserveOutcome::Timeout);
}

#[test]
fn a_nonblocking_question_is_a_request_once_the_provider_accepted_it() {
    let setup = setup();
    let (pinned, cursor, _) = baseline_for(&setup, &requests());
    let [asked, accepted] = async_question_hooks("call_async");
    replay(
        &setup,
        "codex",
        [
            asked,
            accepted,
            (
                "PreToolUse",
                json!({"tool_name":"request_permissions","tool_use_id":"call_perm","turn_id":"turn-a"}),
            ),
        ],
    );
    let answer = observe_now(&setup, &pinned, &requests(), Some(&cursor));
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    let events = request_events(&answer);
    assert_eq!(events.len(), 2, "{events:#?}");
    // The publication, not the preflight attempt, is the request.
    assert_eq!(events[0]["kind"], "tool_result");
    assert_eq!(events[0]["request_kind"], "question");
    assert_eq!(events[0]["question_mode"], "nonblocking");
    assert_eq!(events[0]["tool_call_id"], "call_async");
    assert_eq!(events[1]["kind"], "tool_preflight");
    assert_eq!(events[1]["request_kind"], "permission");
    assert_eq!(events[1]["question_mode"], Value::Null);
    assert_eq!(events[1]["tool_call_id"], "call_perm");
    assert_eq!(events[0]["tool_name"], "request_user_input_async");
    assert_eq!(events[1]["tool_name"], "request_permissions");
}

#[test]
fn observe_cli_reports_a_request_only_when_named() {
    let setup = Setup::started("claude", SESSION);
    let scope = serde_json::to_value(setup.scope(None)).unwrap();
    let run = |args: &[&str]| run_cli(&setup, args, &scope);
    let cursor_of = |output: std::process::Output| -> String {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let baseline: Value = serde_json::from_slice(&output.stdout).unwrap();
        baseline["result"]["cursor"].as_str().unwrap().to_owned()
    };
    let cursor = cursor_of(run(&["--for", "request"]));
    let default_cursor = cursor_of(run(&[]));
    setup.apply_hook(
        "claude",
        "PermissionRequest",
        SESSION,
        json!({"tool_name":"Bash"}),
        300,
    );
    let output = run(&["--for", "request", "--since", &cursor]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["result"]["outcome"], "events");
    let event = &answer["result"]["events"][0];
    assert_eq!(event["event"], "request");
    assert_eq!(event["kind"], "approval_requested");
    assert_eq!(event["request_kind"], "approval");
    // Without --for, a request is not among the waited-for events.
    let output = run(&["--since", &default_cursor]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let plain: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plain["result"]["outcome"], "timeout", "{plain}");
}

fn answers() -> ObserveFilters {
    ObserveFilters {
        answer: true,
        ..ObserveFilters::default()
    }
}

#[test]
fn a_blocking_question_s_own_result_is_its_answer_unless_it_failed() {
    let setup = Setup::started("claude", SESSION);
    let call_q = ObserveFilters {
        call: Some("call_q".into()),
        ..answers()
    };
    let (pinned, cursor, _) = baseline_for(&setup, &answers());
    let (_, call_cursor, _) = baseline_for(&setup, &call_q);
    let hooks = [
        (
            "PreToolUse",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"call_q"}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"call_q","tool_response":"Blue"}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"call_other","tool_response":"Green"}),
        ),
        // A result that failed, one that was interrupted and one that names
        // no call answer nothing.
        (
            "PostToolUseFailure",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"call_f","error":"denied"}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"AskUserQuestion","tool_use_id":"call_i","is_interrupt":true,"tool_response":""}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"AskUserQuestion","tool_response":"Red"}),
        ),
    ];
    replay(&setup, "claude", hooks);
    let raw =
        fs::read_to_string(setup.binding_dir("claude", SESSION).join("lifecycle.json")).unwrap();
    assert_eq!(
        raw.matches("\"tool_result\"").count(),
        5,
        "every result is stored, so the missing answers are the rule's doing: {raw}"
    );
    let all = observe_now(&setup, &pinned, &answers(), Some(&cursor));
    let events = request_events(&all);
    assert_eq!(
        events
            .iter()
            .map(|e| (
                e["event"].clone(),
                e["kind"].clone(),
                e["tool_call_id"].clone()
            ))
            .collect::<Vec<_>>(),
        [
            (json!("answer"), json!("tool_result"), json!("call_q")),
            (json!("answer"), json!("tool_result"), json!("call_other")),
        ],
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .all(|e| e["question_index"].is_null() && e["tool_name"].is_null())
    );
    let narrowed = observe_now(&setup, &pinned, &call_q, Some(&call_cursor));
    let narrowed: Vec<_> = narrowed
        .events
        .iter()
        .map(|e| e.tool_call_id.as_deref())
        .collect();
    assert_eq!(narrowed, [Some("call_q")]);
}

#[test]
fn a_codex_blocking_question_s_result_is_its_answer_and_an_async_one_s_is_not() {
    let setup = setup();
    let (pinned, cursor, _) = baseline_for(&setup, &answers());
    let hooks = [
        (
            "PreToolUse",
            json!({"tool_name":"request_user_input","tool_use_id":"call_block","turn_id":"turn-a"}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"request_user_input","tool_use_id":"call_block","turn_id":"turn-a","tool_response":"{}"}),
        ),
        (
            "PostToolUse",
            json!({"tool_name":"request_user_input_async","tool_use_id":"call_async","turn_id":"turn-a","tool_response":"{\"accepted\":true}"}),
        ),
    ];
    replay(&setup, "codex", hooks);
    let answer = observe_now(&setup, &pinned, &answers(), Some(&cursor));
    let calls: Vec<(&str, &str, Option<&str>)> = answer
        .events
        .iter()
        .map(|e| (e.event.as_str(), e.kind.as_str(), e.tool_call_id.as_deref()))
        .collect();
    assert_eq!(calls, [("answer", "tool_result", Some("call_block"))]);
}
