use super::*;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;
use wezterm_attention::consumer::{self, DeliveryEffect, DeliveryStage};
use wezterm_attention::hook_content::HookContent::{self, NotRequested};
use wezterm_attention::lifecycle::outcome::Persistence;
use wezterm_attention::lifecycle::{HookOutcome, apply_provider_event_with_outcome};

const SESSION: &str = "consumer-session";
const STRICT_CONSUMER: &[&str] = &["--consumer-timeout-ms", "10000", "--strict"];

fn bound(provider: &str) -> Fixture {
    Fixture::started(provider, SESSION)
}

fn hook(
    setup: &Setup,
    provider: &str,
    payload: &Value,
    consumers: &[PathBuf],
    extra: &[&str],
) -> Output {
    let name = payload["hook_event_name"].as_str().unwrap();
    let mut cmd = rust_command(setup);
    cmd.args(["hooks", "event", provider, name, "--debug"]);
    for c in consumers {
        cmd.arg("--consumer").arg(c);
    }
    run_with_json(cmd.args(extra), payload)
}

fn delivery(
    outcome: &HookOutcome,
    reply: HookContent,
    prompt: HookContent,
) -> Result<Value, consumer::NotDispatchedReason> {
    consumer::delivery_bytes(outcome, reply, prompt)
        .map(|b| serde_json::from_slice(&b).expect("delivery JSON"))
}

fn maximum_json_bytes() -> usize {
    wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .max_json_bytes
}

fn avail(status: &str) -> Value {
    json!({"availability": status})
}

fn large_content(len: usize) -> HookContent {
    HookContent::Available {
        text: "x".repeat(len),
    }
}

#[track_caller]
fn bounded_delivery(outcome: &HookOutcome, reply: HookContent, prompt: HookContent) -> Value {
    let bytes = consumer::delivery_bytes(outcome, reply, prompt).unwrap();
    assert!(bytes.len() <= maximum_json_bytes());
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn admitted_content_is_transient_scoped_and_runs_after_locks_release() {
    let sentinel = "SYNTHETIC-CONTENT-ONLY";
    let text = "SYNTHETIC-CONTENT-ONLY\nUnicode 中文 🧪\n";
    let check = |name: &str, field: &str, content: &str, other: &str, flag: &str| {
        for provider in ["claude", "codex"] {
            let fx = bound(provider);
            let sink = fx._scratch.0.join("delivery.json");
            let script = format!(
                "set -e\n/bin/cat > '{}'\n'{}' mark thinking --json >/dev/null\nprintf 'CHILD-OUTPUT-MUST-NOT-LEAK'\nprintf 'CHILD-ERROR-MUST-NOT-LEAK' >&2",
                sink.display(),
                env!("CARGO_BIN_EXE_attention")
            );
            let consumer = fx.write_executable("consumer", &script);
            let body = json!({"hook_event_name": name, "session_id": SESSION, field: text});
            let flags = [flag, "--consumer-timeout-ms", "10000", "--strict"];
            let out = hook(&fx, provider, &body, &[consumer], &flags);
            assert_output_ok(&out);
            assert!(out.stdout.is_empty());
            let diag = String::from_utf8(out.stderr).unwrap();
            for bad in [sentinel, "CHILD-OUTPUT", "CHILD-ERROR"] {
                assert!(!diag.contains(bad), "{bad} leaked");
            }
            let delivered = json_record(&sink);
            let bid = binding_id(provider, SESSION, fx.launch_id());
            assert_fields(
                &delivered,
                json!({
                    content: {"availability": "available", "text": text},
                    other: {"availability": "not_requested"},
                    "scope": {"launch_id": fx.launch_id(), "target": {"binding_id": bid}},
                    "persistence": {"native_state": "confirmed", "activity": "confirmed", "lifecycle": "confirmed"},
                }),
            );
            assert!(
                delivered.get("observation_id").is_some() && delivered.get("correlation").is_none()
            );
            assert_no_sentinel_under(&fx.state_root(), sentinel);
            let report: Value = serde_json::from_str(&diag).unwrap();
            assert_fields(
                &report["result"]["consumers"][0],
                json!({"stage": "completed", "effect": "possible"}),
            );
        }
    };
    check(
        "Stop",
        "last_assistant_message",
        "reply",
        "prompt",
        "--include-reply",
    );
    check(
        "UserPromptSubmit",
        "prompt",
        "prompt",
        "reply",
        "--include-prompt",
    );
}

#[test]
fn consumer_startup_and_exit_failures_preserve_facts_and_continue() {
    let fx = bound("claude");
    let missing = fx._scratch.0.join("missing");
    let denied = fx.write_executable("denied", "exit 0");
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o600)).unwrap();
    let invalid = fx.write_executable("invalid", "");
    fs::write(&invalid, "invalid executable bytes").unwrap();
    let interp = fx.write_executable("interpreter", "");
    fs::write(&interp, "#!/nonexistent-synthetic-interpreter\n").unwrap();
    let failed = fx.write_executable("failed", "/bin/cat >/dev/null\nexit 7");
    let sink = fx._scratch.0.join("sink");
    let ok = fx.write_executable("successful", &format!("/bin/cat > '{}'", sink.display()));
    let body = json!({"hook_event_name": "Stop", "session_id": SESSION});
    let out = hook(
        &fx,
        "claude",
        &body,
        &[missing, denied, invalid, interp, failed, ok],
        STRICT_CONSUMER,
    );
    assert_eq!(out.status.code(), Some(1));
    let report = stderr_json(&out);
    let outcomes = report["result"]["consumers"].as_array().unwrap();
    for outcome in &outcomes[..4] {
        assert_fields(outcome, json!({"stage": "not_started", "effect": "none"}));
        assert!(outcome.get("exit_code").is_none());
    }
    assert_fields(&outcomes[4], json!({"stage": "failed", "exit_code": 7}));
    assert_eq!(outcomes[5]["stage"], "completed");
    assert_eq!(report["result"]["persistence"]["lifecycle"], "confirmed");
    assert!(sink.exists() && fx.has("lifecycle.json"));
}

