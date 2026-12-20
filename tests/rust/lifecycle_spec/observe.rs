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

fn requests() -> ObserveFilters {
    ObserveFilters {
        request: true,
        ..ObserveFilters::default()
    }
}

fn answers() -> ObserveFilters {
    ObserveFilters {
        answer: true,
        ..ObserveFilters::default()
    }
}

struct Obs(Fixture);

impl std::ops::Deref for Obs {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.0
    }
}

struct Stream {
    scope: PaneScope,
    filters: ObserveFilters,
    cursor: ObserveCursor,
    encoded: String,
}

impl Stream {
    #[track_caller]
    fn poll(&self, obs: &Obs) -> ObserveAnswer {
        self.wait(obs, Duration::ZERO)
    }
    #[track_caller]
    fn wait(&self, obs: &Obs, timeout: Duration) -> ObserveAnswer {
        observe(
            &obs.state_root(),
            &self.scope,
            &self.filters,
            Some(&self.cursor),
            timeout,
        )
        .unwrap()
    }
    #[track_caller]
    fn advance(&mut self, answer: &ObserveAnswer) {
        let encoded = answer.cursor.as_deref().expect("cursor").to_owned();
        self.cursor = ObserveCursor::parse(&encoded, &self.scope, &self.filters).unwrap();
        self.encoded = encoded;
    }
    #[track_caller]
    fn assert_quiet(&self, obs: &Obs) {
        let quiet = self.poll(obs);
        assert_eq!(quiet.outcome, ObserveOutcome::Timeout);
        assert!(quiet.events.is_empty());
    }
}

impl Obs {
    fn codex() -> Self {
        Self(Fixture::started("codex", SESSION))
    }
    fn claude() -> Self {
        Self(Fixture::started("claude", SESSION))
    }
    fn prompt(&self, prompt: &str, at: u64) {
        self.hook("UserPromptSubmit", json!({"prompt": prompt}), at);
    }
    #[track_caller]
    fn baseline(&self, filters: ObserveFilters) -> Stream {
        let answer = self.observe_raw(&self.setup.scope(None), &filters, None);
        assert_eq!(answer.outcome, ObserveOutcome::Baseline);
        assert!(answer.events.is_empty());
        let encoded = answer.cursor.expect("baseline cursor");
        let cursor = ObserveCursor::parse(&encoded, &answer.scope, &filters).unwrap();
        Stream {
            scope: answer.scope,
            filters,
            cursor,
            encoded,
        }
    }
    #[track_caller]
    fn observe_raw(
        &self,
        scope: &PaneScope,
        filters: &ObserveFilters,
        cursor: Option<&ObserveCursor>,
    ) -> ObserveAnswer {
        observe(&self.state_root(), scope, filters, cursor, Duration::ZERO).unwrap()
    }
    fn edit_snapshot(&self, edit: impl FnOnce(&mut LifecycleSnapshot)) {
        let mut s: LifecycleSnapshot = self.read("lifecycle.json");
        edit(&mut s);
        atomic_replace(&self.file("lifecycle.json"), &json!(s)).unwrap();
    }
    fn edit_prompts(&self, edit: impl FnOnce(&mut LeadPrompts)) {
        let mut p: LeadPrompts = self.read("prompts.json");
        edit(&mut p);
        atomic_replace(&self.file("prompts.json"), &json!(p)).unwrap();
    }
    fn reduce_lead_obs(&self, id: String, source: &str, at: u64, unix: u64, body: ObservationBody) {
        let corr = NativeCorrelation {
            turn_id: Some("turn-a".into()),
            ..Default::default()
        };
        let obs = LifecycleObservation {
            observation_id: id,
            source_event: source.into(),
            source_version: None,
            observed_mono_ns: ns20(at),
            written_at_unix_ns: ns20(unix),
            actor: Actor::Lead,
            correlation: Some(corr),
            turn_end: None,
            body,
        };
        self.edit_snapshot(|s| {
            s.reduce(obs, None).unwrap();
        });
    }
    fn async_question(&self, call: &str, at: u64) {
        let mut p = json!({"tool_name": "request_user_input_async", "tool_use_id": call, "turn_id": "turn-a"});
        self.hook("PreToolUse", p.clone(), at);
        p["tool_response"] = json!("{\"accepted\":true}");
        self.hook("PostToolUse", p, at + 1);
    }
    fn async_answer(&self, call: &str, at: u64) {
        let id = json!(["request_user_input_async", call, 0]).to_string();
        let items = json!([{"answer": "yes", "question": "Which one?", "questionItemId": id}]);
        let prompt = format!(
            "<send_user_message_question_reply>\n{items}\n</send_user_message_question_reply>"
        );
        self.hook(
            "UserPromptSubmit",
            json!({"prompt": prompt, "turn_id": "turn-a"}),
            at,
        );
    }
    fn cli_scope(&self) -> Value {
        serde_json::to_value(self.setup.scope(None)).unwrap()
    }
    #[track_caller]
    fn cli(&self, args: &[&str], scope: &Value) -> Output {
        run_with_json(
            rust_command(self)
                .args(["observe", "--scope", "-"])
                .args(args),
            scope,
        )
    }
    #[track_caller]
    fn cli_ok(&self, args: &[&str], scope: &Value) -> Value {
        let out = self.cli(args, scope);
        assert!(out.status.success(), "{out:?}");
        stdout_json(&out)
    }
}

