use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;
use wezterm_attention::consumer::{self, DeliveryEffect, DeliveryStage};
use wezterm_attention::hook_content::HookContent::{self, NotRequested};
use wezterm_attention::lifecycle::outcome::Persistence;
use wezterm_attention::lifecycle::{HookOutcome, apply_provider_event_with_outcome};

const SESSION: &str = "consumer-session";
const STRICT_CONSUMER: &[&str] = &["--consumer-timeout-ms", "10000", "--strict"];

fn bound(provider: &str) -> Setup {
    Setup::started(provider, SESSION)
}

fn executable(setup: &Setup, name: &str, body: &str) -> PathBuf {
    let path = setup._scratch.0.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn hook(
    setup: &Setup,
    provider: &str,
    payload: &Value,
    consumers: &[PathBuf],
    extra: &[&str],
) -> std::process::Output {
    let mut command = rust_command(setup);
    command.args([
        "hooks",
        "event",
        provider,
        payload["hook_event_name"].as_str().unwrap(),
        "--debug",
    ]);
    for consumer in consumers {
        command.arg("--consumer").arg(consumer);
    }
    command
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(payload).unwrap())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[track_caller]
fn read_delivery(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn apply(setup: &Setup, event: &ProviderEvent, order: &str) -> HookOutcome {
    apply_provider_event_with_outcome(event, &setup.env, order, &setup.ports())
}

fn delivery(
    outcome: &HookOutcome,
    reply: HookContent,
    prompt: HookContent,
) -> Result<Value, consumer::NotDispatchedReason> {
    consumer::delivery_bytes(outcome, reply, prompt)
        .map(|bytes| serde_json::from_slice(&bytes).expect("delivery JSON"))
}

fn write_future_lifecycle(setup: &Setup) {
    fs::write(
        setup.binding_dir("claude", SESSION).join("lifecycle.json"),
        r#"{"schema":99}"#,
    )
    .unwrap();
}

fn maximum_json_bytes() -> usize {
    wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .max_json_bytes
}

fn availability(status: &str) -> Value {
    json!({"availability":status})
}

fn assert_no_content(root: &Path, text: &str) {
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_content(&path, text);
        } else {
            assert!(!String::from_utf8_lossy(&fs::read(path).unwrap()).contains(text));
        }
    }
}

#[test]
fn admitted_content_is_transient_scoped_and_runs_after_locks_release() {
    for (name, field, content, other, flag) in [
        (
            "Stop",
            "last_assistant_message",
            "reply",
            "prompt",
            "--include-reply",
        ),
        (
            "UserPromptSubmit",
            "prompt",
            "prompt",
            "reply",
            "--include-prompt",
        ),
    ] {
        for provider in ["claude", "codex"] {
            let setup = bound(provider);
            let sink = setup._scratch.0.join("delivery.json");
            let consumer = executable(
                &setup,
                "consumer",
                &format!(
                    "set -e\n/bin/cat > '{}'\n'{}' mark thinking --json >/dev/null\nprintf 'CHILD-OUTPUT-MUST-NOT-LEAK'\nprintf 'CHILD-ERROR-MUST-NOT-LEAK' >&2",
                    sink.display(),
                    env!("CARGO_BIN_EXE_attention")
                ),
            );
            let text = "SYNTHETIC-CONTENT-ONLY\nUnicode 中文 🧪\n";
            let payload = json!({"hook_event_name":name, "session_id":SESSION, field:text});
            let output = hook(
                &setup,
                provider,
                &payload,
                &[consumer],
                &[flag, "--consumer-timeout-ms", "10000", "--strict"],
            );
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stdout.is_empty());
            let diagnostics = String::from_utf8(output.stderr).unwrap();
            assert!(
                !diagnostics.contains("SYNTHETIC-CONTENT-ONLY")
                    && !diagnostics.contains("CHILD-OUTPUT")
                    && !diagnostics.contains("CHILD-ERROR")
            );
            let delivery = read_delivery(&sink);
            assert_eq!(
                delivery[content],
                json!({"availability":"available", "text":text})
            );
            assert_eq!(
                delivery["scope"]["launch_id"],
                setup.env["WEZTERM_ATTENTION_LAUNCH_ID"]
            );
            assert_eq!(
                delivery["scope"]["target"]["binding_id"],
                binding_id(provider, SESSION, &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"])
            );
            assert_eq!(
                delivery["persistence"],
                json!({"native_state":"confirmed", "activity":"confirmed", "lifecycle":"confirmed"})
            );
            assert!(delivery.get("observation_id").is_some());
            assert!(delivery.get("correlation").is_none());
            assert_eq!(delivery[other], availability("not_requested"));
            assert_no_content(&state_root(&setup.env).unwrap(), "SYNTHETIC-CONTENT-ONLY");
            let diagnostics: Value = serde_json::from_str(&diagnostics).unwrap();
            assert_eq!(diagnostics["result"]["consumers"][0]["stage"], "completed");
            assert_eq!(diagnostics["result"]["consumers"][0]["effect"], "possible");
        }
    }
}

