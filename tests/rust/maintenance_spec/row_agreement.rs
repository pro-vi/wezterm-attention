//! `bindings` lists a row and `inspect` reads it in depth; a consumer moves
//! from one to the other, so the row's assessment must read the same in both,
//! and in `bindings --socket`, which lists one server's rows.

use super::*;
use wezterm_attention::query::ScopeRelation;

/// The bindings row for `scope`, the `bindings --socket` row for it, and
/// inspect's answer, with the row inside it, must carry the same health,
/// confidence and presence. Returns inspect's answer for further checks.
#[track_caller]
fn assert_agree(setup: &Setup, scope: &PaneScope, case: &str) -> PaneFacts {
    let matches = |r: &BindingRow| {
        r.address == *scope.address() && Some(r.binding_id.as_str()) == scope.binding_id()
    };
    let row_key = |r: &BindingRow| (r.binding_health, r.reader_confidence, r.pane_presence);
    let (rows, _) = setup.read_bindings();
    let row = rows.iter().find(|r| matches(r)).expect("bindings row");
    let (_, sock_rows, _) = setup.read_socket_bindings();
    let sock = sock_rows.iter().find(|r| matches(r)).expect("socket row");
    let facts = setup.inspect(scope);
    let inner = facts.binding.as_ref().expect("inspect binding row");
    let want = row_key(row);
    let fkey = (
        facts.binding_health,
        facts.reader_confidence,
        facts.pane_presence,
    );
    assert_eq!(row_key(sock), want, "{case}: bindings --socket");
    assert_eq!(fkey, want, "{case}: inspect");
    assert_eq!(row_key(inner), want, "{case}: inspect.binding");
    facts
}

/// A record beside the binding that cannot be read is a diagnostic about that
/// record. It does not make the binding invalid, and it does not stop a reader
/// from acting on a pane that is present and currently bound.
#[test]
fn an_unreadable_record_beside_the_binding_is_a_diagnostic_not_binding_health() {
    let setup = Setup::bound();
    let scope = setup.claude_scope("session-a");
    let review = setup
        .pane_dir()
        .join(format!("reviews/{}.json", "a".repeat(64)));
    write_bytes(&review, "not json");
    let facts = assert_agree(&setup, &scope, "unreadable review");
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert_eq!(facts.reader_confidence, ReaderConfidence::Confirmed);
    assert!(!facts.complete(), "the unreadable review is still reported");
    assert_diagnostic(&facts.diagnostics, DiagnosticCode::RecordInvalid);

    fs::write(setup.binding_dir().join("agents"), "not a directory").expect("agents");
    let facts = assert_agree(&setup, &scope, "agents not directory");
    assert_eq!(facts.binding_health, BindingHealth::Valid);
    assert_eq!(facts.reader_confidence, ReaderConfidence::Confirmed);
}

#[track_caller]
fn assert_agree_health(setup: &Setup, expected: BindingHealth, case: &str) {
    let got = assert_agree(setup, &setup.claude_scope("session-a"), case).binding_health;
    assert_eq!(got, expected, "{case}");
}

/// `bindings`, `bindings --socket`, and `inspect` agree on `BindingHealth`
/// across corrupted end records, live same-server and cross-server rivals, and
/// history left behind under a restarted server (valid, not a rival).
#[test]
fn cross_reader_binding_health_agreement() {
    use BindingHealth::{Conflicted, Invalid, Valid};

    let setup = Setup::bound();
    fs::write(setup.binding_dir().join("end.json"), "not json").expect("end");
    assert_agree_health(&setup, Invalid, "unreadable end record");

    let setup = Setup::bound();
    let rec =
        setup.write_resumed_binding("99", "00000000-0000-4000-8000-000000000702", "session-a");
    // As the writer does, the binding with its session index entry.
    let (p, e) = wezterm_attention::records::binding_session_entry(&setup.root(), &rec).unwrap();
    atomic_replace(&p, &e).expect("write the entry");
    setup.panes.set(vec![
        pane_row("42", "/dev/ttys888"),
        pane_row("99", "/dev/ttys889"),
    ]);
    assert_agree_health(&setup, Conflicted, "same-server rival");
    // The other pane is gone: history, not a rival.
    setup.set_pane_ids(&["42"]);
    setup.processes.set(Presence::Absent);
    assert_agree_health(&setup, Valid, "same-server rival gone");

    let setup = Setup::bound();
    let (_srv, _) =
        super::realm_filters::bind_on_another_socket(&setup, "second.sock", "session-a");
    assert_agree_health(&setup, Conflicted, "other-server rival");

    let setup = Setup::bound();
    setup.remove_socket();
    let _srv = UnixListener::bind(setup.socket()).expect("rebind socket");
    setup.claim_and_bind();
    let (rows, _) = setup.read_bindings();
    assert_eq!(rows.len(), 2, "restarted-server history: {rows:?}");
    assert_agree_health(&setup, Valid, "restarted-server history");
    assert!(
        rows.iter().all(|r| r.binding_health == Valid),
        "restarted-server history: {rows:?}"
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
