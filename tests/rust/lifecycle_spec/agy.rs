//! Antigravity CLI (`agy`) lifecycle, subagent lineage, quiet checks,
//! transient prompt/reply delivery, `--resume` lazy binding, clear replay
//! guard, and Esc status-database turn follower integration tests.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicUsize, Ordering};

use super::self_claim::{AGENT_LAUNCH, apply_as, install, self_owned_claim, stored_claim};
#[cfg(target_os = "macos")]
use super::turn_follower::{follow_every, last_request, recorded};
use super::*;
use wezterm_attention::consumer::{NotDispatchedReason, delivery_bytes};
use wezterm_attention::hook_content::HookContent;
use wezterm_attention::lifecycle::apply_provider_event_with_outcome;
use wezterm_attention::lifecycle::outcome::Persistence;
#[cfg(target_os = "macos")]
use wezterm_attention::turn_follower::{AgyTurn, FollowedTurn};

const LEAD: &str = "agy-lead-1";

fn claimed_setup() -> Setup {
    let setup = Setup::new();
    setup.claim();
    setup
}

fn make_executable(setup: &Setup, name: &str, body: &str) -> PathBuf {
    let path = setup._scratch.0.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn done_step(index: u64, step_type: &str, content: &str) -> Value {
    json!({"step_index": index, "type": step_type, "status": "DONE", "content": content})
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

fn write_jsonl(path: &Path, rows: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let content = rows
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(path, content).unwrap();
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

fn link_agy_child(setup: &Setup, parent: &str, child: &str, role: &str) -> String {
    let brain = setup._scratch.0.join("app_data").join("brain");
    write_agy_child_link(&brain, parent, child, role, "self")
        .to_string_lossy()
        .into_owned()
}

fn child_event(name: &str, child: &str, artifact: &str, mut fields: Value) -> ProviderEvent {
    fields["artifactDirectoryPath"] = json!(artifact);
    fields["lastUserInput"] = json!("");
    event("agy", name, child, fields)
}

fn kill_children_payload(call_id: &str, children: &[&str]) -> Value {
    json!({
        "toolCall": {
            "name": "manage_subagents",
            "id": call_id,
            "args": {"Action": "kill", "ConversationIds": children}
        },
        "error": ""
    })
}

fn lead_payload(name: &str, transcript: &Path, prompt: &str, mut fields: Value) -> Value {
    fields["hookEventName"] = json!(name);
    fields["conversationId"] = json!(LEAD);
    fields["transcriptPath"] = json!(transcript.to_string_lossy());
    fields["cwd"] = json!("/tmp/project");
    fields["lastUserInput"] = json!(prompt);
    fields
}

fn pre_invocation(
    transcript: &Path,
    prompt: &str,
    invocation_number: u64,
    initial_steps: u64,
    mut fields: Value,
) -> Value {
    fields["invocationNum"] = json!(invocation_number);
    fields["initialNumSteps"] = json!(initial_steps);
    lead_payload("PreInvocation", transcript, prompt, fields)
}

fn completed_stop(
    transcript: &Path,
    prompt: &str,
    execution_number: u64,
    mut fields: Value,
) -> Value {
    fields["terminationReason"] = json!("NO_TOOL_CALL");
    fields["fullyIdle"] = json!(true);
    fields["continuationActive"] = json!(false);
    fields["executionNum"] = json!(execution_number);
    lead_payload("Stop", transcript, prompt, fields)
}

/// Apply enough tool receipts to evict older entries from the general pool.
/// Return the prior high-water stamp so a test can replay older work.
#[track_caller]
fn evict_general_observations(
    setup: &Setup,
    transcript: &Path,
    prompt: &str,
    execution_id: Option<&str>,
    call_prefix: &str,
) -> u128 {
    let snapshot: LifecycleSnapshot =
        load_json(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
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
            let mut payload = lead_payload(
                name,
                transcript,
                prompt,
                json!({
                    "toolCall": {"name": "run_command", "id": call_id},
                    "error": ""
                }),
            );
            if let Some(execution_id) = execution_id {
                payload["executionId"] = json!(execution_id);
            }
            let event = parse_provider_event("agy", name, &payload, &setup.env);
            apply_as(
                setup,
                &setup.env,
                &event,
                &format!("{:020}", latest_stamp + offset),
            );
        }
    }
    latest_stamp
}

fn agy_hook_cli(
    setup: &Setup,
    event_name: &str,
    payload: &Value,
    extra: &[&str],
) -> std::process::Output {
    let mut args = vec!["hooks", "event", "agy", event_name];
    args.extend_from_slice(extra);
    run_hook(setup, &args, payload)
}

#[track_caller]
fn successful_hook(
    setup: &Setup,
    name: &str,
    payload: &Value,
    flags: &[&str],
) -> std::process::Output {
    let out = agy_hook_cli(setup, name, payload, flags);
    assert!(
        out.status.success(),
        "{name} exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[track_caller]
fn strict_hook(setup: &Setup, name: &str, payload: &Value) -> std::process::Output {
    successful_hook(setup, name, payload, &["--strict"])
}

fn capture_delivery(
    setup: &Setup,
    filename: impl AsRef<Path>,
    executable: &str,
) -> (PathBuf, PathBuf) {
    let sink = setup._scratch.0.join(filename);
    let consumer = make_executable(
        setup,
        executable,
        &format!("/bin/cat > '{}'", sink.display()),
    );
    (sink, consumer)
}

fn strict_consumer_flags<'a>(consumer: &'a Path, include: &'a str) -> [&'a str; 6] {
    [
        "--consumer",
        consumer.to_str().unwrap(),
        "--consumer-timeout-ms",
        "5000",
        include,
        "--strict",
    ]
}

#[track_caller]
fn observe_questions_and_turn_ends(setup: &Setup, scope: &Value, cursor: Option<&str>) -> Value {
    let mut args = vec!["observe", "--scope", "-"];
    if let Some(cursor) = cursor {
        args.extend(["--since", cursor]);
    }
    args.extend(["--for", "request", "--for", "answer", "--for", "turn_end"]);
    let out = run_hook(setup, &args, scope);
    serde_json::from_slice(&out.stdout).unwrap()
}

#[track_caller]
fn load_json<T: serde::de::DeserializeOwned>(path: impl AsRef<Path>) -> T {
    let path = path.as_ref();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => panic!("read {}: {error}", path.display()),
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => panic!("decode {}: {error}", path.display()),
    }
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

fn bind_lead(setup: &Setup) {
    setup.apply(
        &event("agy", "SessionStart", LEAD, json!({})),
        "00000000000000000200",
    );
}

fn lead_activity(setup: &Setup) -> Option<Value> {
    shown_activity(&setup.binding_dir("agy", LEAD))
}

#[test]
fn agy_lead_turn_prompt_reply_observation_kind_and_wakeup_separation() {
    let setup = claimed_setup();
    let (artifact, tx) = agy_brain_dir(&setup, LEAD);
    let artifact_str = artifact.to_string_lossy().into_owned();

    // SessionStart binds the conversation.
    let start_payload = lead_payload(
        "SessionStart",
        &tx,
        "Summarize the tests",
        json!({
            "artifactDirectoryPath": artifact_str,
            "modelName": "gemini-3.8-flash-medium",
        }),
    );
    let start_out = strict_hook(&setup, "SessionStart", &start_payload);
    assert!(start_out.stdout.is_empty());

    // Transcript ends on USER_INPUT -> real user prompt.
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "Summarize the tests")]);
    let (prompt_sink, prompt_consumer) =
        capture_delivery(&setup, "prompt-delivery.json", "prompt-consumer");
    let pre_inv = pre_invocation(
        &tx,
        "Summarize the tests",
        0,
        1,
        json!({
            "executionId": "exec-1",
            "artifactDirectoryPath": artifact_str,
            "modelName": "gemini-3.8-flash-medium",
        }),
    );
    successful_hook(
        &setup,
        "PreInvocation",
        &pre_inv,
        &strict_consumer_flags(&prompt_consumer, "--include-prompt"),
    );
    let prompt_delivery: Value = load_json(&prompt_sink);
    assert_eq!(prompt_delivery["provider"], "agy");
    assert_eq!(prompt_delivery["source_event"], "PreInvocation");
    assert_eq!(prompt_delivery["observation_kind"], "prompt_submitted");
    assert!(prompt_delivery["observation_id"].is_string());
    assert_eq!(
        prompt_delivery["prompt"],
        json!({"availability": "available", "text": "Summarize the tests"})
    );

    // Background subagent wakeup: PLANNER_RESPONSE followed by SYSTEM_MESSAGE
    // still sends invocationNum=0 and stale lastUserInput, but must NOT emit
    // PromptSubmitted or deliver --include-prompt.
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Summarize the tests"),
            done_step(1, "PLANNER_RESPONSE", "LAUNCHED"),
            done_step(2, "SYSTEM_MESSAGE", "subagent done"),
        ],
    );
    let (wakeup_sink, wakeup_consumer) =
        capture_delivery(&setup, "wakeup-delivery.json", "wakeup-consumer");
    successful_hook(
        &setup,
        "PreInvocation",
        &pre_inv,
        &strict_consumer_flags(&wakeup_consumer, "--include-prompt"),
    );
    let wakeup_delivery: Value = load_json(&wakeup_sink);
    assert!(wakeup_delivery.get("observation_id").is_none());
    assert!(wakeup_delivery.get("observation_kind").is_none());
    assert_eq!(
        wakeup_delivery["prompt"],
        json!({"availability": "unsupported"})
    );

    // Normal Stop with empty finalModelOutput falls back to transcript tail.
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Summarize the tests"),
            done_step(1, "PLANNER_RESPONSE", ""),
            done_step(2, "PLANNER_RESPONSE", "All 67 tests pass."),
        ],
    );
    let (stop_sink, stop_consumer) =
        capture_delivery(&setup, "stop-delivery.json", "stop-consumer");
    let stop_payload = completed_stop(
        &tx,
        "Summarize the tests",
        1,
        json!({
            "executionId": "exec-1",
            "artifactDirectoryPath": artifact_str,
            "modelName": "gemini-3.8-flash-medium",
        }),
    );
    let stop_flags = strict_consumer_flags(&stop_consumer, "--include-reply");
    successful_hook(&setup, "Stop", &stop_payload, &stop_flags);
    let stop_delivery: Value = load_json(&stop_sink);
    assert_eq!(stop_delivery["observation_kind"], "response_finished");
    assert_eq!(
        stop_delivery["reply"],
        json!({"availability": "available", "text": "All 67 tests pass."})
    );
    // executionNum: 1 with continuationActive: false sets stop_hook_active: true.
    let snapshot: LifecycleSnapshot =
        load_json(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
    let stop_obs = snapshot
        .pools
        .general
        .observations
        .iter()
        .find(|item| item.body.kind() == "response_finished")
        .unwrap();
    assert_eq!(
        serde_json::to_value(&stop_obs.body).unwrap()["stop_hook_active"],
        json!(true)
    );

    // After a newer turn writes a newer reply, replaying Turn 1's Stop keeps
    // its original observation_id and suppresses transcript fallback (while
    // populated finalModelOutput still delivers); a late Stop for an earlier
    // executionId also reports absent.
    let turn1_stop_id = stop_delivery["observation_id"].as_str().unwrap().to_owned();
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Summarize the tests"),
            done_step(1, "PLANNER_RESPONSE", "All 67 tests pass."),
            done_step(2, "USER_INPUT", "Next turn"),
        ],
    );
    let prompts_path = setup.binding_dir("agy", LEAD).join("prompts.json");
    let turn1_prompts_bytes = fs::read(&prompts_path).unwrap();
    let mut turn2_pre = pre_inv.clone();
    turn2_pre["executionId"] = json!("exec-2");
    turn2_pre["lastUserInput"] = json!("Next turn");
    turn2_pre["initialNumSteps"] = json!(3);
    strict_hook(&setup, "PreInvocation", &turn2_pre);
    // Simulate Turn 2's prompts.json write failing (leaving Turn 1 in
    // prompts.json while Turn 2 reached lifecycle.json): subsequent writes must
    // heal Turn 2 into prompts.json before tool traffic can evict Turn 2's
    // prompt from lifecycle.json.
    fs::write(&prompts_path, &turn1_prompts_bytes).unwrap();
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Summarize the tests"),
            done_step(1, "PLANNER_RESPONSE", "All 67 tests pass."),
            done_step(2, "USER_INPUT", "Next turn"),
            done_step(3, "PLANNER_RESPONSE", "Next turn reply."),
        ],
    );
    successful_hook(&setup, "Stop", &stop_payload, &stop_flags);
    let replay_delivery: Value = load_json(&stop_sink);
    assert_eq!(replay_delivery["observation_id"], turn1_stop_id);
    assert_eq!(replay_delivery["reply"], json!({"availability": "absent"}));

    let mut fwd_stop = stop_payload.clone();
    fwd_stop["finalModelOutput"] = json!("Direct payload reply");
    successful_hook(&setup, "Stop", &fwd_stop, &stop_flags);
    let fwd_delivery: Value = load_json(&stop_sink);
    assert_eq!(fwd_delivery["observation_id"], turn1_stop_id);
    assert_eq!(
        fwd_delivery["reply"],
        json!({"availability": "available", "text": "Direct payload reply"})
    );

    // A delayed PostToolUse for Turn 1 arriving after Turn 2's prompt must not
    // let Turn 1's Stop or an anonymous Stop claim Turn 2, flip thinking to
    // stop, or forward Turn 2's reply.
    let delayed_turn1_tool = lead_payload(
        "PostToolUse",
        &tx,
        "Summarize the tests",
        json!({
            "executionId": "exec-1",
            "toolCall": {"name": "run_command", "id": "delayed-t1"},
            "error": ""
        }),
    );
    strict_hook(&setup, "PostToolUse", &delayed_turn1_tool);

    let mut stale_stop = stop_payload.clone();
    stale_stop["executionId"] = json!("exec-stale");
    stale_stop["executionNum"] = json!(0);
    let _ = fs::remove_file(&stop_sink);
    let stale_out = agy_hook_cli(&setup, "Stop", &stale_stop, &stop_flags);
    assert!(!stale_out.status.success());
    assert!(
        String::from_utf8_lossy(&stale_out.stderr)
            .contains("turn end was superseded by newer native state")
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert!(!stop_sink.exists());

    let mut anon_stop = stop_payload.clone();
    anon_stop.as_object_mut().unwrap().remove("executionId");
    anon_stop["executionNum"] = json!(0);
    let anon_out = agy_hook_cli(&setup, "Stop", &anon_stop, &stop_flags);
    assert!(!anon_out.status.success());
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert!(!stop_sink.exists());

    // Evict Turn 1's Stop and Turn 2's PromptSubmitted from the 64-entry
    // general pool with Turn 2 tool traffic: even after a delayed Turn 1
    // PostToolUse, replaying Turn 1's Stop is superseded, keeps Turn 2
    // thinking, and suppresses consumer delivery while real Turn 2's Stop
    // positively matches Turn 2's prompt record; after removing lifecycle.json,
    // replaying Turn 1 also stays superseded and suppresses delivery.
    evict_general_observations(&setup, &tx, "Next turn", Some("exec-2"), "evict");
    let mut delayed_after_evict = delayed_turn1_tool;
    delayed_after_evict["toolCall"]["id"] = json!("delayed-t1-after-evict");
    strict_hook(&setup, "PostToolUse", &delayed_after_evict);
    let evicted_out = agy_hook_cli(&setup, "Stop", &stop_payload, &stop_flags);
    assert!(!evicted_out.status.success());
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert!(!stop_sink.exists());

    let mut turn2_stop = stop_payload.clone();
    turn2_stop["executionId"] = json!("exec-2");
    turn2_stop["lastUserInput"] = json!("Next turn");
    turn2_stop["executionNum"] = json!(0);
    successful_hook(&setup, "Stop", &turn2_stop, &stop_flags);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "stop");
    let turn2_delivery: Value = load_json(&stop_sink);
    assert_eq!(
        turn2_delivery["reply"],
        json!({"availability": "available", "text": "Next turn reply."})
    );

    // Same-execution continuation after evicting Turn 2's Stop(0), even if a
    // prior partial write had left prompts.json without last_execution_num:
    // the tool traffic heals last_execution_num into prompts.json before
    // Stop(0) is evicted, so replaying Stop(0) stays superseded and leaves
    // continuation 1 thinking without leaking its reply, while genuine Stop(1)
    // completes and delivers it.
    let prompts_path = setup.binding_dir("agy", LEAD).join("prompts.json");
    let strip_last_execution_num = || {
        let mut prompts_json: Value = load_json(&prompts_path);
        assert_eq!(prompts_json["last_execution_num"], json!(0));
        prompts_json
            .as_object_mut()
            .unwrap()
            .remove("last_execution_num");
        fs::write(&prompts_path, serde_json::to_vec(&prompts_json).unwrap()).unwrap();
    };
    strip_last_execution_num();

    let mut turn2_cont1 = turn2_pre.clone();
    turn2_cont1["invocationNum"] = json!(1);
    turn2_cont1["initialNumSteps"] = json!(4);
    strict_hook(&setup, "PreInvocation", &turn2_cont1);
    // PreInvocation continuation heals last_execution_num from lifecycle.json;
    // strip it again to also prove subsequent tool writes heal it before
    // evicting Stop(0) from the bounded pool.
    strip_last_execution_num();
    evict_general_observations(&setup, &tx, "Next turn", Some("exec-2"), "cont-evict");
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Summarize the tests"),
            done_step(1, "PLANNER_RESPONSE", "All 67 tests pass."),
            done_step(2, "USER_INPUT", "Next turn"),
            done_step(3, "PLANNER_RESPONSE", "Next turn reply."),
            done_step(4, "PLANNER_RESPONSE", "Continuation 1 reply."),
        ],
    );
    let _ = fs::remove_file(&stop_sink);
    let evicted_same_exec = agy_hook_cli(&setup, "Stop", &turn2_stop, &stop_flags);
    assert!(!evicted_same_exec.status.success());
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert!(!stop_sink.exists());

    let mut turn2_stop_cont1 = turn2_stop.clone();
    turn2_stop_cont1["executionNum"] = json!(1);
    successful_hook(&setup, "Stop", &turn2_stop_cont1, &stop_flags);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "stop");
    let cont1_delivery: Value = load_json(&stop_sink);
    assert_eq!(
        cont1_delivery["reply"],
        json!({"availability": "available", "text": "Continuation 1 reply."})
    );

    fs::remove_file(setup.binding_dir("agy", LEAD).join("lifecycle.json")).unwrap();
    let _ = fs::remove_file(&stop_sink);
    let rebuilt_out = agy_hook_cli(&setup, "Stop", &stop_payload, &stop_flags);
    assert!(!rebuilt_out.status.success());
    assert!(!stop_sink.exists());
    let rebuilt_same_exec = agy_hook_cli(&setup, "Stop", &turn2_stop_cont1, &stop_flags);
    assert!(!rebuilt_same_exec.status.success());
    assert!(!stop_sink.exists());
    // Even if last_execution_num was also lost before lifecycle.json was
    // deleted, replaying a numbered Stop without invocation evidence stays
    // superseded across repeated deliveries.
    let mut lost_ord_prompts: Value = load_json(&prompts_path);
    lost_ord_prompts
        .as_object_mut()
        .unwrap()
        .remove("last_execution_num");
    fs::write(
        &prompts_path,
        serde_json::to_vec(&lost_ord_prompts).unwrap(),
    )
    .unwrap();
    let _ = fs::remove_file(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
    let lost_both = agy_hook_cli(&setup, "Stop", &turn2_stop_cont1, &stop_flags);
    assert!(!lost_both.status.success());
    assert!(!stop_sink.exists());
    // Replaying the same Stop deduplicates to the Superseded record with
    // absent reply, and a higher executionNum on the rebuilt snapshot still
    // lacks live turn evidence and stays superseded.
    successful_hook(&setup, "Stop", &turn2_stop_cont1, &stop_flags);
    let lost_replay: Value = load_json(&stop_sink);
    assert_eq!(lost_replay["turn_end"]["status"], "superseded");
    assert_eq!(lost_replay["reply"], json!({"availability": "absent"}));
    let _ = fs::remove_file(&stop_sink);
    let mut lost_higher = turn2_stop_cont1.clone();
    lost_higher["executionNum"] = json!(2);
    assert!(
        !agy_hook_cli(&setup, "Stop", &lost_higher, &stop_flags)
            .status
            .success()
    );
    assert!(!stop_sink.exists());

    // Regression: after losing lifecycle.json while prompts.json holds an older
    // last_execution_num (0), a replayed Stop(1) (> 0) stays superseded BOTH as
    // the very first event after loss AND after a continuation PreToolUse
    // rebuilds lifecycle.json under the same executionId.
    let reset_lost_state = || {
        let mut partial_prompts: Value = load_json(&prompts_path);
        partial_prompts["last_execution_num"] = json!(0);
        partial_prompts
            .as_object_mut()
            .unwrap()
            .remove("execution_history_lost");
        fs::write(&prompts_path, serde_json::to_vec(&partial_prompts).unwrap()).unwrap();
        let _ = fs::remove_file(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
    };
    reset_lost_state();
    let mut turn2_cont2 = turn2_pre.clone();
    turn2_cont2["invocationNum"] = json!(2);
    turn2_cont2["initialNumSteps"] = json!(5);
    strict_hook(&setup, "PreInvocation", &turn2_cont2);
    let _ = fs::remove_file(&stop_sink);
    assert!(
        !agy_hook_cli(&setup, "Stop", &turn2_stop_cont1, &stop_flags)
            .status
            .success()
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert!(!stop_sink.exists());

    reset_lost_state();
    strict_hook(
        &setup,
        "PreToolUse",
        &lead_payload(
            "PreToolUse",
            &tx,
            "Next turn",
            json!({
                "executionId": "exec-2",
                "toolCall": {"name": "run_command", "id": "rebuilt-tool-1"}
            }),
        ),
    );
    let rebuilt_prompts: Value = load_json(&prompts_path);
    assert_eq!(rebuilt_prompts["execution_history_lost"], json!(true));
    let _ = fs::remove_file(&stop_sink);
    assert!(
        !agy_hook_cli(&setup, "Stop", &turn2_stop_cont1, &stop_flags)
            .status
            .success()
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert!(!stop_sink.exists());

    // Error Stop (ERROR) produces attempt_outcome, notify with
    // label, and unsupported reply (never leaks the prior turn's reply).
    let (err_sink, err_consumer) = capture_delivery(&setup, "err-delivery.json", "err-consumer");
    let err_stop = lead_payload(
        "Stop",
        &tx,
        "Next turn",
        json!({
            "executionId": "exec-2",
            "terminationReason": "ERROR",
            "fullyIdle": true,
            "continuationActive": false,
            "executionNum": 0
        }),
    );
    successful_hook(
        &setup,
        "Stop",
        &err_stop,
        &strict_consumer_flags(&err_consumer, "--include-reply"),
    );
    let err_delivery: Value = load_json(&err_sink);
    assert_eq!(err_delivery["observation_kind"], "attempt_outcome");
    assert_eq!(
        err_delivery["reply"],
        json!({"availability": "unsupported"})
    );
    let activity = lead_activity(&setup).unwrap();
    assert_eq!(activity["type"], "notify");
    assert_eq!(activity["label"], "ERROR");
}

#[test]
fn agy_hook_ended_stop_fails_only_when_its_transcript_ends_on_an_error_message() {
    let setup = Setup::new();
    let agent_env = setup.agent_env();
    let (_, tx) = agy_brain_dir(&setup, "hook-ended-conv");
    let stop = || {
        parse_provider_event(
            "agy",
            "Stop",
            &json!({
                "hookEventName": "Stop",
                "conversationId": "hook-ended-conv",
                "executionId": "exec-1",
                "transcriptPath": tx.to_string_lossy(),
                "cwd": "/tmp/project",
                "lastUserInput": "/compact",
                "terminationReason": "TERMINAL_CUSTOM_HOOK",
                "error": "",
                "fullyIdle": true,
                "continuationActive": false,
                "executionNum": 0
            }),
            &agent_env,
        )
    };
    // As of agy 1.6.0 a `/compact` that wrote its summary leaves a CHECKPOINT
    // step last and ends with TERMINAL_CUSTOM_HOOK.
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "/compact"),
            done_step(1, "CHECKPOINT", "summary"),
        ],
    );
    let compacted = stop();
    assert_eq!(compacted.activity_type.as_deref(), Some("stop"));
    assert_eq!(compacted.label, None);

    // A hook that blocks the turn with a message leaves an ERROR_MESSAGE step
    // last, with the same reason and an empty `error` (agy 1.5.16 probe).
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "go"),
            done_step(1, "ERROR_MESSAGE", "blocked"),
        ],
    );
    let blocked = stop();
    assert_eq!(blocked.activity_type.as_deref(), Some("notify"));
    assert_eq!(blocked.label.as_deref(), Some("TERMINAL_CUSTOM_HOOK"));
}