#[test]
fn consumer_startup_and_exit_failures_preserve_facts_and_continue() {
    let setup = bound("claude");
    let missing = setup._scratch.0.join("missing");
    let denied = executable(&setup, "denied", "exit 0");
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o600)).unwrap();
    let invalid = executable(&setup, "invalid", "");
    fs::write(&invalid, "invalid executable bytes").unwrap();
    let interpreter = executable(&setup, "interpreter", "");
    fs::write(&interpreter, "#!/nonexistent-synthetic-interpreter\n").unwrap();
    let failed = executable(&setup, "failed", "/bin/cat >/dev/null\nexit 7");
    let sink = setup._scratch.0.join("sink");
    let successful = executable(
        &setup,
        "successful",
        &format!("/bin/cat > '{}'", sink.display()),
    );
    let output = hook(
        &setup,
        "claude",
        &json!({"hook_event_name":"Stop","session_id":SESSION}),
        &[missing, denied, invalid, interpreter, failed, successful],
        STRICT_CONSUMER,
    );
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stderr).unwrap();
    let outcomes = report["result"]["consumers"].as_array().unwrap();
    for outcome in &outcomes[..4] {
        assert_eq!(outcome["stage"], "not_started");
        assert_eq!(outcome["effect"], "none");
        assert!(outcome.get("exit_code").is_none());
    }
    assert_eq!(outcomes[4]["stage"], "failed");
    assert_eq!(outcomes[4]["exit_code"], 7);
    assert_eq!(outcomes[5]["stage"], "completed");
    assert_eq!(report["result"]["persistence"]["lifecycle"], "confirmed");
    assert!(
        sink.exists()
            && setup
                .binding_dir("claude", SESSION)
                .join("lifecycle.json")
                .exists()
    );
}

#[test]
fn consumer_deadline_covers_blocked_stdin_and_child_exit() {
    let setup = Setup::new();
    let never_reads = executable(&setup, "never-reads", "exec /bin/sleep 5");
    let started = Instant::now();
    let outcome = consumer::dispatch(
        never_reads.to_str().unwrap(),
        &vec![b'x'; 1024 * 1024],
        Duration::from_millis(60),
    );
    assert_eq!(outcome.stage, DeliveryStage::TimedOut);
    assert_eq!(outcome.effect, DeliveryEffect::Possible);
    assert!(outcome.exit_code.is_none());
    assert!(started.elapsed() < Duration::from_secs(2));
    let closes_pipe = executable(&setup, "closed-stdin", "exec 0<&-\nexec /bin/sleep 60");
    let outcome = consumer::dispatch(
        closes_pipe.to_str().unwrap(),
        &vec![b'x'; 1024 * 1024],
        Duration::from_secs(10),
    );
    assert_eq!(outcome.stage, DeliveryStage::StdinFailed);
    assert_eq!(outcome.effect, DeliveryEffect::Possible);
}

#[test]
fn reply_availability_and_optionality_are_exact() {
    let setup = bound("codex");
    let event = event("codex", "Stop", SESSION, json!({}));
    let outcome = apply(&setup, &event, "00000000000000000300");
    for (payload, requested, expected) in [
        (
            json!({"last_assistant_message":"hidden"}),
            false,
            availability("not_requested"),
        ),
        (json!({}), true, availability("absent")),
        // Codex declares the field nullable and sends null for a turn that
        // ended without final text, which is a normal turn, not bad input.
        (
            json!({"last_assistant_message":null}),
            true,
            availability("absent"),
        ),
        (
            json!({"last_assistant_message":3}),
            true,
            availability("invalid"),
        ),
        (
            json!({"last_assistant_message":""}),
            true,
            json!({"availability":"available","text":""}),
        ),
    ] {
        let reply = wezterm_attention::providers::reply_content(&event, &payload, requested);
        assert_eq!(
            delivery(&outcome, reply, NotRequested).unwrap()["reply"],
            expected,
            "requested={requested}, payload={payload}"
        );
    }
    let maximum = maximum_json_bytes();
    let bytes = consumer::delivery_bytes(
        &outcome,
        HookContent::Available {
            text: "x".repeat(maximum),
        },
        NotRequested,
    )
    .unwrap();
    assert!(bytes.len() <= maximum);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["reply"],
        availability("too_large")
    );
    let pi = super::event("pi", "agent_settled", "p", json!({}));
    assert_eq!(
        serde_json::to_value(wezterm_attention::providers::reply_content(
            &pi,
            &json!({"last_assistant_message":"not supported"}),
            true
        ))
        .unwrap(),
        availability("unsupported")
    );
}

