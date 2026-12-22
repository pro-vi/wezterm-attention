//! What `bindings --incarnation` says of a server's sessions after it is gone:
//! the last activity and what became of its mark, the user's review flag, and
//! the binding that resumed the session.

use super::*;
use wezterm_attention::lifecycle::set_user_review;

const RESUMED: &str = "00000000-0000-4000-8000-0000000000bb";
const LEFT: [&str; 3] = ["last_activity", "user_review", "resumed_by"];

fn query(setup: &Setup, extra: &[&str]) -> (Option<i32>, Value) {
    let server = setup.address().incarnation_id;
    let mut args = vec!["bindings", "--json", "--incarnation", &server];
    args.extend(extra);
    setup.cli_outside_with_script("printf '[]\\n'", &args)
}

fn write_mark(setup: &Setup, name: &str, value: Value) {
    let binding = read_json(&setup.binding_dir().join("binding.json"));
    let mut record = json!({
        "schema": binding["schema"], "address": binding["address"],
        "launch_id": binding["launch_id"], "event_id": "00000000-0000-4000-8000-00000000000e",
        "target": {"kind": "binding", "binding_id": binding["binding_id"]},
    });
    record
        .as_object_mut()
        .unwrap()
        .extend(value.as_object().unwrap().clone());
    write_bytes(
        &setup.binding_dir().join(name),
        serde_json::to_vec(&record).unwrap(),
    );
}

const STOP: &str = "00000000-0000-4000-8000-000000000001";
const EARLIER: &str = "00000000-0000-4000-8000-000000000002";

fn activity(patch: Value) -> Value {
    let mut value = json!({
        "kind": "activity", "event_id": STOP, "type": "stop", "source": "claude",
        "observed_mono_ns": mono_ns(500), "written_at_unix_ns": "01796195737929493000",
    });
    value
        .as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    value
}

fn acknowledge(setup: &Setup, event: &str) {
    write_mark(
        setup,
        "ack.json",
        json!({"kind": "acknowledgement", "activity_event_id": event}),
    );
}

#[test]
fn a_gone_servers_row_says_what_became_of_its_last_mark() {
    type Prep = fn(&Setup);
    let cases: [(&str, Prep, Value); _] = [
        ("nothing recorded", |_| {}, Value::Null),
        (
            "an unseen stop",
            |s| write_mark(s, "activity.json", activity(json!({"ttl_ms": 5}))),
            json!({"type": "stop", "ttl_ms": 5, "seen": false, "cleared": false, "quiet": false, "held": false, "unseen_stop": false}),
        ),
        (
            "a seen quiet stop",
            |s| {
                let notes = json!({"hold_notes": {"wezpup": {"answer": "lane", "quiet": true}}});
                write_mark(s, "activity.json", activity(notes));
                acknowledge(s, STOP);
            },
            json!({"type": "stop", "seen": true, "cleared": false, "quiet": true, "held": false}),
        ),
        (
            "a seen quiet stop over an earlier one",
            |s| {
                let stop = json!({"hold_notes": {"wezpup": {"answer": "lane", "quiet": true}},
                    "unseen_stop": {"event_id": EARLIER, "source": "claude",
                        "observed_mono_ns": mono_ns(400),
                        "written_at_unix_ns": "01796195737929493000"}});
                write_mark(s, "activity.json", activity(stop));
                acknowledge(s, STOP);
            },
            json!({"type": "stop", "seen": true, "unseen_stop": false}),
        ),
        (
            "work over an unseen stop",
            |s| {
                let work = json!({"type": "thinking", "event_id": EARLIER,
                    "hold_notes": {"wezpup": {"answer": "lane", "quiet": true}},
                    "unseen_stop": {"event_id": STOP, "source": "claude",
                        "observed_mono_ns": mono_ns(400),
                        "written_at_unix_ns": "01796195737929493000"}});
                write_mark(s, "activity.json", activity(work));
            },
            json!({"type": "thinking", "seen": false, "unseen_stop": true}),
        ),
        (
            "cleared at the prompt",
            |s| {
                let work = json!({"type": "thinking", "unseen_stop": {"event_id": STOP,
                    "source": "claude", "observed_mono_ns": mono_ns(400),
                    "written_at_unix_ns": "01796195737929493000"}, "event_id": EARLIER});
                write_mark(s, "activity.json", activity(work));
                let binding = read_json(&s.binding_dir().join("binding.json"));
                write_bytes(
                    &s.binding_dir().join("activity-clear.json"),
                    serde_json::to_vec(&json!({
                        "kind": "activity_clear", "schema": binding["schema"],
                        "address": binding["address"], "launch_id": binding["launch_id"],
                        "binding_id": binding["binding_id"], "event_id": EARLIER,
                        "observed_mono_ns": mono_ns(500),
                    }))
                    .unwrap(),
                );
            },
            json!({"type": "thinking", "cleared": true, "unseen_stop": false}),
        ),
    ];
    for (name, prep, want) in cases {
        let setup = Setup::bound();
        prep(&setup);
        setup.remove_socket();
        let (code, response) = query(&setup, &[]);
        assert_eq!(code, Some(0), "{name}: {response}");
        let row = &response["result"]["rows"][0];
        if want.is_null() {
            assert!(row.as_object().unwrap().contains_key("last_activity"));
            assert_eq!(row["last_activity"], want, "{name}");
        } else {
            assert_json_subset(&row["last_activity"], &want);
        }
        assert_eq!(row["user_review"], false, "{name}");
        assert_eq!(row["resumed_by"], Value::Null, "{name}");
    }
}