#[test]
fn agy_resume_lazily_binds_self_claimed_pane_and_blocks_foreign_host() {
    let setup = Setup::new();
    let agent_env = setup.agent_env();
    let (_, tx) = agy_brain_dir(&setup, "resumed-conv");
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "old"),
            done_step(1, "PLANNER_RESPONSE", "old"),
            done_step(2, "USER_INPUT", "resumed prompt"),
        ],
    );
    let pre_inv = parse_provider_event(
        "agy",
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "resumed-conv",
            "transcriptPath": tx.to_string_lossy(),
            "cwd": "/tmp/project",
            "lastUserInput": "resumed prompt",
            "invocationNum": 0,
            "initialNumSteps": 3
        }),
        &agent_env,
    );
    let res = apply_as(&setup, &agent_env, &pre_inv, "00000000000000000300");
    assert_eq!(res.disposition, "applied", "{res:?}");

    // Same host `/new` SessionStart replaces active binding cleanly.
    let (_, tx2) = agy_brain_dir(&setup, "new-conv");
    let new_start = parse_provider_event(
        "agy",
        "SessionStart",
        &json!({
            "hookEventName": "SessionStart",
            "conversationId": "new-conv",
            "transcriptPath": tx2.to_string_lossy(),
            "cwd": "/tmp/project",
            "lastUserInput": "brand new chat"
        }),
        &agent_env,
    );
    let replaced = apply_as(&setup, &agent_env, &new_start, "00000000000000000400");
    assert_eq!(replaced.disposition, "replaced", "{replaced:?}");

    // A second live agent process on the same terminal cannot hijack via
    // SessionStart or PreInvocation.
    let foreign_pid = AGENT_PID + 55;
    setup.processes.set(
        foreign_pid,
        ProcessRead::Found(process_facts(
            foreign_pid,
            SHELL_PID,
            ControllingTerminal::Device(PANE_TTY_DEVICE),
        )),
    );
    setup
        .processes
        .change(HOOK_PID, |facts| facts.parent_pid = foreign_pid);
    let mut foreign_env = agent_env.clone();
    foreign_env.insert(
        "WEZTERM_ATTENTION_HOST_PID".to_owned(),
        foreign_pid.to_string(),
    );
    let foreign_pre = parse_provider_event(
        "agy",
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "hijack-conv",
            "transcriptPath": "/tmp/hijack.jsonl",
            "cwd": "/tmp/project",
            "lastUserInput": "hijack",
            "invocationNum": 0
        }),
        &foreign_env,
    );
    let refused = apply_as(&setup, &foreign_env, &foreign_pre, "00000000000000000500");
    assert_eq!(refused.disposition, "ignored", "{refused:?}");
    assert_eq!(
        refused.diagnostic.as_ref().map(|d| d.code.as_str()),
        Some("claim_stale")
    );
}

#[test]
fn agy_quiet_checks_run_on_prompt_first_tool_and_normal_stop_only() {
    let setup = claimed_setup();
    let (_, tx) = agy_brain_dir(&setup, LEAD);
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "auto prompt")]);
    let start_payload = lead_payload("SessionStart", &tx, "auto prompt", json!({}));
    strict_hook(&setup, "SessionStart", &start_payload);

    let log_file = setup._scratch.0.join("quiet-inputs.ndjson");
    let checker = make_executable(
        &setup,
        "quiet-check",
        &format!(
            "line=$(/bin/cat)\nprintf '%s\\n' \"$line\" >> '{}'\nprintf '{{\"quiet\":true,\"answer\":\"controller_submitted\"}}\\n'",
            log_file.display()
        ),
    );
    let check_arg = format!("wezpup={}", checker.display());
    let quiet_flags = ["--quiet-check", &check_arg, "--strict"];

    // 1. PreInvocation(inv=0) runs before_thinking quiet check with prompt.
    let pre0 = pre_invocation(&tx, "auto prompt", 0, 1, json!({}));
    successful_hook(&setup, "PreInvocation", &pre0, &quiet_flags);
    let act = lead_activity(&setup).unwrap();
    assert_eq!(act["type"], "thinking");
    assert_eq!(act["hold_notes"]["wezpup"]["quiet"], json!(true));

    // 2. First PreToolUse re-runs before_thinking quiet check; a second
    // PreToolUse skips it while preserving the thinking quiet note.
    for call in ["call-tool-1", "call-tool-2"] {
        let tool = lead_payload(
            "PreToolUse",
            &tx,
            "auto prompt",
            json!({"toolCall": {"name": "run_command", "id": call}}),
        );
        successful_hook(&setup, "PreToolUse", &tool, &quiet_flags);
    }
    let act = lead_activity(&setup).unwrap();
    assert_eq!(act["hold_notes"]["wezpup"]["quiet"], json!(true));

    // 3. Intra-turn PreInvocation(inv=1) and Stop(fullyIdle: false) preserve
    // the thinking quiet note without re-running the check.
    let pre1 = pre_invocation(&tx, "auto prompt", 1, 3, json!({}));
    successful_hook(&setup, "PreInvocation", &pre1, &quiet_flags);
    let act = lead_activity(&setup).unwrap();
    assert_eq!(act["hold_notes"]["wezpup"]["quiet"], json!(true));

    let non_idle_stop = lead_payload(
        "Stop",
        &tx,
        "auto prompt",
        json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        }),
    );
    successful_hook(&setup, "Stop", &non_idle_stop, &quiet_flags);
    let act = lead_activity(&setup).unwrap();
    assert_eq!(act["type"], "thinking");
    assert_eq!(act["hold_notes"]["wezpup"]["quiet"], json!(true));

    // 3. Error Stop must NOT run quiet check (`not_applicable`).
    let err_stop = lead_payload(
        "Stop",
        &tx,
        "auto prompt",
        json!({
            "terminationReason": "ERROR",
            "fullyIdle": true
        }),
    );
    let err_out = successful_hook(
        &setup,
        "Stop",
        &err_stop,
        &["--quiet-check", &check_arg, "--debug", "--strict"],
    );
    let err_env: Value = serde_json::from_slice(&err_out.stderr).unwrap();
    assert_eq!(
        err_env["result"]["hold_checks"][0]["reason"],
        "not_applicable"
    );

    // 4. Normal ResponseFinished Stop runs before_turn_end quiet check.
    let ok_stop = completed_stop(&tx, "auto prompt", 0, json!({}));
    successful_hook(&setup, "Stop", &ok_stop, &quiet_flags);
    let act = lead_activity(&setup).unwrap();
    assert_eq!(act["type"], "stop");
    assert_eq!(act["hold_notes"]["wezpup"]["quiet"], json!(true));

    // Exactly 3 invocations: PreInvocation(0), first PreToolUse, and normal Stop.
    let logged: Vec<Value> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(logged.len(), 3, "{logged:?}");
    assert_eq!(logged[0]["phase"], "before_thinking");
    assert_eq!(logged[0]["source_event"], "PreInvocation");
    assert_eq!(
        logged[0]["prompt"],
        json!({"availability": "available", "text": "auto prompt"})
    );
    assert_eq!(logged[1]["phase"], "before_thinking");
    assert_eq!(logged[1]["source_event"], "PreToolUse");
    assert_eq!(logged[2]["phase"], "before_turn_end");
    assert_eq!(logged[2]["source_event"], "Stop");
}

#[test]
fn agy_ask_question_surfaces_notify_request_and_answer_and_replayed_clear_does_not_wipe_new_turn() {
    let setup = claimed_setup();
    bind_lead(&setup);

    let (address, _) = pane_address(&setup.env).unwrap();
    let scope = json!({
        "address": address,
        "launch_id": setup.env["WEZTERM_ATTENTION_LAUNCH_ID"],
        "binding_id": binding_id("agy", LEAD, &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"])
    });
    let base = observe_questions_and_turn_ends(&setup, &scope, None);
    let cursor = base["result"]["cursor"].as_str().unwrap().to_owned();

    // Blocking ask_question sets notify and emits request.
    setup.apply(
        &event(
            "agy",
            "PreToolUse",
            LEAD,
            json!({"toolCall": {"name": "ask_question", "id": "call-ask-1"}}),
        ),
        "00000000000000000300",
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");

    // PostToolUse restores thinking and emits answer.
    setup.apply(
        &event(
            "agy",
            "PostToolUse",
            LEAD,
            json!({"toolCall": {"name": "ask_question", "id": "call-ask-1"}, "error": ""}),
        ),
        "00000000000000000400",
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");

    let obs = observe_questions_and_turn_ends(&setup, &scope, Some(&cursor));
    let events = obs["result"]["events"].as_array().unwrap();
    assert!(events.iter().any(|e| e["event"] == "request"
        && e["request_kind"] == "question"
        && e["question_mode"] == "blocking"
        && e["tool_call_id"] == "call-ask-1"));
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
        setup.apply(&cancel_ev, "00000000000000000500").disposition,
        "applied"
    );
    assert!(lead_activity(&setup).is_none());

    // New turn starts (turn-2) -> thinking.
    setup.apply(
        &event(
            "agy",
            "PreInvocation",
            LEAD,
            json!({"invocationNum": 0, "executionId": "turn-2"}),
        ),
        "00000000000000000600",
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");

    // Late replay of turn-1's USER_CANCELED Stop with a newer local timestamp
    // must be skipped and MUST NOT wipe turn-2's thinking!
    let replay_res = setup.apply(&cancel_ev, "00000000000000000700");
    assert_eq!(replay_res.disposition, "skipped", "{replay_res:?}");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
}

#[test]
fn agy_subagents_walk_grandchild_messages_and_handle_kill_and_reconcile() {
    let setup = claimed_setup();
    let (lead_dir, lead_tx) = agy_brain_dir(&setup, LEAD);
    let (child_dir, child_tx) = agy_brain_dir(&setup, "child-1");
    let (grand_dir, grand_tx) = agy_brain_dir(&setup, "grand-1");

    // Write invoke_subagent message JSON for child -> lead and grandchild -> child.
    let brain = setup._scratch.0.join("app_data").join("brain");
    write_agy_child_link(&brain, LEAD, "child-1", "Worker", "self");
    write_agy_child_link(&brain, "child-1", "grand-1", "Leaf", "research");

    // Lead binds.
    setup.apply(
        &parse_provider_event(
            "agy",
            "SessionStart",
            &lead_payload(
                "SessionStart",
                &lead_tx,
                "spawn tree",
                json!({
                    "artifactDirectoryPath": lead_dir.to_string_lossy(),
                }),
            ),
            &setup.env,
        ),
        "00000000000000000200",
    );

    // Unlinked event with empty lastUserInput is skipped, never hijacks lead.
    let unlinked = parse_provider_event(
        "agy",
        "SessionStart",
        &json!({
            "hookEventName": "SessionStart",
            "conversationId": "orphan-1",
            "cwd": "/tmp/project",
            "lastUserInput": ""
        }),
        &setup.env,
    );
    let skip_res = setup.apply(&unlinked, "00000000000000000250");
    assert_eq!(skip_res.disposition, "skipped");
    assert!(skip_res.diagnostic.is_none());

    // Child and grandchild SessionStart both link onto root lead's children.json.
    for (cid, dir, tx, ts) in [
        ("child-1", &child_dir, &child_tx, "00000000000000000300"),
        ("grand-1", &grand_dir, &grand_tx, "00000000000000000310"),
    ] {
        let ev = parse_provider_event(
            "agy",
            "SessionStart",
            &json!({
                "hookEventName": "SessionStart",
                "conversationId": cid,
                "transcriptPath": tx.to_string_lossy(),
                "artifactDirectoryPath": dir.to_string_lossy(),
                "cwd": "/tmp/project",
                "lastUserInput": ""
            }),
            &setup.env,
        );
        assert_eq!(ev.provider_session_id.as_deref(), Some(LEAD));
        assert_eq!(ev.agent_id.as_deref(), Some(cid));
        assert_eq!(setup.apply(&ev, ts).disposition, "applied");
    }
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 2);

    // Child Stop with fullyIdle=false keeps child live while grandchild runs.
    let child_pause = parse_provider_event(
        "agy",
        "Stop",
        &json!({
            "hookEventName": "Stop",
            "conversationId": "child-1",
            "artifactDirectoryPath": child_dir.to_string_lossy(),
            "lastUserInput": "",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        }),
        &setup.env,
    );
    setup.apply(&child_pause, "00000000000000000320");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 2);

    // Child asks a question -> pane shows notify and child is waiting.
    let child_ask = parse_provider_event(
        "agy",
        "PreToolUse",
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "child-1",
            "artifactDirectoryPath": child_dir.to_string_lossy(),
            "lastUserInput": "",
            "toolCall": {"name": "ask_question", "id": "child-q1"}
        }),
        &setup.env,
    );
    setup.apply(&child_ask, "00000000000000000330");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");

    // Lead PostToolUse(manage_subagents, kill child-1) stops child-1 AND
    // releases its held notify so lead resumes thinking!
    let kill_ev = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_children_payload("call-kill", &["child-1"]),
    );
    setup.apply(&kill_ev, "00000000000000000350");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 1);
    assert_eq!(children["live"][0]["agent_id"], "grand-1");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");

    // Lead terminal Stop(fullyIdle=true) reconciles any remaining grandchild.
    let lead_stop = event(
        "agy",
        "Stop",
        LEAD,
        json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true,
            "continuationActive": false,
            "executionNum": 0
        }),
    );
    setup.apply(&lead_stop, "00000000000000000400");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 0);
}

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
const FOLLOWER_CLOCK: FixedClock = FixedClock {
    monotonic: "00000000000000000900",
    unix: "00000000099999999900",
};

#[cfg(target_os = "macos")]
fn on_agent_read(setup: &Setup, read: impl Fn() -> Option<ProcessRead> + Send + Sync + 'static) {
    *setup.processes.on_read.lock().unwrap() =
        Some(Arc::new(
            move |pid| if pid == AGENT_PID { read() } else { None },
        ));
}

#[cfg(target_os = "macos")]
#[track_caller]
fn set_step_status(db: &Path, index: i64, status: i64) {
    run_sqlite(
        db,
        &format!("UPDATE steps SET status = {status} WHERE idx = {index};"),
    );
}