#[track_caller]
fn assert_unavailable_with_baseline(output: &Output, baseline: &Value) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let r = &baseline["result"];
    assert_fields(
        &stdout_json(output),
        json!({"result": {"outcome": "unavailable", "cursor": r["cursor"], "provider": "codex", "scope": r["scope"]}}),
    );
}

fn request_events(answer: &ObserveAnswer) -> Vec<Value> {
    answer
        .events
        .iter()
        .map(|e| json!({"event": e.event, "kind": e.kind, "request_kind": e.request_kind, "question_mode": e.question_mode, "tool_call_id": e.tool_call_id, "tool_name": e.tool_name, "question_index": e.question_index}))
        .collect()
}

#[test]
fn baseline_then_prompt_and_turn_end_arrive_once_in_a_chain() {
    let obs = Obs::codex();
    let mut stream = obs.baseline(filters());
    obs.prompt("go", 300);
    obs.stop(400);
    let answer = stream.poll(&obs);
    assert_fields(
        &answer,
        json!({
            "outcome": "events",
            "events": [
                {"event": "prompt", "kind": "prompt_submitted"},
                {"event": "turn_end", "kind": "response_finished", "source_event": "Stop"},
            ],
        }),
    );
    // The chain advances: the same events are not reported twice.
    stream.advance(&answer);
    stream.assert_quiet(&obs);
    // A cursor belongs to its filter set.
    let other = ObserveFilters {
        turn_end: true,
        ..ObserveFilters::default()
    };
    assert!(ObserveCursor::parse(&stream.encoded, &stream.scope, &other).is_err());
    assert!(ObserveCursor::parse("!!!", &stream.scope, &filters()).is_err());
}

#[test]
fn a_follower_produced_end_is_a_turn_end_like_any_other() {
    let obs = Obs::codex();
    let stream = obs.baseline(filters());
    obs.prompt("go", 300);
    // What the turn follower writes for an errored Codex end: an
    // attempt_outcome whose source is the rollout, stamped just after the
    // turn's last record rather than when it was published.
    let body = ObservationBody::AttemptOutcome {
        outcome: AttemptOutcome::Failed,
        error_category: None,
        error_code: Some("server_overloaded".into()),
    };
    obs.reduce_lead_obs(Uuid::new_v4().to_string(), "task_complete", 301, 900, body);
    let answer = stream.poll(&obs);
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    let end = answer
        .events
        .iter()
        .find(|e| e.event == "turn_end")
        .unwrap();
    let want = json!({"kind": "attempt_outcome", "source_event": "task_complete", "error_code": "server_overloaded"});
    assert_fields(end, want);
}

#[test]
fn an_answer_names_its_call_and_answers_the_call_filter() {
    let obs = Obs::codex();
    let stream = obs.baseline(filters());
    obs.async_question("call_q", 300);
    obs.async_answer("call_q", 400);
    let answer = stream.poll(&obs);
    let answered = answer
        .events
        .iter()
        .find(|e| e.event == "answer")
        .expect("answer");
    assert_fields(
        answered,
        json!({"tool_call_id": "call_q", "question_index": 0}),
    );
}

