//! The monotonic clock restarts at boot, so a binding recorded before a reboot
//! carries a larger stamp than anything written after it. An end that sweep
//! writes for such a binding after the reboot still ends it, for every reader.

use super::*;

/// Uptime when the binding was recorded, before the reboot.
const BEFORE_REBOOT: u64 = 9_000_000_000_000_000_000;
/// Uptime of the first sweep after the reboot.
const AFTER_REBOOT: u64 = 5_000;

/// Binds pane 42 before the reboot, then lets two sweeps after it end the
/// binding. Returns the end record sweep wrote.
fn end_after_a_reboot(setup: &Setup) -> Value {
    setup.claim();
    setup.start_session("session-a", "startup", BEFORE_REBOOT);
    setup.pane_is_absent();
    setup.assert_sweep_at(AFTER_REBOOT, true, "absence", &["first_absence"]);
    setup.assert_sweep_at(AFTER_REBOOT + ABSENCE_INTERVAL, true, "absence", &["end"]);
    read_json(&setup.binding_dir().join("end.json"))
}

fn inspect(setup: &Setup, env: &BTreeMap<String, String>) -> PaneFacts {
    let (address, _) = pane_address(env).expect("address");
    let scope =
        PaneScope::new(address, env["WEZTERM_ATTENTION_LAUNCH_ID"].clone(), None).expect("scope");
    setup.inspect(&scope)
}

#[test]
fn an_end_written_after_a_reboot_ends_the_binding_for_sweep_bindings_and_inspect() {
    let setup = Setup::new();
    let end = end_after_a_reboot(&setup);

    setup.assert_sweep_at(
        AFTER_REBOOT + 2 * ABSENCE_INTERVAL,
        true,
        "absence",
        &["already_ended"],
    );
    assert_eq!(
        read_json(&setup.binding_dir().join("end.json"))["event_id"],
        end["event_id"],
        "an ended binding's end is not written again"
    );

    let (rows, _) = setup.read_bindings();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].binding_phase, "ended");

    let facts = inspect(&setup, &setup.env);
    assert_eq!(
        facts.binding.as_ref().expect("binding row").binding_phase,
        "ended"
    );
    assert_eq!(
        facts.binding_end.availability,
        wezterm_attention::query::RecordAvailability::Present
    );
}

/// Pane retention counts its own two sightings after the end, and the end
/// here is from the new boot, so they follow it and the tree goes.
#[test]
fn a_pane_ended_after_a_reboot_is_retained_by_the_usual_rule() {
    let setup = Setup::new();
    end_after_a_reboot(&setup);
    setup.clock.set_unix(RETENTION_AGE + 1_000_000_001);
    setup.assert_sweep_at(
        AFTER_REBOOT + 2 * ABSENCE_INTERVAL,
        true,
        "pane_retention",
        &["first_absence"],
    );
    setup.assert_sweep_at(
        AFTER_REBOOT + 3 * ABSENCE_INTERVAL,
        true,
        "pane_retention",
        &["prune"],
    );
    assert!(!setup.pane_dir().exists());
}

/// The same session resumed in another pane is not a conflict with a binding
/// that sweep ended, even while the ended pane is listed again.
#[test]
fn a_binding_ended_after_a_reboot_is_no_rival_for_its_session() {
    let setup = Setup::new();
    end_after_a_reboot(&setup);
    setup.set_pane_ids(&["42", "99"]);
    setup.processes.set(Presence::Present);
    let resumed = setup.env_for("99", "00000000-0000-4000-8000-000000000702");
    setup.claim_and_bind_in(&resumed, "session-a", "resume", 9_000);

    let (rows, diagnostics) = setup.read_bindings();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r.binding_health == BindingHealth::Valid),
        "{rows:?}"
    );
    assert_no_diagnostic(&diagnostics, DiagnosticCode::BindingConflict);
    let (_, socket_rows, _) = setup.read_socket_bindings();
    assert!(
        socket_rows
            .iter()
            .all(|r| r.binding_health == BindingHealth::Valid)
    );
    assert_eq!(
        inspect(&setup, &resumed).binding_health,
        BindingHealth::Valid
    );
}
