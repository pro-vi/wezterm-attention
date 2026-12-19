//! Retention of a binding the pane has moved on from: what the preview says
//! is what apply does, and neither an interrupted write nor a turn follower's
//! lock pins a binding.

use super::*;

/// Ends session-a long ago and starts session-b, so session-a's binding is
/// old history. Returns session-a's binding directory.
pub(super) fn old_history(setup: &Setup) -> PathBuf {
    setup.claim_and_bind();
    let old_dir = setup.binding_dir();
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    old_dir
}

#[track_caller]
fn assert_pruned_by_apply(setup: &Setup, old_dir: &Path) {
    for apply in [false, true] {
        let (result, _) = setup.run_sweep(apply);
        assert_eq!(
            super::pane_retention::actions(&result.details, "binding_retention"),
            [&json!("prune")],
            "apply={apply}: {:?}",
            result.details
        );
    }
    assert!(!old_dir.exists(), "retained {}", old_dir.display());
}

#[test]
fn the_retention_preview_says_keep_where_apply_would_keep() {
    let setup = Setup::new();
    let old_dir = old_history(&setup);
    fs::write(old_dir.join("notes.txt"), "keep me").expect("unknown file");
    let (preview, diagnostics) = setup.run_sweep(false);
    assert_eq!(
        super::pane_retention::actions(&preview.details, "binding_retention"),
        [&json!("keep")]
    );
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
    let (applied, _) = setup.run_sweep(true);
    assert!(super::pane_retention::actions(&applied.details, "binding_retention").is_empty());
    assert!(old_dir.exists());
}

/// A crash between writing a record's temporary file and renaming it leaves
/// the temporary beside the record. It is part of the binding it sits in, and
/// goes with it.
#[test]
fn an_interrupted_write_does_not_block_retention() {
    let setup = Setup::new();
    let old_dir = old_history(&setup);
    fs::write(
        old_dir.join(".activity.json.00000000-0000-4000-8000-00000000abcd"),
        "{",
    )
    .expect("rust leftover");
    fs::write(old_dir.join("ack.json.session.tmp"), "{").expect("plugin leftover");
    assert_pruned_by_apply(&setup, &old_dir);
}

/// The follower of a binding's Codex turns leaves its lock beside the
/// binding's records. The lock is part of the binding, and goes with it.
#[test]
fn a_turn_follower_lock_does_not_block_retention() {
    let setup = Setup::new();
    let old_dir = old_history(&setup);
    fs::write(old_dir.join(".follower.lock"), "turn-1").expect("follower lock");
    assert_pruned_by_apply(&setup, &old_dir);
}