#[test]
fn an_answer_to_another_call_does_not_match_the_call_filter() {
    let obs = Obs::codex();
    let stream = obs.baseline(ObserveFilters {
        call: Some("call_other".into()),
        ..filters()
    });
    obs.async_answer("call_q", 300);
    assert!(stream.poll(&obs).events.iter().all(|e| e.event != "answer"));
}

#[test]
fn retention_past_the_cursor_is_a_gap_not_the_survivors() {
    let obs = Obs::codex();
    obs.prompt("go", 300);
    let stream = obs.baseline(filters());
    obs.edit_snapshot(|s| {
        s.pools.general.observations.clear();
        s.pools.general.retention_floor_mono_ns = Some(ns20(999));
    });
    let answer = stream.poll(&obs);
    assert_eq!(answer.outcome, ObserveOutcome::Gap);
    assert!(answer.cursor.is_none(), "a gap ends the cursor chain");
    assert!(!answer.outcome.complete());
}

#[test]
fn a_floor_that_moved_below_the_highest_stamp_is_still_a_gap() {
    // A late observation stamped below the cursor's newest can arrive
    // and be evicted while a newer one stays: the floor moved, so the
    // chain ends instead of returning the survivors as if complete.
    let obs = Obs::codex();
    obs.prompt("go", 300);
    let stream = obs.baseline(filters());
    obs.edit_snapshot(|s| s.pools.general.retention_floor_mono_ns = Some(ns20(200)));
    let answer = stream.poll(&obs);
    assert_eq!(answer.outcome, ObserveOutcome::Gap);
    assert!(answer.cursor.is_none());
}

#[test]
fn a_prompt_seen_only_in_the_prompt_record_is_not_reported_twice() {
    // lifecycle.json and prompts.json are not a transaction: one read can
    // see the prompt record name a prompt no pool holds yet, and a later
    // read finds it pooled. It is one prompt, reported once.
    let obs = Obs::codex();
    obs.prompt("first", 250);
    let mut stream = obs.baseline(filters());
    let id = Uuid::new_v4().to_string();
    obs.edit_prompts(|p| {
        p.latest = Some(PromptReference {
            observation_id: id.clone(),
            observed_mono_ns: ns20(300),
            written_at_unix_ns: ns20(300),
            turn_id: None,
        });
    });
    let answer = stream.poll(&obs);
    assert_eq!(
        answer
            .events
            .iter()
            .filter(|e| e.observation_id == id)
            .count(),
        1
    );
    // Now the pool holds it too.
    let body = ObservationBody::PromptSubmitted { input_source: None };
    obs.reduce_lead_obs(id.clone(), "UserPromptSubmit", 300, 300, body);
    stream.advance(&answer);
    assert!(
        stream
            .poll(&obs)
            .events
            .iter()
            .all(|e| e.observation_id != id)
    );
}

#[test]
fn a_replaced_binding_and_an_unreadable_lifecycle_are_their_own_outcomes() {
    let obs = Obs::codex();
    // A scope naming a binding that is not the current one.
    let wrong = obs.setup.scope(Some("d".repeat(64)));
    let answer = obs.observe_raw(&wrong, &filters(), None);
    assert_fields(
        &answer,
        json!({
            "outcome": "binding_replaced", "scope_relation": "binding_changed",
            "current_binding_id": binding_id("codex", SESSION, obs.launch_id()),
        }),
    );
    // A lifecycle file that cannot be used: unavailable, and the caller's
    // cursor is handed back unchanged to retry from.
    let stream = obs.baseline(filters());
    obs.write("lifecycle.json", "invalid");
    let answer = stream.poll(&obs);
    assert_fields(
        &answer,
        json!({"outcome": "unavailable", "cursor": stream.encoded}),
    );
}