#[cfg(target_os = "macos")]
#[track_caller]
fn set_step_payload(db: &Path, index: i64, status: i64, payload: &str) {
    run_sqlite(
        db,
        &format!(
            "UPDATE steps SET status = {status}, step_payload = X'{payload}' WHERE idx = {index};"
        ),
    );
}

#[cfg(target_os = "macos")]
#[track_caller]
fn open_next_permission_prompt(db: &Path, finished_index: i64) {
    let next_index = finished_index + 1;
    run_sqlite(
        db,
        &format!(
            "UPDATE steps SET status = 3, step_payload = X'{ANSWERED_PAYLOAD}' WHERE idx = {finished_index};
             INSERT INTO steps VALUES ({next_index}, 9, X'{WAITING_PAYLOAD}');"
        ),
    );
}

#[cfg(target_os = "macos")]
#[track_caller]
fn settle_summaries(db: &Path) {
    run_sqlite(
        db,
        "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0;",
    );
}

#[cfg(target_os = "macos")]
#[track_caller]
fn settle_lead_summary(db: &Path) {
    run_sqlite(
        db,
        "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=0 WHERE conversation_id='agy-lead-1';",
    );
}

#[cfg(target_os = "macos")]
fn first_live_child(binding_dir: &Path) -> Option<Value> {
    read_json(binding_dir.join("children.json")).and_then(|value| {
        value["live"]
            .as_array()
            .and_then(|live| live.first().cloned())
    })
}

#[cfg(target_os = "macos")]
fn waiting_child_notify(activity: Option<&Value>, child: Option<&Value>) -> bool {
    activity.is_some_and(|value| value["type"] == "notify")
        && child.is_some_and(|value| value["status"] == "waiting")
}

#[cfg(target_os = "macos")]
#[track_caller]
fn settle_child_and_lead(child: &Path, child_index: i64, lead: &Path, summaries: &Path) {
    set_step_status(child, child_index, 3);
    set_step_status(lead, 1, 3);
    settle_summaries(summaries);
}

#[cfg(target_os = "macos")]
fn deny_waiting_child(
    setup: &Setup,
    summaries: PathBuf,
    child_db: PathBuf,
    child_status: i64,
    lead_db: PathBuf,
    lead_status: i64,
) -> Arc<std::sync::atomic::AtomicBool> {
    let binding_dir = setup.binding_dir("agy", LEAD);
    let denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = Arc::clone(&denied);
    on_agent_read(setup, move || {
        if watch.load(Ordering::SeqCst) {
            return None;
        }
        let shown = shown_activity(&binding_dir);
        let child = first_live_child(&binding_dir);
        if waiting_child_notify(shown.as_ref(), child.as_ref()) {
            set_step_payload(&child_db, 1, child_status, ANSWERED_PAYLOAD);
            set_step_status(&lead_db, 1, lead_status);
            settle_summaries(&summaries);
            watch.store(true, Ordering::SeqCst);
        }
        None
    });
    denied
}

#[cfg(target_os = "macos")]
#[track_caller]
fn start_follower_invocation(
    setup: &Setup,
    prompt_index: u64,
    prompt: &str,
    mut invocation_fields: Value,
) -> FollowRequest {
    let (artifact, transcript) = agy_brain_dir(setup, LEAD);
    write_jsonl(
        &transcript,
        &[done_step(prompt_index, "USER_INPUT", prompt)],
    );
    let env = setup.naming(AGENT_PID);
    invocation_fields["artifactDirectoryPath"] = json!(artifact.to_string_lossy());
    invocation_fields["invocationNum"] = json!(0);
    let start = lead_payload(
        "SessionStart",
        &transcript,
        prompt,
        json!({"artifactDirectoryPath": artifact.to_string_lossy()}),
    );
    let pre = lead_payload("PreInvocation", &transcript, prompt, invocation_fields);
    for (name, payload, stamp) in [
        ("SessionStart", start, "00000000000000000200"),
        ("PreInvocation", pre, "00000000000000000300"),
    ] {
        let event = parse_provider_event("agy", name, &payload, &env);
        let result = apply_as(setup, &env, &event, stamp);
        assert_eq!(result.disposition, "applied", "{name}: {result:?}");
    }
    last_request(setup)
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
#[track_caller]
fn follower_databases(request: &FollowRequest) -> (PathBuf, PathBuf) {
    let turn = follower_turn(request);
    let summaries = PathBuf::from(&turn.summaries_db);
    let conv = PathBuf::from(turn.conv_db.as_deref().expect("conversation database path"));
    (summaries, conv)
}

#[cfg(target_os = "macos")]
#[track_caller]
fn create_lead_summary(db: &Path, status: &str, not_fully_idle: i64) {
    run_sqlite(
        db,
        &format!(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT, not_fully_idle INTEGER);
             INSERT INTO conversation_summaries VALUES ('{LEAD}', '{status}', {not_fully_idle});"
        ),
    );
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
#[test]
fn agy_turn_follower_records_esc_from_working_to_idle_and_canceled_step() {
    // 1. Working -> Idle (without last_modified_time change) clears thinking.
    {
        let mut setup = claimed_setup();
        let req = start_follower_invocation(&setup, 0, "hi", json!({"initialNumSteps": 1}));
        assert_eq!(follower_turn(&req).initial_step_count, 1);
        let (summaries, conv) = follower_databases(&req);
        create_lead_summary(&summaries, "CASCADE_RUN_STATUS_RUNNING", 1);
        run_sqlite(
            &conv,
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);",
        );

        setup.clock = FOLLOWER_CLOCK;
        let polls = Arc::new(AtomicUsize::new(0));
        let sum_clone = summaries.clone();
        on_agent_read(&setup, move || {
            let n = polls.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                settle_lead_summary(&sum_clone);
            } else if n > 4 {
                return Some(ProcessRead::Gone);
            }
            None
        });
        let followed = follow_every(&setup, &req, Duration::from_millis(10));
        *setup.processes.on_read.lock().unwrap() = None;
        assert_eq!(recorded(&followed), "applied");
        assert!(lead_activity(&setup).is_none());
        let snapshot: Value = load_json(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
        let interrupt = snapshot["pools"]["general"]["observations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == "user_interrupt")
            .unwrap();
        assert_eq!(interrupt["source_event"], "agy_status");
    }

    // 2. Canceled step at idx >= initial_step_count fires even when summaries
    // stayed IDLE; canceled step from earlier turn (< initial_step_count) or
    // status=9 (WAITING, with no requested interaction readable in its
    // payload) reads as working and does NOT fire.
    {
        let setup = claimed_setup();
        let req = start_follower_invocation(&setup, 3, "turn 2", json!({"initialNumSteps": 4}));
        let (summaries, conv) = follower_databases(&req);
        create_lead_summary(&summaries, "CASCADE_RUN_STATUS_IDLE", 0);
        // Step 2 (older turn) is CANCELED (6), step 4 (this turn) is WAITING (9).
        run_sqlite(
            &conv,
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);
             INSERT INTO steps VALUES (2, 6);
             INSERT INTO steps VALUES (4, 9);",
        );
        let polls = Arc::new(AtomicUsize::new(0));
        let conv_clone = conv.clone();
        on_agent_read(&setup, move || {
            let n = polls.fetch_add(1, Ordering::SeqCst);
            if n == 2 {
                // Now user hits Esc on step 4 -> status flips 9 -> 6.
                set_step_status(&conv_clone, 4, 6);
            } else if n > 5 {
                return Some(ProcessRead::Gone);
            }
            None
        });
        let followed = follow_every(&setup, &req, Duration::from_millis(10));
        *setup.processes.on_read.lock().unwrap() = None;
        assert_eq!(recorded(&followed), "applied");
        assert!(lead_activity(&setup).is_none());
    }
}

/// A `CortexStep` payload whose `requested_interaction` (field 56) holds a
/// `permission` member (field 21), as a step held at a command permission
/// prompt carries it as of `agy` 1.5.25.
#[cfg(target_os = "macos")]
const WAITING_PAYLOAD: &str = "0801C20305AA01020801E00800";
/// The same step once its prompt was approved: field 56 is gone.
#[cfg(target_os = "macos")]
const ANSWERED_PAYLOAD: &str = "0801E00800";

/// Start an `agy` lead turn whose first step is index 1, make its status
/// databases with step 1 holding `status` and `payload`, and return the
/// follower request with both database paths.
#[cfg(target_os = "macos")]
fn agy_turn_with_step(
    setup: &Setup,
    status: i64,
    payload: &str,
) -> (
    wezterm_attention::turn_follower::FollowRequest,
    PathBuf,
    PathBuf,
) {
    let req = start_follower_invocation(setup, 0, "hi", json!({"initialNumSteps": 1}));
    let (summaries, conv) = follower_databases(&req);
    create_lead_summary(&summaries, "CASCADE_RUN_STATUS_RUNNING", 1);
    create_steps_with_payload(&conv, status, payload);
    (req, summaries, conv)
}

/// A lead hook event the follower's process read asks the test to apply,
/// at its monotonic stamp, before that read returns; the read gets back the
/// event's disposition.
#[cfg(target_os = "macos")]
type HookRequest = (Value, String, std::sync::mpsc::SyncSender<String>);

/// Apply the hook on the test thread before the follower's process read returns.
#[cfg(target_os = "macos")]
#[track_caller]
fn apply_hook_during_poll(
    hooks: &std::sync::mpsc::Sender<HookRequest>,
    payload: &Value,
    stamp: String,
) -> String {
    let (done, applied) = std::sync::mpsc::sync_channel(0);
    hooks.send((payload.clone(), stamp, done)).unwrap();
    applied.recv().unwrap()
}