#[test]
fn a_row_names_the_binding_that_resumed_it_and_its_review_flag() {
    let setup = Setup::bound();
    let address = setup.address();
    let claim = read_json(&setup.pane_dir().join("claim.json"));
    let launch = claim["launch_id"].as_str().unwrap();
    set_user_review(&setup.root(), &address, launch).unwrap();
    let old = read_json(&setup.binding_dir().join("binding.json"));
    let session = old["provider_session_id"].as_str().unwrap().to_owned();
    setup.set_pane_ids(&["42", "99"]);
    setup.claim_and_bind_in(&setup.env_for("99", RESUMED), &session, "resume", 600);
    let other = PaneAddress {
        pane_id: "99".into(),
        ..address
    };
    let newer = pane_dir(&setup.root(), &other)
        .join(format!("launches/{RESUMED}/bindings"))
        .join(binding_id("claude", &session, RESUMED))
        .join("binding.json");
    patch_json(&newer, |b| {
        b["written_at_unix_ns"] = json!("09999999999999999999")
    });
    let (_, response) = query(&setup, &[]);
    let row = |pane: &str| {
        response["result"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["address"]["pane_id"] == pane)
            .unwrap_or_else(|| panic!("{pane}: {response}"))
            .clone()
    };
    assert_eq!(row("42")["resumed_by"]["launch_id"], RESUMED);
    assert_eq!(row("42")["resumed_by"]["address"]["pane_id"], "99");
    assert_eq!(row("42")["user_review"], true);
    assert_eq!(row("99")["resumed_by"], Value::Null);
    assert_eq!(row("99")["user_review"], false);
    let (_, one) = query(&setup, &["--pane", "99"]);
    assert_eq!(one["result"]["returned"], 1);
    assert_eq!(one["result"]["rows"][0]["address"]["pane_id"], "99");
}