#[test]
fn observe_cli_baseline_events_and_usage_errors() {
    let obs = Obs::codex();
    let scope = obs.cli_scope();
    let baseline = obs.cli_ok(&["--for", "turn_end"], &scope);
    assert_fields(
        &baseline,
        json!({"command": "observe", "result": {"outcome": "baseline"}}),
    );
    let cursor = baseline["result"]["cursor"].as_str().unwrap().to_owned();
    obs.stop(300);
    let answer = obs.cli_ok(&["--for", "turn_end", "--since", &cursor], &scope);
    assert_eq!(answer["result"]["outcome"], "events");
    assert_eq!(answer["result"]["events"][0]["kind"], "response_finished");
    for options in [
        // A turn_end cursor cannot be reused under all filters.
        &["--since", cursor.as_str()][..],
        &["--for", "turn_end", "--since", "!!!"],
        // --call requires answer among --for.
        &["--for", "prompt", "--call", "call_q"],
        &["--timeout-ms", "86400001"],
    ] {
        let out = obs.cli(options, &scope);
        assert_eq!(out.status.code(), Some(2), "{options:?}: {out:?}");
    }
}

#[test]
fn an_unavailable_resume_keeps_its_cursor_pinned_scope() {
    let obs = Obs::codex();
    let scope = obs.cli_scope();
    let baseline = obs.cli_ok(&[], &scope);
    let cursor = baseline["result"]["cursor"].as_str().unwrap();
    obs.write("lifecycle.json", "invalid");
    assert_unavailable_with_baseline(&obs.cli(&["--since", cursor], &scope), &baseline);
}

#[test]
fn an_unavailable_blocking_call_keeps_its_baseline_scope() {
    let obs = Obs::codex();
    let scope = obs.cli_scope();
    let baseline = obs.cli_ok(&[], &scope);
    let path = obs.file("lifecycle.json");
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        fs::write(path, "invalid").unwrap();
    });
    let out = obs.cli(&["--timeout-ms", "5000"], &scope);
    writer.join().unwrap();
    assert_unavailable_with_baseline(&out, &baseline);
}

#[test]
fn a_floor_moving_between_polls_is_a_gap_not_a_timeout() {
    let obs = Obs::codex();
    obs.prompt("go", 300);
    let stream = obs.baseline(filters());
    let path = obs.file("lifecycle.json");
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        let mut s: LifecycleSnapshot = read_json_file(&path);
        s.pools.general.retention_floor_mono_ns = Some(ns20(200));
        atomic_replace(&path, &json!(s)).unwrap();
    });
    let answer = stream.wait(&obs, Duration::from_secs(3));
    writer.join().unwrap();
    assert_eq!(answer.outcome, ObserveOutcome::Gap);
}

#[test]
fn an_absent_prompt_record_is_not_a_gap_when_it_never_existed() {
    let obs = Obs::codex();
    obs.prompt("go", 300);
    fs::remove_file(obs.file("prompts.json")).unwrap();
    assert_eq!(
        obs.baseline(filters()).poll(&obs).outcome,
        ObserveOutcome::Timeout
    );
}

#[test]
fn answers_missing_from_a_small_replacement_record_are_a_gap() {
    let obs = Obs::codex();
    let mut stream = obs.baseline(filters());
    obs.async_question("call_q", 300);
    obs.async_answer("call_q", 400);
    let answered = stream.poll(&obs);
    assert_eq!(answered.outcome, ObserveOutcome::Events);
    stream.advance(&answered);
    // The prompt record is replaced by one that no longer holds the
    // answer the chain already reported, at well under 64 answers.
    obs.edit_prompts(|p| p.answers.clear());
    assert_eq!(stream.poll(&obs).outcome, ObserveOutcome::Gap);
}

#[test]
fn a_replacement_is_named_even_when_its_records_are_unreadable() {
    let obs = Obs::codex();
    let stream = obs.baseline(filters());
    // The caller resumes with the scope it originally asked with —
    // unpinned — plus the cursor; the binding comes from the cursor.
    let unpinned = obs.setup.scope(None);
    // The launch's pointer now selects another binding, whose records
    // cannot be read: that must not hide the replacement.
    let replacement = "d".repeat(64);
    patch_json_file(&obs.launch_dir().join("current-binding.json"), |p| {
        p["binding_id"] = json!(replacement)
    });
    let other = obs.dir().parent().unwrap().join(&replacement);
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("lifecycle.json"), "invalid").unwrap();
    let answer = obs.observe_raw(&unpinned, &filters(), Some(&stream.cursor));
    assert_fields(
        &answer,
        json!({"outcome": "binding_replaced", "current_binding_id": replacement}),
    );
}

