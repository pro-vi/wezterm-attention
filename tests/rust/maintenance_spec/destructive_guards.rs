//! Each test here holds one guard on a path where sweep --apply deletes or
//! overwrites something. Removing the guard turns its test red.

use super::{binding_retention::old_history, *};

/// Sweep ends a binding only if no newer end has been recorded; it never
/// overwrites a hook's own end with its absence verdict.
#[test]
fn sweep_never_overwrites_a_newer_end() {
    let setup = Setup::bound();
    let binding_dir = setup.binding_dir();
    setup.pane_is_absent();
    setup.sweep_at(1_000, true);
    let observation = 1_000 + ABSENCE_INTERVAL;
    setup.clock.set_monotonic(observation);
    let launch = setup.launch_id();
    let end = binding_record(
        "binding_end",
        &setup.address(),
        launch,
        &binding_id("claude", "session-a", launch),
        json!({
            "reason": "session_end", "event_id": Uuid::new_v4().to_string(),
            "observed_mono_ns": mono_ns(observation + 5), "written_at_unix_ns": mono_ns(1_000_000_000)
        }),
    );
    let end_path = binding_dir.join("end.json");
    // On the second listing (sweep's recheck), simulate a SessionEnd landing mid-decision.
    let panes = StubPanes::new(|call, _| {
        if call == 1 {
            atomic_replace(&end_path, &end).expect("hook end");
        }
        Ok(Vec::new())
    });
    setup.sweep_with(true, &panes, Some(&setup.processes));
    assert_eq!(read_json(&end_path), end, "the hook's end survives");
}

/// A symlink inside a binding keeps it, even one named like a record and
/// pointing at a valid one.
#[test]
fn retention_keeps_a_binding_holding_a_symlink() {
    let setup = Setup::new();
    let old_dir = old_history(&setup);
    let outside = setup._scratch.0.join("outside-end.json");
    fs::rename(old_dir.join("end.json"), &outside).expect("move end outside");
    symlink(&outside, old_dir.join("end.json")).expect("link end");
    setup.run_sweep_apply();
    assert!(old_dir.exists());
}

/// A record in a binding directory that names another binding is not that
/// binding's state, and the directory is kept.
#[test]
fn retention_keeps_a_binding_holding_another_bindings_record() {
    let setup = Setup::new();
    let old_dir = old_history(&setup);
    let mut foreign = read_json(&old_dir.join("end.json"));
    foreign["kind"] = json!("activity_clear");
    foreign["binding_id"] = json!("d".repeat(64));
    let obj = foreign.as_object_mut().expect("object");
    obj.remove("reason");
    obj.remove("written_at_unix_ns");
    write_json(&old_dir.join("activity-clear.json"), &foreign);
    let (_, diagnostics) = setup.run_sweep_apply();
    assert!(old_dir.exists());
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
}

/// A pane claimed again while sweep probed it is not the pane sweep decided
/// to remove.
#[test]
fn pane_retention_keeps_a_pane_claimed_again_during_the_decision() {
    let setup = Setup::bound();
    setup.end_long_ago();
    setup.pane_is_absent();
    let pane = setup.pane_dir();
    setup.sweep_at(1_000, true);
    assert!(pane.join("absence-probe.json").exists());
    setup.clock.set_monotonic(1_000 + ABSENCE_INTERVAL);
    let claim_path = pane.join("claim.json");
    // On the first listing, simulate a new agent claiming the pane mid-decision.
    let panes = StubPanes::new(|call, _| {
        if call == 0 {
            patch_json_atomic(&claim_path, |claim| {
                claim["launch_id"] = json!("00000000-0000-4000-8000-000000000799");
            });
        }
        Ok(Vec::new())
    });
    let (result, diagnostics) = setup.sweep_with(true, &panes, Some(&setup.processes));
    assert!(claim_path.exists(), "{:?}", result.details);
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
}

/// Moves `v2/` outside the state root behind a symlink, then checks that
/// sweep keeps the probe untouched instead of deleting through the link.
#[track_caller]
fn assert_probe_kept_across_symlink(setup: &Setup, kind: &str) {
    let probe = setup.pane_dir().join("absence-probe.json");
    assert!(probe.exists());
    let relative = probe
        .strip_prefix(setup.root().join("v2"))
        .unwrap()
        .to_path_buf();
    let outside = setup._scratch.0.join("outside-v2");
    fs::rename(setup.root().join("v2"), &outside).expect("move v2 outside");
    symlink(&outside, setup.root().join("v2")).expect("link v2");
    setup.set_pane_ids(&["42"]);
    let (result, diagnostics) = setup.run_sweep_apply();
    assert!(outside.join(&relative).exists(), "{diagnostics:?}");
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
    assert_sweep_actions(&result.details, kind, &["keep"]);
}

/// The absence probe a present pane clears is removed only inside the root.
#[test]
fn an_absence_probe_is_never_cleared_through_a_symlinked_state_directory() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    setup.sweep_at(1_000, true);
    assert_probe_kept_across_symlink(&setup, "absence");
}

/// Pane retention clears a retention probe the same way, and reports it the
/// same way: kept, with a detail row and the diagnostic.
#[test]
fn a_retention_probe_is_never_cleared_through_a_symlinked_state_directory() {
    let setup = Setup::bound();
    setup.end_long_ago();
    setup.pane_is_absent();
    setup.assert_sweep_at(1_000, true, "pane_retention", &["first_absence"]);
    assert_probe_kept_across_symlink(&setup, "pane_retention");
}
