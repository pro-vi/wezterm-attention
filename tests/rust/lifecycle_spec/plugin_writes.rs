//! The plugin's own writes: the user's review flag, the user's mute and the
//! acknowledgement of an activity the user has looked at. The plugin is not a
//! process in the pane, so each command names its pane and launch in flags,
//! and runs here with none of the pane's environment.

use super::*;

const LAUNCH: &str = "00000000-0000-4000-8000-000000000401";
const OTHER_LAUNCH: &str = "00000000-0000-4000-8000-000000000499";

/// `attention plugin <action>` for `setup`'s pane, handing over only the state
/// root and nothing of the pane's own environment.
fn run_plugin(
    setup: &Setup,
    action: &str,
    realm: Option<&str>,
    launch: Option<&str>,
    extra: &[&str],
) -> (i32, Value) {
    let (addr, _) = pane_address(&setup.env).expect("address");
    let mut args = vec![
        "plugin",
        action,
        "--realm-id",
        realm.unwrap_or(&addr.realm_id),
        "--incarnation-id",
        &addr.incarnation_id,
        "--pane-id",
        &addr.pane_id,
    ];
    if let Some(id) = launch {
        args.extend(["--launch-id", id]);
    }
    args.extend(extra);
    let out = Command::new(env!("CARGO_BIN_EXE_attention"))
        .env_clear()
        .env("HOME", &setup.env["HOME"])
        .env("WEZTERM_ATTENTION_DIR", &setup.env["WEZTERM_ATTENTION_DIR"])
        .args(&args)
        .output()
        .expect("run plugin command");
    let res = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "plugin {action} printed no envelope: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code().expect("exit code"), res)
}

#[track_caller]
fn check_ok((code, res): (i32, Value), disposition: &str) -> Value {
    assert_eq!(code, 0, "{res}");
    assert_eq!(res["result"]["disposition"], disposition, "{res}");
    res
}

#[track_caller]
fn check_err((code, res): (i32, Value), diag: &str) {
    assert_eq!(code, 1, "{res}");
    assert_eq!(res["diagnostics"][0]["code"], diag, "{res}");
}

fn future_review(address: Value, event_id: &str) -> Value {
    json!({
        "kind": "review",
        "schema": 999,
        "address": address,
        "owner_id": "user",
        "owner_key": key_hex("user"),
        "event_id": event_id,
    })
}

struct Client(Fixture);

impl std::ops::Deref for Client {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.0
    }
}

impl Client {
    fn bound() -> Self {
        Self(Fixture::started("claude", "plugin"))
    }
    fn run(&self, action: &str, launch: &str, extra: &[&str]) -> (i32, Value) {
        run_plugin(self, action, None, Some(launch), extra)
    }
    #[track_caller]
    fn assert_ok(&self, action: &str, disposition: &str) -> Value {
        check_ok(self.run(action, LAUNCH, &[]), disposition)
    }
    #[track_caller]
    fn assert_ok_with(
        &self,
        action: &str,
        launch: &str,
        extra: &[&str],
        disposition: &str,
    ) -> Value {
        check_ok(self.run(action, launch, extra), disposition)
    }
    #[track_caller]
    fn assert_err(&self, action: &str, launch: &str, extra: &[&str], diag: &str) {
        check_err(self.run(action, launch, extra), diag);
    }
    #[track_caller]
    fn locked(&self, lock: &Path, action: &str, extra: &[&str]) -> (i32, Value) {
        with_lock(lock, Duration::from_secs(5), || {
            Ok(self.run(action, LAUNCH, extra))
        })
        .unwrap()
    }
    #[track_caller]
    fn locked_unavailable(&self, lock: &Path, action: &str, extra: &[&str]) -> Duration {
        let started = std::time::Instant::now();
        check_err(self.locked(lock, action, extra), "probe_unavailable");
        started.elapsed()
    }
    #[track_caller]
    fn assert_locked_pair(&self, locks: &[PathBuf], set: &str, clear: &str, file: &Path) {
        for lock in locks {
            self.locked_unavailable(lock, set, &[]);
            assert!(!file.exists());
        }
        self.run(set, LAUNCH, &[]);
        for lock in locks {
            assert_eq!(self.locked(lock, clear, &[]).0, 1);
            assert!(file.exists());
        }
    }
    fn user_review(&self) -> PathBuf {
        self.review_path("user")
    }
    fn mute(&self) -> PathBuf {
        self.pane_dir().join("mute.json")
    }
    /// The current activity's event id, after a Stop.
    fn stopped(&self, at: u64) -> String {
        self.stop(at);
        let a = self.json("activity.json");
        assert_eq!(a["type"], "stop");
        a["event_id"].as_str().expect("event id").to_owned()
    }
}