#[test]
fn prompt_availability_and_independent_requests_are_exact() {
    use wezterm_attention::providers::{prompt_content, reply_content};
    let setup = bound("codex");
    let submit = event("codex", "UserPromptSubmit", SESSION, json!({}));
    let outcome = apply(&setup, &submit, "00000000000000000300");
    for (payload, requested, expected) in [
        (
            json!({"prompt":"hidden"}),
            false,
            availability("not_requested"),
        ),
        (json!({}), true, availability("absent")),
        (json!({"prompt":null}), true, availability("invalid")),
        (json!({"prompt":3}), true, availability("invalid")),
        (json!({"prompt":false}), true, availability("invalid")),
        (json!({"prompt":[]}), true, availability("invalid")),
        (json!({"prompt":{}}), true, availability("invalid")),
        (
            json!({"prompt":""}),
            true,
            json!({"availability":"available","text":""}),
        ),
    ] {
        let delivery = delivery(
            &outcome,
            reply_content(&submit, &payload, true),
            prompt_content(&submit, &payload, requested),
        )
        .unwrap();
        assert_eq!(
            delivery["prompt"], expected,
            "requested={requested}, payload={payload}"
        );
        assert_eq!(delivery["reply"], availability("unsupported"));
    }
    for (provider, name, patch) in [
        ("claude", "Stop", json!({})),
        ("codex", "PreToolUse", json!({"tool_name":"Read"})),
        ("claude", "UserPromptSubmit", json!({"agent_id":"child"})),
        ("codex", "UserPromptSubmit", json!({"agent_id":"child"})),
        ("pi", "input", json!({"source":"interactive"})),
    ] {
        let event = event(provider, name, SESSION, patch);
        assert_eq!(
            serde_json::to_value(prompt_content(
                &event,
                &json!({"prompt":"not supported"}),
                true
            ))
            .unwrap(),
            availability("unsupported")
        );
        assert_eq!(
            serde_json::to_value(prompt_content(&event, &json!({}), false)).unwrap(),
            availability("not_requested")
        );
    }
    let maximum = maximum_json_bytes();
    assert_eq!(
        serde_json::to_value(prompt_content(
            &submit,
            &json!({"prompt":"x".repeat(maximum + 1)}),
            true
        ))
        .unwrap(),
        availability("too_large")
    );
    for prompt_large in [true, false] {
        let large = HookContent::Available {
            text: "x".repeat(maximum),
        };
        let (reply, prompt) = if prompt_large {
            (HookContent::Unsupported, large)
        } else {
            (large, NotRequested)
        };
        let bytes = consumer::delivery_bytes(&outcome, reply, prompt).unwrap();
        assert!(bytes.len() <= maximum);
        let delivery: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            delivery[if prompt_large { "prompt" } else { "reply" }],
            availability("too_large")
        );
        assert_eq!(
            delivery[if prompt_large { "reply" } else { "prompt" }],
            json!({"availability":if prompt_large { "unsupported" } else { "not_requested" }})
        );
    }
    let bytes = consumer::delivery_bytes(
        &outcome,
        HookContent::Available {
            text: "x".repeat(maximum),
        },
        HookContent::Available {
            text: "y".repeat(maximum),
        },
    )
    .unwrap();
    let delivery: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(delivery["reply"], availability("too_large"));
    assert_eq!(delivery["prompt"], availability("too_large"));
    let mut oversized = outcome;
    let persistence = oversized.persistence.clone();
    for field in ["native_state", "activity", "lifecycle"] {
        for value in [Persistence::Rejected, Persistence::Unconfirmed] {
            oversized.persistence = persistence.clone();
            match field {
                "native_state" => oversized.persistence.native_state = value,
                "activity" => oversized.persistence.activity = value,
                "lifecycle" => oversized.persistence.lifecycle = value,
                _ => unreachable!(),
            }
            assert!(
                consumer::delivery_bytes(
                    &oversized,
                    NotRequested,
                    HookContent::Available {
                        text: "SYNTHETIC-BLOCKED".into()
                    }
                )
                .is_err()
            );
        }
    }
    oversized.persistence = persistence;
    oversized.admission.as_mut().unwrap().source_event = "x".repeat(maximum);
    assert!(matches!(
        consumer::delivery_bytes(&oversized, NotRequested, HookContent::Absent),
        Err(consumer::NotDispatchedReason::EnvelopeTooLarge)
    ));
}