/// Run the follower to its first recorded end with `clock` in place of the
/// setup's, applying on this thread each hook event that `hooks` receives
/// while the follower waits for it. The setup's process read hook
/// runs at the top of each poll, holding no lock, and also inside each of
/// the follower's writes, under the launch and claim locks: an event must be
/// asked for only at the first.
#[cfg(target_os = "macos")]
fn follow_applying_hooks(
    setup: &Setup,
    clock: &dyn Clock,
    request: &wezterm_attention::turn_follower::FollowRequest,
    hooks: &std::sync::mpsc::Receiver<HookRequest>,
) -> wezterm_attention::turn_follower::Followed {
    let env = setup.naming(AGENT_PID);
    std::thread::scope(|scope| {
        let follower = scope.spawn(|| {
            wezterm_attention::turn_follower::follow_turn(
                request,
                &setup.env,
                &RuntimePorts {
                    clock,
                    ..setup.ports()
                },
                Duration::from_millis(5),
                &mut || std::ops::ControlFlow::Break(()),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !follower.is_finished() {
            if std::time::Instant::now() > deadline {
                setup.processes.set(AGENT_PID, ProcessRead::Gone);
            }
            if let Ok((payload, stamp, done)) = hooks.recv_timeout(Duration::from_millis(5)) {
                let name = payload["hookEventName"].as_str().unwrap().to_owned();
                let event = parse_provider_event("agy", &name, &payload, &env);
                let result = apply_as(setup, &env, &event, &stamp);
                done.send(result.disposition.as_str().to_owned()).unwrap();
            }
        }
        follower.join().unwrap().expect("the follower runs")
    })
}

#[cfg(target_os = "macos")]
fn follow_without_concurrent_hooks(
    setup: &Setup,
    request: &FollowRequest,
) -> wezterm_attention::turn_follower::Followed {
    let clock = Ticking(std::sync::atomic::AtomicU64::new(900));
    let (_sender, hooks) = std::sync::mpsc::channel();
    follow_applying_hooks(setup, &clock, request, &hooks)
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_shows_a_permission_prompt_as_notify_and_takes_it_back_on_approval() {
    use std::sync::mpsc::channel;

    // As of agy 1.5.25 a command permission prompt runs no hook: the step
    // waits (status 9) with a requested interaction, runs again (status 2) on
    // approval, and ends in ERROR (7) with the summary settled when the user
    // refuses it from the menu, which runs no Stop either. Three prompts
    // follow one another here with no running reading between them: the
    // second after the next command's PreToolUse wrote thinking, the third
    // after the person saw the second's notify.
    let setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let clock = Ticking(std::sync::atomic::AtomicU64::new(900));
    let binding_dir = setup.binding_dir("agy", LEAD);
    let root = state_root(&setup.env).unwrap();
    let (address, _) = pane_address(&setup.env).unwrap();
    let launch_id = setup.env["WEZTERM_ATTENTION_LAUNCH_ID"].clone();
    let (lead_dir, lead_tx) = agy_brain_dir(&setup, LEAD);
    let run_command = lead_payload(
        "PreToolUse",
        &lead_tx,
        "hi",
        json!({
            "artifactDirectoryPath": lead_dir.to_string_lossy(),
            "toolCall": {"name": "run_command", "id": "call-run-2"}
        }),
    );
    let (hook_sender, hooks) = channel::<HookRequest>();
    #[derive(Default)]
    struct Seen {
        calls: usize,
        stage: usize,
        sightings: usize,
        notify_ids: Vec<String>,
        thinking_id: Option<String>,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watch = Arc::clone(&seen);
    on_agent_read(&setup, move || {
        // Applying a hook reads the agent's process too, from the test's
        // thread, while this call waits for that hook with the state held.
        let Ok(mut seen) = watch.try_lock() else {
            return None;
        };
        seen.calls += 1;
        let shown = shown_activity(&binding_dir);
        let shown_type = shown.as_ref().map(|activity| activity["type"].clone());
        let shown_id = shown
            .as_ref()
            .and_then(|activity| activity["event_id"].as_str())
            .map(str::to_owned);
        let new_notify = shown_type == Some(json!("notify"))
            && shown_id
                .as_ref()
                .is_some_and(|id| !seen.notify_ids.contains(id));
        match seen.stage {
            // The follower has read the step running; the first prompt opens.
            0 if seen.calls > 2 => {
                set_step_payload(&conv, 1, 9, WAITING_PAYLOAD);
                seen.stage = 1;
            }
            1 if new_notify => {
                assert_eq!(shown.as_ref().unwrap()["source"], "agy");
                seen.notify_ids.push(shown_id.unwrap());
            }
            // The first notify stays one notify over several readings. Then
            // the first command is approved and ends, and the next one's
            // PreToolUse writes thinking before its prompt opens.
            1 if shown_type == Some(json!("notify")) => {
                seen.sightings += 1;
                if seen.sightings == 4 {
                    open_next_permission_prompt(&conv, 1);
                    let after_notify = shown.as_ref().unwrap()["observed_mono_ns"]
                        .as_str()
                        .unwrap()
                        .parse::<u64>()
                        .unwrap()
                        + 1;
                    assert_eq!(
                        apply_hook_during_poll(
                            &hook_sender,
                            &run_command,
                            format!("{after_notify:020}")
                        ),
                        "applied"
                    );
                    assert_eq!(shown_activity(&binding_dir).unwrap()["type"], "thinking");
                    seen.stage = 2;
                }
            }
            // The second prompt is called although no reading saw a step
            // running. The person sees it; it is approved, and the third
            // prompt opens at once.
            2 if new_notify => {
                let id = shown_id.unwrap();
                let ack = wezterm_attention::lifecycle::acknowledge_activity(
                    &root,
                    &address,
                    &launch_id,
                    &id,
                    "00000000020000000000",
                )
                .unwrap();
                assert_eq!(ack.disposition.as_str(), "applied");
                seen.notify_ids.push(id);
                open_next_permission_prompt(&conv, 2);
                seen.stage = 3;
            }
            // The third prompt is called again; it is approved.
            3 if new_notify => {
                seen.notify_ids.push(shown_id.unwrap());
                set_step_payload(&conv, 3, 2, ANSWERED_PAYLOAD);
                seen.stage = 4;
            }
            // The tab shows thinking again. The turn then ends as a refusal
            // from the menu leaves it: the step in ERROR, the summary
            // settled, and no Stop.
            4 if shown_type == Some(json!("thinking")) => {
                seen.thinking_id = shown_id;
                set_step_status(&conv, 3, 7);
                settle_summaries(&summaries);
                seen.stage = 5;
            }
            _ => {}
        }
        None
    });
    let followed = follow_applying_hooks(&setup, &clock, &req, &hooks);
    *setup.processes.on_read.lock().unwrap() = None;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.stage, 5, "the follower did not show each step");
    // One notify for each prompt, however many readings found it open.
    assert_eq!(seen.notify_ids.len(), 3);
    assert!(
        seen.thinking_id
            .as_ref()
            .is_some_and(|id| !seen.notify_ids.contains(id))
    );
    assert_eq!(recorded(&followed), "applied");
    assert!(lead_activity(&setup).is_none());
    let snapshot: Value = load_json(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
    // The prompts are shown, not recorded: only the interrupt comes from the
    // status databases.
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
fn agy_turn_follower_leaves_a_hook_notify_standing_through_a_waiting_step() {
    // An `ask_question` turns the tab red from its own hook, and the person
    // has seen it. The follower writes no notify of its own over it, which
    // would call them again, and takes nothing back when the step runs
    // again: the question's PostToolUse does that.
    let mut setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 9, WAITING_PAYLOAD);
    let (lead_dir, lead_tx) = agy_brain_dir(&setup, LEAD);
    let env = setup.naming(AGENT_PID);
    let ask = parse_provider_event(
        "agy",
        "PreToolUse",
        &lead_payload(
            "PreToolUse",
            &lead_tx,
            "hi",
            json!({
                "artifactDirectoryPath": lead_dir.to_string_lossy(),
                "toolCall": {"name": "ask_question", "id": "call-ask-1"}
            }),
        ),
        &env,
    );
    assert_eq!(
        apply_as(&setup, &env, &ask, "00000000000000000400").disposition,
        "applied"
    );
    let binding_dir = setup.binding_dir("agy", LEAD);
    let hook_notify = shown_activity(&binding_dir).unwrap();
    assert_eq!(hook_notify["type"], "notify");
    let (address, _) = pane_address(&setup.env).unwrap();
    let ack = wezterm_attention::lifecycle::acknowledge_activity(
        &state_root(&setup.env).unwrap(),
        &address,
        &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"],
        hook_notify["event_id"].as_str().unwrap(),
        "00000000020000000000",
    )
    .unwrap();
    assert_eq!(ack.disposition.as_str(), "applied");
    setup.clock = FOLLOWER_CLOCK;
    let standing = Arc::new(Mutex::new(Vec::new()));
    let watch = Arc::clone(&standing);
    let calls = Arc::new(AtomicUsize::new(0));
    on_agent_read(&setup, move || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        watch
            .lock()
            .unwrap()
            .push(shown_activity(&binding_dir).map(|activity| activity["event_id"].clone()));
        match n {
            4 => run_sqlite(
                &conv,
                &format!(
                    "UPDATE steps SET status = 2, step_payload = X'{ANSWERED_PAYLOAD}' WHERE idx = 1;"
                ),
            ),
            10 => {
                set_step_status(&conv, 1, 3);
                settle_summaries(&summaries);
            }
            _ => {}
        }
        None
    });
    let followed = follow_every(&setup, &req, Duration::from_millis(5));
    *setup.processes.on_read.lock().unwrap() = None;
    let standing = standing.lock().unwrap();
    assert!(standing.len() > 10);
    assert!(
        standing[..10]
            .iter()
            .all(|id| id.as_ref() == Some(&hook_notify["event_id"])),
        "{standing:?}"
    );
    assert_eq!(recorded(&followed), "applied");
}

/// A monotonic clock each reading of which is later than the last, as the
/// real one is between polls.
#[cfg(target_os = "macos")]
struct Ticking(std::sync::atomic::AtomicU64);

#[cfg(target_os = "macos")]
impl Clock for Ticking {
    fn monotonic_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(format!("{:020}", self.0.fetch_add(10, Ordering::SeqCst)))
    }
    fn unix_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok("00000000099999999900".to_owned())
    }
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_shows_a_sub_agents_permission_prompt_held_against_the_lead() {
    use std::sync::mpsc::channel;

    // As of agy 1.5.25 a sub-agent's command permission prompt runs no hook
    // either, and the lead's database shows nothing of it: only the child's
    // own database, beside the lead's, holds the waiting step. The prompt
    // marks the child waiting and the tab red, held against the lead's tool
    // calls as a Claude child's PermissionRequest is. A reading that cannot
    // read the child set, and the child's next prompt opening before the
    // next reading, keep both; approving the last prompt takes both back.
    const CHILD: &str = "agy-child-1";
    let setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let child_db = start_agy_child(&setup, &conv, CHILD, 2, ANSWERED_PAYLOAD);
    let clock = Ticking(std::sync::atomic::AtomicU64::new(900));
    let binding_dir = setup.binding_dir("agy", LEAD);
    let (lead_dir, lead_tx) = agy_brain_dir(&setup, LEAD);
    let lead_tool = lead_payload(
        "PreToolUse",
        &lead_tx,
        "hi",
        json!({
            "artifactDirectoryPath": lead_dir.to_string_lossy(),
            "toolCall": {"name": "run_command", "id": "call-lead-2"}
        }),
    );
    let (hook_sender, hooks) = channel::<HookRequest>();
    #[derive(Default)]
    struct Seen {
        calls: usize,
        stage: usize,
        sightings: usize,
        notify_id: Option<String>,
        held: Option<String>,
    }
    let children_path = setup.binding_dir("agy", LEAD).join("children.json");
    let set_mode = move |mode: u32| {
        fs::set_permissions(&children_path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watch = Arc::clone(&seen);
    let child = move || {
        let children = read_json(binding_dir.join("children.json")).unwrap();
        let live = children["live"].as_array().unwrap();
        assert_eq!(live.len(), 1);
        (live[0]["status"].clone(), live[0]["last_event"].clone())
    };
    let binding_dir = setup.binding_dir("agy", LEAD);
    on_agent_read(&setup, move || {
        let Ok(mut seen) = watch.try_lock() else {
            return None;
        };
        seen.calls += 1;
        let shown = shown_activity(&binding_dir);
        let shown_type = shown.as_ref().map(|activity| activity["type"].clone());
        match seen.stage {
            // The follower has read the lead working; the child's command
            // stops at its prompt.
            0 if seen.calls > 2 => {
                set_step_payload(&child_db, 1, 9, WAITING_PAYLOAD);
                seen.stage = 1;
            }
            // The tab is red and the child waits. The lead calls a tool,
            // which leaves the notify standing.
            1 if shown_type == Some(json!("notify")) => {
                let notify = shown.unwrap();
                assert_eq!(notify["source"], "agy");
                assert_eq!(child(), (json!("waiting"), json!("permission")));
                let after = notify["observed_mono_ns"]
                    .as_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    + 1;
                seen.held = Some(apply_hook_during_poll(
                    &hook_sender,
                    &lead_tool,
                    format!("{after:020}"),
                ));
                assert_eq!(
                    shown_activity(&binding_dir).unwrap()["event_id"],
                    notify["event_id"]
                );
                seen.notify_id = notify["event_id"].as_str().map(str::to_owned);
                seen.stage = 2;
            }
            // The notify stays one notify over several readings. Then one
            // reading cannot read the child set.
            2 => {
                assert_eq!(
                    shown
                        .as_ref()
                        .and_then(|activity| activity["event_id"].as_str()),
                    seen.notify_id.as_deref()
                );
                seen.sightings += 1;
                if seen.sightings == 4 {
                    set_mode(0o000);
                    seen.stage = 3;
                }
            }
            3 => {
                set_mode(0o600);
                seen.sightings = 0;
                seen.stage = 4;
            }
            // The child's first command is approved and its next one stops at
            // its prompt before the next reading. The child never reads
            // running, and the notify stands for both prompts.
            4 | 5 => {
                assert_eq!(
                    shown
                        .as_ref()
                        .and_then(|activity| activity["event_id"].as_str()),
                    seen.notify_id.as_deref()
                );
                assert_eq!(child().0, json!("waiting"));
                seen.sightings += 1;
                if seen.stage == 4 && seen.sightings == 3 {
                    open_next_permission_prompt(&child_db, 1);
                    seen.stage = 5;
                } else if seen.stage == 5 && seen.sightings == 7 {
                    set_step_payload(&child_db, 2, 2, ANSWERED_PAYLOAD);
                    seen.stage = 6;
                }
            }
            // The tab shows thinking again and the child runs. The child and
            // lead then finish.
            6 if shown_type == Some(json!("thinking")) => {
                assert_eq!(child(), (json!("running"), json!("tool")));
                settle_child_and_lead(&child_db, 2, &conv, &summaries);
                seen.stage = 7;
            }
            _ => {}
        }
        None
    });
    let followed = follow_applying_hooks(&setup, &clock, &req, &hooks);
    *setup.processes.on_read.lock().unwrap() = None;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.stage, 7, "the follower did not show each step");
    assert_eq!(seen.held.as_deref(), Some("ignored"));
    assert_eq!(recorded(&followed), "applied");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_records_no_end_from_one_idle_reading() {
    // One idle reading does not end the turn: the follower records an end
    // only when the next reading, a poll later, shows it too.
    let mut setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let binding_dir = setup.binding_dir("agy", LEAD);
    setup.clock = FOLLOWER_CLOCK;
    let set_idle = move |idle: bool| {
        let (step, status, busy) = if idle {
            (3, "CASCADE_RUN_STATUS_IDLE", 0)
        } else {
            (2, "CASCADE_RUN_STATUS_RUNNING", 1)
        };
        set_step_status(&conv, 1, step);
        run_sqlite(
            &summaries,
            &format!(
                "UPDATE conversation_summaries SET status = '{status}', not_fully_idle = {busy};"
            ),
        );
    };
    let shown = Arc::new(Mutex::new(Vec::new()));
    let watch = Arc::clone(&shown);
    let calls = Arc::new(AtomicUsize::new(0));
    on_agent_read(&setup, move || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        watch
            .lock()
            .unwrap()
            .push(shown_activity(&binding_dir).map(|activity| activity["type"].clone()));
        match n {
            // The follower has read the turn working. One reading finds it
            // idle, and the next working again.
            2 => set_idle(true),
            3 => set_idle(false),
            // The turn ends for good.
            8 => set_idle(true),
            _ => {}
        }
        None
    });
    let followed = follow_every(&setup, &req, Duration::from_millis(5));
    *setup.processes.on_read.lock().unwrap() = None;
    let shown = shown.lock().unwrap();
    assert!(
        shown.len() > 9
            && shown[..10]
                .iter()
                .all(|activity| activity == &Some(json!("thinking"))),
        "{shown:?}"
    );
    assert_eq!(recorded(&followed), "applied");
    assert!(lead_activity(&setup).is_none());
}

/// Register a sub-agent under `LEAD` with a `SessionStart` hook and create its
/// SQLite steps database beside `conv` with step 1 at `status` and `payload`.
#[cfg(target_os = "macos")]
#[track_caller]
fn start_agy_child(setup: &Setup, conv: &Path, child: &str, status: i64, payload: &str) -> PathBuf {
    let env = setup.naming(AGENT_PID);
    let child_dir = link_agy_child(setup, LEAD, child, "Worker");
    let (_, child_tx) = agy_brain_dir(setup, child);
    let child_start = parse_provider_event(
        "agy",
        "SessionStart",
        &json!({
            "hookEventName": "SessionStart",
            "conversationId": child,
            "transcriptPath": child_tx.to_string_lossy(),
            "artifactDirectoryPath": child_dir,
            "cwd": "/tmp/project",
            "lastUserInput": ""
        }),
        &env,
    );
    assert_eq!(child_start.agent_id.as_deref(), Some(child));
    assert_eq!(
        apply_as(setup, &env, &child_start, "00000000000000000350").disposition,
        "applied"
    );
    let child_db = conv.with_file_name(format!("{child}.db"));
    create_steps_with_payload(&child_db, status, payload);
    child_db
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_child_resume_keeps_a_newer_child_hook() {
    use std::sync::mpsc::channel;

    // The follower stamps a sub-agent's resume just after its own mark, so a
    // child hook observed after that mark survives even when the polled step
    // later stops waiting.
    const CHILD: &str = "agy-child-hook-wins";
    let setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let child_db = start_agy_child(&setup, &conv, CHILD, 9, WAITING_PAYLOAD);
    let (child_dir, child_tx) = agy_brain_dir(&setup, CHILD);
    let child_ask = json!({
        "hookEventName": "PreToolUse",
        "conversationId": CHILD,
        "transcriptPath": child_tx.to_string_lossy(),
        "artifactDirectoryPath": child_dir.to_string_lossy(),
        "cwd": "/tmp/project",
        "lastUserInput": "",
        "toolCall": {"name": "ask_question", "id": "child-ask-1"}
    });
    let clock = Ticking(std::sync::atomic::AtomicU64::new(900));
    let binding_dir = setup.binding_dir("agy", LEAD);
    let (hook_sender, hooks) = channel::<HookRequest>();
    #[derive(Default)]
    struct Seen {
        stage: usize,
        polls_after_approve: usize,
        hook_stamp: Option<String>,
        hook_notify_id: Option<String>,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watch = Arc::clone(&seen);
    on_agent_read(&setup, move || {
        let Ok(mut seen) = watch.try_lock() else {
            return None;
        };
        let entry = read_json(binding_dir.join("children.json")).and_then(|value| {
            value["live"]
                .as_array()
                .and_then(|live| live.first().cloned())
        });
        match seen.stage {
            0 => {
                if let Some(child_entry) = entry
                    && child_entry["status"] == "waiting"
                    && child_entry["last_event"] == "permission"
                {
                    let marked = child_entry["last_mono_ns"]
                        .as_str()
                        .unwrap()
                        .parse::<u64>()
                        .unwrap();
                    let hook_stamp = format!("{:020}", marked + 5);
                    let disp = apply_hook_during_poll(&hook_sender, &child_ask, hook_stamp.clone());
                    assert!(disp == "applied" || disp == "skipped", "{disp}");
                    let updated_child =
                        read_json(binding_dir.join("children.json")).unwrap()["live"][0].clone();
                    assert_eq!(updated_child["last_mono_ns"], hook_stamp);
                    assert_eq!(updated_child["status"], "waiting");
                    let hook_notify = shown_activity(&binding_dir).unwrap();
                    assert_eq!(hook_notify["type"], "notify");
                    seen.hook_stamp = Some(hook_stamp);
                    seen.hook_notify_id = hook_notify["event_id"].as_str().map(str::to_owned);
                    set_step_payload(&child_db, 1, 2, ANSWERED_PAYLOAD);
                    seen.stage = 1;
                }
            }
            1 => {
                seen.polls_after_approve += 1;
                let child_entry = entry.expect("child remains counted");
                assert_eq!(child_entry["status"], "waiting");
                assert_eq!(child_entry["last_event"], "permission");
                assert_eq!(
                    child_entry["last_mono_ns"].as_str(),
                    seen.hook_stamp.as_deref()
                );
                assert_eq!(
                    shown_activity(&binding_dir)
                        .and_then(|activity| activity["event_id"].as_str().map(str::to_owned)),
                    seen.hook_notify_id
                );
                if seen.polls_after_approve >= 4 {
                    settle_child_and_lead(&child_db, 1, &conv, &summaries);
                    seen.stage = 2;
                }
            }
            _ => {}
        }
        None
    });
    let followed = follow_applying_hooks(&setup, &clock, &req, &hooks);
    *setup.processes.on_read.lock().unwrap() = None;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.stage, 2);
    assert_eq!(recorded(&followed), "applied");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_follower_kept_out_of_the_lock_writes_nothing() {
    // An Agy turn end needs two readings, so a follower kept out of the lock
    // reads once and writes no record even when the database already shows a
    // canceled turn.
    let setup = claimed_setup();
    let (req, summaries, _conv) = agy_turn_with_step(&setup, 6, ANSWERED_PAYLOAD);
    settle_summaries(&summaries);
    let root = state_root(&setup.env).unwrap();
    let (address, _) = pane_address(&setup.env).unwrap();
    let launch_id = &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"];
    let lock = wezterm_attention::records::turn_follower_lock(
        &root,
        &address,
        launch_id,
        &req.binding_id(),
    );
    let wezterm_attention::turn_follower::TakenTurn::Taken(_other) =
        wezterm_attention::turn_follower::take_turn(
            &lock,
            "another-prompt",
            Duration::from_millis(5),
        )
        .unwrap()
    else {
        panic!("the lock is free");
    };
    let binding_dir = setup.binding_dir("agy", LEAD);
    let snapshot_dir = || -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(&binding_dir)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let path = entry.path();
                path.is_file().then(|| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        fs::read(&path).unwrap(),
                    )
                })
            })
            .collect()
    };
    let before = snapshot_dir();
    let followed = follow_every(&setup, &req, Duration::from_millis(5));
    assert!(
        matches!(
            followed,
            wezterm_attention::turn_follower::Followed::AlreadyFollowed
        ),
        "{followed:?}"
    );
    assert_eq!(snapshot_dir(), before);
    assert_eq!(shown_activity(&binding_dir).unwrap()["type"], "thinking");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_does_not_readd_a_child_stopped_before_its_mark() {
    // A sub-agent that stops between the follower's unlocked read of the child
    // set and its locked mark write must not be added back or raise notify.
    const CHILD: &str = "agy-child-stopped-mid-poll";
    let mut setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let child_db = start_agy_child(&setup, &conv, CHILD, 9, WAITING_PAYLOAD);
    setup.clock = FOLLOWER_CLOCK;
    let binding_dir = setup.binding_dir("agy", LEAD);
    let children_path = binding_dir.join("children.json");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch_removed = Arc::clone(&saw_removed);
    let observed = Arc::new(Mutex::new(Vec::<(Value, Option<Value>)>::new()));
    let watch_observed = Arc::clone(&observed);
    on_agent_read(&setup, move || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        match n {
            // Poll 1 top read: leave CHILD counted so counted_child_ids sees it.
            0 => {}
            // Inside record_agy_user_wait's lock (after counted_child_ids,
            // before mark_child reads children.json): remove CHILD as if its
            // Stop hook committed first.
            1 => {
                let mut record = read_json(children_path.clone()).unwrap();
                record["live"] = json!([]);
                fs::write(&children_path, serde_json::to_vec(&record).unwrap()).unwrap();
                watch_removed.store(true, Ordering::SeqCst);
            }
            // Subsequent polls: record live children and shown activity.
            2..=4 => {
                let record = read_json(children_path.clone()).unwrap();
                watch_observed.lock().unwrap().push((
                    record["live"].clone(),
                    shown_activity(&binding_dir).map(|a| a["type"].clone()),
                ));
            }
            5 => {
                settle_child_and_lead(&child_db, 1, &conv, &summaries);
            }
            _ => {}
        }
        None
    });
    let followed = follow_every(&setup, &req, Duration::from_millis(5));
    *setup.processes.on_read.lock().unwrap() = None;
    assert!(saw_removed.load(Ordering::SeqCst));
    let observed = observed.lock().unwrap();
    assert!(!observed.is_empty());
    for (live, shown_type) in observed.iter() {
        assert_eq!(live, &json!([]), "stopped child was re-added: {live}");
        assert_eq!(
            shown_type,
            &Some(json!("thinking")),
            "stopped child raised activity: {shown_type:?}"
        );
    }
    assert_eq!(recorded(&followed), "applied");
    let record = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(record["live"], json!([]));
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_leaves_a_hook_notify_standing_through_a_sub_agents_wait() {
    // While a hook's notify stands (such as the lead's ask_question), a
    // sub-agent's waiting step marks the child waiting without replacing the
    // hook's notify, and clears the child back to running without taking that
    // notify back.
    const CHILD: &str = "agy-child-under-hook-notify";
    let setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let child_db = start_agy_child(&setup, &conv, CHILD, 2, ANSWERED_PAYLOAD);
    let (lead_dir, lead_tx) = agy_brain_dir(&setup, LEAD);
    let env = setup.naming(AGENT_PID);
    let ask = parse_provider_event(
        "agy",
        "PreToolUse",
        &lead_payload(
            "PreToolUse",
            &lead_tx,
            "hi",
            json!({
                "artifactDirectoryPath": lead_dir.to_string_lossy(),
                "toolCall": {"name": "ask_question", "id": "lead-ask-child-wait"}
            }),
        ),
        &env,
    );
    assert_eq!(
        apply_as(&setup, &env, &ask, "00000000000000000400").disposition,
        "applied"
    );
    let binding_dir = setup.binding_dir("agy", LEAD);
    let hook_notify = shown_activity(&binding_dir).unwrap();
    assert_eq!(hook_notify["type"], "notify");
    let hook_notify_id = hook_notify["event_id"].as_str().unwrap().to_owned();
    let (address, _) = pane_address(&setup.env).unwrap();
    let ack = wezterm_attention::lifecycle::acknowledge_activity(
        &state_root(&setup.env).unwrap(),
        &address,
        &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"],
        &hook_notify_id,
        "00000000020000000000",
    )
    .unwrap();
    assert_eq!(ack.disposition.as_str(), "applied");

    #[derive(Default)]
    struct Seen {
        calls: usize,
        stage: usize,
        sightings: usize,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watch = Arc::clone(&seen);
    let expected_id = hook_notify_id.clone();
    on_agent_read(&setup, move || {
        let Ok(mut seen) = watch.try_lock() else {
            return None;
        };
        seen.calls += 1;
        let shown = shown_activity(&binding_dir);
        let child_entry = first_live_child(&binding_dir);
        match seen.stage {
            0 if seen.calls > 2 => {
                assert_eq!(
                    shown.as_ref().and_then(|a| a["event_id"].as_str()),
                    Some(expected_id.as_str())
                );
                set_step_payload(&child_db, 1, 9, WAITING_PAYLOAD);
                seen.stage = 1;
            }
            1 => {
                assert_eq!(
                    shown.as_ref().and_then(|a| a["event_id"].as_str()),
                    Some(expected_id.as_str())
                );
                if let Some(entry) = child_entry
                    && entry["status"] == "waiting"
                    && entry["last_event"] == "permission"
                {
                    seen.sightings += 1;
                    if seen.sightings >= 3 {
                        set_step_payload(&child_db, 1, 2, ANSWERED_PAYLOAD);
                        seen.sightings = 0;
                        seen.stage = 2;
                    }
                }
            }
            2 => {
                assert_eq!(
                    shown.as_ref().and_then(|a| a["event_id"].as_str()),
                    Some(expected_id.as_str())
                );
                if let Some(entry) = child_entry
                    && entry["status"] == "running"
                    && entry["last_event"] == "tool"
                {
                    seen.sightings += 1;
                    if seen.sightings >= 3 {
                        settle_child_and_lead(&child_db, 1, &conv, &summaries);
                        seen.stage = 3;
                    }
                }
            }
            _ => {}
        }
        None
    });
    let followed = follow_without_concurrent_hooks(&setup, &req);
    *setup.processes.on_read.lock().unwrap() = None;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.stage, 3);
    assert_eq!(recorded(&followed), "applied");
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
    let setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let child_db = start_agy_child(&setup, &conv, CHILD, 2, ANSWERED_PAYLOAD);
    run_sqlite(
        &summaries,
        &format!(
            "INSERT INTO conversation_summaries VALUES ('{CHILD}', 'CASCADE_RUN_STATUS_RUNNING', 1);"
        ),
    );
    let binding_dir = setup.binding_dir("agy", LEAD);
    #[derive(Default)]
    struct Seen {
        calls: usize,
        stage: usize,
        idle_polls: usize,
        wait_polls: usize,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watch = Arc::clone(&seen);
    on_agent_read(&setup, move || {
        let Ok(mut seen) = watch.try_lock() else {
            return None;
        };
        seen.calls += 1;
        let shown = shown_activity(&binding_dir);
        let shown_type = shown.as_ref().map(|activity| activity["type"].clone());
        let child_entry = first_live_child(&binding_dir);
        match seen.stage {
            // After seeing the lead working, flip only the lead idle while the
            // child keeps running.
            0 if seen.calls > 2 => {
                set_step_status(&conv, 1, 3);
                run_sqlite(
                    &summaries,
                    &format!(
                        "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = '{LEAD}';"
                    ),
                );
                seen.stage = 1;
            }
            // Across more than two polls of an idle lead, the turn stays open.
            // Then the child hits a command permission prompt while the lead is
            // still idle.
            1 => {
                assert_eq!(shown_type, Some(json!("thinking")));
                seen.idle_polls += 1;
                if seen.idle_polls >= 5 {
                    set_step_payload(&child_db, 1, 9, WAITING_PAYLOAD);
                    seen.stage = 2;
                }
            }
            // The child's prompt still turns the tab red and marks the child
            // waiting even though the lead reads idle.
            2 if shown_type == Some(json!("notify")) => {
                let entry = child_entry.expect("child counted");
                assert_eq!(entry["status"], "waiting");
                assert_eq!(entry["last_event"], "permission");
                seen.wait_polls += 1;
                if seen.wait_polls >= 4 {
                    // Deny the child prompt: step becomes ERROR (7) and child
                    // summary settles idle with no Stop hook.
                    set_step_payload(&child_db, 1, 7, ANSWERED_PAYLOAD);
                    run_sqlite(
                        &summaries,
                        &format!(
                            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = '{CHILD}';"
                        ),
                    );
                    seen.stage = 3;
                }
            }
            _ => {}
        }
        None
    });
    let followed = follow_without_concurrent_hooks(&setup, &req);
    *setup.processes.on_read.lock().unwrap() = None;
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.stage, 3,
        "follower ended before the child finished (stage {}, idle_polls {})",
        seen.stage, seen.idle_polls
    );
    assert_eq!(recorded(&followed), "applied");
    assert!(lead_activity(&setup).is_none());
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    let live = children["live"].as_array().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["status"], "running");
    assert_eq!(live[0]["last_event"], "tool");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_clears_a_marked_child_when_denial_and_lead_idle_land_together() {
    // When a sub-agent's permission prompt is denied and both the child and
    // lead settle idle (or the lead cancels) before the next poll, the
    // follower clears its waiting mark on the child before exiting.
    for (lead_step_status, child_step_status) in [(3, 7), (6, 6)] {
        const CHILD: &str = "agy-child-denied-with-lead";
        let setup = claimed_setup();
        let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
        let child_db = start_agy_child(&setup, &conv, CHILD, 9, WAITING_PAYLOAD);
        run_sqlite(
            &summaries,
            &format!(
                "INSERT INTO conversation_summaries VALUES ('{CHILD}', 'CASCADE_RUN_STATUS_RUNNING', 1);"
            ),
        );
        let flipped = deny_waiting_child(
            &setup,
            summaries,
            child_db,
            child_step_status,
            conv,
            lead_step_status,
        );
        let followed = follow_without_concurrent_hooks(&setup, &req);
        *setup.processes.on_read.lock().unwrap() = None;
        assert!(flipped.load(Ordering::SeqCst));
        assert_eq!(recorded(&followed), "applied");
        assert!(lead_activity(&setup).is_none());
        let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
        let live = children["live"].as_array().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(
            (live[0]["status"].clone(), live[0]["last_event"].clone()),
            (json!("running"), json!("tool")),
            "lead_step={lead_step_status} child_step={child_step_status}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_retains_child_mark_when_remark_write_fails() {
    // If re-marking a sub-agent for a second permission prompt fails once and
    // that prompt is approved before the next reading, the follower still
    // remembers its earlier mark, clears the child back to running, and takes
    // back its notify.
    const CHILD: &str = "agy-child-remark-fail";
    let setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let child_db = start_agy_child(&setup, &conv, CHILD, 9, WAITING_PAYLOAD);
    let binding_dir = setup.binding_dir("agy", LEAD);
    let activity_path = binding_dir.join("activity.json");
    let restore_activity = activity_path.clone();
    #[derive(Default)]
    struct Seen {
        stage: usize,
        polls: usize,
        cleared: bool,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watch = Arc::clone(&seen);
    on_agent_read(&setup, move || {
        let Ok(mut seen) = watch.try_lock() else {
            return None;
        };
        let shown = shown_activity(&binding_dir);
        let child_entry = first_live_child(&binding_dir);
        match seen.stage {
            // Wait for prompt 1 to be marked waiting + notify. Then advance to
            // prompt 2 while blocking writes to activity.json so re-marking fails.
            0 => {
                if waiting_child_notify(shown.as_ref(), child_entry.as_ref()) {
                    open_next_permission_prompt(&child_db, 1);
                    fs::set_permissions(&activity_path, fs::Permissions::from_mode(0o000)).unwrap();
                    seen.polls = 0;
                    seen.stage = 1;
                }
            }
            // Let at least one poll fail the re-mark write, then restore
            // permissions and approve prompt 2.
            1 => {
                seen.polls += 1;
                if seen.polls >= 2 {
                    fs::set_permissions(&activity_path, fs::Permissions::from_mode(0o600)).unwrap();
                    set_step_payload(&child_db, 2, 2, ANSWERED_PAYLOAD);
                    seen.polls = 0;
                    seen.stage = 2;
                }
            }
            // Both the child mark and the follower's notify must clear back to
            // running/thinking rather than staying stuck.
            2 => {
                seen.polls += 1;
                let activity_thinking = shown.as_ref().is_some_and(|a| a["type"] == "thinking");
                let child_running = child_entry
                    .as_ref()
                    .is_some_and(|c| c["status"] == "running" && c["last_event"] == "tool");
                if activity_thinking && child_running {
                    seen.cleared = true;
                    settle_child_and_lead(&child_db, 2, &conv, &summaries);
                    seen.stage = 3;
                } else if seen.polls >= 20 {
                    // Fail promptly instead of waiting for the 10 s timeout.
                    settle_child_and_lead(&child_db, 2, &conv, &summaries);
                    seen.stage = 3;
                }
            }
            _ => {}
        }
        None
    });
    let followed = follow_without_concurrent_hooks(&setup, &req);
    *setup.processes.on_read.lock().unwrap() = None;
    let _ = fs::set_permissions(&restore_activity, fs::Permissions::from_mode(0o600));
    let seen = seen.lock().unwrap();
    assert!(
        seen.cleared,
        "child mark and notify stayed stuck after failed re-mark write"
    );
    assert_eq!(recorded(&followed), "applied");
}

#[cfg(target_os = "macos")]
#[test]
fn agy_continuation_turn_follower_clears_notify_after_denied_sub_agent_prompt() {
    // In a continuation invocation (no new lead observation after an earlier
    // Stop), the follower's notify replaces thinking in activity.json. When
    // that prompt is denied and both child and lead settle idle, the interrupt
    // still recognizes the active continuation and clears the tab instead of
    // skipping and leaving notify stuck.
    const CHILD: &str = "agy-child-continuation-deny";
    let setup = claimed_setup();
    let (_req0, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let (lead_dir, lead_tx) = agy_brain_dir(&setup, LEAD);
    let env = setup.naming(AGENT_PID);
    let stop = parse_provider_event(
        "agy",
        "Stop",
        &completed_stop(
            &lead_tx,
            "hi",
            0,
            json!({"artifactDirectoryPath": lead_dir.to_string_lossy()}),
        ),
        &env,
    );
    assert_eq!(
        apply_as(&setup, &env, &stop, "00000000000000000400").disposition,
        "applied"
    );
    let cont_pre = parse_provider_event(
        "agy",
        "PreInvocation",
        &pre_invocation(
            &lead_tx,
            "hi",
            1,
            1,
            json!({"artifactDirectoryPath": lead_dir.to_string_lossy()}),
        ),
        &env,
    );
    assert_eq!(
        apply_as(&setup, &env, &cont_pre, "00000000000000000500").disposition,
        "applied"
    );
    let req = last_request(&setup);
    let child_dir = link_agy_child(&setup, LEAD, CHILD, "Worker");
    let (_, child_tx) = agy_brain_dir(&setup, CHILD);
    let child_start = parse_provider_event(
        "agy",
        "SessionStart",
        &json!({
            "hookEventName": "SessionStart",
            "conversationId": CHILD,
            "transcriptPath": child_tx.to_string_lossy(),
            "artifactDirectoryPath": child_dir,
            "cwd": "/tmp/project",
            "lastUserInput": ""
        }),
        &env,
    );
    assert_eq!(
        apply_as(&setup, &env, &child_start, "00000000000000000550").disposition,
        "applied"
    );
    let child_db = conv.with_file_name(format!("{CHILD}.db"));
    create_steps_with_payload(&child_db, 9, WAITING_PAYLOAD);
    run_sqlite(
        &summaries,
        &format!(
            "INSERT INTO conversation_summaries VALUES ('{CHILD}', 'CASCADE_RUN_STATUS_RUNNING', 1);"
        ),
    );

    let denied = deny_waiting_child(&setup, summaries, child_db, 7, conv, 3);
    let followed = follow_without_concurrent_hooks(&setup, &req);
    *setup.processes.on_read.lock().unwrap() = None;
    assert!(denied.load(Ordering::SeqCst));
    assert_eq!(recorded(&followed), "applied");
    assert!(lead_activity(&setup).is_none());
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    let live = children["live"].as_array().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(
        (live[0]["status"].clone(), live[0]["last_event"].clone()),
        (json!("running"), json!("tool"))
    );
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_clears_idle_lead_despite_corrupt_child_or_old_pending_step() {
    // Once the lead itself reads idle twice, a corrupt child database, an
    // invalid children.json, or an old PENDING step whose child summary row is
    // already idle must not hold the tab on thinking indefinitely.
    for case in [
        "garbage_child_db",
        "invalid_children_json",
        "old_pending_child_step",
    ] {
        const CHILD: &str = "agy-child-non-blocking";
        let setup = claimed_setup();
        let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
        let child_db = start_agy_child(&setup, &conv, CHILD, 2, ANSWERED_PAYLOAD);
        let binding_dir = setup.binding_dir("agy", LEAD);
        let children_path = binding_dir.join("children.json");
        let calls = Arc::new(AtomicUsize::new(0));
        on_agent_read(&setup, move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 2 {
                match case {
                    "garbage_child_db" => {
                        fs::write(&child_db, b"not a sqlite database").unwrap();
                    }
                    "invalid_children_json" => {
                        fs::write(&children_path, b"{not json").unwrap();
                    }
                    "old_pending_child_step" => {
                        set_step_status(&child_db, 1, 1);
                        run_sqlite(
                            &summaries,
                            &format!(
                                "INSERT INTO conversation_summaries VALUES ('{CHILD}', 'CASCADE_RUN_STATUS_IDLE', 0);"
                            ),
                        );
                    }
                    _ => unreachable!(),
                }
                set_step_status(&conv, 1, 3);
                run_sqlite(
                    &summaries,
                    &format!(
                        "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = '{LEAD}';"
                    ),
                );
            }
            None
        });
        let followed = follow_every(&setup, &req, Duration::from_millis(5));
        *setup.processes.on_read.lock().unwrap() = None;
        assert_eq!(recorded(&followed), "applied", "case={case}");
        assert!(lead_activity(&setup).is_none(), "case={case}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_history_lost_idle_does_not_arm_end_gate() {
    // Under execution_history_lost, an Idle reading is suppressed and must not
    // arm the two-reading end gate: a single Canceled reading right after it
    // followed by Working must leave the turn open until two Canceled readings
    // appear in a row.
    let mut setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let prompts_path = setup.binding_dir("agy", LEAD).join("prompts.json");
    let mut prompts: Value = load_json(&prompts_path);
    prompts["execution_history_lost"] = json!(true);
    fs::write(&prompts_path, serde_json::to_vec(&prompts).unwrap()).unwrap();
    setup.clock = FOLLOWER_CLOCK;
    let binding_dir = setup.binding_dir("agy", LEAD);
    let polls = Arc::new(AtomicUsize::new(0));
    let saw_working_after_single_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = Arc::clone(&saw_working_after_single_cancel);
    on_agent_read(&setup, move || {
        let n = polls.fetch_add(1, Ordering::SeqCst);
        match n {
            // Poll 0..1: lead works. Poll 2: flip to suppressed Idle.
            2 => {
                set_step_status(&conv, 1, 3);
                settle_summaries(&summaries);
            }
            // Poll 4: one Canceled reading after suppressed Idle (must not end).
            4 => {
                set_step_status(&conv, 1, 6);
            }
            // Poll 5: back to Working before a second Canceled reading.
            5 => {
                set_step_status(&conv, 1, 2);
                run_sqlite(
                    &summaries,
                    "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_RUNNING', not_fully_idle = 1;",
                );
            }
            // Poll 7: confirm turn stayed open, then enter two Canceled reads.
            7 => {
                if shown_activity(&binding_dir)
                    .as_ref()
                    .is_some_and(|a| a["type"] == "thinking")
                {
                    watch.store(true, Ordering::SeqCst);
                }
                set_step_status(&conv, 1, 6);
                settle_summaries(&summaries);
            }
            _ => {}
        }
        None
    });
    let followed = follow_every(&setup, &req, Duration::from_millis(5));
    *setup.processes.on_read.lock().unwrap() = None;
    assert!(
        saw_working_after_single_cancel.load(Ordering::SeqCst),
        "single Canceled reading after history-lost Idle ended the turn prematurely"
    );
    assert_eq!(recorded(&followed), "applied");
    assert!(lead_activity(&setup).is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn agy_turn_follower_skipped_without_event_id_keeps_ours_for_resume() {
    // When record_agy_user_wait returns Disposition::Skipped with event_id None
    // (such as a transient prompts.json read failure inside the lock), the
    // follower must not drop self.ours or record an unwritten child mark, so
    // prompt approval still takes back the standing notify.
    const CHILD: &str = "agy-child-skipped-no-id";
    let setup = claimed_setup();
    let (req, summaries, conv) = agy_turn_with_step(&setup, 2, ANSWERED_PAYLOAD);
    let child_db = start_agy_child(&setup, &conv, CHILD, 9, WAITING_PAYLOAD);
    let binding_dir = setup.binding_dir("agy", LEAD);
    let prompts_path = binding_dir.join("prompts.json");
    let restore_prompts = prompts_path.clone();
    #[derive(Default)]
    struct Seen {
        stage: usize,
        blocked_write: bool,
        polls: usize,
        cleared: bool,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watch = Arc::clone(&seen);
    on_agent_read(&setup, move || {
        let Ok(mut seen) = watch.try_lock() else {
            return None;
        };
        let shown = shown_activity(&binding_dir);
        let child_entry = first_live_child(&binding_dir);
        match seen.stage {
            // Wait until prompt 1 is marked waiting + notify, then advance to
            // prompt 2 so the next poll calls record_agy_user_wait(Asked).
            0 => {
                if waiting_child_notify(shown.as_ref(), child_entry.as_ref()) {
                    open_next_permission_prompt(&child_db, 1);
                    seen.stage = 1;
                }
            }
            // Inside record_agy_user_wait's lock for prompt 2: make
            // prompts.json unreadable so inner latest_prompt_is returns false
            // -> Skipped { event_id: None }.
            1 => {
                fs::set_permissions(&prompts_path, fs::Permissions::from_mode(0o000)).unwrap();
                seen.blocked_write = true;
                seen.stage = 2;
            }
            // Top of next poll (before outer latest_prompt_is): restore
            // prompts.json and approve prompt 2.
            2 => {
                fs::set_permissions(&prompts_path, fs::Permissions::from_mode(0o600)).unwrap();
                set_step_payload(&child_db, 2, 2, ANSWERED_PAYLOAD);
                seen.polls = 0;
                seen.stage = 3;
            }
            // Both notify and child mark must clear back to thinking/running.
            3 => {
                seen.polls += 1;
                let activity_thinking = shown.as_ref().is_some_and(|a| a["type"] == "thinking");
                let child_running = child_entry
                    .as_ref()
                    .is_some_and(|c| c["status"] == "running" && c["last_event"] == "tool");
                if activity_thinking && child_running {
                    seen.cleared = true;
                    settle_child_and_lead(&child_db, 2, &conv, &summaries);
                    seen.stage = 4;
                } else if seen.polls >= 20 {
                    settle_child_and_lead(&child_db, 2, &conv, &summaries);
                    seen.stage = 4;
                }
            }
            _ => {}
        }
        None
    });
    let followed = follow_without_concurrent_hooks(&setup, &req);
    *setup.processes.on_read.lock().unwrap() = None;
    let _ = fs::set_permissions(&restore_prompts, fs::Permissions::from_mode(0o600));
    let seen = seen.lock().unwrap();
    assert!(seen.blocked_write);
    assert!(
        seen.cleared,
        "notify stayed stuck after Skipped(event_id: None) cleared self.ours"
    );
    assert_eq!(recorded(&followed), "applied");
}

#[test]
fn agy_hook_outcome_reports_observation_kind() {
    let setup = claimed_setup();
    bind_lead(&setup);
    let stop = event(
        "agy",
        "Stop",
        LEAD,
        json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
    );
    let outcome = apply_provider_event_with_outcome(
        &stop,
        &setup.env,
        "00000000000000000300",
        &setup.ports(),
    );
    assert!(outcome.observation_id.is_some());
    assert_eq!(
        outcome.observation_kind.as_deref(),
        Some("response_finished")
    );
}

#[test]
fn agy_stop_ids_conflict_is_atomic_and_self_kill_and_delayed_child_kill_work() {
    let setup = claimed_setup();
    bind_lead(&setup);
    let c1_dir = link_agy_child(&setup, LEAD, "c1", "worker");
    let c2_dir = link_agy_child(&setup, LEAD, "c2", "worker");
    for (cid, dir, ts) in [
        ("c1", &c1_dir, "00000000000000000300"),
        ("c2", &c2_dir, "00000000000000000350"),
    ] {
        let start = child_event("SessionStart", cid, dir, json!({}));
        assert_eq!(setup.apply(&start, ts).disposition, "applied");
    }

    // 1. Multi-id StopIds from lead where 2nd id conflicts at equal order
    // leaves children.json completely unchanged (c1 stays live).
    let before_children =
        fs::read_to_string(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    let conflict_kill = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_children_payload("call-k-conflict", &["c1", "c2"]),
    );
    let res = setup.apply(&conflict_kill, "00000000000000000350");
    assert_eq!(res.disposition, "partial", "{res:?}");
    let after_children =
        fs::read_to_string(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(before_children, after_children);

    // 2. Child apply_child with StopIds conflict commits neither transition.
    let child_conflict = child_event(
        "PostToolUse",
        "c1",
        &c1_dir,
        kill_children_payload("child-k-conflict", &["c2"]),
    );
    let res = setup.apply(&child_conflict, "00000000000000000350");
    assert_eq!(res.disposition, "conflict", "{res:?}");
    let after_child_conflict =
        fs::read_to_string(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(before_children, after_child_conflict);

    // 3. Delayed child PostToolUse where caller's own Tool is older than its
    // latest timestamp still applies StopIds for an older target child.
    let c1_newer = child_event(
        "PreToolUse",
        "c1",
        &c1_dir,
        json!({
            "toolCall": {"name": "run_command", "id": "c1-run"}
        }),
    );
    assert_eq!(
        setup.apply(&c1_newer, "00000000000000000400").disposition,
        "applied"
    );
    let delayed_kill = child_event(
        "PostToolUse",
        "c1",
        &c1_dir,
        kill_children_payload("c1-kill-c2", &["c2"]),
    );
    let res = setup.apply(&delayed_kill, "00000000000000000380");
    assert_eq!(res.disposition, "applied", "{res:?}");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 1);
    assert_eq!(children["live"][0]["agent_id"], "c1");

    // 4. Child self-kill removes itself cleanly without self-conflicting.
    let self_kill = child_event(
        "PostToolUse",
        "c1",
        &c1_dir,
        kill_children_payload("c1-self-kill", &["c1"]),
    );
    let res = setup.apply(&self_kill, "00000000000000000450");
    assert_eq!(res.disposition, "applied", "{res:?}");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 0);
}

#[test]
fn agy_sequential_waiting_child_kills_and_delayed_kills_preserve_notify_semantics() {
    let setup = claimed_setup();
    bind_lead(&setup);
    for (cid, ts, expected) in [
        ("w1", "00000000000000000310", "applied"),
        ("w2", "00000000000000000320", "skipped"),
    ] {
        let dir = link_agy_child(&setup, LEAD, cid, "worker");
        let ask = child_event(
            "PreToolUse",
            cid,
            &dir,
            json!({
                "toolCall": {"name": "ask_question", "id": format!("q-{cid}")}
            }),
        );
        assert_eq!(setup.apply(&ask, ts).disposition, expected);
    }
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 2);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");

    // Kill w1 first: w1 must be removed from children.json while w2 still holds notify.
    let kill_w1 = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_children_payload("kill-w1", &["w1"]),
    );
    let res1 = setup.apply(&kill_w1, "00000000000000000350");
    assert_eq!(res1.disposition, "applied", "{res1:?}");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 1);
    assert_eq!(children["live"][0]["agent_id"], "w2");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");

    // Kill w2 second: clears w2 and releases notify back to thinking.
    let kill_w2 = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_children_payload("kill-w2", &["w2"]),
    );
    let res2 = setup.apply(&kill_w2, "00000000000000000360");
    assert_eq!(res2.disposition, "applied", "{res2:?}");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 0);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");

    // Newer waiting child w3 at t=460 must survive both delayed kill and delayed kill_all at t=450.
    let w3_dir = link_agy_child(&setup, LEAD, "w3", "worker");
    let ask_w3 = child_event(
        "PreToolUse",
        "w3",
        &w3_dir,
        json!({
            "toolCall": {"name": "ask_question", "id": "q-w3"}
        }),
    );
    assert_eq!(
        setup.apply(&ask_w3, "00000000000000000460").disposition,
        "applied"
    );
    let delayed_kill_w3 = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_children_payload("delayed-kill-w3", &["w3"]),
    );
    setup.apply(&delayed_kill_w3, "00000000000000000450");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 1);

    let delayed_kill_all = event(
        "agy",
        "PostToolUse",
        LEAD,
        json!({
            "toolCall": {
                "name": "manage_subagents",
                "id": "delayed-kill-all",
                "args": {"Action": "kill_all"}
            },
            "error": ""
        }),
    );
    setup.apply(&delayed_kill_all, "00000000000000000450");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 1);
}

#[test]
fn agy_malformed_post_tool_error_generic_child_post_tool_and_grandchild_parent_id() {
    let setup = claimed_setup();
    bind_lead(&setup);

    // 1. Malformed non-string PostToolUse.error fails closed without killing subagents.
    let c1_dir = link_agy_child(&setup, LEAD, "c1", "worker");
    let child_ask = child_event(
        "PreToolUse",
        "c1",
        &c1_dir,
        json!({
            "toolCall": {"name": "ask_question", "id": "q-1"}
        }),
    );
    assert_eq!(
        setup.apply(&child_ask, "00000000000000000300").disposition,
        "applied"
    );
    for args in [
        json!({"Action": "kill", "ConversationIds": ["c1"]}),
        json!({"Action": "kill_all"}),
    ] {
        let bad_kill = event(
            "agy",
            "PostToolUse",
            LEAD,
            json!({
                "toolCall": {"name": "manage_subagents", "id": "bad-err", "args": args},
                "error": 123
            }),
        );
        assert!(bad_kill.stopped_child_ids.is_empty());
        assert!(bad_kill.in_flight_task_ids.is_none());
        assert_eq!(bad_kill.action, ProviderAction::Observation);
        setup.apply(&bad_kill, "00000000000000000320");
    }
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 1);

    // 2. Generic child PostToolUse (e.g. run_command) stays Observation and
    // preserves child Waiting state so lead PreToolUse cannot clear notify.
    let generic_child_post = child_event(
        "PostToolUse",
        "c1",
        &c1_dir,
        json!({
            "toolCall": {"name": "run_command", "id": "run-1"},
            "error": ""
        }),
    );
    assert_eq!(generic_child_post.action, ProviderAction::Observation);
    setup.apply(&generic_child_post, "00000000000000000340");
    let lead_tool = event(
        "agy",
        "PreToolUse",
        LEAD,
        json!({"toolCall": {"name": "run_command", "id": "lead-run"}}),
    );
    setup.apply(&lead_tool, "00000000000000000350");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");

    // 3. Grandchild walks messages/*.json upward through mid-child to the root lead session id.
    let _mid_dir = link_agy_child(&setup, LEAD, "mid-child", "Worker");
    let grand_dir = link_agy_child(&setup, "mid-child", "leaf-grand", "Worker");
    let grand_ev = parse_provider_event(
        "agy",
        "SessionStart",
        &json!({
            "hookEventName": "SessionStart",
            "conversationId": "leaf-grand",
            "artifactDirectoryPath": grand_dir,
            "lastUserInput": ""
        }),
        &setup.env,
    );
    assert_eq!(grand_ev.provider_session_id.as_deref(), Some(LEAD));
    assert_eq!(grand_ev.agent_id.as_deref(), Some("leaf-grand"));
}

#[test]
fn agy_rejected_transcript_and_corrupt_user_input_fail_closed() {
    use std::os::unix::fs::symlink;

    let setup = claimed_setup();
    let (_, tx) = agy_brain_dir(&setup, LEAD);
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "turn1"),
            done_step(1, "PLANNER_RESPONSE", "PRIOR_REPLY"),
            done_step(2, "SYSTEM_MESSAGE", "wakeup"),
        ],
    );
    let tx_link = setup._scratch.0.join("tx-symlink.jsonl");
    symlink(&tx, &tx_link).unwrap();

    bind_lead(&setup);

    // Symlinked and rejected relative transcriptPath on PreInvocation(inv=0)
    // must never emit PromptSubmitted or deliver stale lastUserInput.
    for (idx, bad_path) in [
        tx_link.to_string_lossy().into_owned(),
        "relative/transcript.jsonl".to_owned(),
    ]
    .into_iter()
    .enumerate()
    {
        let (sink, consumer) = capture_delivery(
            &setup,
            format!("bad-tx-delivery-{idx}.json"),
            &format!("bad-tx-consumer-{idx}"),
        );
        let pre = json!({
            "hookEventName": "PreInvocation",
            "conversationId": LEAD,
            "transcriptPath": bad_path,
            "cwd": "/tmp/project",
            "lastUserInput": "stale prompt",
            "invocationNum": 0,
            "initialNumSteps": 3
        });
        successful_hook(
            &setup,
            "PreInvocation",
            &pre,
            &[
                "--consumer",
                consumer.to_str().unwrap(),
                "--consumer-timeout-ms",
                "5000",
                "--include-prompt",
            ],
        );
        let delivery: Value = load_json(&sink);
        assert!(delivery.get("observation_id").is_none());
        assert!(delivery.get("observation_kind").is_none());
        assert_eq!(delivery["prompt"], json!({"availability": "unsupported"}));
    }

    // Corrupt USER_INPUT boundary in transcript prevents leaking PRIOR_REPLY on Stop.
    write_corrupt_user_input(&tx, "turn1");
    let (stop_sink, stop_consumer) = capture_delivery(
        &setup,
        "corrupt-stop-delivery.json",
        "corrupt-stop-consumer",
    );
    let stop_payload = completed_stop(&tx, "turn2", 0, json!({}));
    successful_hook(
        &setup,
        "Stop",
        &stop_payload,
        &strict_consumer_flags(&stop_consumer, "--include-reply"),
    );
    let stop_delivery: Value = load_json(&stop_sink);
    assert_eq!(stop_delivery["reply"], json!({"availability": "absent"}));
}

