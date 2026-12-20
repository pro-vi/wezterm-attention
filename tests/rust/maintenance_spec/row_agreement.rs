//! `bindings` lists a row and `inspect` reads it in depth; a consumer moves
//! from one to the other, so the row's assessment must read the same in both,
//! and in `bindings --socket`, which lists one server's rows.

use super::*;
use wezterm_attention::query::ScopeRelation;

/// The bindings row for `scope`, the `bindings --socket` row for it, and
/// inspect's answer, with the row inside it, must carry the same health,
/// confidence and presence. Returns inspect's answer for further checks.
fn assert_agree(setup: &Setup, scope: &PaneScope) -> PaneFacts {
    let scoped = |row: &&BindingRow| {
        row.address == *scope.address() && Some(row.binding_id.as_str()) == scope.binding_id()
    };
    let (rows, _) = setup.read_bindings();
    let row = rows
        .iter()
        .find(scoped)
        .expect("bindings row for the scope");
    let (_, socket_rows, _) = setup.read_socket_bindings();
    let socket_row = socket_rows
        .iter()
        .find(scoped)
        .expect("bindings --socket row");
    let facts = setup.inspect(scope);
    let expected = json!({
        "binding_health": row.binding_health,
        "reader_confidence": row.reader_confidence,
        "pane_presence": row.pane_presence,
    });
    for actual in [
        json!(socket_row),
        json!({
            "binding_health": facts.binding_health,
            "reader_confidence": facts.reader_confidence,
            "pane_presence": facts.pane_presence,
        }),
        json!(facts.binding.as_ref().expect("inspect's binding row")),
    ] {
        assert_json_subset(&actual, &expected);
    }
    facts
}

/// A record beside the binding that cannot be read is a diagnostic about that
/// record. It does not make the binding invalid, and it does not stop a reader
/// from acting on a pane that is present and currently bound.
#[test]
fn an_unreadable_record_beside_the_binding_is_a_diagnostic_not_binding_health() {
    let setup = Setup::bound();
    let scope = setup.claude_scope("session-a");
    write_bytes(
        &setup
            .pane_dir()
            .join("reviews")
            .join(format!("{}.json", "a".repeat(64))),
        "not json",
    );
    let facts = assert_agree(&setup, &scope);
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert_eq!(facts.reader_confidence, ReaderConfidence::Confirmed);
    assert!(!facts.complete(), "the unreadable review is still reported");
    assert_diagnostic(&facts.diagnostics, DiagnosticCode::RecordInvalid);

    fs::write(setup.binding_dir().join("agents"), "not a directory").expect("agents");
    let facts = assert_agree(&setup, &scope);
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert_eq!(facts.reader_confidence, ReaderConfidence::Confirmed);
}

#[track_caller]
fn assert_agree_health(setup: &Setup, expected: BindingHealth) {
    assert_eq!(
        assert_agree(setup, &setup.claude_scope("session-a")).binding_health,
        expected
    );
}

/// An unreadable end record is part of the binding itself, and both answers
/// call the binding invalid for it.
#[test]
fn an_unreadable_end_record_is_invalid_health_in_both_answers() {
    let setup = Setup::bound();
    fs::write(setup.binding_dir().join("end.json"), "not json").expect("end");
    assert_agree_health(&setup, BindingHealth::Invalid);
}

/// A provider session bound at two live pane addresses is a conflict whichever
/// command looks at it.
#[test]
fn a_conflicted_row_reads_conflicted_through_inspect() {
    let setup = Setup::bound();
    let root = setup.root();
    let record =
        setup.write_resumed_binding("99", "00000000-0000-4000-8000-000000000702", "session-a");
    // As the writer does, the binding with its session index entry.
    let (entry_path, entry) =
        wezterm_attention::records::binding_session_entry(&root, &record).expect("entry");
    atomic_replace(&entry_path, &entry).expect("write the entry");
    setup.panes.set(vec![
        pane_row("42", "/dev/ttys888"),
        pane_row("99", "/dev/ttys889"),
    ]);
    assert_agree_health(&setup, BindingHealth::Conflicted);

    // The other pane is gone: history, not a rival.
    setup.set_pane_ids(&["42"]);
    setup.processes.set(Presence::Absent);
    assert_agree_health(&setup, BindingHealth::Valid);
}

/// A rival binding of the same provider session under another server is a
/// conflict for the row, and `bindings --socket` sees it although the rival is
/// not one of that server's rows.
#[test]
fn a_rival_under_another_server_reads_conflicted_through_every_answer() {
    let setup = Setup::bound();
    let (_second, _) =
        super::realm_filters::bind_on_another_socket(&setup, "second.sock", "session-a");
    assert_agree_health(&setup, BindingHealth::Conflicted);
}

/// After the mux server restarts, a session resumed under the new server
/// leaves its binding under the old one. That server is gone, so the old
/// binding is history, not a rival, in every answer.
#[test]
fn a_binding_under_a_server_that_is_gone_does_not_conflict() {
    let setup = Setup::bound();
    setup.remove_socket();
    let _new_server = UnixListener::bind(setup.socket()).expect("a new server on the same path");
    setup.claim_and_bind();
    let (rows, _) = setup.read_bindings();
    assert_eq!(rows.len(), 2, "one binding under each server: {rows:?}");
    assert_agree_health(&setup, BindingHealth::Valid);
    assert!(
        rows.iter()
            .all(|r| r.binding_health == BindingHealth::Valid),
        "{rows:?}"
    );
}

/// A scope whose launch is no longer the pane's claim is stale, and a stale
/// row is not a broken one: `bindings` lists it as valid and not current.
#[test]
fn a_stale_launch_is_unconfirmed_not_invalid() {
    let setup = Setup::bound();
    let stale = PaneScope::new(
        setup.address(),
        "00000000-0000-4000-8000-000000000799".to_owned(),
        None,
    )
    .expect("scope");
    let facts = setup.inspect(&stale);
    assert_eq!(facts.scope_relation, ScopeRelation::LaunchChanged);
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert_eq!(facts.reader_confidence, ReaderConfidence::Unconfirmed);
}

/// An inspect that took seconds says which phase took them, as a bindings
/// answer does: the pane listing, the process probe, or the record reads.
#[test]
fn inspect_says_where_its_time_went() {
    let setup = Setup::bound();
    let slow = StubPanes::new(|_, _| {
        std::thread::sleep(Duration::from_millis(150));
        Ok(vec![pane_row_no_tty("42")])
    });
    let value =
        serde_json::to_value(setup.inspect_with_panes(&setup.claude_scope("session-a"), &slow))
            .expect("facts serialize");
    let timing = &value["timing_ms"];
    for phase in ["pane_list", "process_list", "records"] {
        assert!(timing[phase].is_u64(), "{phase}: {timing}");
    }
    assert!(timing["pane_list"].as_u64().unwrap() >= 150, "{timing}");
    assert!(timing["records"].as_u64().unwrap() < 150, "{timing}");
    assert_eq!(timing["process_list"], 0, "the pane was listed: {timing}");
}