#[test]
fn the_plugin_sets_and_clears_the_users_review_on_the_pane_it_names() {
    let c = Client::bound();
    let res = c.assert_ok("set-review", "applied");
    assert_fields(
        &res,
        json!({"command": "plugin set-review", "status": "ok"}),
    );
    assert_fields(
        &json_record(&c.user_review()),
        json!({"owner_id": "user", "event_id": res["result"]["event_id"]}),
    );
    c.assert_ok("clear-review", "applied");
    assert!(!c.user_review().exists());
    c.assert_ok("clear-review", "skipped");
}

// A reader shows nothing for a pane whose claim is not the launch the pane
// published, so a flag written then would light nothing.
#[test]
fn the_users_review_is_refused_where_the_claim_names_another_launch() {
    let c = Client::bound();
    c.assert_err("set-review", OTHER_LAUNCH, &[], "claim_stale");
    assert!(!c.user_review().exists());
}

#[test]
fn the_plugin_leaves_no_trace_on_a_pane_with_no_records() {
    let setup = Setup::new();
    let pane = setup.pane_dir();
    assert!(!pane.exists(), "the pane starts with no records");
    let call = |action, extra: &[&str]| run_plugin(&setup, action, None, Some(LAUNCH), extra);
    for action in ["set-review", "set-mute"] {
        check_err(call(action, &[]), "claim_stale");
    }
    for action in ["clear-review", "clear-mute"] {
        check_ok(call(action, &[]), "skipped");
    }
    let ack = [
        "--activity-event-id",
        "00000000-0000-4000-8000-000000000402",
    ];
    check_err(call("acknowledge", &ack), "claim_stale");
    assert!(
        !pane.exists(),
        "no command creates the pane's directory or its locks"
    );
}

// The command writes the flag and the plugin's review key looks for it, in
// two languages: each has to name the owner the other does.
#[test]
fn the_review_key_finds_the_flag_the_command_sets() {
    let c = Client::bound();
    assert_eq!(
        mark_clear::plugin_reader_answer(&c, "user_review"),
        "user_review=false"
    );
    c.assert_ok("set-review", "applied");
    assert_eq!(
        mark_clear::plugin_reader_answer(&c, "user_review"),
        "user_review=true"
    );
}

// A withdrawal lights nothing, so the claim does not gate it: a flag the
// review key finds on disk is one the key can take back.
#[test]
fn the_users_review_is_withdrawn_whatever_launch_the_claim_names() {
    let c = Client::bound();
    c.assert_ok("set-review", "applied");
    c.assert_ok_with("clear-review", OTHER_LAUNCH, &[], "applied");
    assert!(!c.user_review().exists());
}

// The plugin is not a process in the pane: the launch it names is the one the
// pane published, whichever kind of claim holds it.
#[test]
fn a_claim_an_agent_holds_for_itself_takes_the_users_review() {
    let c = Client::bound();
    let claim = self_claim::self_owned_claim(&c, LAUNCH, AGENT_PID);
    self_claim::install(&c, &claim);
    c.assert_ok("set-review", "applied");
    assert!(c.user_review().exists());
}

// A review is withdrawn only by its owner.
#[test]
fn clearing_the_users_review_leaves_another_owners() {
    let c = Client::bound();
    apply_mark_review(&c.env, "build").expect("build's review");
    c.run("set-review", LAUNCH, &[]);
    c.assert_ok("clear-review", "applied");
    assert!(!c.user_review().exists() && c.review_path("build").exists());
}

#[test]
fn the_users_review_is_written_and_removed_only_under_the_review_locks() {
    let c = Client::bound();
    let pane = c.pane_dir();
    let locks = [
        pane.join(".claim.lock"),
        pane.join("reviews")
            .join(format!(".{}.lock", key_hex("user"))),
    ];
    c.assert_locked_pair(&locks, "set-review", "clear-review", &c.user_review());
}

#[test]
fn the_plugin_sets_and_clears_the_users_mute_on_the_pane_it_names() {
    let c = Client::bound();
    let res = c.assert_ok("set-mute", "applied");
    assert_eq!(res["command"], "plugin set-mute");
    let (addr, _) = pane_address(&c.env).unwrap();
    let mute = json_record(&c.mute());
    assert_fields(
        &mute,
        json!({"kind": "mute", "address": addr, "event_id": res["result"]["event_id"]}),
    );
    wezterm_attention::protocol::validate_record(&mute, Some("mute")).expect("a valid mute");
    assert_eq!(
        c.assert_ok("clear-mute", "applied")["command"],
        "plugin clear-mute"
    );
    assert!(!c.mute().exists());
    c.assert_ok("clear-mute", "skipped");
}

