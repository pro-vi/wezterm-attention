//! Finding a provider session's other bindings -- for `bindings --socket` and
//! `inspect` -- reads the session index rather than walking every binding.
//! The index is derived state: a store written before it existed answers the
//! same by the walk, and `sweep --apply` completes it.

use super::*;
use wezterm_attention::query::read_bindings_for_socket_timed;
use wezterm_attention::records::{session_entry_path, session_index_path};

const OTHER_LAUNCH: &str = "00000000-0000-4000-8000-000000000702";

fn entry_of(setup: &Setup, pane_id: &str, session: &str, launch_id: &str) -> PathBuf {
    session_entry_path(
        &setup.root(),
        "claude",
        session,
        &setup.address_for(pane_id),
        launch_id,
        &binding_id("claude", session, launch_id),
    )
}

fn own_entry(setup: &Setup) -> PathBuf {
    entry_of(setup, "42", "session-a", setup.launch_id())
}

fn unmark_index(setup: &Setup) {
    fs::remove_file(session_index_path(&setup.root())).expect("unmark the index");
}

/// The answers the session lookup feeds: every `bindings --socket` row and
/// diagnostic, and inspect's health for the fixture's own pane.
fn answers(setup: &Setup) -> (Value, String) {
    let (_, rows, diagnostics) = setup.read_socket_bindings();
    let scope = PaneScope::new(setup.address(), setup.launch_id().to_owned(), None).expect("scope");
    let facts = setup.inspect(&scope);
    (
        json!({"rows": rows, "diagnostics": diagnostics}),
        serde_json::to_value(facts.binding_health)
            .expect("health")
            .as_str()
            .expect("health text")
            .to_owned(),
    )
}

#[test]
fn a_bind_names_its_binding_in_the_index_of_a_store_it_started() {
    let setup = Setup::bound();
    assert!(session_index_path(&setup.root()).exists());
    assert_json_subset(
        &read_json(&own_entry(&setup)),
        &json!({
            "kind": "session_binding",
            "address": setup.address(),
            "launch_id": setup.launch_id(),
        }),
    );
}

/// A store whose bindings came before the index, some with entries and some
/// without, answers by the walk; after `sweep --apply` it answers from the
/// index. Both answers are the same, a live rival in another pane included.
#[test]
fn the_indexed_answer_is_the_walked_answer_on_a_mixed_store() {
    let setup = Setup::bound();
    unmark_index(&setup);
    setup.write_resumed_binding("99", OTHER_LAUNCH, "session-a");
    setup.write_resumed_binding("98", "00000000-0000-4000-8000-000000000703", "session-b");
    setup.set_pane_ids(&["42", "98", "99"]);

    let walked = answers(&setup);
    assert_eq!(walked.1, "conflicted", "the rival is found: {walked:?}");

    let (_, diagnostics) = setup.run_sweep_apply();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(session_index_path(&setup.root()).exists());
    assert!(entry_of(&setup, "99", "session-a", OTHER_LAUNCH).exists());
    assert_eq!(answers(&setup), walked);
}

/// For each selection of panes, the rows a read of only those panes returns,
/// set against the whole server's rows for them, and the codes of its
/// diagnostics.
fn assert_pane_reads_agree(setup: &Setup, cases: &[(&[&str], &[&str])]) {
    let (_, all_rows, _) = setup.read_socket_bindings();
    for (selected, codes) in cases {
        let ids: BTreeSet<String> = selected.iter().map(|id| (*id).to_owned()).collect();
        let (_, rows, diagnostics, _) = read_bindings_for_socket_timed(
            &setup.root(),
            setup.socket(),
            Some(&ids),
            Some(&setup.panes),
            Some(&setup.processes),
            None,
        )
        .expect("pane read");
        let expected: Vec<_> = all_rows
            .iter()
            .filter(|row| ids.contains(&row.address.pane_id))
            .collect();
        assert_eq!(json!(rows), json!(expected), "{selected:?}");
        assert_eq!(
            diagnostic_codes(&diagnostics),
            *codes,
            "{selected:?}: {diagnostics:?}"
        );
    }
}

/// A read of some of a server's panes returns their rows as the whole
/// server's read does, a conflict with another pane of the server included,
/// whether that rival is found by walking the store or from a complete
/// index. It walks no other pane: the walk reports a symlinked record
/// wherever it finds one, and the one in pane 97 is not part of its answer.
/// Like the whole walk, it does not follow a symlinked pane directory.
#[test]
fn a_pane_selected_read_answers_for_its_panes_as_the_whole_read_does() {
    let setup = Setup::bound();
    unmark_index(&setup);
    setup.write_resumed_binding("99", OTHER_LAUNCH, "session-a");
    setup.write_resumed_binding("98", "00000000-0000-4000-8000-000000000703", "session-b");
    let pane_path = |pane_id: &str| pane_dir(&setup.root(), &setup.address_for(pane_id));
    let linked_record = pane_path("97")
        .join("launches/00000000-0000-4000-8000-000000000704/bindings")
        .join("f".repeat(64))
        .join("binding.json");
    fs::create_dir_all(linked_record.parent().unwrap()).expect("linked binding directory");
    symlink(setup.binding_dir().join("binding.json"), &linked_record).expect("linked binding");
    setup.write_resumed_binding("96", "00000000-0000-4000-8000-000000000705", "session-c");
    let linked_pane = pane_path("96");
    let moved_pane = setup._scratch.0.join("pane-96");
    fs::rename(&linked_pane, &moved_pane).expect("move pane 96");
    symlink(&moved_pane, &linked_pane).expect("linked pane directory");
    setup.set_pane_ids(&["42", "96", "98", "99"]);
    let conflict: &[&str] = &["binding_conflict"];
    let cases: &[(&[&str], &[&str])] = &[
        (&["42"], conflict),
        (&["98"], &[]),
        (&["42", "98"], conflict),
        (&["5"], &[]),
        (&["96"], &["record_invalid"]),
    ];
    assert_pane_reads_agree(&setup, cases);

    // The links would leave the index unmarked; without them a sweep marks it
    // complete, and pane 99's rival comes from its entry.
    fs::remove_file(&linked_record).expect("unlink the record");
    fs::remove_file(&linked_pane).expect("unlink the pane");
    let (_, diagnostics) = setup.run_sweep_apply();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(session_index_path(&setup.root()).exists());
    assert!(entry_of(&setup, "99", "session-a", OTHER_LAUNCH).exists());
    assert_pane_reads_agree(&setup, &cases[..4]);
}

