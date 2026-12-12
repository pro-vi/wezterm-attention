//! The plugin's own writes: the user's review flag, the user's mute and the
//! acknowledgement of an activity the user has looked at. The plugin is not a
//! process in the pane, so each command names its pane and launch in flags,
//! and runs here with none of the pane's environment.

use super::*;

const LAUNCH: &str = "00000000-0000-4000-8000-000000000401";
const OTHER_LAUNCH: &str = "00000000-0000-4000-8000-000000000499";

fn bound() -> Setup {
    let setup = Setup::new();
    setup.claim();
    setup.apply(
        &event(
            "claude",
            "SessionStart",
            "plugin",
            json!({"source":"startup"}),
        ),
        "00000000000000000200",
    );
    setup
}

/// `attention plugin <action>` for the pane the setup claimed, as the plugin
/// runs it: the state root handed over, and nothing of the pane's own.
fn plugin(setup: &Setup, action: &str, launch_id: &str, extra: &[&str]) -> (i32, Value) {
    let (address, _) = pane_address(&setup.env).expect("address");
    let output = Command::new(env!("CARGO_BIN_EXE_attention"))
        .env_clear()
        .env("HOME", &setup.env["HOME"])
        .env("WEZTERM_ATTENTION_DIR", &setup.env["WEZTERM_ATTENTION_DIR"])
        .args(["plugin", action])
        .args(["--realm-id", &address.realm_id])
        .args(["--incarnation-id", &address.incarnation_id])
        .args(["--pane-id", &address.pane_id])
        .args(["--launch-id", launch_id])
        .args(extra)
        .output()
        .expect("run plugin command");
    let response = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "plugin {action} printed no envelope: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().expect("exit code"), response)
}

fn review_path(setup: &Setup, owner: &str) -> PathBuf {
    let (address, _) = pane_address(&setup.env).unwrap();
    pane_dir(&state_root(&setup.env).unwrap(), &address)
        .join("reviews")
        .join(format!(
            "{}.json",
            wezterm_attention::protocol::sha256_hex(owner.as_bytes())
        ))
}

fn mute_path(setup: &Setup) -> PathBuf {
    let (address, _) = pane_address(&setup.env).unwrap();
    pane_dir(&state_root(&setup.env).unwrap(), &address).join("mute.json")
}

fn read_json(path: &std::path::Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("record")).expect("record JSON")
}

/// The current activity's event id, after a Stop.
fn stopped(setup: &Setup, observation: &str) -> String {
    setup.apply(
        &event(
            "claude",
            "Stop",
            "plugin",
            json!({"stop_hook_active":false}),
        ),
        observation,
    );
    let activity = read_json(&setup.binding_dir("claude", "plugin").join("activity.json"));
    assert_eq!(activity["type"], "stop");
    activity["event_id"].as_str().expect("event id").to_owned()
}

#[test]
fn the_plugin_sets_and_clears_the_users_review_on_the_pane_it_names() {
    let setup = bound();
    let (code, response) = plugin(&setup, "set-review", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["command"], "plugin set-review");
    assert_eq!(response["status"], "ok");
    assert_eq!(response["result"]["disposition"], "applied");
    let review = read_json(&review_path(&setup, "user"));
    assert_eq!(review["owner_id"], "user");
    assert_eq!(review["event_id"], response["result"]["event_id"]);

    let (code, response) = plugin(&setup, "clear-review", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["result"]["disposition"], "applied");
    assert!(!review_path(&setup, "user").exists());
    let (_, again) = plugin(&setup, "clear-review", LAUNCH, &[]);
    assert_eq!(again["result"]["disposition"], "skipped");
}

// A reader shows nothing for a pane whose claim is not the launch the pane
// published, so a flag written then would light nothing.
#[test]
fn the_users_review_is_refused_where_the_claim_names_another_launch() {
    let setup = bound();
    let (code, response) = plugin(&setup, "set-review", OTHER_LAUNCH, &[]);
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["diagnostics"][0]["code"], "claim_stale");
    assert!(!review_path(&setup, "user").exists());
}