#[test]
fn prompt_cli_opt_in_limits_and_rejection_do_not_leak_content() {
    let setup = bound("claude");
    let sink = setup._scratch.0.join("prompt.json");
    let consumer = executable(
        &setup,
        "prompt-sink",
        &format!("/bin/cat > '{}'", sink.display()),
    );
    let payload = json!({"hook_event_name":"UserPromptSubmit", "session_id":SESSION, "prompt":"SYNTHETIC-PROMPT-SENTINEL"});
    for (flags, expected) in [
        (vec![], availability("not_requested")),
        (vec!["--include-reply"], availability("not_requested")),
        (
            vec!["--include-prompt", "--include-reply"],
            json!({"availability":"available", "text":"SYNTHETIC-PROMPT-SENTINEL"}),
        ),
    ] {
        let mut args = STRICT_CONSUMER.to_vec();
        args.extend(flags);
        let output = hook(
            &setup,
            "claude",
            &payload,
            std::slice::from_ref(&consumer),
            &args,
        );
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC-PROMPT-SENTINEL"));
        let delivery = read_delivery(&sink);
        assert_eq!(delivery["prompt"], expected);
        fs::remove_file(&sink).unwrap();
    }
    let maximum = maximum_json_bytes();
    let mut large = payload.clone();
    // Native JSON fits, but the admitted scope/persistence envelope does not.
    large["prompt"] = json!("x".repeat(maximum - 200));
    assert!(serde_json::to_vec(&large).unwrap().len() < maximum);
    let args = [
        "--consumer-timeout-ms",
        "10000",
        "--include-prompt",
        "--include-reply",
        "--strict",
    ];
    let output = hook(
        &setup,
        "claude",
        &large,
        std::slice::from_ref(&consumer),
        &args,
    );
    assert!(output.status.success());
    let delivery = read_delivery(&sink);
    assert_eq!(delivery["prompt"], availability("too_large"));
    assert_eq!(delivery["reply"], availability("unsupported"));
    fs::remove_file(&sink).unwrap();
    large["prompt"] = json!("x".repeat(maximum));
    assert!(
        !hook(
            &setup,
            "claude",
            &large,
            std::slice::from_ref(&consumer),
            &args
        )
        .status
        .success()
    );
    assert!(!sink.exists());
    // A lifecycle file a newer writer wrote is refused, never overwritten.
    write_future_lifecycle(&setup);
    let output = hook(&setup, "claude", &payload, &[consumer], &args);
    assert!(!output.status.success());
    assert!(!sink.exists());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC-PROMPT-SENTINEL"));
    assert_no_content(
        &state_root(&setup.env).unwrap(),
        "SYNTHETIC-PROMPT-SENTINEL",
    );
}

#[test]
fn rejected_and_partial_native_application_never_dispatch() {
    let setup = bound("claude");
    // A lifecycle file a newer writer wrote is refused, never overwritten.
    write_future_lifecycle(&setup);
    let event = event("claude", "Stop", SESSION, json!({}));
    let outcome = apply(&setup, &event, "00000000000000000300");
    assert_eq!(outcome.persistence.native_state, Persistence::Confirmed);
    assert_eq!(outcome.persistence.activity, Persistence::Confirmed);
    assert_eq!(outcome.persistence.lifecycle, Persistence::Rejected);
    assert!(consumer::delivery_bytes(&outcome, NotRequested, NotRequested).is_err());
    let mut stale = setup.env.clone();
    stale.insert(
        "WEZTERM_ATTENTION_LAUNCH_ID".into(),
        Uuid::new_v4().to_string(),
    );
    let outcome =
        apply_provider_event_with_outcome(&event, &stale, "00000000000000000400", &setup.ports());
    assert!(outcome.admission.is_none());
    let mut legacy = setup.env.clone();
    legacy.remove("WEZTERM_ATTENTION_LAUNCH_ID");
    let outcome =
        apply_provider_event_with_outcome(&event, &legacy, "00000000000000000500", &setup.ports());
    assert!(outcome.admission.is_none());
}