/// A bindings read takes what an earlier pane taught it about the pane's
/// server, but still reads the socket after each pane's look: here the look
/// at pane 99, which the mux does not list, asks the process probe, and a
/// server takes the socket while it does. Pane 99 then reads as the old
/// server's kept history, not as present on the new one.
#[test]
fn a_server_replaced_during_a_later_panes_look_does_not_answer_for_it() {
    let setup = Setup::bound();
    setup.write_resumed_binding("99", OTHER_LAUNCH, "session-b");
    setup.set_pane_ids(&["42"]);
    let socket = PathBuf::from(setup.socket());
    let replacement = Mutex::new(None);
    let probe = StubProcessProbe::custom(
        || true,
        |_, _| {
            let mut slot = replacement.lock().expect("replacement");
            if slot.is_none() {
                fs::remove_file(&socket).expect("remove the socket");
                *slot = Some(UnixListener::bind(&socket).expect("replace the server"));
            }
            Presence::Present
        },
    );
    let (rows, diagnostics) = setup.bindings_with(&setup.panes, &probe);
    let presence = |pane: &str| {
        rows.iter()
            .find(|r| r.address.pane_id == pane)
            .map(|r| r.pane_presence)
    };
    assert_eq!(presence("42"), Some(PanePresence::Present));
    assert_eq!(presence("99"), Some(PanePresence::Unavailable), "{rows:?}");
    assert_diagnostic(&diagnostics, DiagnosticCode::IncarnationChanged);
}

/// Once the index is marked complete, the lookup reads it and nothing else:
/// a binding it does not name is not looked for.
#[test]
fn a_complete_index_is_all_the_session_lookup_reads() {
    let setup = Setup::bound();
    setup.write_resumed_binding("99", OTHER_LAUNCH, "session-a");
    setup.set_pane_ids(&["42", "99"]);
    assert_eq!(answers(&setup).1, "valid");
    unmark_index(&setup);
    assert_eq!(answers(&setup).1, "conflicted");
}

/// A sweep that could not read a binding leaves the index unmarked, so
/// readers keep walking.
#[test]
fn an_unreadable_binding_leaves_the_index_unmarked() {
    let setup = Setup::bound();
    unmark_index(&setup);
    fs::write(setup.binding_dir().join("binding.json"), b"{").expect("break the binding");
    setup.run_sweep_apply();
    assert!(!session_index_path(&setup.root()).exists());
}

#[test]
fn pane_retention_removes_the_entries_of_the_tree_it_removes() {
    let setup = Setup::bound();
    setup.end_long_ago();
    setup.pane_is_absent();
    let entry = own_entry(&setup);
    assert!(entry.exists());
    setup.sweep_at(1_000, true);
    assert!(entry.exists(), "one sighting removes nothing");
    setup.assert_sweep_at(1_000 + ABSENCE_INTERVAL, true, "pane_retention", &["prune"]);
    assert!(!setup.pane_dir().exists() && !entry.exists());
    // A bind of the same session elsewhere may be creating its entry in
    // this directory right now, so retention leaves the directory in place.
    assert!(entry.parent().expect("session directory").is_dir());
}

#[test]
fn binding_retention_removes_the_entry_of_the_binding_it_removes() {
    let setup = Setup::bound();
    let old_entry = own_entry(&setup);
    setup.age_session_a_behind_b();
    let current_entry = entry_of(&setup, "42", "session-b", setup.launch_id());
    setup.run_sweep_apply();
    assert!(!setup.binding_dir().exists() && !old_entry.exists());
    assert!(current_entry.exists());
}

/// A bind whose entry cannot be written leaves no binding behind, so an index
/// marked complete still names every binding the store holds.
#[test]
fn a_bind_that_cannot_write_its_entry_leaves_no_binding() {
    let setup = Setup::bound();
    setup.set_pane_ids(&["42", "99"]);
    // A directory at the entry's path makes the entry write fail.
    let entry = entry_of(&setup, "99", "session-a", OTHER_LAUNCH);
    fs::create_dir_all(&entry).expect("block the entry");
    let env = setup.env_for("99", OTHER_LAUNCH);
    wezterm_attention::claim_launch(&env, &setup.ports()).expect("claim pane 99");
    assert!(
        setup
            .claude_event_in(
                &env,
                "SessionStart",
                "session-a",
                json!({"source": "startup"}),
                300
            )
            .is_err()
    );
    fs::remove_dir(&entry).expect("unblock the entry");

    let (address, _) = pane_address(&env).expect("address");
    let binding = launch_dir(&setup.root(), &address, OTHER_LAUNCH)
        .join("bindings")
        .join(binding_id("claude", "session-a", OTHER_LAUNCH))
        .join("binding.json");
    assert!(!binding.exists(), "a binding the index does not name");
    let indexed = answers(&setup);
    unmark_index(&setup);
    assert_eq!(answers(&setup), indexed);
}