#[test]
fn the_plugin_leaves_no_trace_on_a_pane_with_no_records() {
    let setup = Setup::new();
    let (address, _) = pane_address(&setup.env).unwrap();
    let pane = pane_dir(&state_root(&setup.env).unwrap(), &address);
    assert!(!pane.exists(), "the pane starts with no records");

    let (code, response) = plugin(&setup, "set-review", LAUNCH, &[]);
    assert_eq!(
        (code, response["diagnostics"][0]["code"].as_str()),
        (1, Some("claim_stale"))
    );
    let (code, response) = plugin(&setup, "clear-review", LAUNCH, &[]);
    assert_eq!(
        (code, response["result"]["disposition"].as_str()),
        (0, Some("skipped"))
    );
    let (code, response) = plugin(&setup, "set-mute", LAUNCH, &[]);
    assert_eq!(
        (code, response["diagnostics"][0]["code"].as_str()),
        (1, Some("claim_stale"))
    );
    let (code, response) = plugin(&setup, "clear-mute", LAUNCH, &[]);
    assert_eq!(
        (code, response["result"]["disposition"].as_str()),
        (0, Some("skipped"))
    );
    let (code, response) = plugin(
        &setup,
        "acknowledge",
        LAUNCH,
        &[
            "--activity-event-id",
            "00000000-0000-4000-8000-000000000402",
        ],
    );
    assert_eq!(
        (code, response["diagnostics"][0]["code"].as_str()),
        (1, Some("claim_stale"))
    );
    assert!(
        !pane.exists(),
        "no command creates the pane's directory or its locks"
    );
}

