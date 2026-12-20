//! Hook writers wait at most 2 s for a pane's locks. Sweep must not hold them
//! while it waits on a subprocess that can take 5 s.

use super::*;
use std::sync::Arc;

/// Returns a pane lister that lists no panes, along with a counter of how many
/// times it was asked while either of the pane's locks was held.
pub(super) fn lock_checking_panes(setup: &Setup) -> (StubPanes<'static>, Arc<AtomicUsize>) {
    let locks = [
        setup.launch_dir().join(".lock"),
        setup.pane_dir().join(".claim.lock"),
    ];
    let asked_under_lock = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked_under_lock);
    let panes = StubPanes::new(move |_, _| {
        let held = locks
            .iter()
            .any(|lock| with_lock(lock, Duration::ZERO, || Ok(())).is_err());
        if held {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        Ok(Vec::new())
    });
    (panes, asked_under_lock)
}

#[test]
fn sweep_apply_never_lists_panes_while_holding_a_pane_lock() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let (panes, under_lock) = lock_checking_panes(&setup);
    let (result, _) = setup.sweep_with(true, &panes, Some(&setup.processes));
    assert!(
        sweep_actions(&result.details, "absence").contains(&&json!("first_absence")),
        "{:?}",
        result.details
    );
    assert!(panes.calls() > 0);
    assert_eq!(under_lock.load(Ordering::SeqCst), 0);
}
