//! A directory in the state tree that cannot be read hides whatever is below
//! it. Every walk says so, rather than answering as if it were empty.

use super::*;

/// Makes a directory unreadable for the life of the guard, and readable again
/// on drop so the scratch tree can be removed.
struct Unreadable(PathBuf);
impl Unreadable {
    fn new(path: PathBuf) -> Self {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        Self(path)
    }
}
impl Drop for Unreadable {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

fn hide_bindings(setup: &Setup) -> Unreadable {
    Unreadable::new(setup.launch_dir().join("bindings"))
}

#[test]
fn doctor_reports_a_directory_it_could_not_read() {
    let setup = Setup::bound();
    let _hidden = hide_bindings(&setup);
    let (result, diagnostics) = setup.doctor();
    assert_diagnostic(&diagnostics, DiagnosticCode::StatePermissions);
    assert_probe(&result, "state_files", "finding");
    assert_probe(&result, "permissions", "finding");
}

#[test]
fn a_realm_wide_listing_says_rows_may_be_missing() {
    let setup = Setup::bound();
    let _hidden = hide_bindings(&setup);
    let (rows, diagnostics) = setup.read_bindings();
    assert!(rows.is_empty());
    assert_diagnostic(&diagnostics, DiagnosticCode::StatePermissions);

    let bin = setup.fake_wezterm_rows(r#"[{"pane_id":"42"}]"#);
    let (_, response, _) = setup.cli_with_path(&bin, &["bindings", "--all", "--json"]);
    assert_json_subset(&response, &json!({"complete": false, "status": "findings"}));
}

#[test]
fn sweep_reports_a_directory_it_could_not_read() {
    let setup = Setup::bound();
    let _hidden = hide_bindings(&setup);
    assert_diagnostic(
        &setup.run_sweep_preview().1,
        DiagnosticCode::StatePermissions,
    );
}

/// An apply that could not read a binding record has not swept that binding.
/// It counts the step as failed, which makes the answer incomplete; the
/// preview decides nothing and counts none.
#[test]
fn an_apply_that_could_not_read_a_binding_counts_a_failed_step() {
    let setup = Setup::bound();
    let _hidden = Unreadable::new(setup.binding_dir().join("binding.json"));
    assert_eq!(setup.run_sweep_preview().0.failed_steps, 0);
    let (applied, diagnostics) = setup.run_sweep_apply();
    assert_eq!(applied.failed_steps, 1, "{diagnostics:?}");
}

/// Scoped to one server or realm-wide, a directory that could not be read is
/// reported the same way: `state_permissions`, naming the directory relative
/// to the state root.
#[test]
fn a_socket_scoped_listing_names_the_directory_it_could_not_read() {
    let setup = Setup::bound();
    let root = setup.root();
    let hidden = hide_bindings(&setup);
    for diagnostics in [&setup.read_socket_bindings().2, &setup.read_bindings().1] {
        assert_diagnostic_at(
            diagnostics,
            DiagnosticCode::StatePermissions,
            &root,
            &hidden.0,
        );
    }
}