// The command writes the flag and the plugin's review key looks for it, in
// two languages: each has to name the owner the other does.
#[test]
fn the_review_key_finds_the_flag_the_command_sets() {
    let setup = bound();
    assert_eq!(
        mark_clear::plugin_reader_answer(&setup, "user_review"),
        "user_review=false"
    );
    let (code, response) = plugin(&setup, "set-review", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(
        mark_clear::plugin_reader_answer(&setup, "user_review"),
        "user_review=true"
    );
}

// A withdrawal lights nothing, so the claim does not gate it: a flag the
// review key finds on disk is one the key can take back.
#[test]
fn the_users_review_is_withdrawn_whatever_launch_the_claim_names() {
    let setup = bound();
    let (code, response) = plugin(&setup, "set-review", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    let (code, response) = plugin(&setup, "clear-review", OTHER_LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["result"]["disposition"], "applied");
    assert!(!review_path(&setup, "user").exists());
}

// The plugin is not a process in the pane: the launch it names is the one the
// pane published, whichever kind of claim holds it.
#[test]
fn a_claim_an_agent_holds_for_itself_takes_the_users_review() {
    let setup = bound();
    self_claim::install(
        &setup,
        &self_claim::self_owned_claim(&setup, LAUNCH, AGENT_PID),
    );
    let (code, response) = plugin(&setup, "set-review", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert!(review_path(&setup, "user").exists());
}

// A review is withdrawn only by its owner.
#[test]
fn clearing_the_users_review_leaves_another_owners() {
    let setup = bound();
    apply_mark_review(&setup.env, "build").expect("build's review");
    plugin(&setup, "set-review", LAUNCH, &[]);
    let (code, response) = plugin(&setup, "clear-review", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert!(!review_path(&setup, "user").exists());
    assert!(review_path(&setup, "build").exists());
}

#[test]
fn the_users_review_is_written_and_removed_only_under_the_review_locks() {
    let setup = bound();
    let (address, _) = pane_address(&setup.env).unwrap();
    let pane = pane_dir(&state_root(&setup.env).unwrap(), &address);
    let owner_lock = pane.join("reviews").join(format!(
        ".{}.lock",
        wezterm_attention::protocol::sha256_hex(b"user")
    ));
    for lock in [pane.join(".claim.lock"), owner_lock.clone()] {
        let (code, response) = with_lock(&lock, Duration::from_secs(5), || {
            Ok(plugin(&setup, "set-review", LAUNCH, &[]))
        })
        .unwrap();
        assert_eq!(code, 1, "{response}");
        assert_eq!(response["diagnostics"][0]["code"], "probe_unavailable");
        assert!(!review_path(&setup, "user").exists());
    }
    plugin(&setup, "set-review", LAUNCH, &[]);
    for lock in [pane.join(".claim.lock"), owner_lock] {
        let (code, _) = with_lock(&lock, Duration::from_secs(5), || {
            Ok(plugin(&setup, "clear-review", LAUNCH, &[]))
        })
        .unwrap();
        assert_eq!(code, 1);
        assert!(review_path(&setup, "user").exists());
    }
}

#[test]
fn the_plugin_sets_and_clears_the_users_mute_on_the_pane_it_names() {
    let setup = bound();
    let (code, response) = plugin(&setup, "set-mute", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["command"], "plugin set-mute");
    assert_eq!(response["result"]["disposition"], "applied");
    let (address, _) = pane_address(&setup.env).unwrap();
    let mute = read_json(&mute_path(&setup));
    assert_eq!(mute["kind"], "mute");
    assert_eq!(mute["address"], json!(address));
    assert_eq!(mute["event_id"], response["result"]["event_id"]);
    wezterm_attention::protocol::validate_record(&mute, Some("mute")).expect("a valid mute");

    let (code, response) = plugin(&setup, "clear-mute", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["command"], "plugin clear-mute");
    assert_eq!(response["result"]["disposition"], "applied");
    assert!(!mute_path(&setup).exists());
    let (_, again) = plugin(&setup, "clear-mute", LAUNCH, &[]);
    assert_eq!(again["result"]["disposition"], "skipped");
}

// The mute follows the review's claim rule: setting it needs the launch the
// pane published, and taking it back needs nothing, since it lights nothing.
#[test]
fn the_users_mute_is_set_only_under_the_published_launch_and_withdrawn_under_any() {
    let setup = bound();
    let (code, response) = plugin(&setup, "set-mute", OTHER_LAUNCH, &[]);
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["diagnostics"][0]["code"], "claim_stale");
    assert!(!mute_path(&setup).exists());

    plugin(&setup, "set-mute", LAUNCH, &[]);
    let (code, response) = plugin(&setup, "clear-mute", OTHER_LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["result"]["disposition"], "applied");
    assert!(!mute_path(&setup).exists());
}

#[test]
fn the_users_mute_is_written_and_removed_only_under_the_claim_lock() {
    let setup = bound();
    let (address, _) = pane_address(&setup.env).unwrap();
    let lock = pane_dir(&state_root(&setup.env).unwrap(), &address).join(".claim.lock");
    let (code, response) = with_lock(&lock, Duration::from_secs(5), || {
        Ok(plugin(&setup, "set-mute", LAUNCH, &[]))
    })
    .unwrap();
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["diagnostics"][0]["code"], "probe_unavailable");
    assert!(!mute_path(&setup).exists());
    plugin(&setup, "set-mute", LAUNCH, &[]);
    let (code, _) = with_lock(&lock, Duration::from_secs(5), || {
        Ok(plugin(&setup, "clear-mute", LAUNCH, &[]))
    })
    .unwrap();
    assert_eq!(code, 1);
    assert!(mute_path(&setup).exists());
}

// The command writes the mute and the plugin reads it, in two languages:
// each has to name the file the other does.
#[test]
fn the_mute_key_and_the_tab_find_the_mute_the_command_sets() {
    let setup = bound();
    assert_eq!(
        mark_clear::plugin_reader_answer(&setup, "muted"),
        "user_mute=false muted=false"
    );
    let (code, response) = plugin(&setup, "set-mute", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(
        mark_clear::plugin_reader_answer(&setup, "muted"),
        "user_mute=true muted=true"
    );
}

// The finish sound is played by a consumer, which learns of the mute from the
// delivery: read after the hook's own writes, so a mute set while the agent
// worked silences the turn's end.
#[test]
fn a_delivery_says_whether_the_user_has_muted_the_pane() {
    let setup = bound();
    let stop = |observation: &str| {
        let outcome = wezterm_attention::lifecycle::apply_provider_event_with_outcome(
            &event(
                "claude",
                "Stop",
                "plugin",
                json!({"stop_hook_active":false}),
            ),
            &setup.env,
            observation,
            &setup.ports(),
        );
        super::self_claim::delivered(&outcome).expect("the turn end is delivered")
    };
    assert_eq!(stop("00000000000000000300")["muted"], false);
    let (code, response) = plugin(&setup, "set-mute", LAUNCH, &[]);
    assert_eq!(code, 0, "{response}");
    assert_eq!(stop("00000000000000000310")["muted"], true);
    plugin(&setup, "clear-mute", LAUNCH, &[]);
    assert_eq!(stop("00000000000000000320")["muted"], false);
}

#[test]
fn the_plugin_acknowledges_the_activity_the_user_saw() {
    let setup = bound();
    let event_id = stopped(&setup, "00000000000000000300");
    let wall_ns20 = || {
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        format!("{:020}", elapsed.as_nanos())
    };
    let before = wall_ns20();
    let (code, response) = plugin(
        &setup,
        "acknowledge",
        LAUNCH,
        &["--activity-event-id", &event_id],
    );
    let after = wall_ns20();
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["command"], "plugin acknowledge");
    assert_eq!(response["result"]["disposition"], "applied");
    let directory = setup.binding_dir("claude", "plugin");
    let ack = read_json(&directory.join("ack.json"));
    assert_eq!(ack["activity_event_id"], event_id.as_str());
    assert_eq!(
        ack["target"],
        read_json(&directory.join("activity.json"))["target"]
    );
    assert_eq!(ack["event_id"], response["result"]["event_id"]);
    // The UTC time the acknowledgement was written.
    let written_at = ack["written_at_unix_ns"].as_str().unwrap();
    assert!(
        before.as_str() <= written_at && written_at <= after.as_str(),
        "{before} <= {written_at} <= {after}"
    );
    let (_, again) = plugin(
        &setup,
        "acknowledge",
        LAUNCH,
        &["--activity-event-id", &event_id],
    );
    assert_eq!(again["result"]["disposition"], "skipped");
}

// The user saw one activity; a newer one is still unseen, and acknowledging
// the older one must not hide it.
#[test]
fn an_acknowledgement_for_an_activity_that_moved_on_writes_nothing() {
    let setup = bound();
    let seen = stopped(&setup, "00000000000000000300");
    setup.apply(
        &event("claude", "UserPromptSubmit", "plugin", json!({})),
        "00000000000000000400",
    );
    let current = stopped(&setup, "00000000000000000500");
    assert_ne!(seen, current);
    let (code, response) = plugin(
        &setup,
        "acknowledge",
        LAUNCH,
        &["--activity-event-id", &seen],
    );
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["result"]["disposition"], "ignored");
    assert!(
        !setup
            .binding_dir("claude", "plugin")
            .join("ack.json")
            .exists()
    );
}

#[test]
fn an_acknowledgement_is_refused_where_the_claim_names_another_launch() {
    let setup = bound();
    let event_id = stopped(&setup, "00000000000000000300");
    let (code, response) = plugin(
        &setup,
        "acknowledge",
        OTHER_LAUNCH,
        &["--activity-event-id", &event_id],
    );
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["diagnostics"][0]["code"], "claim_stale");
    assert!(
        !setup
            .binding_dir("claude", "plugin")
            .join("ack.json")
            .exists()
    );
}

