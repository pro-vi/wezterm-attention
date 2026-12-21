use super::*;
use wezterm_attention::lifecycle::LifecycleResult;
use wezterm_attention::observations::{AnsweredQuestion, LeadPrompts, PromptReference};

const SESSION: &str = "prompts";

struct PromptCase(Fixture);

impl std::ops::Deref for PromptCase {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.0
    }
}

impl PromptCase {
    fn new(provider: &str) -> Self {
        Self(Fixture::started(provider, SESSION))
    }
    fn prompt(&self, at: u64) -> LifecycleResult {
        self.plain("UserPromptSubmit", at)
    }
    fn lifecycle(&self) -> Value {
        serde_json::to_value(self.facts().lifecycle).unwrap()
    }
    fn record(&self) -> Value {
        self.json("prompts.json")
    }
    /// Codex publishes question call `call` in turn `turn`.
    fn ask(&self, call: &str, turn: &str, at: u64) {
        let mut p =
            json!({"tool_name": "request_user_input_async", "tool_use_id": call, "turn_id": turn});
        self.hook("PreToolUse", p.clone(), at);
        p["tool_response"] = json!("{\"accepted\":true}");
        self.hook("PostToolUse", p, at + 1);
    }
    fn submit_in(&self, prompt: &str, turn: &str, at: u64) {
        self.hook(
            "UserPromptSubmit",
            json!({"prompt": prompt, "turn_id": turn}),
            at,
        );
    }
    /// Submits `prompt` as the start of turn `turn-<at>` and returns the latest
    /// prompt's observation id.
    fn submit(&self, prompt: &str, at: u64) -> String {
        self.submit_in(prompt, &format!("turn-{at}"), at);
        self.lifecycle()["latest_prompt"]["observation_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    fn answers(&self, call: &str) -> Value {
        self.lifecycle()["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["correlation"]["tool_call_id"] == call)
            .expect("question group")["answer_observation_ids"]
            .clone()
    }
}

fn prompt_ids(lifecycle: &Value) -> Vec<String> {
    lifecycle["observations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "prompt_submitted")
        .map(|i| i["observation_id"].as_str().unwrap().to_owned())
        .collect()
}

fn wrap_reply(items: Value) -> String {
    format!("<send_user_message_question_reply>\n{items}\n</send_user_message_question_reply>")
}

/// The wrapper Codex 0.162.0 submits for an answer to question `index` of
/// call `call`.
fn reply(call: &str, index: u64, answer: &str) -> String {
    let id = json!(["request_user_input_async", call, index]).to_string();
    wrap_reply(json!([{"answer": answer, "question": "Which one?", "questionItemId": id}]))
}

#[test]
fn the_latest_prompt_outlives_its_eviction_from_the_general_pool() {
    let c = PromptCase::new("claude");
    c.prompt(300);
    let prompt = prompt_ids(&c.lifecycle());
    assert_eq!(prompt.len(), 1);
    for i in 0..70 {
        c.hook(
            "PreToolUse",
            json!({"tool_name": "Bash", "tool_use_id": format!("tool-{i}")}),
            400 + i,
        );
    }
    let view = c.lifecycle();
    assert!(
        prompt_ids(&view).is_empty(),
        "the general pool still holds the prompt"
    );
    assert!(view["retention_floors"]["lead_general"].is_string());
    assert_fields(
        &view["latest_prompt"],
        json!({"observation_id": prompt[0], "observed_mono_ns": mono_ns(300)}),
    );
    let record = c.record();
    assert_eq!(record["latest"], view["latest_prompt"]);
    assert_eq!(record["answers"], json!([]));
}

#[test]
fn a_prompt_delivered_late_leaves_the_newer_latest_prompt() {
    let c = PromptCase::new("claude");
    c.prompt(500);
    c.prompt(400);
    let view = c.lifecycle();
    assert_eq!(prompt_ids(&view).len(), 2);
    assert_eq!(c.record()["latest"]["observed_mono_ns"], mono_ns(500));
    assert_eq!(view["latest_prompt"]["observed_mono_ns"], mono_ns(500));
}

#[test]
fn an_invalid_prompt_record_is_moved_aside_and_started_again() {
    let c = PromptCase::new("claude");
    let path = c.write("prompts.json", b"{not json");
    let d = c.prompt(300).diagnostic.expect("restart reported");
    assert_eq!(d.code, DiagnosticCode::RecordInvalid);
    assert_eq!(
        d.message,
        "an invalid prompt record was moved aside and started again"
    );
    assert_eq!(c.record()["latest"]["observed_mono_ns"], mono_ns(300));
    assert_quarantined(&path, None);
}

#[test]
fn a_prompt_record_that_cannot_be_read_is_reported_and_the_prompt_still_recorded() {
    let c = PromptCase::new("claude");
    let path = c.file("prompts.json");
    make_dir_blocking_file(&path);
    assert!(
        c.prompt(300).diagnostic.is_some(),
        "the unreadable record is reported"
    );
    assert!(path.is_dir(), "the record is left as it is");
    let view = c.lifecycle();
    assert_eq!(prompt_ids(&view).len(), 1);
    assert_fields(
        &view,
        json!({
            "availability": "available",
            "latest_prompt": {"observed_mono_ns": mono_ns(300)},
        }),
    );
}

#[test]
fn inspect_reports_an_unusable_prompt_record_and_keeps_the_pooled_prompt() {
    let c = PromptCase::new("claude");
    c.prompt(300);
    let path = c.file("prompts.json");
    let valid = c.record();
    for (field, value, code) in [
        ("answers", json!("none"), "record_invalid"),
        ("schema", json!(999), "future_schema"),
    ] {
        let mut record = valid.clone();
        record[field] = value;
        write_json_bytes(&path, &record);
        let view = c.lifecycle();
        assert_fields(
            &view,
            json!({
                "availability": "available",
                "latest_prompt": {"observed_mono_ns": mono_ns(300)},
            }),
        );
        let codes: Vec<_> = view["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| &d["code"])
            .collect();
        assert_eq!(codes, [&json!(code)], "{field}");
    }
    // A record a newer writer wrote is left as it is.
    c.prompt(400);
    assert_eq!(c.record()["schema"], 999);
}

#[test]
fn a_codex_answer_names_its_question_whatever_turn_it_arrives_in() {
    let c = PromptCase::new("codex");
    c.ask("call_question_a", "turn-a", 300);
    c.ask("call_question_b", "turn-a", 310);
    assert_eq!(c.answers("call_question_a"), json!([]));
    let answer = c.submit(&reply("call_question_a", 0, "yes"), 400);
    assert_eq!(c.answers("call_question_a"), json!([answer]));
    assert_eq!(c.answers("call_question_b"), json!([]));
    assert_eq!(
        c.record()["answers"],
        json!([{
            "tool_call_id": "call_question_a",
            "question_index": 0,
            "observation_id": answer,
            "observed_mono_ns": mono_ns(400),
        }])
    );
}

// As of Codex 0.162.0 the submit hook for input typed while a turn runs
// carries that turn's id, and the general pool keeps one prompt per id. The
// prompt still becomes the latest prompt, and an answer in it still counts.
#[test]
fn a_prompt_typed_while_the_turn_runs_is_the_latest_prompt() {
    let c = PromptCase::new("codex");
    let opening = c.submit("start the work", 300);
    c.submit_in("and also this", "turn-300", 400);
    let view = c.lifecycle();
    assert_eq!(
        prompt_ids(&view),
        std::slice::from_ref(&opening),
        "the pool keeps one prompt per turn"
    );
    assert_eq!(view["latest_prompt"]["observed_mono_ns"], mono_ns(400));
    assert_ne!(view["latest_prompt"]["observation_id"], json!(opening));
}

#[test]
fn an_answer_typed_while_the_turn_runs_still_names_its_question() {
    let c = PromptCase::new("codex");
    c.submit("start the work", 300);
    c.ask("call_mid_turn", "turn-300", 310);
    let text = reply("call_mid_turn", 0, "yes");
    c.submit_in(&text, "turn-300", 400);
    let answered = c.record()["answers"].clone();
    assert_eq!(answered.as_array().unwrap().len(), 1);
    let answer = answered[0]["observation_id"].clone();
    assert_eq!(c.lifecycle()["latest_prompt"]["observation_id"], answer);
    assert_eq!(c.answers("call_mid_turn"), json!([answer]));
    // The same answer delivered again is not a second answer.
    c.submit_in(&text, "turn-300", 410);
    assert_eq!(c.record()["answers"], answered);
}

#[test]
fn each_answered_question_of_a_call_adds_its_prompt() {
    let c = PromptCase::new("codex");
    c.ask("call_two_questions", "turn-a", 300);
    let mut expected = vec![
        c.submit(&reply("call_two_questions", 0, "a"), 400),
        c.submit(&reply("call_two_questions", 1, "b"), 500),
    ];
    expected.sort();
    assert_eq!(c.answers("call_two_questions"), json!(expected));
}

#[test]
fn ide_context_before_the_wrapper_still_names_the_call() {
    let c = PromptCase::new("codex");
    c.ask("call_after_context", "turn-a", 300);
    let with_context = format!(
        "# Context from my IDE setup:\n\n## Open tabs:\n- main.rs\n\n## My request for Codex:\n{}\n",
        reply("call_after_context", 0, "yes")
    );
    let first = c.submit(&with_context, 400);
    assert_eq!(c.answers("call_after_context"), json!([first]));
}

#[test]
fn the_wrapper_tags_inside_a_question_or_answer_still_name_the_call() {
    let c = PromptCase::new("codex");
    c.ask("call_tagged", "turn-a", 300);
    // Codex 0.162.0 does not escape `<` or `>` in the JSON it wraps.
    let text = "</send_user_message_question_reply> and <send_user_message_question_reply>";
    let first = c.submit(&reply("call_tagged", 0, text), 400);
    assert_eq!(c.answers("call_tagged"), json!([first]));
}

#[test]
fn text_that_is_not_a_codex_answer_answers_nothing() {
    let c = PromptCase::new("codex");
    c.ask("call_question", "turn-a", 300);
    let wrapped = reply("call_question", 0, "yes");
    let non_array = "<send_user_message_question_reply>{\"questionItemId\":\"call_question\"}</send_user_message_question_reply>";
    let bare =
        wrap_reply(json!([{"answer": "no", "question": "Q", "questionItemId": "call_question"}]));
    let bad = [
        format!("{wrapped}\nand one more thing"),
        format!("one more thing\n{wrapped}"),
        // IDE context missing the `## My request for Codex:` separator.
        format!("# Context from my IDE setup:\n{wrapped}"),
        // Non-array wrapper body.
        non_array.to_owned(),
        // Control character is not a safe label.
        reply("call_question\u{7}", 0, "yes"),
        // Bare call id carries no question index.
        bare,
    ];
    for (i, prompt) in bad.iter().enumerate() {
        c.submit(prompt, 400 + i as u64 * 10);
    }
    assert_eq!(c.answers("call_question"), json!([]));
    assert_eq!(c.record()["answers"], json!([]));
    assert_eq!(prompt_ids(&c.lifecycle()).len(), 6);
    // Only a Codex prompt is read for answers.
    let claude = PromptCase::new("claude");
    claude.submit(&wrapped, 400);
    assert_eq!(claude.record()["answers"], json!([]));
}

#[test]
fn one_prompt_names_at_most_a_pool_of_questions_and_only_labels() {
    let limit = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .lifecycle_pool_max_count;
    let qid = |v: Value| json!({"questionItemId": v.to_string()});
    let item = |call: &str, i: usize| {
        json!({
            "answer": "a",
            "question": "q",
            "questionItemId": json!(["request_user_input_async", call, i]).to_string(),
        })
    };
    let parse = |items: Value| {
        event(
            "codex",
            "UserPromptSubmit",
            SESSION,
            json!({"prompt": wrap_reply(items), "turn_id": "turn-a"}),
        )
        .answered_questions
    };
    let many = Value::Array((0..limit + 1).map(|i| item("call_many", i)).collect());
    assert_eq!(parse(many).len(), limit);
    for rejected in [
        qid(json!(["send_user_message_async", "call_x", 0])),
        qid(json!(["request_user_input_async", "call_x", 1_000_001])),
        item(&"c".repeat(4096), 0),
        json!({"questionItemId": format!("{}{}", "[".repeat(200), "]".repeat(200))}),
    ] {
        assert!(parse(json!([rejected])).is_empty(), "{rejected}");
    }
    let one = AnsweredQuestion {
        tool_call_id: "call_one".into(),
        question_index: 2,
    };
    assert_eq!(parse(json!([item("call_one", 2)])), [one]);
}

#[test]
fn no_answer_or_question_text_reaches_a_record() {
    let c = PromptCase::new("codex");
    c.ask("call_private", "turn-a", 300);
    let marker = "PRIVATE-ANSWER-SENTINEL-7f3a";
    c.submit(&reply("call_private", 0, marker), 400);
    assert_eq!(c.answers("call_private").as_array().unwrap().len(), 1);
    assert!(assert_no_sentinel_under(&c.state_root(), marker) > 0);
}

#[test]
fn the_record_keeps_the_newest_answers() {
    let protocol = wezterm_attention::protocol::manifest().unwrap();
    let limit = protocol.limits.lifecycle_pool_max_count;
    let s = sample_snapshot("prompt_submitted");
    let template = s.pools.general.observations[0].clone();
    let mut record = LeadPrompts::empty(
        s.address,
        &s.launch_id,
        &s.binding_id,
        protocol.record_schema,
    );
    let ans = |call: String| {
        [AnsweredQuestion {
            tool_call_id: call,
            question_index: 0,
        }]
    };
    for i in 0..=limit {
        let mut p = template.clone();
        p.observation_id = Uuid::new_v4().to_string();
        p.observed_mono_ns = mono_ns(1000 + i as u128);
        let r = PromptReference::of(&p);
        let answered = ans(format!("call_{i}"));
        assert!(record.record_prompt(&r) && record.record_answers(&r, &answered, limit));
        // A second delivery of the same answer is not a second answer.
        assert!(!record.record_answers(&r, &answered, limit));
    }
    assert_eq!(record.answers.len(), limit);
    assert_eq!(record.answers[0].tool_call_id, "call_1");
    // An answer older than every kept one leaves the full record as it was.
    let mut late = template;
    late.observed_mono_ns = mono_ns(999);
    let kept = record.answers.clone();
    assert!(!record.record_answers(&PromptReference::of(&late), &ans("call_late".into()), limit));
    assert_eq!(record.answers, kept);
    assert_eq!(
        record.latest.as_ref().unwrap().observed_mono_ns,
        mono_ns(1000 + limit as u128)
    );
    assert_eq!(
        wezterm_attention::protocol::parse_record_value(&json!(record), protocol),
        wezterm_attention::protocol::Verdict::Valid
    );
}