// An invalid lifecycle file, or one naming another provider, is moved aside
// and started again, so it does not keep consumers from the events after it.
// The new file's floors say that earlier evidence was evicted.
#[test]
fn an_invalid_lifecycle_file_is_started_again_and_its_event_delivered() {
    for case in ["corrupt", "foreign"] {
        let setup = bound("claude");
        let path = setup.binding_dir("claude", SESSION).join("lifecycle.json");
        let content = if case == "corrupt" {
            b"invalid".to_vec()
        } else {
            setup.apply(
                &event(
                    "claude",
                    "PreToolUse",
                    SESSION,
                    json!({"tool_name":"Bash","tool_use_id":"tool-1"}),
                ),
                "00000000000000000300",
            );
            let mut snapshot: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            snapshot["provider"] = json!("codex");
            snapshot["pools"] =
                json!({"requests":{"observations":[]},"general":{"observations":[]}});
            serde_json::to_vec(&snapshot).unwrap()
        };
        fs::write(&path, &content).unwrap();
        let stop = event("claude", "Stop", SESSION, json!({}));
        let outcome = apply(&setup, &stop, "00000000000000000400");
        assert_eq!(
            outcome.persistence.lifecycle,
            Persistence::Confirmed,
            "{case}"
        );
        assert!(
            consumer::delivery_bytes(&outcome, NotRequested, NotRequested).is_ok(),
            "{case}"
        );
        let diagnostic = outcome.result.as_ref().unwrap().diagnostic.clone().unwrap();
        assert_eq!(
            (diagnostic.code.as_str(), diagnostic.message.as_str()),
            (
                "record_invalid",
                "an invalid lifecycle snapshot was moved aside and started again"
            ),
            "{case}"
        );
        let aside = super::child_presence::moved_aside(&path);
        assert_eq!(aside.len(), 1, "{case}");
        assert_eq!(fs::read(&aside[0]).unwrap(), content, "{case}");
        let snapshot: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(snapshot["provider"], "claude", "{case}");
        for pool in ["requests", "general"] {
            assert_eq!(
                snapshot["pools"][pool]["retention_floor_mono_ns"], "00000000000000000399",
                "{case}: {pool}"
            );
        }
        let observations = [
            &snapshot["pools"]["requests"]["observations"],
            &snapshot["pools"]["general"]["observations"],
        ]
        .iter()
        .map(|pool| pool.as_array().unwrap().len())
        .sum::<usize>();
        assert_eq!(observations, 1, "{case}");
    }
}

#[test]
fn non_lifecycle_mutations_have_explicit_native_persistence() {
    for (provider, name, patch) in [
        ("claude", "SessionStart", json!({"source":"startup"})),
        ("claude", "SessionEnd", json!({"reason":"other"})),
        ("pi", "bus", json!({"state":"review"})),
        ("pi", "bus", json!({"state":"clear"})),
    ] {
        let setup = bound(provider);
        let event = event(provider, name, SESSION, patch);
        let outcome = apply(&setup, &event, "00000000000000000300");
        assert_eq!(
            outcome.persistence.native_state,
            Persistence::Confirmed,
            "{provider}/{name}"
        );
        assert_eq!(outcome.persistence.lifecycle, Persistence::NotRequested);
        let delivery = delivery(&outcome, NotRequested, NotRequested).unwrap();
        assert!(delivery.get("observation_id").is_none());
    }
}

#[test]
fn delivery_retains_admitted_identity_after_rotation_and_duplicates_are_distinct() {
    let mut setup = bound("claude");
    let event = event("claude", "UserPromptSubmit", SESSION, json!({}));
    let outcome = apply(&setup, &event, "00000000000000000300");
    let old = setup.env["WEZTERM_ATTENTION_LAUNCH_ID"].clone();
    setup.env.insert(
        "WEZTERM_ATTENTION_LAUNCH_ID".into(),
        Uuid::new_v4().to_string(),
    );
    setup.clock.monotonic = "00000000000000000400";
    setup.claim();
    let a = delivery(
        &outcome,
        NotRequested,
        HookContent::Available {
            text: "SYNTHETIC-ROTATED".into(),
        },
    )
    .unwrap();
    let b = delivery(&outcome, NotRequested, NotRequested).unwrap();
    assert_eq!(a["scope"]["launch_id"], old);
    assert_eq!(a["prompt"]["text"], "SYNTHETIC-ROTATED");
    assert_ne!(a["delivery_id"], b["delivery_id"]);
}