#[test]
fn an_acknowledgement_is_written_only_under_the_activity_locks() {
    let setup = bound();
    let event_id = stopped(&setup, "00000000000000000300");
    let root = state_root(&setup.env).unwrap();
    let (address, _) = pane_address(&setup.env).unwrap();
    for lock in [
        launch_dir(&root, &address, LAUNCH).join(".lock"),
        pane_dir(&root, &address).join(".claim.lock"),
    ] {
        let (code, response) = with_lock(&lock, Duration::from_secs(5), || {
            Ok(plugin(
                &setup,
                "acknowledge",
                LAUNCH,
                &["--activity-event-id", &event_id],
            ))
        })
        .unwrap();
        assert_eq!(code, 1, "{response}");
        assert_eq!(response["diagnostics"][0]["code"], "probe_unavailable");
    }
    assert!(
        !setup
            .binding_dir("claude", "plugin")
            .join("ack.json")
            .exists()
    );
}

// The plugin waits for the answer on the GUI's thread, so a held lock costs
// it a short wait, not the one a hook's agent can afford.
#[test]
fn a_plugin_write_behind_a_held_lock_answers_at_once() {
    let setup = bound();
    let event_id = stopped(&setup, "00000000000000000300");
    let root = state_root(&setup.env).unwrap();
    let (address, _) = pane_address(&setup.env).unwrap();
    let cases: [(PathBuf, &str, &[&str]); 3] = [
        (
            launch_dir(&root, &address, LAUNCH).join(".lock"),
            "acknowledge",
            &["--activity-event-id", &event_id],
        ),
        (
            pane_dir(&root, &address).join(".claim.lock"),
            "acknowledge",
            &["--activity-event-id", &event_id],
        ),
        (
            pane_dir(&root, &address).join(".claim.lock"),
            "set-review",
            &[],
        ),
    ];
    for (lock, action, extra) in cases {
        let started = std::time::Instant::now();
        let (code, response) = with_lock(&lock, Duration::from_secs(5), || {
            Ok(plugin(&setup, action, LAUNCH, extra))
        })
        .unwrap();
        let waited = started.elapsed();
        assert_eq!(code, 1, "{response}");
        assert_eq!(response["diagnostics"][0]["code"], "probe_unavailable");
        assert!(
            waited < wezterm_attention::records::LOCK_TIMEOUT / 2,
            "plugin {action} waited {waited:?} behind {}",
            lock.display()
        );
    }
}

