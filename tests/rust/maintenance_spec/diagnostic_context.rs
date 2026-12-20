//! A diagnostic from a query that walks many records names the record it is
//! about, relative to the state root, so a reader can find it without the
//! local home directory appearing in the output.

use super::*;
use wezterm_attention::query::read_tab_publications;

#[test]
fn a_realm_wide_bindings_diagnostic_names_its_record() {
    let setup = Setup::bound();
    let bad = setup.write_invalid_binding(&"f".repeat(64));
    let end = setup.binding_dir().join("end.json");
    write_bytes(&end, "not json");
    let (_, diagnostics) = setup.read_bindings();
    for path in [&bad, &end] {
        assert_diagnostic_at(
            &diagnostics,
            DiagnosticCode::RecordInvalid,
            &setup.root(),
            path,
        );
    }
}

#[test]
fn a_tab_publication_diagnostic_names_its_file() {
    let setup = Setup::new();
    let root = setup.root();
    write_bytes(&root.join("tabs/9.json"), "not json");
    write_bytes(&root.join("tabs/x.json"), "{}");
    let (_, diagnostics) = read_tab_publications(&root).expect("tabs");
    let named: Vec<_> = diagnostics
        .iter()
        .map(|d| d.context.get("path").cloned())
        .collect();
    assert_eq!(named.len(), 2, "{diagnostics:?}");
    assert!(
        named.contains(&Some(json!("tabs/9.json"))),
        "{diagnostics:?}"
    );
    assert!(
        named.contains(&Some(json!("tabs/x.json"))),
        "{diagnostics:?}"
    );
}

#[test]
fn doctor_and_sweep_name_a_record_they_could_not_read() {
    let setup = Setup::bound();
    let root = setup.root();
    let claim = setup.pane_dir().join("claim.json");
    let review = setup
        .pane_dir()
        .join("reviews")
        .join(format!("{}.json", "c".repeat(64)));
    write_bytes(&claim, r#"{"kind":"claim"}"#);
    write_bytes(&review, "not json");
    let (_, doctor) = setup.doctor();
    let (_, swept) = setup.run_sweep_preview();
    for (command, diagnostics, paths) in [
        ("doctor", &doctor, vec![&claim, &review]),
        ("sweep", &swept, vec![&claim]),
    ] {
        let invalid = diagnostics_of(diagnostics, DiagnosticCode::RecordInvalid);
        assert!(
            invalid.iter().all(|d| d.context.contains_key("path")),
            "{command}: a diagnostic names no record: {invalid:?}"
        );
        for path in paths {
            assert_diagnostic_at(diagnostics, DiagnosticCode::RecordInvalid, &root, path);
        }
    }
}