#[cfg(target_os = "macos")]
#[test]
fn agy_follower_guards_missing_initial_steps_corrupt_conv_db_and_foreign_db() {
    use std::os::unix::fs::symlink;

    // 1. Missing initialNumSteps omits conv_db so an older canceled step
    // cannot falsely fire user_interrupt while summaries says RUNNING.
    {
        let setup = claimed_setup();
        let req = start_follower_invocation(&setup, 3, "turn2", json!({}));
        let turn = follower_turn(&req);
        assert!(
            turn.conv_db.is_none(),
            "missing initialNumSteps must omit conv_db"
        );
        let summaries = PathBuf::from(&turn.summaries_db);
        let conv = setup
            ._scratch
            .0
            .join("app_data")
            .join("conversations")
            .join(format!("{LEAD}.db"));
        create_lead_summary(&summaries, "CASCADE_RUN_STATUS_RUNNING", 1);
        run_sqlite(
            &conv,
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);
             INSERT INTO steps VALUES (1, 6);",
        );
        let polls = Arc::new(AtomicUsize::new(0));
        *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
            if pid == AGENT_PID && polls.fetch_add(1, Ordering::SeqCst) >= 3 {
                return Some(ProcessRead::Gone);
            }
            None
        }));
        let followed = follow_every(&setup, &req, Duration::from_millis(10));
        *setup.processes.on_read.lock().unwrap() = None;
        assert!(matches!(
            followed,
            wezterm_attention::turn_follower::Followed::HostGone
        ));
        assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    }

    // 2. Corrupt conv_db mid-ask_question after seen_working=true must NOT
    // fall through to summaries IDLE/nfi=0 and falsely interrupt the wait.
    {
        let setup = claimed_setup();
        let req = start_follower_invocation(&setup, 0, "ask", json!({"initialNumSteps": 1}));
        let (summaries, conv) = follower_databases(&req);
        create_lead_summary(&summaries, "CASCADE_RUN_STATUS_IDLE", 0);
        run_sqlite(
            &conv,
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);
             INSERT INTO steps VALUES (1, 9);",
        );
        let polls = Arc::new(AtomicUsize::new(0));
        let conv_clone = conv.clone();
        on_agent_read(&setup, move || {
            let n = polls.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                fs::write(&conv_clone, b"corrupt-sqlite").unwrap();
            } else if n >= 4 {
                return Some(ProcessRead::Gone);
            }
            None
        });
        let followed = follow_every(&setup, &req, Duration::from_millis(10));
        *setup.processes.on_read.lock().unwrap() = None;
        assert!(matches!(
            followed,
            wezterm_attention::turn_follower::Followed::HostGone
        ));
        assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    }

    // 3. Symlinked summaries_db exits immediately with AgyStatusRefused(Foreign).
    {
        let setup = claimed_setup();
        let req = start_follower_invocation(&setup, 0, "hi", json!({}));
        let summaries = PathBuf::from(&follower_turn(&req).summaries_db);
        fs::create_dir_all(summaries.parent().unwrap()).unwrap();
        let real = setup._scratch.0.join("real-summaries.db");
        fs::write(&real, b"").unwrap();
        symlink(&real, &summaries).unwrap();
        let followed = follow_every(&setup, &req, Duration::from_millis(10));
        assert!(matches!(
            followed,
            wezterm_attention::turn_follower::Followed::AgyStatusRefused(
                wezterm_attention::agy_status::Unreadable::Foreign
            )
        ));
    }
}