#[test]
fn consumer_deadline_covers_blocked_stdin_and_child_exit() {
    let setup = Setup::new();
    let payload = vec![b'x'; 1024 * 1024];
    let never_reads = setup.write_executable("never-reads", "exec /bin/sleep 5");
    let started = Instant::now();
    let out = consumer::dispatch(
        never_reads.to_str().unwrap(),
        &payload,
        Duration::from_millis(60),
    );
    assert_eq!(
        (out.stage, out.effect, out.exit_code),
        (DeliveryStage::TimedOut, DeliveryEffect::Possible, None)
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    let closes = setup.write_executable("closed-stdin", "exec 0<&-\nexec /bin/sleep 60");
    let out = consumer::dispatch(closes.to_str().unwrap(), &payload, Duration::from_secs(10));
    assert_eq!(
        (out.stage, out.effect),
        (DeliveryStage::StdinFailed, DeliveryEffect::Possible)
    );
}

#[test]
fn reply_availability_and_optionality_are_exact() {
    use wezterm_attention::providers::reply_content;
    let fx = bound("codex");
    let ev = fx.ev("Stop", json!({}));
    let outcome = fx.outcome("Stop", json!({}), 300);
    let check = |val: Option<Value>, req: bool, expected: Value| {
        let body = val.map_or_else(|| json!({}), |v| json!({"last_assistant_message": v}));
        let reply = reply_content(&ev, &body, req);
        let got = &delivery(&outcome, reply, NotRequested).unwrap()["reply"];
        assert_eq!(got, &expected, "{body}");
    };
    check(Some(json!("hidden")), false, avail("not_requested"));
    check(None, true, avail("absent"));
    // Codex declares the field nullable and sends null for a turn that
    // ended without final text, which is a normal turn, not bad input.
    check(Some(Value::Null), true, avail("absent"));
    check(Some(json!(3)), true, avail("invalid"));
    let empty_ok = json!({"availability": "available", "text": ""});
    check(Some(json!("")), true, empty_ok);
    let max = maximum_json_bytes();
    let big = bounded_delivery(&outcome, large_content(max), NotRequested);
    assert_eq!(big["reply"], avail("too_large"));
    let pi = event("pi", "agent_settled", "p", json!({}));
    let body = json!({"last_assistant_message": "not supported"});
    assert_eq!(json!(reply_content(&pi, &body, true)), avail("unsupported"));
}

#[test]
fn prompt_availability_and_independent_requests_are_exact() {
    use wezterm_attention::providers::{prompt_content, reply_content};
    let fx = bound("codex");
    let submit = fx.ev("UserPromptSubmit", json!({}));
    let outcome = fx.outcome("UserPromptSubmit", json!({}), 300);
    let check = |val: Option<Value>, req: bool, expected: Value| {
        let body = val.map_or_else(|| json!({}), |v| json!({"prompt": v}));
        let r = reply_content(&submit, &body, true);
        let d = delivery(&outcome, r, prompt_content(&submit, &body, req)).unwrap();
        assert_eq!(d["prompt"], expected, "requested={req}, payload={body}");
        assert_eq!(d["reply"], avail("unsupported"));
    };
    check(Some(json!("hidden")), false, avail("not_requested"));
    check(None, true, avail("absent"));
    for bad in [json!(null), json!(3), json!(false), json!([]), json!({})] {
        check(Some(bad), true, avail("invalid"));
    }
    let empty_ok = json!({"availability": "available", "text": ""});
    check(Some(json!("")), true, empty_ok);
    let pjson = |ev: &ProviderEvent, body: Value, req| json!(prompt_content(ev, &body, req));
    let unsupported = json!([
        ["claude", "Stop", {}],
        ["codex", "PreToolUse", {"tool_name": "Read"}],
        ["claude", "UserPromptSubmit", {"agent_id": "child"}],
        ["codex", "UserPromptSubmit", {"agent_id": "child"}],
        ["pi", "input", {"source": "interactive"}],
    ]);
    for row in unsupported.as_array().unwrap() {
        let ev = event(
            row[0].as_str().unwrap(),
            row[1].as_str().unwrap(),
            SESSION,
            row[2].clone(),
        );
        assert_eq!(
            pjson(&ev, json!({"prompt": "not supported"}), true),
            avail("unsupported")
        );
        assert_eq!(pjson(&ev, json!({}), false), avail("not_requested"));
    }
    let max = maximum_json_bytes();
    assert_eq!(
        pjson(&submit, json!({"prompt": "x".repeat(max + 1)}), true),
        avail("too_large")
    );
    let check_large = |r, p, r_st, p_st| {
        let d = bounded_delivery(&outcome, r, p);
        assert_fields(&d, json!({"reply": avail(r_st), "prompt": avail(p_st)}));
    };
    let lc = || large_content(max);
    check_large(HookContent::Unsupported, lc(), "unsupported", "too_large");
    check_large(lc(), NotRequested, "too_large", "not_requested");
    let big_y = HookContent::Available {
        text: "y".repeat(max),
    };
    check_large(lc(), big_y, "too_large", "too_large");
    let mut oversized = outcome;
    let persistence = oversized.persistence.clone();
    for i in 0..3 {
        for v in [Persistence::Rejected, Persistence::Unconfirmed] {
            oversized.persistence = persistence.clone();
            let slot = match i {
                0 => &mut oversized.persistence.native_state,
                1 => &mut oversized.persistence.activity,
                _ => &mut oversized.persistence.lifecycle,
            };
            *slot = v;
            let blocked = HookContent::Available {
                text: "SYNTHETIC-BLOCKED".into(),
            };
            assert!(consumer::delivery_bytes(&oversized, NotRequested, blocked).is_err());
        }
    }
    oversized.persistence = persistence;
    oversized.admission.as_mut().unwrap().source_event = "x".repeat(max);
    assert!(matches!(
        consumer::delivery_bytes(&oversized, NotRequested, HookContent::Absent),
        Err(consumer::NotDispatchedReason::EnvelopeTooLarge)
    ));
}

#[test]
fn prompt_cli_opt_in_limits_and_rejection_do_not_leak_content() {
    let fx = bound("claude");
    let sink = fx._scratch.0.join("prompt.json");
    let consumer = fx.write_executable("prompt-sink", &format!("/bin/cat > '{}'", sink.display()));
    let sentinel = "SYNTHETIC-PROMPT-SENTINEL";
    let input =
        json!({"hook_event_name": "UserPromptSubmit", "session_id": SESSION, "prompt": sentinel});
    let send = |f: &Fixture, body: &Value, flags: &[&str]| {
        let mut args = STRICT_CONSUMER.to_vec();
        args.extend_from_slice(flags);
        hook(f, "claude", body, std::slice::from_ref(&consumer), &args)
    };
    let check_flags = |flags: &[&str], expected: Value| {
        let out = send(&fx, &input, flags);
        assert!(out.status.success() && out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains(sentinel));
        assert_eq!(json_record(&sink)["prompt"], expected);
        fs::remove_file(&sink).unwrap();
    };
    check_flags(&[], avail("not_requested"));
    check_flags(&["--include-reply"], avail("not_requested"));
    let both = ["--include-prompt", "--include-reply"];
    check_flags(
        &both,
        json!({"availability": "available", "text": sentinel}),
    );
    let max = maximum_json_bytes();
    let mut large = input.clone();
    // Native JSON fits, but the admitted scope/persistence envelope does not.
    large["prompt"] = json!("x".repeat(max - 200));
    assert!(serde_json::to_vec(&large).unwrap().len() < max);
    assert!(send(&fx, &large, &both).status.success());
    let exp = json!({"prompt": avail("too_large"), "reply": avail("unsupported")});
    assert_fields(&json_record(&sink), exp);
    fs::remove_file(&sink).unwrap();
    large["prompt"] = json!("x".repeat(max));
    assert!(!send(&fx, &large, &both).status.success() && !sink.exists());
    // A lifecycle file a newer writer wrote is refused, never overwritten.
    fx.write("lifecycle.json", r#"{"schema":99}"#);
    let out = send(&fx, &input, &both);
    assert!(!out.status.success() && !sink.exists());
    assert!(!String::from_utf8_lossy(&out.stderr).contains(sentinel));
    assert_no_sentinel_under(&fx.state_root(), sentinel);
    // Distinguishable chunks expose a skipped or repeated short write.
    let fresh = bound("claude");
    large["prompt"] = json!((0..max / 16).map(|i| i.to_string()).collect::<String>());
    assert!(send(&fresh, &large, &both).status.success());
    assert_eq!(json_record(&sink)["prompt"]["text"], large["prompt"]);
}

#[test]
fn rejected_and_partial_native_application_never_dispatch() {
    let fx = bound("claude");
    // A lifecycle file a newer writer wrote is refused, never overwritten.
    fx.write("lifecycle.json", r#"{"schema":99}"#);
    let ev = fx.ev("Stop", json!({}));
    let outcome = fx.outcome("Stop", json!({}), 300);
    assert_eq!(outcome.persistence.native_state, Persistence::Confirmed);
    assert_eq!(outcome.persistence.activity, Persistence::Confirmed);
    assert_eq!(outcome.persistence.lifecycle, Persistence::Rejected);
    assert!(consumer::delivery_bytes(&outcome, NotRequested, NotRequested).is_err());
    let stale = fx.with_launch_id(Uuid::new_v4().to_string());
    let mut legacy = fx.env.clone();
    legacy.remove("WEZTERM_ATTENTION_LAUNCH_ID");
    for (env, at) in [(&stale, 400), (&legacy, 500)] {
        let out = apply_provider_event_with_outcome(&ev, env, &ns20(at), &fx.ports());
        assert!(out.admission.is_none());
    }
}

// An invalid lifecycle file, or one naming another provider, is moved aside
// and started again, so it does not keep consumers from the events after it.
// The new file's floors say that earlier evidence was evicted.
#[test]
fn an_invalid_lifecycle_file_is_started_again_and_its_event_delivered() {
    for case in ["corrupt", "foreign"] {
        let fx = bound("claude");
        let content = if case == "corrupt" {
            b"invalid".to_vec()
        } else {
            fx.hook(
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "tool-1"}),
                300,
            );
            let mut snap = fx.json("lifecycle.json");
            snap["provider"] = json!("codex");
            snap["pools"] =
                json!({"requests": {"observations": []}, "general": {"observations": []}});
            serde_json::to_vec(&snap).unwrap()
        };
        let path = fx.write("lifecycle.json", &content);
        let outcome = fx.outcome("Stop", json!({}), 400);
        assert_eq!(
            outcome.persistence.lifecycle,
            Persistence::Confirmed,
            "{case}"
        );
        assert!(
            consumer::delivery_bytes(&outcome, NotRequested, NotRequested).is_ok(),
            "{case}"
        );
        let d = outcome
            .result
            .as_ref()
            .unwrap()
            .diagnostic
            .as_ref()
            .unwrap();
        assert_eq!(d.code.as_str(), "record_invalid", "{case}");
        let msg = "an invalid lifecycle snapshot was moved aside and started again";
        assert_eq!(d.message, msg, "{case}");
        assert_quarantined(&path, Some(&content));
        let snap = fx.json("lifecycle.json");
        let floor = ns20(399);
        assert_fields(
            &snap,
            json!({"provider": "claude", "pools": {"requests": {"retention_floor_mono_ns": floor}, "general": {"retention_floor_mono_ns": floor}}}),
        );
        let obs: usize = ["requests", "general"]
            .iter()
            .map(|p| snap["pools"][p]["observations"].as_array().unwrap().len())
            .sum();
        assert_eq!(obs, 1, "{case}");
    }
}

#[test]
fn non_lifecycle_mutations_have_explicit_native_persistence() {
    for (provider, name, patch) in [
        ("claude", "SessionStart", json!({"source": "startup"})),
        ("claude", "SessionEnd", json!({"reason": "other"})),
        ("pi", "bus", json!({"state": "review"})),
        ("pi", "bus", json!({"state": "clear"})),
    ] {
        let fx = bound(provider);
        let outcome = fx.outcome(name, patch, 300);
        assert_eq!(
            outcome.persistence.native_state,
            Persistence::Confirmed,
            "{provider}/{name}"
        );
        assert_eq!(
            outcome.persistence.lifecycle,
            Persistence::NotRequested,
            "{provider}/{name}"
        );
        assert!(
            delivery(&outcome, NotRequested, NotRequested)
                .unwrap()
                .get("observation_id")
                .is_none()
        );
    }
}

#[test]
fn delivery_retains_admitted_identity_after_rotation_and_duplicates_are_distinct() {
    let mut fx = bound("claude");
    let outcome = fx.outcome("UserPromptSubmit", json!({}), 300);
    let old = fx.launch_id().to_owned();
    fx.env = fx.with_launch_id(Uuid::new_v4().to_string());
    fx.clock.monotonic = "00000000000000000400";
    fx.claim();
    let prompt = HookContent::Available {
        text: "SYNTHETIC-ROTATED".into(),
    };
    let a = delivery(&outcome, NotRequested, prompt).unwrap();
    let b = delivery(&outcome, NotRequested, NotRequested).unwrap();
    assert_fields(
        &a,
        json!({"scope": {"launch_id": old}, "prompt": {"text": "SYNTHETIC-ROTATED"}}),
    );
    assert_ne!(a["delivery_id"], b["delivery_id"]);
}

#[test]
fn delivery_names_the_session_file_the_callback_named() {
    for (provider, name, patch, expected) in [
        ("claude", "Stop", json!({}), Some("/tmp/session.jsonl")),
        // As of Codex 0.162.0, Stop's `transcript_path` is nullable.
        ("codex", "Stop", json!({"transcript_path": null}), None),
        (
            "pi",
            "bus",
            json!({"state": "review"}),
            Some("/tmp/pi.jsonl"),
        ),
    ] {
        let fx = bound(provider);
        let delivered =
            super::self_claim::delivered(&fx.outcome(name, patch, 300)).expect("delivered");
        assert_eq!(
            delivered.get("transcript_path").and_then(Value::as_str),
            expected,
            "{provider} {name}"
        );
    }
}

#[test]
fn the_guide_lists_the_fields_a_hook_delivery_holds() {
    let guide = include_str!("../../../docs/consumer-guide.md");
    let sentence = guide
        .split_once("`HookDelivery` contains ")
        .and_then(|(_, rest)| rest.split_once(". "))
        .expect("consumer guide lists the delivery's fields")
        .0;
    let mut listed: Vec<&str> = sentence.split('`').skip(1).step_by(2).collect();
    listed.sort_unstable();
    // A lead turn's end with a turn id fills every optional field.
    let fx = bound("codex");
    let outcome = fx.outcome("Stop", json!({"turn_id": "turn-1"}), 300);
    let delivered = delivery(&outcome, NotRequested, NotRequested).unwrap();
    let mut held: Vec<&str> = delivered
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    held.sort_unstable();
    assert_eq!(listed, held);
}

#[test]
fn malformed_consumer_arguments_fail_before_native_application() {
    let fx = bound("claude");
    let input = json!({"hook_event_name": "Stop", "session_id": SESSION});
    for (path, extra) in [
        ("relative", &["--consumer-timeout-ms", "100"][..]),
        ("/missing", &[]),
        ("/missing", &["--consumer-timeout-ms", "0"]),
    ] {
        let out = hook(&fx, "claude", &input, &[PathBuf::from(path)], extra);
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stdout.is_empty() && !fx.has("activity.json"));
    }
}