#[test]
fn the_plugin_command_refuses_a_target_it_cannot_name() {
    let setup = bound();
    let (code, response) = plugin(&setup, "set-review", "not-a-uuid", &[]);
    assert_eq!(code, 2, "{response}");
    assert_eq!(response["status"], "usage_error");
    assert!(!review_path(&setup, "user").exists());
}

// A record of a newer schema is not this version's to replace or remove.
#[test]
fn the_plugin_never_writes_over_a_record_it_cannot_read() {
    let setup = bound();
    let future = |mut record: Value| {
        record["schema"] = json!(999);
        serde_json::to_vec(&record).unwrap()
    };
    let (address, _) = pane_address(&setup.env).unwrap();
    let review = review_path(&setup, "user");
    fs::create_dir_all(review.parent().unwrap()).unwrap();
    let review_bytes = future(json!({
        "kind": "review", "address": address, "owner_id": "user",
        "owner_key": wezterm_attention::protocol::sha256_hex(b"user"),
        "event_id": "00000000-0000-4000-8000-000000000501",
    }));
    fs::write(&review, &review_bytes).unwrap();
    for action in ["set-review", "clear-review"] {
        let (code, response) = plugin(&setup, action, LAUNCH, &[]);
        assert_eq!(code, 1, "{response}");
        assert_eq!(response["diagnostics"][0]["code"], "future_schema");
        assert_eq!(fs::read(&review).unwrap(), review_bytes);
    }

    let mute_bytes = future(json!({
        "kind": "mute", "address": address,
        "event_id": "00000000-0000-4000-8000-000000000504",
    }));
    fs::write(mute_path(&setup), &mute_bytes).unwrap();
    for action in ["set-mute", "clear-mute"] {
        let (code, response) = plugin(&setup, action, LAUNCH, &[]);
        assert_eq!(code, 1, "{response}");
        assert_eq!(response["diagnostics"][0]["code"], "future_schema");
        assert_eq!(fs::read(mute_path(&setup)).unwrap(), mute_bytes);
    }

    let event_id = stopped(&setup, "00000000000000000300");
    let ack = setup.binding_dir("claude", "plugin").join("ack.json");
    let activity = read_json(&setup.binding_dir("claude", "plugin").join("activity.json"));
    let ack_bytes = future(json!({
        "kind": "acknowledgement", "address": address, "launch_id": LAUNCH,
        "target": activity["target"], "activity_event_id": "00000000-0000-4000-8000-000000000502",
        "event_id": "00000000-0000-4000-8000-000000000503",
    }));
    fs::write(&ack, &ack_bytes).unwrap();
    let (code, response) = plugin(
        &setup,
        "acknowledge",
        LAUNCH,
        &["--activity-event-id", &event_id],
    );
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["diagnostics"][0]["code"], "future_schema");
    assert_eq!(fs::read(&ack).unwrap(), ack_bytes);
}