// The mute follows the review's claim rule: setting it needs the launch the
// pane published, and taking it back needs nothing, since it lights nothing.
#[test]
fn the_users_mute_is_set_only_under_the_published_launch_and_withdrawn_under_any() {
    let c = Client::bound();
    c.assert_err("set-mute", OTHER_LAUNCH, &[], "claim_stale");
    assert!(!c.mute().exists());
    c.run("set-mute", LAUNCH, &[]);
    c.assert_ok_with("clear-mute", OTHER_LAUNCH, &[], "applied");
    assert!(!c.mute().exists());
}

#[test]
fn the_users_mute_is_written_and_removed_only_under_the_claim_lock() {
    let c = Client::bound();
    c.assert_locked_pair(
        &[c.pane_dir().join(".claim.lock")],
        "set-mute",
        "clear-mute",
        &c.mute(),
    );
}

// The command writes the mute and the plugin reads it, in two languages:
// each has to name the file the other does.
#[test]
fn the_mute_key_and_the_tab_find_the_mute_the_command_sets() {
    let c = Client::bound();
    assert_eq!(
        mark_clear::plugin_reader_answer(&c, "muted"),
        "user_mute=false muted=false"
    );
    c.assert_ok("set-mute", "applied");
    assert_eq!(
        mark_clear::plugin_reader_answer(&c, "muted"),
        "user_mute=true muted=true"
    );
}

// The finish sound is played by a consumer, which learns of the mute from the
// delivery: read after the hook's own writes, so a mute set while the agent
// worked silences the turn's end.
#[test]
fn a_delivery_says_whether_the_user_has_muted_the_pane() {
    let c = Client::bound();
    let stop = |at| {
        let out = c.outcome("Stop", json!({"stop_hook_active": false}), at);
        super::self_claim::delivered(&out).expect("the turn end is delivered")
    };
    assert_eq!(stop(300)["muted"], false);
    c.assert_ok("set-mute", "applied");
    assert_eq!(stop(310)["muted"], true);
    c.run("clear-mute", LAUNCH, &[]);
    assert_eq!(stop(320)["muted"], false);
}

#[test]
fn the_plugin_acknowledges_the_activity_the_user_saw() {
    let c = Client::bound();
    let id = c.stopped(300);
    let wall = || {
        let d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        format!("{:020}", d.as_nanos())
    };
    let args = ["--activity-event-id", id.as_str()];
    let before = wall();
    let res = c.assert_ok_with("acknowledge", LAUNCH, &args, "applied");
    let after = wall();
    assert_eq!(res["command"], "plugin acknowledge");
    let ack = c.json("ack.json");
    assert_fields(
        &ack,
        json!({
            "activity_event_id": id,
            "target": c.json("activity.json")["target"],
            "event_id": res["result"]["event_id"],
        }),
    );
    // The UTC time the acknowledgement was written.
    let written = ack["written_at_unix_ns"].as_str().unwrap();
    assert!(
        before.as_str() <= written && written <= after.as_str(),
        "{before} <= {written} <= {after}"
    );
    c.assert_ok_with("acknowledge", LAUNCH, &args, "skipped");
}

// The user saw one activity; a newer one is still unseen, and acknowledging
// the older one must not hide it.
#[test]
fn an_acknowledgement_for_an_activity_that_moved_on_writes_nothing() {
    let c = Client::bound();
    let seen = c.stopped(300);
    c.plain("UserPromptSubmit", 400);
    assert_ne!(seen, c.stopped(500));
    c.assert_ok_with(
        "acknowledge",
        LAUNCH,
        &["--activity-event-id", &seen],
        "ignored",
    );
    assert!(!c.has("ack.json"));
}

#[test]
fn an_acknowledgement_is_refused_where_the_claim_names_another_launch() {
    let c = Client::bound();
    let id = c.stopped(300);
    c.assert_err(
        "acknowledge",
        OTHER_LAUNCH,
        &["--activity-event-id", &id],
        "claim_stale",
    );
    assert!(!c.has("ack.json"));
}

#[test]
fn an_acknowledgement_is_written_only_under_the_activity_locks() {
    let c = Client::bound();
    let id = c.stopped(300);
    let args = ["--activity-event-id", id.as_str()];
    for lock in [
        c.launch_dir().join(".lock"),
        c.pane_dir().join(".claim.lock"),
    ] {
        c.locked_unavailable(&lock, "acknowledge", &args);
    }
    assert!(!c.has("ack.json"));
}

