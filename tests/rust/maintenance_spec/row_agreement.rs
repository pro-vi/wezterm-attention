//! `bindings` lists a row and `inspect` reads it in depth; a consumer moves
//! from one to the other, so the row's assessment must read the same in both,
//! and in `bindings --socket`, which lists one server's rows.

use super::*;
use wezterm_attention::query::ScopeRelation;

/// The bindings row for `scope`, the `bindings --socket` row for it, and
/// inspect's answer, with the row inside it, must carry the same health,
/// confidence and presence. Returns inspect's answer for further checks.
fn assert_agree(setup: &Setup, scope: &PaneScope) -> PaneFacts {
    let (rows, _) = setup.read_bindings();
    let scoped = |row: &&wezterm_attention::query::BindingRow| {
        row.address == *scope.address() && Some(row.binding_id.as_str()) == scope.binding_id()
    };
    let row = rows
        .iter()
        .find(scoped)
        .expect("bindings row for the scope");
    let (_, socket_rows, _) = setup.read_socket_bindings();
    let socket_row = socket_rows
        .iter()
        .find(scoped)
        .expect("bindings --socket row for the scope");
    for field in ["binding_health", "reader_confidence", "pane_presence"] {
        assert_eq!(
            serde_json::to_value(socket_row).expect("socket row")[field],
            serde_json::to_value(row).expect("row")[field],
            "{field} differs between bindings and bindings --socket"
        );
    }
    let facts = setup.inspect(scope);
    assert_eq!(
        serde_json::to_value(facts.binding_health).expect("health"),
        json!(row.binding_health),
        "binding_health differs; inspect diagnostics: {:?}",
        facts.diagnostics
    );
    assert_eq!(
        serde_json::to_value(facts.reader_confidence).expect("confidence"),
        json!(row.reader_confidence),
        "reader_confidence differs"
    );
    assert_eq!(
        serde_json::to_value(facts.pane_presence).expect("presence"),
        json!(row.pane_presence)
    );
    let nested = facts.binding.as_ref().expect("inspect's binding row");
    for field in ["binding_health", "reader_confidence", "pane_presence"] {
        assert_eq!(
            serde_json::to_value(nested).expect("inspect's row")[field],
            serde_json::to_value(row).expect("row")[field],
            "{field} differs between bindings and inspect's binding row"
        );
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
    let address = setup.address();
    let reviews = pane_dir(&setup.root(), &address).join("reviews");
    fs::create_dir_all(&reviews).expect("reviews");
    fs::write(reviews.join(format!("{}.json", "a".repeat(64))), "not json").expect("review");
    let facts = assert_agree(&setup, &scope);
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert_eq!(facts.reader_confidence, ReaderConfidence::Confirmed);
    assert!(!facts.complete(), "the unreadable review is still reported");
    assert!(
        facts
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::RecordInvalid)
    );

    fs::write(setup.binding_dir().join("agents"), "not a directory").expect("agents");
    let facts = assert_agree(&setup, &scope);
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert_eq!(facts.reader_confidence, ReaderConfidence::Confirmed);
}

/// An unreadable end record is part of the binding itself, and both answers
/// call the binding invalid for it.
#[test]
fn an_unreadable_end_record_is_invalid_health_in_both_answers() {
    let setup = Setup::bound();
    let scope = setup.claude_scope("session-a");
    fs::write(setup.binding_dir().join("end.json"), "not json").expect("end");
    let facts = assert_agree(&setup, &scope);
    assert_eq!(facts.binding_health, BindingHealth::Invalid);
}

/// A provider session bound at two live pane addresses is a conflict whichever
/// command looks at it.
#[test]
fn a_conflicted_row_reads_conflicted_through_inspect() {
    let setup = Setup::bound();
    let root = setup.root();
    let address = setup.address();
    let mut other = address.clone();
    other.pane_id = "99".to_owned();
    let launch_id = "00000000-0000-4000-8000-000000000702";
    let record = write_resumed_binding(&root, &other, launch_id, "session-a");
    // As the writer does, the binding with its session index entry.
    let (entry_path, entry) =
        wezterm_attention::records::binding_session_entry(&root, &record).expect("entry");
    atomic_replace(&entry_path, &entry).expect("write the entry");
    setup.panes.set(vec![
        pane_row("42", "/dev/ttys888"),
        pane_row("99", "/dev/ttys889"),
    ]);
    let facts = assert_agree(&setup, &setup.claude_scope("session-a"));
    assert_eq!(facts.binding_health, BindingHealth::Conflicted);

    // The other pane is gone: history, not a rival.
    setup.panes.set(vec![pane_row("42", "/dev/ttys888")]);
    setup.processes.set(Presence::Absent);
    let facts = assert_agree(&setup, &setup.claude_scope("session-a"));
    assert_eq!(facts.binding_health, BindingHealth::Valid);
}

/// A rival binding of the same provider session under another server is a
/// conflict for the row, and `bindings --socket` sees it although the rival is
/// not one of that server's rows.
#[test]
fn a_rival_under_another_server_reads_conflicted_through_every_answer() {
    let setup = Setup::bound();
    let (_second, _) =
        super::realm_filters::bind_on_another_socket(&setup, "second.sock", "session-a");
    let facts = assert_agree(&setup, &setup.claude_scope("session-a"));
    assert_eq!(facts.binding_health, BindingHealth::Conflicted);
}

/// After the mux server restarts, a session resumed under the new server
/// leaves its binding under the old one. That server is gone, so the old
/// binding is history, not a rival, in every answer.
#[test]
fn a_binding_under_a_server_that_is_gone_does_not_conflict() {
    let setup = Setup::bound();
    let socket = PathBuf::from(&setup.env["WEZTERM_UNIX_SOCKET"]);
    fs::remove_file(&socket).expect("remove socket");
    let _new_server = UnixListener::bind(&socket).expect("a new server on the same path");
    setup.claim_and_bind();
    let (rows, _) = setup.read_bindings();
    assert_eq!(rows.len(), 2, "one binding under each server: {rows:?}");
    let facts = assert_agree(&setup, &setup.claude_scope("session-a"));
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert!(
        rows.iter()
            .all(|row| row.binding_health == BindingHealth::Valid),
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

struct SlowPanes;

impl PaneLister for SlowPanes {
    fn list(&self, _socket_path: &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>> {
        std::thread::sleep(std::time::Duration::from_millis(150));
        Ok(vec![PaneRow {
            pane_id: "42".to_owned(),
            tty_name: None,
        }])
    }
}

/// An inspect that took seconds says which phase took them, as a bindings
/// answer does: the pane listing, the process probe, or the record reads.
#[test]
fn inspect_says_where_its_time_went() {
    let setup = Setup::bound();
    let facts = setup.inspect_with_panes(&setup.claude_scope("session-a"), &SlowPanes);
    let value = serde_json::to_value(&facts).expect("facts serialize");
    let timing = &value["timing_ms"];
    for phase in ["pane_list", "process_list", "records"] {
        assert!(timing[phase].is_u64(), "{phase}: {timing}");
    }
    assert!(timing["pane_list"].as_u64().unwrap() >= 150, "{timing}");
    assert!(timing["records"].as_u64().unwrap() < 150, "{timing}");
    assert_eq!(timing["process_list"], 0, "the pane was listed: {timing}");
}