#[test]
fn delivery_names_the_session_file_the_callback_named() {
    for (provider, name, patch, expected) in [
        ("claude", "Stop", json!({}), Some("/tmp/session.jsonl")),
        // As of Codex 0.162.0, Stop's `transcript_path` is nullable.
        ("codex", "Stop", json!({"transcript_path":null}), None),
        (
            "pi",
            "bus",
            json!({"state":"review"}),
            Some("/tmp/pi.jsonl"),
        ),
    ] {
        let setup = bound(provider);
        let event = event(provider, name, SESSION, patch);
        let outcome = apply(&setup, &event, "00000000000000000300");
        let delivery = super::self_claim::delivered(&outcome).expect("the event is delivered");
        assert_eq!(
            delivery.get("transcript_path").and_then(Value::as_str),
            expected,
            "{provider} {name}"
        );
    }
}

#[test]
fn malformed_consumer_arguments_fail_before_native_application() {
    let setup = bound("claude");
    let payload = json!({"hook_event_name":"Stop","session_id":SESSION});
    for (path, extra) in [
        ("relative", vec!["--consumer-timeout-ms", "100"]),
        ("/missing", vec![]),
        ("/missing", vec!["--consumer-timeout-ms", "0"]),
    ] {
        let output = hook(&setup, "claude", &payload, &[PathBuf::from(path)], &extra);
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stdout.is_empty());
        assert!(
            !setup
                .binding_dir("claude", SESSION)
                .join("activity.json")
                .exists()
        );
    }
}

fn apply_running_turn_prompt(
    setup: &Setup,
    provider: &str,
    id_field: &str,
    prompt: &str,
    at: &str,
) -> HookOutcome {
    let submit = event(
        provider,
        "UserPromptSubmit",
        SESSION,
        json!({ "prompt": prompt, id_field: "turn-1" }),
    );
    apply(setup, &submit, at)
}

// A prompt typed while a turn runs carries that turn's id, and the general
// pool keeps one prompt per turn id, so the pool does not hold it. The prompt
// record does, and consumers still receive it, with the turn's id beside it,
// so they can pair it with that turn's Stop.
#[test]
fn a_prompt_typed_while_the_turn_runs_reaches_consumers_with_its_turn_id() {
    for (provider, id_field) in [("codex", "turn_id"), ("claude", "prompt_id")] {
        let setup = bound(provider);
        let mut delivered = Vec::new();
        for (prompt, at) in [
            ("start the work", "00000000000000000300"),
            ("and also this", "00000000000000000400"),
        ] {
            let outcome = apply_running_turn_prompt(&setup, provider, id_field, prompt, at);
            assert_eq!(
                outcome.persistence.lifecycle,
                Persistence::Confirmed,
                "{provider} {prompt}"
            );
            let delivery = delivery(&outcome, NotRequested, NotRequested)
                .unwrap_or_else(|reason| panic!("{provider} {prompt}: {reason:?}"));
            delivered.push(delivery);
        }
        for delivery in &delivered {
            assert_eq!(delivery["correlation"]["turn_id"], "turn-1", "{provider}");
        }
        assert_ne!(
            delivered[0]["observation_id"], delivered[1]["observation_id"],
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
        let setup = bound(provider);
        let apply = |prompt, at| apply_running_turn_prompt(&setup, provider, id_field, prompt, at);
        apply("start the work", "00000000000000000300");
        let record = setup.binding_dir(provider, SESSION).join("prompts.json");
        let flag = |flag: &str| {
            assert!(
                Command::new("chflags")
                    .arg(flag)
                    .arg(&record)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        flag("uchg");
        let unwritten = apply("and also this", "00000000000000000400");
        flag("nouchg");
        assert_eq!(
            unwritten.persistence.lifecycle,
            Persistence::Unconfirmed,
            "{provider}"
        );
        assert!(unwritten.observation_id.is_none(), "{provider}");
        assert!(
            matches!(
                consumer::delivery_bytes(&unwritten, NotRequested, NotRequested),
                Err(consumer::NotDispatchedReason::LifecycleUnconfirmed)
            ),
            "{provider}"
        );
        let written = apply("and this too", "00000000000000000500");
        assert_eq!(
            written.persistence.lifecycle,
            Persistence::Confirmed,
            "{provider}"
        );
        let prompts: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        assert_eq!(
            prompts["latest"]["observation_id"].as_str(),
            written.observation_id.as_deref(),
            "{provider}"
        );
    }
}