// The plugin waits for the answer on the GUI's thread, so a held lock costs
// it a short wait, not the one a hook's agent can afford.
#[test]
fn a_plugin_write_behind_a_held_lock_answers_at_once() {
    let c = Client::bound();
    let id = c.stopped(300);
    let ack = ["--activity-event-id", id.as_str()];
    let claim = c.pane_dir().join(".claim.lock");
    let check = |lock: &Path, action, extra: &[&str]| {
        let waited = c.locked_unavailable(lock, action, extra);
        assert!(
            waited < wezterm_attention::records::LOCK_TIMEOUT / 2,
            "plugin {action} waited {waited:?} behind {}",
            lock.display()
        );
    };
    check(&c.launch_dir().join(".lock"), "acknowledge", &ack);
    check(&claim, "acknowledge", &ack);
    check(&claim, "set-review", &[]);
}

#[test]
fn the_plugin_command_refuses_a_target_it_cannot_name() {
    let c = Client::bound();
    let (code, res) = c.run("set-review", "not-a-uuid", &[]);
    assert_eq!(code, 2, "{res}");
    assert_eq!(res["status"], "usage_error");
    assert!(!c.user_review().exists());
}

// A record of a newer schema is not this version's to replace or remove.
#[test]
fn the_plugin_never_writes_over_a_record_it_cannot_read() {
    let c = Client::bound();
    let addr = json!(pane_address(&c.env).unwrap().0);
    let id = c.stopped(300);
    let ack = ["--activity-event-id", id.as_str()];
    let check = |path: PathBuf, record: Value, actions: &[&str], extra: &[&str]| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = write_json_bytes(&path, &record);
        for action in actions {
            c.assert_err(action, LAUNCH, extra, "future_schema");
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    };
    let rev = future_review(addr.clone(), "00000000-0000-4000-8000-000000000501");
    check(c.user_review(), rev, &["set-review", "clear-review"], &[]);
    let mute = json!({
        "kind": "mute",
        "schema": 999,
        "address": addr,
        "event_id": "00000000-0000-4000-8000-000000000504",
    });
    check(c.mute(), mute, &["set-mute", "clear-mute"], &[]);
    let ack_rec = json!({
        "kind": "acknowledgement",
        "schema": 999,
        "address": addr,
        "launch_id": LAUNCH,
        "target": c.json("activity.json")["target"],
        "activity_event_id": "00000000-0000-4000-8000-000000000502",
        "event_id": "00000000-0000-4000-8000-000000000503",
    });
    check(c.file("ack.json"), ack_rec, &["acknowledge"], &ack);
}

#[test]
fn the_plugin_sets_and_clears_review_without_launch_id_and_preserves_it_across_claim() {
    let setup = Setup::new();
    let addr = json!(pane_address(&setup.env).expect("address").0);
    let root = setup.state_root();
    let unclaimed = |action, realm| run_plugin(&setup, action, realm, None, &[]);
    let review = setup.review_path("user");

    // Invalid address without --launch-id still fails as bad usage.
    let (bad_code, bad_res) = unclaimed("set-review", Some("not-hex"));
    assert_eq!(bad_code, 2, "{bad_res}");
    assert!(!root.join("v2").exists());

    // Clearing an unclaimed pane with no directory skips and creates nothing.
    check_ok(unclaimed("clear-review", None), "skipped");
    assert!(!root.join("v2").exists());

    // Setting without --launch-id writes the review and seeds session-index completeness.
    let res = check_ok(unclaimed("set-review", None), "applied");
    assert_fields(
        &json_record(&review),
        json!({"owner_id": "user", "event_id": res["result"]["event_id"]}),
    );
    assert!(
        wezterm_attention::records::session_index_path(&root).is_file(),
        "starting a fresh v2 store must keep the session index marked complete"
    );

    // Clearing without --launch-id removes the flag.
    check_ok(unclaimed("clear-review", None), "applied");
    assert!(!review.exists());

    // Flagging before an agent claims preserves the flag once the pane is claimed and bound.
    let kept = check_ok(unclaimed("set-review", None), "applied")["result"]["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    setup.claim();
    setup.apply_hook("agy", "SessionStart", "agy-1", json!({}), 200);
    assert_eq!(json_record(&review)["event_id"], kept);

    // Setting without --launch-id still works if a claim arrived after the plugin read unclaimed.
    let raced = check_ok(unclaimed("set-review", None), "applied");
    assert_ne!(raced["result"]["event_id"], kept);

    // Future-schema review is still never overwritten without --launch-id.
    let future = write_json_bytes(
        &review,
        &future_review(addr, "00000000-0000-4000-8000-000000000599"),
    );
    check_err(unclaimed("set-review", None), "future_schema");
    assert_eq!(fs::read(&review).unwrap(), future);
}