fn running_turn_prompt(fx: &Fixture, id_field: &str, prompt: &str, at: u64) -> HookOutcome {
    fx.outcome(
        "UserPromptSubmit",
        json!({"prompt": prompt, id_field: "turn-1"}),
        at,
    )
}

// A prompt typed while a turn runs carries that turn's id, and the general
// pool keeps one prompt per turn id, so the pool does not hold it. The prompt
// record does, and consumers still receive it, with the turn's id beside it,
// so they can pair it with that turn's Stop.
#[test]
fn a_prompt_typed_while_the_turn_runs_reaches_consumers_with_its_turn_id() {
    for (provider, id_field) in [("codex", "turn_id"), ("claude", "prompt_id")] {
        let fx = bound(provider);
        let mut ids = Vec::new();
        for (prompt, at) in [("start the work", 300), ("and also this", 400)] {
            let outcome = running_turn_prompt(&fx, id_field, prompt, at);
            assert_eq!(
                outcome.persistence.lifecycle,
                Persistence::Confirmed,
                "{provider} {prompt}"
            );
            let d = delivery(&outcome, NotRequested, NotRequested).unwrap();
            assert_eq!(d["correlation"]["turn_id"], "turn-1", "{provider}");
            ids.push(d["observation_id"].clone());
        }
        assert_ne!(
            ids[0], ids[1],
            "{provider}: each prompt keeps its own observation id"
        );
    }
}

