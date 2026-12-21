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
    #[track_caller]
    fn assert_lua(&self, case: &str, question: &str, want: &str) {
        assert_eq!(
            mark_clear::plugin_reader_answer(self, question),
            want,
            "{case}"
        );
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

// The plugin writes the user's review and mute flags, clears them, and the Lua
// plugin reader sees the exact same files under the same names.
#[test]
fn plugin_set_and_clear_round_trip_matches_lua_reader_for_review_and_mute() {
    let cases = [
        (
            "user review",
            "set-review",
            "clear-review",
            "user_review",
            "user_review=false",
            "user_review=true",
        ),
        (
            "user mute",
            "set-mute",
            "clear-mute",
            "muted",
            "user_mute=false muted=false",
            "user_mute=true muted=true",
        ),
    ];
    for (name, set_act, clear_act, question, off, on) in cases {
        let c = Client::bound();
        c.assert_lua(name, question, off);
        let res = c.assert_ok(set_act, "applied");
        assert_fields(
            &res,
            json!({"command": format!("plugin {set_act}"), "status": "ok"}),
        );
        let path = if set_act == "set-review" {
            let path = c.user_review();
            let want = json!({"owner_id": "user", "event_id": res["result"]["event_id"]});
            assert_fields(&json_record(&path), want);
            path
        } else {
            let path = c.mute();
            let (addr, _) = pane_address(&c.env).unwrap();
            let mute = json_record(&path);
            let want =
                json!({"kind": "mute", "address": addr, "event_id": res["result"]["event_id"]});
            assert_fields(&mute, want);
            wezterm_attention::protocol::validate_record(&mute, Some("mute")).expect("valid mute");
            path
        };
        c.assert_lua(name, question, on);
        let cleared = c.assert_ok(clear_act, "applied");
        assert_eq!(cleared["command"], format!("plugin {clear_act}"), "{name}");
        assert!(!path.exists(), "{name}: removed on clear");
        c.assert_ok(clear_act, "skipped");
    }
}

// A reader shows nothing for a pane whose claim is not the launch the pane
// published, so setting a flag or acknowledgement under another launch is
// refused. A withdrawal lights nothing, so any launch can take it back.
#[test]
fn plugin_claim_launch_gates_writes_and_allows_withdrawals_under_any_launch() {
    for (name, set_act, clear_act) in [
        ("review", "set-review", Some("clear-review")),
        ("mute", "set-mute", Some("clear-mute")),
        ("acknowledge", "acknowledge", None),
    ] {
        let c = Client::bound();
        let id = clear_act.is_none().then(|| c.stopped(300));
        let extra = id
            .as_deref()
            .map_or(vec![], |id| vec!["--activity-event-id", id]);
        let path = match name {
            "review" => c.user_review(),
            "mute" => c.mute(),
            _ => c.file("ack.json"),
        };
        let (code, res) = c.run(set_act, OTHER_LAUNCH, &extra);
        assert_eq!(code, 1, "{name}: {res}");
        assert_eq!(
            res["diagnostics"][0]["code"], "claim_stale",
            "{name}: {res}"
        );
        assert!(!path.exists(), "{name}: stale launch must write nothing");
        if let Some(clear_act) = clear_act {
            c.assert_ok(set_act, "applied");
            c.assert_ok_with(clear_act, OTHER_LAUNCH, &[], "applied");
            assert!(
                !path.exists(),
                "{name}: withdrawal succeeds under any launch"
            );
        }
    }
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

// The plugin is not a process in the pane: the launch it names is the one the
// pane published, whichever kind of claim holds it; and a review is withdrawn
// only by its owner.
#[test]
fn user_review_accepts_self_owned_claim_and_leaves_other_owners_reviews() {
    let c = Client::bound();
    apply_mark_review(&c.env, "build").expect("build's review");
    let claim = self_claim::self_owned_claim(&c, LAUNCH, AGENT_PID);
    self_claim::install(&c, &claim);
    c.assert_ok("set-review", "applied");
    assert!(c.user_review().exists());
    c.assert_ok("clear-review", "applied");
    assert!(!c.user_review().exists() && c.review_path("build").exists());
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

// Every plugin write enforces its locks and answers at once on a held lock:
// the plugin waits on the GUI thread, so it cannot afford a hook's lock wait.
#[test]
fn plugin_writes_enforce_their_locks_and_answer_at_once_when_held() {
    let c = Client::bound();
    let pane = c.pane_dir();
    let claim = pane.join(".claim.lock");
    let rev_lock = pane
        .join("reviews")
        .join(format!(".{}.lock", key_hex("user")));
    let launch_lock = c.launch_dir().join(".lock");
    let rev = c.user_review();
    c.assert_locked_pair(
        &[claim.clone(), rev_lock],
        "set-review",
        "clear-review",
        &rev,
    );
    c.assert_locked_pair(
        std::slice::from_ref(&claim),
        "set-mute",
        "clear-mute",
        &c.mute(),
    );
    let id = c.stopped(300);
    let ack = ["--activity-event-id", id.as_str()];
    for (name, lock, action, extra) in [
        ("ack launch lock", &launch_lock, "acknowledge", &ack[..]),
        ("ack claim lock", &claim, "acknowledge", &ack[..]),
        ("review claim lock", &claim, "set-review", &[][..]),
    ] {
        let waited = c.locked_unavailable(lock, action, extra);
        let half = wezterm_attention::records::LOCK_TIMEOUT / 2;
        assert!(waited < half, "{name}: {action} waited {waited:?}");
    }
    assert!(!c.has("ack.json"));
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
    let mute = json!({"kind":"mute","schema":999,"address":addr,"event_id":"00000000-0000-4000-8000-000000000504"});
    check(c.mute(), mute, &["set-mute", "clear-mute"], &[]);
    let ack_rec = json!({
        "kind": "acknowledgement", "schema": 999, "address": addr, "launch_id": LAUNCH,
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

    // Invalid address without --launch-id fails as bad usage; clearing unclaimed creates nothing.
    let (bad_code, bad_res) = unclaimed("set-review", Some("not-hex"));
    assert_eq!(bad_code, 2, "{bad_res}");
    assert!(!root.join("v2").exists());
    check_ok(unclaimed("clear-review", None), "skipped");
    assert!(!root.join("v2").exists());

    // Setting without --launch-id writes the review and seeds session-index completeness.
    let res = check_ok(unclaimed("set-review", None), "applied");
    let want = json!({"owner_id": "user", "event_id": res["result"]["event_id"]});
    assert_fields(&json_record(&review), want);
    assert!(wezterm_attention::records::session_index_path(&root).is_file());

    // Clearing removes the flag; re-flagging before claim survives claim + bind; re-setting updates.
    check_ok(unclaimed("clear-review", None), "applied");
    assert!(!review.exists());
    let set = check_ok(unclaimed("set-review", None), "applied");
    let kept = set["result"]["event_id"].as_str().unwrap().to_owned();
    setup.claim();
    setup.apply_hook("agy", "SessionStart", "agy-1", json!({}), 200);
    assert_eq!(json_record(&review)["event_id"], kept);
    let raced = check_ok(unclaimed("set-review", None), "applied");
    assert_ne!(raced["result"]["event_id"], kept);

    // Future-schema review is still never overwritten without --launch-id.
    let future_rec = future_review(addr, "00000000-0000-4000-8000-000000000599");
    let future = write_json_bytes(&review, &future_rec);
    check_err(unclaimed("set-review", None), "future_schema");
    assert_eq!(fs::read(&review).unwrap(), future);
}