#[test]
fn agy_delayed_self_kill_ignores_empty_transcript_fails_closed_and_delayed_lead_kill_runs_past_unheld_notify()
 {
    let setup = claimed_setup();
    bind_lead(&setup);

    // 1. Delayed child PostToolUse self-kill returns Ignored (not Skipped)
    // matching ChildTransition::Stop parity.
    let self_c_dir = link_agy_child(&setup, LEAD, "self-c", "worker");
    let start_c = child_event("SessionStart", "self-c", &self_c_dir, json!({}));
    assert_eq!(
        setup.apply(&start_c, "00000000000000000300").disposition,
        "applied"
    );
    let delayed_self_kill = child_event(
        "PostToolUse",
        "self-c",
        &self_c_dir,
        kill_children_payload("self-kill-old", &["self-c"]),
    );
    let res = setup.apply(&delayed_self_kill, "00000000000000000250");
    assert_eq!(res.disposition, "ignored", "{res:?}");

    // 2. Empty-string transcriptPath on lead PreInvocation(inv=0) fails closed
    // (no PromptSubmitted observation, dropped_fields diagnostic reported).
    let empty_tx_pre = parse_provider_event(
        "agy",
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": LEAD,
            "transcriptPath": "",
            "cwd": "/tmp/project",
            "lastUserInput": "stale prompt",
            "invocationNum": 0
        }),
        &setup.env,
    );
    assert!(empty_tx_pre.observation.is_none());
    assert!(empty_tx_pre.diagnostic.is_some());

    // 3. Delayed lead manage_subagents kill for child A (t=400) still removes A
    // even when child B's newer notify (t=500) is no longer held (B answered at t=550).
    let child_a_dir = link_agy_child(&setup, LEAD, "child-a", "worker");
    let child_b_dir = link_agy_child(&setup, LEAD, "child-b", "worker");
    let start_a = child_event("SessionStart", "child-a", &child_a_dir, json!({}));
    assert_eq!(
        setup.apply(&start_a, "00000000000000000350").disposition,
        "applied"
    );
    let ask_b = child_event(
        "PreToolUse",
        "child-b",
        &child_b_dir,
        json!({
            "toolCall": {"name": "ask_question", "id": "q-b"}
        }),
    );
    assert_eq!(
        setup.apply(&ask_b, "00000000000000000500").disposition,
        "applied"
    );
    let answer_b = child_event(
        "PostToolUse",
        "child-b",
        &child_b_dir,
        json!({
            "toolCall": {"name": "ask_question", "id": "q-b"},
            "error": ""
        }),
    );
    assert_eq!(
        setup.apply(&answer_b, "00000000000000000550").disposition,
        "applied"
    );
    let delayed_kill_a = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_children_payload("kill-a-delayed", &["child-a"]),
    );
    let res = setup.apply(&delayed_kill_a, "00000000000000000400");
    assert_eq!(res.disposition, "applied", "{res:?}");
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    let live_ids: Vec<&str> = children["live"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["agent_id"].as_str().unwrap())
        .collect();
    assert!(!live_ids.contains(&"child-a"), "{live_ids:?}");
    assert!(live_ids.contains(&"child-b"), "{live_ids:?}");
    // Newer notify at t=500 stays preserved.
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");

    // 4. USER_CANCELED Stop reconciles live children to empty while clearing activity.
    let cancel = event(
        "agy",
        "Stop",
        LEAD,
        json!({"terminationReason": "USER_CANCELED", "fullyIdle": true, "executionId": "turn-c"}),
    );
    assert_eq!(
        setup.apply(&cancel, "00000000000000000600").disposition,
        "applied"
    );
    assert!(lead_activity(&setup).is_none());
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 0);

    // 5. Lazy binding refusal under a shell claim without host proof when
    // another binding is already active aborts without replacing the binding.
    let (_, other_tx) = agy_brain_dir(&setup, "other-session");
    write_jsonl(&other_tx, &[done_step(0, "USER_INPUT", "other")]);
    let other_pre = parse_provider_event(
        "agy",
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "other-session",
            "transcriptPath": other_tx.to_string_lossy(),
            "cwd": "/tmp/project",
            "lastUserInput": "other",
            "invocationNum": 0
        }),
        &setup.env,
    );
    let refused = setup.apply(&other_pre, "00000000000000000700");
    assert_eq!(refused.disposition, "conflict", "{refused:?}");
    assert_eq!(
        refused.diagnostic.as_ref().map(|d| d.code.as_str()),
        Some("binding_conflict")
    );
}