#[test]
fn a_blocking_observe_returns_the_event_it_waited_for() {
    let obs = Obs::codex();
    let mut stream = obs.baseline(filters());
    obs.stop(300);
    let answer = stream.wait(&obs, Duration::from_secs(5));
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    assert_eq!(answer.events.len(), 1);
    // And an empty wait times out as a complete answer.
    stream.advance(&answer);
    let started = std::time::Instant::now();
    let answer = stream.wait(&obs, Duration::from_millis(250));
    assert_eq!(answer.outcome, ObserveOutcome::Timeout);
    assert!(answer.outcome.complete() && started.elapsed() >= Duration::from_millis(250));
}

#[test]
fn each_request_for_the_user_is_a_request_event_and_nothing_else_is() {
    let obs = Obs::claude();
    let mut stream = obs.baseline(requests());
    obs.replay(
        300,
        json!([
        ["UserPromptSubmit", {"prompt": "go"}],
        ["PreToolUse", {"tool_name": "Bash", "tool_use_id": "call_bash"}],
        ["PermissionRequest", {"tool_name": "Bash", "tool_use_id": "call_bash"}],
        ["PermissionDenied", {"tool_name": "Bash", "tool_use_id": "denied-1", "permission_mode": "auto"}],
        ["PreToolUse", {"tool_name": "AskUserQuestion", "tool_use_id": "call_q"}],
        ["PostToolUse", {"tool_name": "AskUserQuestion", "tool_use_id": "call_q", "tool_response": "Blue"}],
        ["Notification", {"notification_type": "permission_prompt", "message": "needs permission"}],
        ["Elicitation", {"mcp_server_name": "server-a", "elicitation_id": "form-1", "mode": "form"}],
        ["ElicitationResult", {"mcp_server_name": "server-a", "elicitation_id": "form-1", "action": "accept"}],
    ]),
    );
    // Every observation that must not be a request is stored, so its absence
    // below is the rule's doing, not a missing observation.
    let stored = obs.json("lifecycle.json");
    let has = |kind, tool| {
        ["general", "requests"].iter().any(|p| {
            stored["pools"][p]["observations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["kind"] == kind && i["tool_name"].as_str().unwrap_or("") == tool)
        })
    };
    for (k, t) in [
        ("tool_preflight", "Bash"),
        ("automatic_denial", "Bash"),
        ("tool_result", "AskUserQuestion"),
        ("elicitation_action_selected", ""),
    ] {
        assert!(has(k, t), "({k}, {t}) not stored");
    }
    let answer = stream.poll(&obs);
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    // Only a tool call's own hooks name the call; the permission hook, the
    // notice and the elicitation do not, though this one was given an id.
    assert_eq!(
        request_events(&answer),
        [
            json!({"event": "request", "kind": "approval_requested", "request_kind": "approval", "question_mode": null, "tool_call_id": null, "tool_name": "Bash", "question_index": null}),
            json!({"event": "request", "kind": "tool_preflight", "request_kind": "question", "question_mode": "blocking", "tool_call_id": "call_q", "tool_name": "AskUserQuestion", "question_index": null}),
            json!({"event": "request", "kind": "notice", "request_kind": "notice", "question_mode": null, "tool_call_id": null, "tool_name": null, "question_index": null}),
            json!({"event": "request", "kind": "elicitation_requested", "request_kind": "elicitation", "question_mode": null, "tool_call_id": null, "tool_name": null, "question_index": null}),
        ]
    );
    // The chain advances past them.
    stream.advance(&answer);
    stream.assert_quiet(&obs);
}

#[test]
fn a_nonblocking_question_is_a_request_once_the_provider_accepted_it() {
    let obs = Obs::codex();
    let stream = obs.baseline(requests());
    obs.async_question("call_async", 300);
    obs.hook(
        "PreToolUse",
        json!({"tool_name": "request_permissions", "tool_use_id": "call_perm", "turn_id": "turn-a"}),
        302,
    );
    let answer = stream.poll(&obs);
    assert_eq!(answer.outcome, ObserveOutcome::Events);
    // The publication, not the preflight attempt, is the request.
    assert_eq!(
        request_events(&answer),
        [
            json!({"event": "request", "kind": "tool_result", "request_kind": "question", "question_mode": "nonblocking", "tool_call_id": "call_async", "tool_name": "request_user_input_async", "question_index": null}),
            json!({"event": "request", "kind": "tool_preflight", "request_kind": "permission", "question_mode": null, "tool_call_id": "call_perm", "tool_name": "request_permissions", "question_index": null}),
        ]
    );
}

#[test]
fn observe_cli_reports_a_request_only_when_named() {
    let obs = Obs::claude();
    let scope = obs.cli_scope();
    let cursor = |args: &[&str]| {
        obs.cli_ok(args, &scope)["result"]["cursor"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let req_cursor = cursor(&["--for", "request"]);
    let default_cursor = cursor(&[]);
    obs.hook("PermissionRequest", json!({"tool_name": "Bash"}), 300);
    let answer = obs.cli_ok(&["--for", "request", "--since", &req_cursor], &scope);
    assert_fields(&answer["result"], json!({"outcome": "events"}));
    assert_fields(
        &answer["result"]["events"][0],
        json!({"event": "request", "kind": "approval_requested", "request_kind": "approval"}),
    );
    // Without --for, a request is not among the waited-for events.
    let plain = obs.cli_ok(&["--since", &default_cursor], &scope);
    assert_eq!(plain["result"]["outcome"], "timeout", "{plain}");
}

#[test]
fn a_blocking_question_s_own_result_is_its_answer_unless_it_failed() {
    let obs = Obs::claude();
    let all_stream = obs.baseline(answers());
    let call_stream = obs.baseline(ObserveFilters {
        call: Some("call_q".into()),
        ..answers()
    });
    obs.replay(
        300,
        json!([
        ["PreToolUse", {"tool_name": "AskUserQuestion", "tool_use_id": "call_q"}],
        ["PostToolUse", {"tool_name": "AskUserQuestion", "tool_use_id": "call_q", "tool_response": "Blue"}],
        ["PostToolUse", {"tool_name": "AskUserQuestion", "tool_use_id": "call_other", "tool_response": "Green"}],
        ["PostToolUseFailure", {"tool_name": "AskUserQuestion", "tool_use_id": "call_f", "error": "denied"}],
        ["PostToolUse", {"tool_name": "AskUserQuestion", "tool_use_id": "call_i", "is_interrupt": true, "tool_response": ""}],
        ["PostToolUse", {"tool_name": "AskUserQuestion", "tool_response": "Red"}],
    ]),
    );
    let raw = obs.text("lifecycle.json");
    assert_eq!(raw.matches("\"tool_result\"").count(), 5, "{raw}");
    assert_eq!(
        request_events(&all_stream.poll(&obs)),
        [
            json!({"event": "answer", "kind": "tool_result", "request_kind": null, "question_mode": null, "tool_call_id": "call_q", "tool_name": null, "question_index": null}),
            json!({"event": "answer", "kind": "tool_result", "request_kind": null, "question_mode": null, "tool_call_id": "call_other", "tool_name": null, "question_index": null}),
        ]
    );
    let polled = call_stream.poll(&obs);
    let narrowed: Vec<_> = polled
        .events
        .iter()
        .map(|e| e.tool_call_id.as_deref())
        .collect();
    assert_eq!(narrowed, [Some("call_q")]);
}

#[test]
fn a_codex_blocking_question_s_result_is_its_answer_and_an_async_one_s_is_not() {
    let obs = Obs::codex();
    let stream = obs.baseline(answers());
    obs.replay(300, json!([
        ["PreToolUse", {"tool_name": "request_user_input", "tool_use_id": "call_block", "turn_id": "turn-a"}],
        ["PostToolUse", {"tool_name": "request_user_input", "tool_use_id": "call_block", "turn_id": "turn-a", "tool_response": "{}"}],
        ["PostToolUse", {"tool_name": "request_user_input_async", "tool_use_id": "call_async", "turn_id": "turn-a", "tool_response": "{\"accepted\":true}"}],
    ]));
    let answer = stream.poll(&obs);
    let calls: Vec<_> = answer
        .events
        .iter()
        .map(|e| (e.event.as_str(), e.kind.as_str(), e.tool_call_id.as_deref()))
        .collect();
    assert_eq!(calls, [("answer", "tool_result", Some("call_block"))]);
}