// A prompt typed while its turn runs is stored by the prompt record alone, so
// it reaches consumers only once that record is written: a failed write of
// it leaves the prompt unconfirmed and undelivered. The record is made
// immutable to fail its replacement, since the writer resets its directory's
// permissions; `chflags` is macOS's.
#[cfg(target_os = "macos")]
#[test]
fn a_prompt_typed_while_the_turn_runs_reaches_consumers_only_once_its_record_is_written() {
    for (provider, id_field) in [("codex", "turn_id"), ("claude", "prompt_id")] {
        let fx = bound(provider);
        running_turn_prompt(&fx, id_field, "start the work", 300);
        let record = fx.file("prompts.json");
        let unwritten = with_immutable_file(&record, || {
            running_turn_prompt(&fx, id_field, "and also this", 400)
        });
        assert_eq!(
            unwritten.persistence.lifecycle,
            Persistence::Unconfirmed,
            "{provider}"
        );
        assert!(unwritten.observation_id.is_none(), "{provider}");
        assert!(matches!(
            consumer::delivery_bytes(&unwritten, NotRequested, NotRequested),
            Err(consumer::NotDispatchedReason::LifecycleUnconfirmed)
        ));
        let written = running_turn_prompt(&fx, id_field, "and this too", 500);
        assert_eq!(
            written.persistence.lifecycle,
            Persistence::Confirmed,
            "{provider}"
        );
        let latest = fx.json("prompts.json")["latest"]["observation_id"].clone();
        assert_eq!(
            latest.as_str(),
            written.observation_id.as_deref(),
            "{provider}"
        );
    }
}