#[test]
fn claude_stop_hold_check_still_runs_when_optional_observation_field_is_malformed() {
    let setup = claimed_setup();
    setup.apply(
        &event(
            "claude",
            "SessionStart",
            "c-hold",
            json!({"source": "startup"}),
        ),
        "00000000000000000200",
    );
    let checker = make_executable(
        &setup,
        "claude-hold-check",
        "/bin/cat >/dev/null\nprintf '{\"hold\":true,\"answer\":\"still_waiting\"}\\n'",
    );
    let check_arg = format!("jev={}", checker.display());
    // Malformed stop_hook_active (non-bool) causes observation parsing to fail
    // (event.observation = None), while activity_type is still "stop".
    let stop_payload = json!({
        "hook_event_name": "Stop",
        "session_id": "c-hold",
        "transcript_path": "/tmp/c-hold.jsonl",
        "cwd": "/tmp/project",
        "last_assistant_message": "Waiting for background job",
        "background_tasks": [{"id": "bg-1", "type": "shell", "status": "running", "description": "bg task"}],
        "stop_hook_active": "not-a-bool"
    });
    let out = run_hook(
        &setup,
        &[
            "hooks",
            "event",
            "claude",
            "Stop",
            "--hold-check",
            &check_arg,
            "--debug",
        ],
        &stop_payload,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let act = shown_activity(&setup.binding_dir("claude", "c-hold")).unwrap();
    assert_eq!(act["type"], "stop");
    assert_eq!(act["hold_notes"]["jev"]["hold"], json!(true));
}

#[cfg(target_os = "macos")]
#[test]
fn agy_follower_clears_esc_during_stop_hook_continuation_without_new_observation() {
    let mut setup = claimed_setup();
    let req = start_follower_invocation(
        &setup,
        0,
        "cont",
        json!({"executionId": "exec-cont", "initialNumSteps": 1}),
    );
    let (lead_dir, lead_tx) = agy_brain_dir(&setup, LEAD);
    let env = setup.naming(AGENT_PID);

    // Normal Stop ends attempt 1 (ResponseFinished at t=400).
    let stop1 = parse_provider_event(
        "agy",
        "Stop",
        &completed_stop(&lead_tx, "cont", 0, json!({"executionId": "exec-cont"})),
        &env,
    );
    apply_as(&setup, &env, &stop1, "00000000000000000400");

    // Once Stop(0) lands after invocation 0, follower #1 sees its invocation
    // ended and exits Skipped immediately.
    let (summaries, conv) = follower_databases(&req);
    create_lead_summary(&summaries, "CASCADE_RUN_STATUS_RUNNING", 1);
    run_sqlite(
        &conv,
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);",
    );
    let followed_idle = follow_every(&setup, &req, Duration::from_millis(10));
    assert_eq!(recorded(&followed_idle), "skipped");

    // Stop hook continuation resumes the same turn with PreInvocation(inv=1),
    // writing thinking at t=500 with NO lead observation and spawning a new
    // invocation-scoped follower even while follower #1's lock is still held.
    let (address, _) = pane_address(&env).unwrap();
    let lock_path = wezterm_attention::records::turn_follower_lock(
        &state_root(&env).unwrap(),
        &address,
        &env["WEZTERM_ATTENTION_LAUNCH_ID"],
        &req.binding_id(),
    );
    let wezterm_attention::turn_follower::TakenTurn::Taken(held_old) =
        wezterm_attention::turn_follower::take_turn(
            &lock_path,
            &req.turn.key(),
            Duration::from_millis(10),
        )
        .unwrap()
    else {
        panic!("expected lock");
    };
    let started_before = setup.followers.started.lock().unwrap().len();
    let pre1 = parse_provider_event(
        "agy",
        "PreInvocation",
        &pre_invocation(
            &lead_tx,
            "cont",
            1,
            2,
            json!({"artifactDirectoryPath": lead_dir.to_string_lossy()}),
        ),
        &env,
    );
    assert!(pre1.observation.is_none());
    apply_as(&setup, &env, &pre1, "00000000000000000500");
    drop(held_old);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert_eq!(
        setup.followers.started.lock().unwrap().len(),
        started_before + 1
    );
    let req2 = last_request(&setup);
    assert_ne!(req2.turn.key(), req.turn.key());
    let FollowedTurn::Agy(ref turn2) = req2.turn else {
        panic!("expected AgyTurn");
    };
    assert_eq!(turn2.initial_step_count, 2);

    // A tool-loop PreInvocation while follower #2 holds the lock does not spawn
    // a duplicate follower.
    let wezterm_attention::turn_follower::TakenTurn::Taken(held_new) =
        wezterm_attention::turn_follower::take_turn(
            &lock_path,
            &req2.turn.key(),
            Duration::from_millis(10),
        )
        .unwrap()
    else {
        panic!("expected lock");
    };
    let before_loop = setup.followers.started.lock().unwrap().len();
    let pre2 = parse_provider_event(
        "agy",
        "PreInvocation",
        &pre_invocation(
            &lead_tx,
            "cont",
            2,
            3,
            json!({"artifactDirectoryPath": lead_dir.to_string_lossy()}),
        ),
        &env,
    );
    apply_as(&setup, &env, &pre2, "00000000000000000550");
    assert_eq!(setup.followers.started.lock().unwrap().len(), before_loop);
    drop(held_new);

    // A superseded Stop from an older execution persisted during continuation 1
    // must keep thinking and must NOT retire follower #2.
    let stale_stop = parse_provider_event(
        "agy",
        "Stop",
        &completed_stop(&lead_tx, "old", 0, json!({"executionId": "exec-stale"})),
        &env,
    );
    let stale_res = apply_as(&setup, &env, &stale_stop, "00000000000000000600");
    assert_eq!(stale_res.disposition, "ignored", "{stale_res:?}");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");

    // An old follower from invocation 0 cannot clear continuation 1's thinking
    // even if it already sees IDLE / canceled state; after execution_history_lost,
    // follower #2 must keep polling across an ambiguous Working -> Idle
    // transition without recording false Esc, and the SAME follower must still
    // catch a canceled step written later in conv_db.
    let prompts_path = setup.binding_dir("agy", LEAD).join("prompts.json");
    let mut prompts_json: Value = load_json(&prompts_path);
    prompts_json["execution_history_lost"] = json!(true);
    fs::write(&prompts_path, serde_json::to_vec(&prompts_json).unwrap()).unwrap();
    setup.clock = FOLLOWER_CLOCK;
    let stale_follow = follow_every(&setup, &req, Duration::from_millis(10));
    assert_eq!(recorded(&stale_follow), "skipped");
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");

    let summaries_for_thread = summaries.clone();
    let conv_for_thread = conv.clone();
    let binding_dir_for_thread = setup.binding_dir("agy", LEAD);
    let driver = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        settle_lead_summary(&summaries_for_thread);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            shown_activity(&binding_dir_for_thread).unwrap()["type"],
            "thinking"
        );
        run_sqlite(&conv_for_thread, "INSERT INTO steps VALUES (2, 6);");
    });
    let followed = follow_every(&setup, &req2, Duration::from_millis(10));
    driver.join().unwrap();
    assert_eq!(recorded(&followed), "applied");
    assert!(lead_activity(&setup).is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn agy_follower_ignores_malformed_summary_and_active_killed_step_then_interrupts_on_valid_idle() {
    let mut setup = claimed_setup();
    let req = start_follower_invocation(&setup, 0, "work", json!({"initialNumSteps": 1}));
    let (summaries, conv) = follower_databases(&req);
    // Poll 1: earlier background tool step was killed (status=6), later step
    // finished (status=3), and summary reports IDLE with not_fully_idle=1
    // (waiting on background subagents) -> Working (sets seen_working=true,
    // must NOT record user_interrupt).
    run_sqlite(
        &summaries,
        "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT, not_fully_idle);
         INSERT INTO conversation_summaries VALUES ('agy-lead-1', 'CASCADE_RUN_STATUS_IDLE', 1);",
    );
    run_sqlite(
        &conv,
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);
         INSERT INTO steps VALUES (1, 6), (2, 3);",
    );

    let polls = Arc::new(AtomicUsize::new(0));
    let polls_for_hook = Arc::clone(&polls);
    let summaries_for_hook = summaries.clone();
    let conv_for_hook = conv.clone();
    let binding_dir_for_hook = setup.binding_dir("agy", LEAD);
    *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
        if pid == AGENT_PID {
            let n = polls_for_hook.fetch_add(1, Ordering::SeqCst);
            if n == 2 {
                // Still working after active killed-step poll: activity must stay thinking.
                assert_eq!(
                    shown_activity(&binding_dir_for_hook).unwrap()["type"],
                    "thinking"
                );
                // Switch steps to quiescent DONE and corrupt not_fully_idle to TEXT 'true'.
                run_sqlite(
                    &conv_for_hook,
                    "DELETE FROM steps; INSERT INTO steps VALUES (1, 3), (2, 3);",
                );
                run_sqlite(
                    &summaries_for_hook,
                    "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle='true' WHERE conversation_id='agy-lead-1';",
                );
            } else if n == 4 {
                // Embedded-NUL TEXT status must also fail closed without ending the turn.
                assert_eq!(
                    shown_activity(&binding_dir_for_hook).unwrap()["type"],
                    "thinking"
                );
                run_sqlite(
                    &summaries_for_hook,
                    "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE' || char(0) || 'INVALID', not_fully_idle=0 WHERE conversation_id='agy-lead-1';",
                );
            } else if n == 7 {
                // After malformed summary polls, no interrupt may have been recorded.
                assert_eq!(
                    shown_activity(&binding_dir_for_hook).unwrap()["type"],
                    "thinking"
                );
                // Finally deliver valid IDLE + integer 0 -> follower records user_interrupt.
                settle_lead_summary(&summaries_for_hook);
            }
        }
        None
    }));

    setup.clock = FOLLOWER_CLOCK;
    let followed = follow_every(&setup, &req, Duration::from_millis(10));
    assert_eq!(recorded(&followed), "applied");
    assert!(lead_activity(&setup).is_none());
    assert!(polls.load(Ordering::SeqCst) >= 8);
}

#[test]
fn delayed_manage_subagents_kill_over_activity_clear_clears_diagnostic_and_rejects_activity_delivery()
 {
    let setup = claimed_setup();
    bind_lead(&setup);
    let child_a_dir = link_agy_child(&setup, LEAD, "child-a", "worker");
    let start_a = child_event("SessionStart", "child-a", &child_a_dir, json!({}));
    assert_eq!(
        setup.apply(&start_a, "00000000000000000300").disposition,
        "applied"
    );
    // Clear lead activity at t=500 while child-a remains live so the delayed
    // PostToolUse at t=400 is covered by activity-clear.
    let interrupt = ProviderEvent::agy_turn_interrupt(LEAD);
    assert_eq!(
        setup.apply(&interrupt, "00000000000000000500").disposition,
        "applied"
    );

    // Delayed PostToolUse(manage_subagents, kill child-a) at t=400 is covered by
    // the t=500 activity clear, so plan_activity returns Ignored + BindingConflict,
    // while StopIds still removes child-a.
    let delayed_kill = event(
        "agy",
        "PostToolUse",
        LEAD,
        kill_children_payload("kill-a-covered", &["child-a"]),
    );
    let outcome = apply_provider_event_with_outcome(
        &delayed_kill,
        &setup.env,
        "00000000000000000400",
        &setup.ports(),
    );
    let res = outcome.result.as_ref().expect("applied child cleanup");
    assert_eq!(res.disposition, "applied", "{res:?}");
    assert!(
        res.diagnostic.is_none(),
        "stale binding_conflict diagnostic must not remain on an applied cleanup: {res:?}"
    );
    assert_eq!(outcome.persistence.activity, Persistence::Rejected);
    assert_eq!(outcome.persistence.native_state, Persistence::Rejected);
    assert_eq!(
        delivery_bytes(
            &outcome,
            HookContent::NotRequested,
            HookContent::NotRequested
        ),
        Err(NotDispatchedReason::NativeStateRejected)
    );
    let children = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children["live"].as_array().unwrap().len(), 0);
}

#[test]
fn agy_resume_self_claim_reuses_same_host_replaces_dead_owner_and_refuses_shell_claim() {
    // 1. Same-host self-owned claim is reused without querying the WezTerm mux.
    let setup = Setup::new();
    install(&setup, &self_owned_claim(&setup, AGENT_LAUNCH, AGENT_PID));
    let mux_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mux_calls_hook = std::sync::Arc::clone(&mux_calls);
    *setup.panes.on_list.lock().unwrap() = Some(std::sync::Arc::new(move || {
        mux_calls_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    setup.panes.set(None);
    let agent_env = setup.agent_env();
    let (_, tx) = agy_brain_dir(&setup, "resume-same-host");
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "hi")]);
    let pre = parse_provider_event(
        "agy",
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "resume-same-host",
            "transcriptPath": tx.to_string_lossy(),
            "cwd": "/tmp/project",
            "lastUserInput": "hi",
            "invocationNum": 0
        }),
        &agent_env,
    );
    let res = apply_as(&setup, &agent_env, &pre, "00000000000000000300");
    assert_eq!(res.disposition, "applied", "{res:?}");
    assert_eq!(mux_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        stored_claim(&setup).unwrap()["launch_id"],
        json!(AGENT_LAUNCH)
    );

    // 2. Dead prior agent's self-owned claim is replaced via mux proof on ClaimStale.
    let setup2 = Setup::new();
    let dead_pid = AGENT_PID + 77;
    setup2.processes.set(
        dead_pid,
        ProcessRead::Found(process_facts(
            dead_pid,
            SHELL_PID,
            ControllingTerminal::Device(PANE_TTY_DEVICE),
        )),
    );
    install(&setup2, &self_owned_claim(&setup2, AGENT_LAUNCH, dead_pid));
    setup2.processes.set(dead_pid, ProcessRead::Gone);
    let agent_env2 = setup2.agent_env();
    let (_, tx2) = agy_brain_dir(&setup2, "resume-dead-owner");
    write_jsonl(&tx2, &[done_step(0, "USER_INPUT", "hi")]);
    let pre2 = parse_provider_event(
        "agy",
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "resume-dead-owner",
            "transcriptPath": tx2.to_string_lossy(),
            "cwd": "/tmp/project",
            "lastUserInput": "hi",
            "invocationNum": 0
        }),
        &agent_env2,
    );
    let res2 = apply_as(&setup2, &agent_env2, &pre2, "00000000000000000400");
    assert_eq!(res2.disposition, "applied", "{res2:?}");
    let replaced_claim = stored_claim(&setup2).unwrap();
    assert_ne!(replaced_claim["launch_id"], json!(AGENT_LAUNCH));
    assert_eq!(replaced_claim["owner_pid"], json!(AGENT_PID.to_string()));

    // 3. Existing shell claim without WEZTERM_ATTENTION_LAUNCH_ID refuses without touching mux.
    let setup3 = Setup::new();
    setup3.claim();
    let mux_calls3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mux_calls3_hook = std::sync::Arc::clone(&mux_calls3);
    *setup3.panes.on_list.lock().unwrap() = Some(std::sync::Arc::new(move || {
        mux_calls3_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    setup3.panes.set(None);
    let agent_env3 = setup3.agent_env();
    let (_, tx3) = agy_brain_dir(&setup3, "resume-shell-claim");
    write_jsonl(&tx3, &[done_step(0, "USER_INPUT", "hi")]);
    let pre3 = parse_provider_event(
        "agy",
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "resume-shell-claim",
            "transcriptPath": tx3.to_string_lossy(),
            "cwd": "/tmp/project",
            "lastUserInput": "hi",
            "invocationNum": 0
        }),
        &agent_env3,
    );
    let res3 = apply_as(&setup3, &agent_env3, &pre3, "00000000000000000500");
    assert_eq!(res3.disposition, "ignored", "{res3:?}");
    assert_eq!(mux_calls3.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn agy_user_canceled_stop_commits_clear_but_marks_partial_and_suppresses_delivery_when_children_refused()
 {
    let setup = claimed_setup();
    bind_lead(&setup);
    setup.apply(
        &event("agy", "PreInvocation", LEAD, json!({"invocationNum": 1})),
        "00000000000000000300",
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    // Write a future-schema children.json so Reconcile refuses the child set.
    let children_path = setup.binding_dir("agy", LEAD).join("children.json");
    let launch_id = setup.env["WEZTERM_ATTENTION_LAUNCH_ID"].as_str();
    fs::write(
        &children_path,
        serde_json::to_vec(&json!({
            "kind": "children",
            "schema": 999,
            "binding_id": binding_id("agy", LEAD, launch_id),
            "live": []
        }))
        .unwrap(),
    )
    .unwrap();

    let cancel = event(
        "agy",
        "Stop",
        LEAD,
        json!({"terminationReason": "USER_CANCELED", "fullyIdle": true}),
    );
    let outcome = apply_provider_event_with_outcome(
        &cancel,
        &setup.env,
        "00000000000000000400",
        &setup.ports(),
    );
    let res = outcome.result.as_ref().expect("partial clear result");
    assert_eq!(res.disposition, "partial", "{res:?}");
    assert_eq!(
        res.diagnostic.as_ref().map(|d| d.code.as_str()),
        Some("future_schema")
    );
    assert!(lead_activity(&setup).is_none());
    assert_eq!(outcome.persistence.activity, Persistence::Confirmed);
    assert_eq!(outcome.persistence.native_state, Persistence::Rejected);
    assert_eq!(
        delivery_bytes(
            &outcome,
            HookContent::NotRequested,
            HookContent::NotRequested
        ),
        Err(NotDispatchedReason::NativeStateRejected)
    );
}

#[test]
fn agy_quiet_continuation_wakeup_and_unseen_stop_with_checks_json() {
    let setup = claimed_setup();
    let (_, tx) = agy_brain_dir(&setup, LEAD);
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "human prompt")]);

    // 1. Human turn ends with an unread stop.
    strict_hook(
        &setup,
        "SessionStart",
        &lead_payload("SessionStart", &tx, "human prompt", json!({})),
    );
    strict_hook(
        &setup,
        "Stop",
        &completed_stop(&tx, "human prompt", 0, json!({})),
    );
    let human_stop = lead_activity(&setup).unwrap();
    let human_stop_id = human_stop["event_id"].as_str().unwrap().to_owned();
    assert_eq!(human_stop["type"], "stop");

    // 2. Register quiet checks for agy via checks.json (no CLI --quiet-check flag).
    let check_log = setup._scratch.0.join("agy-checks-json-calls.log");
    let check_log_quoted = format!(
        "'{}'",
        check_log.display().to_string().replace('\'', "'\\''")
    );
    let checker = make_executable(
        &setup,
        "agy-checks-json-quiet",
        &format!(
            "/bin/cat >/dev/null\nprintf 'called\\n' >> {check_log_quoted}\nprintf '{{\"quiet\":true,\"answer\":\"controller_submitted\"}}\\n'",
        ),
    );
    let check_calls = || {
        fs::read_to_string(&check_log)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    };
    let prompt_observations = || {
        let snapshot: Value = load_json(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
        snapshot["pools"]["general"]["observations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["kind"] == "prompt_submitted")
            .count()
    };
    let latest_stop_id = || {
        let snapshot: Value = load_json(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
        snapshot["pools"]["general"]["observations"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|item| item["kind"] == "response_finished")
            .unwrap()["observation_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let checks_path = PathBuf::from(&setup.env["WEZTERM_ATTENTION_DIR"]).join("checks.json");
    fs::write(
        &checks_path,
        serde_json::to_vec(&json!({
            "schema": 1,
            "checks": [
                {"provider": "agy", "event": "PreInvocation", "kind": "quiet", "name": "wezpup", "executable": checker.to_string_lossy()},
                {"provider": "agy", "event": "PreToolUse", "kind": "quiet", "name": "wezpup", "executable": checker.to_string_lossy()},
                {"provider": "agy", "event": "Stop", "kind": "quiet", "name": "wezpup", "executable": checker.to_string_lossy()}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&checks_path, fs::Permissions::from_mode(0o600)).unwrap();

    // 3. Application turn runs PreInvocation(0) -> PreToolUse -> Stop(exec=0)
    // -> Stop-hook continuation PreInvocation(inv=1) -> PreToolUse -> Stop(exec=1)
    // -> tool-free continuation PreInvocation(inv=2) -> Stop(exec=2);
    // every step lands in its expected activity, stays quiet, and keeps the
    // unread human unseen_stop, and each continuation Stop records its own end.
    let auto_stop = |number| {
        completed_stop(
            &tx,
            "auto prompt",
            number,
            json!({"executionId": "exec-auto"}),
        )
    };
    let auto_invocation = |number, steps| {
        pre_invocation(
            &tx,
            "auto prompt",
            number,
            steps,
            json!({"executionId": "exec-auto"}),
        )
    };
    let auto_tool = |call_id| {
        lead_payload(
            "PreToolUse",
            &tx,
            "auto prompt",
            json!({
                "executionId": "exec-auto",
                "toolCall": {"name": "run_command", "id": call_id}
            }),
        )
    };
    let mut stop_ids = Vec::new();
    let stop_exec1 = auto_stop(1);
    let stop_exec2 = auto_stop(2);
    for (event_name, expected_type, payload) in [
        ("PreInvocation", "thinking", auto_invocation(0, 1)),
        ("PreToolUse", "thinking", auto_tool("call-1")),
        ("Stop", "stop", auto_stop(0)),
        ("PreInvocation", "thinking", auto_invocation(1, 2)),
        ("PreToolUse", "thinking", auto_tool("call-2")),
        ("Stop", "stop", stop_exec1.clone()),
        ("PreInvocation", "thinking", auto_invocation(2, 3)),
        // Delayed replay of Stop(exec=1) during continuation 2 must not close
        // continuation 2 or replace Stop(exec=1)'s observation id.
        ("Stop", "thinking", stop_exec1),
        ("Stop", "stop", stop_exec2.clone()),
    ] {
        strict_hook(&setup, event_name, &payload);
        let act = lead_activity(&setup).unwrap();
        assert_eq!(act["type"], expected_type, "{event_name}: {act}");
        assert_eq!(
            act["hold_notes"]["wezpup"]["quiet"],
            json!(true),
            "{event_name} lost quiet note: {act}"
        );
        assert_eq!(
            act["unseen_stop"]["event_id"],
            json!(human_stop_id),
            "{event_name} lost unseen_stop: {act}"
        );
        if event_name == "Stop" {
            stop_ids.push(latest_stop_id());
        }
    }
    assert_eq!(stop_ids.len(), 4);
    assert_ne!(stop_ids[0], stop_ids[1]);
    assert_eq!(stop_ids[2], stop_ids[1]);
    assert_ne!(stop_ids[3], stop_ids[1]);
    // Immediate replay of Stop(exec=2) still deduplicates to the stored end.
    strict_hook(&setup, "Stop", &stop_exec2);
    assert_eq!(latest_stop_id(), stop_ids[3]);

    // 4. Confirmed background wakeup (invocationNum=0, transcript ending in SYSTEM_MESSAGE
    // after a completed PLANNER_RESPONSE) over the quiet stop preserves quiet note and
    // unseen_stop via continues_turn without running before_thinking or appending a prompt.
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "auto prompt"),
            done_step(1, "PLANNER_RESPONSE", "working"),
            done_step(2, "SYSTEM_MESSAGE", "subagent done"),
        ],
    );
    let wakeup_payload = pre_invocation(&tx, "auto prompt", 0, 3, json!({}));
    let parsed_wakeup = parse_provider_event("agy", "PreInvocation", &wakeup_payload, &setup.env);
    assert!(parsed_wakeup.continues_turn);
    assert!(!parsed_wakeup.is_lead_prompt);
    assert!(parsed_wakeup.observation.is_none());

    let calls_before_wakeup = check_calls();
    let prompts_before_wakeup = prompt_observations();
    let wakeup_out = agy_hook_cli(&setup, "PreInvocation", &wakeup_payload, &["--strict"]);
    assert!(wakeup_out.status.success());
    assert_eq!(check_calls(), calls_before_wakeup);
    assert_eq!(prompt_observations(), prompts_before_wakeup);
    let wakeup_act = lead_activity(&setup).unwrap();
    assert_eq!(wakeup_act["type"], "thinking");
    assert_eq!(wakeup_act["hold_notes"]["wezpup"]["quiet"], json!(true));
    assert_eq!(wakeup_act["unseen_stop"]["event_id"], json!(human_stop_id));

    // 4b. Lead PostToolUse for manage_subagents kill and kill_all during a quiet
    // turn preserves quiet hold_notes and unseen_stop while stopping the children.
    let quiet_w1_dir = link_agy_child(&setup, LEAD, "quiet-w1", "worker-1");
    let quiet_w2_dir = link_agy_child(&setup, LEAD, "quiet-w2", "worker-2");
    for (child_id, child_dir) in [("quiet-w1", &quiet_w1_dir), ("quiet-w2", &quiet_w2_dir)] {
        strict_hook(
            &setup,
            "SessionStart",
            &json!({
                "hookEventName": "SessionStart",
                "conversationId": child_id,
                "artifactDirectoryPath": child_dir,
                "cwd": "/tmp/project"
            }),
        );
    }
    let children_before = read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children_before["live"].as_array().unwrap().len(), 2);

    let kill_one_payload = lead_payload(
        "PostToolUse",
        &tx,
        "auto prompt",
        kill_children_payload("call-kill-1", &["quiet-w1"]),
    );
    let kill_all_payload = lead_payload(
        "PostToolUse",
        &tx,
        "auto prompt",
        json!({
            "toolCall": {
                "name": "manage_subagents",
                "id": "call-kill-all",
                "args": {"Action": "kill_all"}
            },
            "error": ""
        }),
    );
    let ask_done_payload = lead_payload(
        "PostToolUse",
        &tx,
        "auto prompt",
        json!({
            "toolCall": {
                "name": "ask_question",
                "id": "call-ask-done",
                "args": {"questions": []}
            },
            "error": ""
        }),
    );
    assert!(
        parse_provider_event("agy", "PostToolUse", &kill_one_payload, &setup.env).continues_turn
    );
    assert!(
        parse_provider_event("agy", "PostToolUse", &kill_all_payload, &setup.env).continues_turn
    );
    assert!(
        !parse_provider_event("agy", "PostToolUse", &ask_done_payload, &setup.env).continues_turn
    );

    strict_hook(&setup, "PostToolUse", &kill_one_payload);
    assert_eq!(check_calls(), calls_before_wakeup);
    let after_kill_one = lead_activity(&setup).unwrap();
    assert_eq!(after_kill_one["type"], "thinking");
    assert_eq!(after_kill_one["hold_notes"]["wezpup"]["quiet"], json!(true));
    assert_eq!(
        after_kill_one["unseen_stop"]["event_id"],
        json!(human_stop_id)
    );
    let children_after_one =
        read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children_after_one["live"].as_array().unwrap().len(), 1);
    assert_eq!(children_after_one["live"][0]["agent_id"], "quiet-w2");

    strict_hook(&setup, "PostToolUse", &kill_all_payload);
    assert_eq!(check_calls(), calls_before_wakeup);
    let after_kill_all = lead_activity(&setup).unwrap();
    assert_eq!(after_kill_all["type"], "thinking");
    assert_eq!(after_kill_all["hold_notes"]["wezpup"]["quiet"], json!(true));
    assert_eq!(
        after_kill_all["unseen_stop"]["event_id"],
        json!(human_stop_id)
    );
    let children_after_all =
        read_json(setup.binding_dir("agy", LEAD).join("children.json")).unwrap();
    assert_eq!(children_after_all["live"].as_array().unwrap().len(), 0);

    // Acknowledging the unseen_stop event_id succeeds while carried under quiet thinking.
    let (address, _) = pane_address(&setup.env).unwrap();
    let ack = wezterm_attention::lifecycle::acknowledge_activity(
        &state_root(&setup.env).unwrap(),
        &address,
        &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"],
        &human_stop_id,
        "00000000020000000000",
    )
    .unwrap();
    assert_eq!(ack.disposition.as_str(), "applied");

    // 5. Fail-closed invocationNum=0 with an unreadable/missing transcriptPath must
    // NOT inherit quiet notes from a prior quiet stop.
    strict_hook(&setup, "Stop", &auto_stop(3));
    let unreadable_out = agy_hook_cli(
        &setup,
        "PreInvocation",
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": LEAD,
            "transcriptPath": "/nonexistent/agy/transcript_full.jsonl",
            "cwd": "/tmp/project",
            "lastUserInput": "new human prompt",
            "invocationNum": 0,
            "initialNumSteps": 3
        }),
        &["--strict"],
    );
    assert!(unreadable_out.status.success());
    let unreadable_act = lead_activity(&setup).unwrap();
    assert_eq!(unreadable_act["type"], "thinking");
    assert!(
        unreadable_act.get("hold_notes").is_none(),
        "{unreadable_act}"
    );
    assert!(
        unreadable_act.get("unseen_stop").is_none(),
        "{unreadable_act}"
    );

    // Genuine no-ID turn (PreInvocation(0) with valid USER_INPUT transcript and
    // no executionId) still transitions from thinking to stop on its no-ID Stop.
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "anonymous prompt")]);
    strict_hook(
        &setup,
        "PreInvocation",
        &pre_invocation(&tx, "anonymous prompt", 0, 1, json!({})),
    );
    strict_hook(
        &setup,
        "Stop",
        &completed_stop(&tx, "anonymous prompt", 0, json!({})),
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "stop");

    // 6. Omitted-executionNum replay (continuationActive: true) must not reopen
    // on PreInvocation or a delayed PostToolUse, and a stale-execution Stop must
    // not run checks.json Stop checks.
    strict_hook(
        &setup,
        "PreInvocation",
        &pre_invocation(
            &tx,
            "auto prompt",
            0,
            1,
            json!({"executionId": "exec-no-ord"}),
        ),
    );
    let no_ord_stop = lead_payload(
        "Stop",
        &tx,
        "auto prompt",
        json!({
            "executionId": "exec-no-ord",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true,
            "continuationActive": true
        }),
    );
    strict_hook(&setup, "Stop", &no_ord_stop);
    let no_ord_id = latest_stop_id();
    strict_hook(
        &setup,
        "PreInvocation",
        &pre_invocation(
            &tx,
            "auto prompt",
            1,
            2,
            json!({"executionId": "exec-no-ord"}),
        ),
    );
    strict_hook(
        &setup,
        "PostToolUse",
        &lead_payload(
            "PostToolUse",
            &tx,
            "auto prompt",
            json!({
                "executionId": "exec-no-ord",
                "toolCall": {"name": "run_command", "id": "delayed-no-ord"},
                "error": ""
            }),
        ),
    );
    let calls_before_stale = check_calls();
    strict_hook(&setup, "Stop", &no_ord_stop);
    assert_eq!(latest_stop_id(), no_ord_id);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
    assert_eq!(check_calls(), calls_before_stale);

    let stale_checked = agy_hook_cli(
        &setup,
        "Stop",
        &completed_stop(
            &tx,
            "auto prompt",
            0,
            json!({"executionId": "exec-old-checked"}),
        ),
        &["--strict"],
    );
    assert!(!stale_checked.status.success());
    assert_eq!(check_calls(), calls_before_stale);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
}