#[test]
fn a_record_that_cannot_be_read_is_not_reported_as_nothing_there() {
    let setup = Setup::bound();
    write_bytes(&setup.binding_dir().join("activity.json"), "{");
    let (code, response) = query(&setup, &[]);
    assert_eq!(code, Some(1), "{response}");
    assert_eq!(response["complete"], false);
    let row = response["result"]["rows"][0].as_object().unwrap();
    assert!(
        LEFT.iter().all(|field| !row.contains_key(*field)),
        "{row:?}"
    );
    let named = response["diagnostics"].as_array().unwrap().iter().any(|d| {
        d["context"]["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("activity.json"))
    });
    assert!(named, "{response}");
}

/// An older writer leaves its binding out of the session index. The row is still
/// found, and so must be the binding that resumed it.
#[test]
fn a_row_the_index_does_not_name_still_finds_its_resume() {
    let setup = Setup::bound();
    let old = setup.binding_dir().join("binding.json");
    let session = read_json(&old)["provider_session_id"].clone();
    let session = session.as_str().unwrap();
    let entry = wezterm_attention::records::session_entry_path(
        &setup.root(),
        "claude",
        session,
        &setup.address(),
        setup.launch_id(),
        &binding_id("claude", session, setup.launch_id()),
    );
    setup.set_pane_ids(&["42", "99"]);
    setup.claim_and_bind_in(&setup.env_for("99", RESUMED), session, "resume", 600);
    patch_json(&old, |b| {
        b["written_at_unix_ns"] = json!("00000000000000000001")
    });
    fs::remove_file(&entry).unwrap();
    let (_, response) = query(&setup, &["--pane", "42"]);
    let row = &response["result"]["rows"][0];
    assert_eq!(row["resumed_by"]["address"]["pane_id"], "99", "{response}");
}

/// Without the index marker the search for a resume walks the whole store, so
/// a broken record of another session must not take the facts of this one.
#[test]
fn a_broken_record_elsewhere_leaves_the_rows_whole() {
    let setup = Setup::bound();
    write_mark(&setup, "activity.json", activity(json!({})));
    let other = setup.write_resumed_binding("99", RESUMED, "session-b");
    let path = pane_dir(
        &setup.root(),
        &PaneAddress {
            pane_id: "99".into(),
            ..setup.address()
        },
    )
    .join(format!("launches/{RESUMED}/bindings"))
    .join(other["binding_id"].as_str().unwrap())
    .join("binding.json");
    write_bytes(&path, "{");
    fs::remove_file(wezterm_attention::records::session_index_path(
        &setup.root(),
    ))
    .unwrap();
    let (code, response) = query(&setup, &["--pane", "42"]);
    assert_eq!(code, Some(1), "{response}");
    assert_eq!(
        response["result"]["rows"][0]["last_activity"]["type"],
        "stop"
    );
    let (_, whole) = query(&setup, &[]);
    let invalid = |d: &&Value| d["code"] == "record_invalid";
    let named = whole["diagnostics"].as_array().unwrap().iter();
    assert_eq!(named.filter(invalid).count(), 1, "{whole}");
}

/// `current` and `binding_phase` decide which rows a consumer keeps, so an
/// answer that could not read what decides them is not complete.
#[test]
fn an_unreadable_claim_end_or_binding_makes_the_answer_incomplete() {
    for name in ["claim", "end", "binding"] {
        let setup = Setup::bound();
        let path = match name {
            "claim" => setup.pane_dir().join("claim.json"),
            "end" => setup.binding_dir().join("end.json"),
            _ => setup.binding_dir().join("binding.json"),
        };
        write_bytes(&path, "{");
        setup.remove_socket();
        let (code, response) = query(&setup, &[]);
        assert_eq!(code, Some(1), "{name}: {response}");
        assert_eq!(response["complete"], false, "{name}");
    }
}

/// The search for a resume walks the store when the index is not complete, and
/// a directory that walk could not open may hold the resume.
#[test]
fn a_directory_the_search_could_not_open_makes_the_answer_incomplete() {
    let setup = Setup::bound();
    let (_, whole) = query(&setup, &["--pane", "42"]);
    assert_eq!(whole["complete"], true, "{whole}");
    setup.write_resumed_binding("99", RESUMED, "session-b");
    let index = wezterm_attention::records::session_index_path(&setup.root());
    fs::remove_file(index).unwrap();
    let hidden = setup.pane_dir().parent().unwrap().join("99");
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let (code, response) = query(&setup, &["--pane", "42"]);
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!((code, &response["complete"]), (Some(1), &json!(false)));
}

#[test]
fn only_the_incarnation_query_adds_what_was_left() {
    let setup = Setup::bound();
    let (_, all) = setup.cli_outside_with_script("printf '[]\\n'", &["bindings", "--json"]);
    let row = all["result"]["rows"][0].as_object().unwrap();
    assert!(
        LEFT.iter().all(|field| !row.contains_key(*field)),
        "{row:?}"
    );
    let (code, none) = setup.cli_outside_with_script(
        "printf '[]\\n'",
        &["bindings", "--json", "--incarnation", &"0".repeat(64)],
    );
    assert_eq!((code, &none["result"]["returned"]), (Some(0), &json!(0)));
    let server = setup.address().incarnation_id;
    let (code, _) = setup.cli_outside_with_script(
        "exit 3",
        &[
            "bindings",
            "--incarnation",
            &server,
            "--socket",
            setup.socket(),
        ],
    );
    assert_eq!(code, Some(2));
}
