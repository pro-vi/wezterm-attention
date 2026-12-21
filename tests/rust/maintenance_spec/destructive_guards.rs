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

/// An old binding holding a symlink (even pointing at a valid record) or a
/// record naming another binding is kept rather than pruned.
#[test]
fn retention_guards_keep_compromised_old_bindings() {
    for (name, foreign) in [("symlink", false), ("foreign record", true)] {
        let setup = Setup::new();
        let old_dir = old_history(&setup);
        if foreign {
            let mut rec = read_json(&old_dir.join("end.json"));
            rec["kind"] = json!("activity_clear");
            rec["binding_id"] = json!("d".repeat(64));
            let obj = rec.as_object_mut().expect("object");
            obj.remove("reason");
            obj.remove("written_at_unix_ns");
            write_json(&old_dir.join("activity-clear.json"), &rec);
        } else {
            let outside = setup._scratch.0.join("outside-end.json");
            fs::rename(old_dir.join("end.json"), &outside).expect("move end outside");
            symlink(&outside, old_dir.join("end.json")).expect("link end");
        }
        let (_, diags) = setup.run_sweep_apply();
        assert!(old_dir.exists(), "{name}");
        if foreign {
            assert_diag_for(name, &diags, DiagnosticCode::RecordInvalid);
        }
    }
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

/// Both absence probes and pane-retention probes are cleared only inside the
/// state root; moving `v2/` behind a symlink keeps the probe untouched with a
/// `keep` detail row and `record_invalid`.
#[test]
fn probes_are_never_cleared_through_a_symlinked_state_directory() {
    // (name, sweep_kind, aged_pane)
    let cases = [
        ("absence", "absence", false),
        ("retention", "pane_retention", true),
    ];
    for (name, kind, aged) in cases {
        let setup = Setup::bound();
        if aged {
            setup.end_long_ago();
        }
        setup.pane_is_absent();
        let seed = setup.sweep_at(1_000, true).0.details;
        if aged {
            assert_actions_for(name, &seed, "pane_retention", &["first_absence"]);
        }
        let probe = setup.pane_dir().join("absence-probe.json");
        assert!(probe.exists(), "{name}");
        let rel = probe
            .strip_prefix(setup.root().join("v2"))
            .unwrap()
            .to_path_buf();
        let outside = setup._scratch.0.join("outside-v2");
        fs::rename(setup.root().join("v2"), &outside).expect("move v2 outside");
        symlink(&outside, setup.root().join("v2")).expect("link v2");
        setup.set_pane_ids(&["42"]);
        let (result, diags) = setup.run_sweep_apply();
        assert!(outside.join(&rel).exists(), "{name}: {diags:?}");
        assert_diag_for(name, &diags, DiagnosticCode::RecordInvalid);
        assert_actions_for(name, &result.details, kind, &["keep"]);
    }
}