#[test]
fn agy_unclaimed_prompt_holds_unseen_stop_until_first_tool_and_malformed_execution_id_keeps_lead_prompt()
 {
    let setup = claimed_setup();
    let (_, tx) = agy_brain_dir(&setup, LEAD);
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "human turn")]);

    strict_hook(
        &setup,
        "SessionStart",
        &lead_payload("SessionStart", &tx, "human turn", json!({})),
    );
    strict_hook(
        &setup,
        "Stop",
        &lead_payload(
            "Stop",
            &tx,
            "human turn",
            json!({
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
        ),
    );
    let unseen_id = lead_activity(&setup).unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Unclaiming quiet check: PreInvocation(0) tentatively holds unseen_stop until
    // the turn's unclaimed first PreToolUse strips it.
    let unclaiming = make_executable(&setup, "agy-unclaiming-check", "/bin/cat >/dev/null");
    let check_arg = format!("wezpup={}", unclaiming.display());
    successful_hook(
        &setup,
        "PreInvocation",
        &pre_invocation(&tx, "second human turn", 0, 1, json!({})),
        &["--quiet-check", &check_arg, "--strict"],
    );
    let after_prompt = lead_activity(&setup).unwrap();
    assert_eq!(after_prompt["type"], "thinking");
    assert_eq!(after_prompt["unseen_stop"]["event_id"], json!(unseen_id));

    successful_hook(
        &setup,
        "PreToolUse",
        &lead_payload(
            "PreToolUse",
            &tx,
            "second human turn",
            json!({
                "toolCall": {"name": "run_command", "id": "call-unclaimed-1"}
            }),
        ),
        &["--quiet-check", &check_arg, "--strict"],
    );
    let after_tool = lead_activity(&setup).unwrap();
    assert_eq!(after_tool["type"], "thinking");
    assert!(after_tool.get("unseen_stop").is_none(), "{after_tool}");

    // Confirmed lead PreInvocation(0) with a malformed optional executionId must
    // still act as a lead prompt: it does not inherit prior quiet thinking notes,
    // still replaces a waiting child's notify, and enters Phase::BeforeThinking
    // (where Purpose::Quiet checks bypass with HistoryUnavailable because
    // observation is None).
    let claiming = make_executable(
        &setup,
        "agy-claiming-check",
        "/bin/cat >/dev/null\nprintf '{\"quiet\":true,\"answer\":\"controller_submitted\"}\\n'",
    );
    let claim_arg = format!("wezpup={}", claiming.display());
    successful_hook(
        &setup,
        "PreInvocation",
        &pre_invocation(&tx, "quiet turn", 0, 2, json!({})),
        &["--quiet-check", &claim_arg, "--strict"],
    );
    assert_eq!(
        lead_activity(&setup).unwrap()["hold_notes"]["wezpup"]["quiet"],
        json!(true)
    );

    let bad_exec_payload = pre_invocation(
        &tx,
        "fresh prompt with bad exec id",
        0,
        3,
        json!({"executionId": "bad\nexec"}),
    );
    let parsed_bad = parse_provider_event("agy", "PreInvocation", &bad_exec_payload, &setup.env);
    assert!(parsed_bad.is_lead_prompt);
    assert!(!parsed_bad.continues_turn);
    assert!(parsed_bad.observation.is_none());
    assert!(parsed_bad.observation_diagnostic.is_some());

    // Over quiet thinking with a claiming check: enters Phase::BeforeThinking,
    // bypasses Purpose::Quiet with history_unavailable because observation is None,
    // and does NOT inherit the prior turn's quiet note.
    let bad_exec_out = agy_hook_cli(
        &setup,
        "PreInvocation",
        &bad_exec_payload,
        &["--quiet-check", &claim_arg, "--debug"],
    );
    assert!(bad_exec_out.status.success());
    let bad_exec_env: Value = serde_json::from_slice(&bad_exec_out.stderr).unwrap();
    assert_eq!(
        bad_exec_env["result"]["hold_checks"][0]["reason"],
        "history_unavailable"
    );
    let after_bad_exec = lead_activity(&setup).unwrap();
    assert_eq!(after_bad_exec["type"], "thinking");
    assert!(
        after_bad_exec.get("hold_notes").is_none(),
        "{after_bad_exec}"
    );

    // Over a waiting child's notify: replaces notify immediately instead of holding.
    let child_dir = link_agy_child(&setup, LEAD, "waiting-child", "worker");
    strict_hook(
        &setup,
        "PreToolUse",
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "waiting-child",
            "artifactDirectoryPath": child_dir,
            "lastUserInput": "",
            "toolCall": {"name": "ask_question", "id": "q-wait"}
        }),
    );
    assert_eq!(lead_activity(&setup).unwrap()["type"], "notify");
    successful_hook(&setup, "PreInvocation", &bad_exec_payload, &[]);
    assert_eq!(lead_activity(&setup).unwrap()["type"], "thinking");
}

#[test]
fn agy_anonymous_stop_reads_transcript_reply_and_keeps_guards() {
    let setup = claimed_setup();
    let (artifact, tx) = agy_brain_dir(&setup, LEAD);
    let artifact_str = artifact.to_string_lossy().into_owned();

    let start_payload = lead_payload(
        "SessionStart",
        &tx,
        "Turn 1",
        json!({
            "artifactDirectoryPath": artifact_str,
            "modelName": "gemini-4-neon-xhigh",
        }),
    );
    strict_hook(&setup, "SessionStart", &start_payload);

    let (stop_sink, stop_consumer) =
        capture_delivery(&setup, "anon-stop-delivery.json", "anon-stop-consumer");
    let stop_flags = strict_consumer_flags(&stop_consumer, "--include-reply");

    // 1. Short turn without executionId or finalModelOutput (as agy 1.5.16 and 1.5.25 emit).
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "Turn 1")]);
    let pre_turn1 = pre_invocation(
        &tx,
        "Turn 1",
        0,
        1,
        json!({
            "artifactDirectoryPath": artifact_str,
            "modelName": "gemini-4-neon-xhigh",
        }),
    );
    strict_hook(&setup, "PreInvocation", &pre_turn1);
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Turn 1"),
            done_step(1, "PLANNER_RESPONSE", "Anonymous turn 1 reply."),
        ],
    );
    let stop_turn1 = completed_stop(
        &tx,
        "Turn 1",
        0,
        json!({
            "artifactDirectoryPath": artifact_str,
            "modelName": "gemini-4-neon-xhigh",
        }),
    );
    successful_hook(&setup, "Stop", &stop_turn1, &stop_flags);
    let delivery: Value = load_json(&stop_sink);
    assert_eq!(delivery["turn_end"]["status"], "recorded");
    assert_eq!(
        delivery["reply"],
        json!({"availability": "available", "text": "Anonymous turn 1 reply."})
    );

    // 2. Stop-hook continuation without executionId reads the continuation reply.
    let mut pre_cont = pre_turn1.clone();
    pre_cont["invocationNum"] = json!(1);
    pre_cont["initialNumSteps"] = json!(2);
    strict_hook(&setup, "PreInvocation", &pre_cont);
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Turn 1"),
            done_step(1, "PLANNER_RESPONSE", "Anonymous turn 1 reply."),
            done_step(2, "PLANNER_RESPONSE", "Anonymous continuation reply."),
        ],
    );
    let mut stop_cont = stop_turn1.clone();
    stop_cont["executionNum"] = json!(1);
    let _ = fs::remove_file(&stop_sink);
    successful_hook(&setup, "Stop", &stop_cont, &stop_flags);
    let cont_delivery: Value = load_json(&stop_sink);
    assert_eq!(
        cont_delivery["reply"],
        json!({"availability": "available", "text": "Anonymous continuation reply."})
    );

    // 3. Long anonymous turn evicting prompt_submitted from the 64-entry general pool.
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "Turn 2")]);
    let mut pre_turn2 = pre_turn1.clone();
    pre_turn2["lastUserInput"] = json!("Turn 2");
    strict_hook(&setup, "PreInvocation", &pre_turn2);
    let base_mono = evict_general_observations(&setup, &tx, "Turn 2", None, "anon-evict");
    let after_evict: LifecycleSnapshot =
        load_json(setup.binding_dir("agy", LEAD).join("lifecycle.json"));
    assert!(after_evict.pools.general.retention_floor_mono_ns.is_some());
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Turn 2"),
            done_step(1, "PLANNER_RESPONSE", "Anonymous long turn reply."),
        ],
    );
    let mut stop_turn2 = stop_turn1.clone();
    stop_turn2["lastUserInput"] = json!("Turn 2");
    let _ = fs::remove_file(&stop_sink);
    successful_hook(&setup, "Stop", &stop_turn2, &stop_flags);
    let long_delivery: Value = load_json(&stop_sink);
    assert_eq!(
        long_delivery["reply"],
        json!({"availability": "available", "text": "Anonymous long turn reply."})
    );

    // 4. Corrupt USER_INPUT boundary after an active anonymous prompt still fails closed.
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "Turn 3")]);
    let mut pre_turn3 = pre_turn1.clone();
    pre_turn3["lastUserInput"] = json!("Turn 3");
    strict_hook(&setup, "PreInvocation", &pre_turn3);
    write_corrupt_user_input(&tx, "Turn 2");
    let mut stop_turn3 = stop_turn1.clone();
    stop_turn3["lastUserInput"] = json!("Turn 3");
    let _ = fs::remove_file(&stop_sink);
    successful_hook(&setup, "Stop", &stop_turn3, &stop_flags);
    let corrupt_delivery: Value = load_json(&stop_sink);
    assert_eq!(corrupt_delivery["reply"], json!({"availability": "absent"}));

    // 5. Delayed anonymous Stop observed before a newer turn's PreInvocation is superseded
    //    and does not fall back to the newer turn's transcript tail.
    write_jsonl(&tx, &[done_step(0, "USER_INPUT", "Turn 4")]);
    let mut pre_turn4 = pre_turn1.clone();
    pre_turn4["lastUserInput"] = json!("Turn 4");
    strict_hook(&setup, "PreInvocation", &pre_turn4);
    write_jsonl(
        &tx,
        &[
            done_step(0, "USER_INPUT", "Turn 4"),
            done_step(1, "PLANNER_RESPONSE", "Turn 4 reply."),
        ],
    );
    let delayed_ev = parse_provider_event("agy", "Stop", &stop_turn1, &setup.env);
    let delayed_outcome = apply_provider_event_with_outcome(
        &delayed_ev,
        &setup.env,
        &format!("{:020}", base_mono),
        &setup.ports(),
    );
    assert!(!delayed_outcome.reply_transcript_attributable);
    assert!(matches!(
        wezterm_attention::providers::reply_content_for_outcome(
            &delayed_ev,
            &stop_turn1,
            true,
            &delayed_outcome,
        ),
        HookContent::Absent
    ));

    // 6. Lost lifecycle.json stays fail-closed (Unknown ownership, no reply fallback).
    fs::remove_file(setup.binding_dir("agy", LEAD).join("lifecycle.json")).unwrap();
    let _ = fs::remove_file(&stop_sink);
    let lost_out = agy_hook_cli(&setup, "Stop", &stop_turn1, &stop_flags);
    assert!(!lost_out.status.success());
    assert!(!stop_sink.exists());
}