#[test]
fn the_plugin_sets_and_clears_review_without_launch_id_and_preserves_it_across_claim() {
    let setup = Setup::new();
    let (address, _) = pane_address(&setup.env).expect("address");
    let root = state_root(&setup.env).expect("root");
    let run_unclaimed = |action: &str, realm: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_attention"))
            .env_clear()
            .env("HOME", &setup.env["HOME"])
            .env("WEZTERM_ATTENTION_DIR", &setup.env["WEZTERM_ATTENTION_DIR"])
            .args(["plugin", action])
            .args(["--realm-id", realm])
            .args(["--incarnation-id", &address.incarnation_id])
            .args(["--pane-id", &address.pane_id])
            .output()
            .expect("run unclaimed plugin command");
        let response: Value = serde_json::from_slice(&output.stdout).expect("envelope");
        (output.status.code().unwrap_or(-1), response)
    };

    // Invalid address without --launch-id still fails as bad usage.
    let (bad_code, bad_response) = run_unclaimed("set-review", "not-hex");
    assert_eq!(bad_code, 2, "{bad_response}");
    assert!(!root.join("v2").exists());

    // Clearing an unclaimed pane with no directory skips and creates nothing.
    let (code, response) = run_unclaimed("clear-review", &address.realm_id);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["result"]["disposition"], "skipped");
    assert!(!root.join("v2").exists());

    // Setting without --launch-id writes the review and seeds session-index completeness.
    let (code, response) = run_unclaimed("set-review", &address.realm_id);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["result"]["disposition"], "applied");
    let saved = read_json(&review_path(&setup, "user"));
    assert_eq!(saved["owner_id"], "user");
    assert_eq!(saved["event_id"], response["result"]["event_id"]);
    assert!(
        wezterm_attention::records::session_index_path(&root).is_file(),
        "starting a fresh v2 store must keep the session index marked complete"
    );

    // Clearing without --launch-id removes the flag.
    let (code, response) = run_unclaimed("clear-review", &address.realm_id);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["result"]["disposition"], "applied");
    assert!(!review_path(&setup, "user").exists());

    // Flagging before an agent claims preserves the flag once the pane is claimed and bound.
    let (code, set_resp) = run_unclaimed("set-review", &address.realm_id);
    assert_eq!(code, 0, "{set_resp}");
    let kept_event_id = set_resp["result"]["event_id"].as_str().unwrap().to_owned();
    setup.claim();
    setup.apply(
        &event("agy", "SessionStart", "agy-1", json!({})),
        "00000000000000000200",
    );
    let after_claim = read_json(&review_path(&setup, "user"));
    assert_eq!(after_claim["event_id"], kept_event_id);

    // Setting without --launch-id still works if a claim arrived after the plugin read unclaimed.
    let (code, raced) = run_unclaimed("set-review", &address.realm_id);
    assert_eq!(code, 0, "{raced}");
    assert_eq!(raced["result"]["disposition"], "applied");
    assert_ne!(raced["result"]["event_id"], kept_event_id);

    // Future-schema review is still never overwritten without --launch-id.
    let review = review_path(&setup, "user");
    let future_bytes = serde_json::to_vec(&json!({
        "kind": "review", "schema": 999, "address": address, "owner_id": "user",
        "owner_key": wezterm_attention::protocol::sha256_hex(b"user"),
        "event_id": "00000000-0000-4000-8000-000000000599",
    }))
    .unwrap();
    fs::write(&review, &future_bytes).unwrap();
    let (code, response) = run_unclaimed("set-review", &address.realm_id);
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["diagnostics"][0]["code"], "future_schema");
    assert_eq!(fs::read(&review).unwrap(), future_bytes);
}
