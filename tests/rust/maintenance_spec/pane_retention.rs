//! A pane's records outlive the pane. When its mux server is gone, or the
//! pane closed, sweep ends its binding by the two-observation absence rule,
//! and once that binding has been over for the retention age, sweep --apply
//! removes the pane's whole tree. Reads never delete anything.

use super::lock_scope::lock_checking_panes;
use super::*;
use wezterm_attention::lifecycle::{apply_mark_clear, apply_mark_review, set_user_mute};
use wezterm_attention::protocol::sha256_hex;
use wezterm_attention::wezterm::SystemProcessProbe;

pub(super) fn end_reason(binding_dir: &Path) -> Option<Value> {
    let end = fs::read(binding_dir.join("end.json")).ok()?;
    Some(serde_json::from_slice::<Value>(&end).expect("end JSON")["reason"].clone())
}

pub(super) fn tree_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                result.insert(path.clone(), fs::read(&path).expect("read"));
            }
        }
    }
    result
}

#[track_caller]
fn assert_aged_pane_pruned(setup: &Setup) {
    setup.end_long_ago();
    setup.pane_is_absent();
    let (result, _) = setup.two_sweeps();
    assert_sweep_actions(&result.details, "pane_retention", &["prune"]);
    assert!(!setup.pane_dir().exists());
}

/// The server that owned the pane is gone and its socket file with it, and no
/// process carries the socket and pane id. Nothing can list the pane again,
/// and that counts as absence -- observed twice, a minute apart, before the
/// binding ends.
#[test]
fn a_binding_on_a_vanished_socket_ends_after_two_observations() {
    let setup = Setup::bound();
    let binding_dir = setup.binding_dir();
    setup.remove_socket();
    setup.processes.set(Presence::Absent);
    setup.assert_sweep_at(1_000, true, "absence", &["first_absence"]);
    assert_eq!(
        end_reason(&binding_dir),
        None,
        "one sighting never ends a binding"
    );
    setup.assert_sweep_at(1_000 + ABSENCE_INTERVAL, true, "absence", &["end"]);
    assert_eq!(end_reason(&binding_dir), Some(json!("sweep_absent")));
}

/// A process still running with the pane's socket and id means the server
/// may be alive with its socket file removed; that is not absence, and there
/// is nothing to decide about the binding.
#[test]
fn a_process_still_on_a_vanished_socket_is_not_absence() {
    let setup = Setup::bound();
    setup.remove_socket();
    setup.processes.set(Presence::Present);
    assert_sweep_actions(&setup.run_sweep_apply().0.details, "absence", &[]);
    assert!(!setup.pane_dir().join("absence-probe.json").exists());
}

/// A vanished socket alone does not show the server gone: it may still run
/// with its socket file deleted. Without a process probe that answers "no
/// process carries this pane" -- the probe failed, or there is none -- the
/// records are kept however many sweeps see the socket missing. That is the
/// recorded history, reported as the gone socket, not a probe that did not
/// answer.
#[test]
fn a_vanished_socket_without_a_process_answer_never_ends_a_binding() {
    let setup = Setup::bound();
    setup.remove_socket();
    setup.processes.set(Presence::Unavailable);
    let probes: [Option<&dyn ProcessProbe>; 2] = [Some(&setup.processes), None];
    for (step, processes) in probes.into_iter().cycle().take(4).enumerate() {
        setup
            .clock
            .set_monotonic(1_000 + step as u64 * ABSENCE_INTERVAL);
        let (result, diagnostics) = setup.sweep_with(true, &setup.panes, processes);
        assert_sweep_actions(&result.details, "absence", &[]);
        assert_no_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
        assert_diagnostic(&diagnostics, DiagnosticCode::SocketGone);
    }
    assert_eq!(end_reason(&setup.binding_dir()), None);
    assert!(!setup.pane_dir().join("absence-probe.json").exists());
}

/// The same holds for removing an old pane's tree: two applies a minute apart
/// with the socket gone and no process answer keep every record.
#[test]
fn a_vanished_socket_without_a_process_answer_keeps_an_old_panes_tree() {
    let setup = Setup::bound();
    setup.end_long_ago();
    setup.remove_socket();
    setup.processes.set(Presence::Unavailable);
    for processes in [Some(&setup.processes as &dyn ProcessProbe), None] {
        let before = tree_bytes(&setup.root());
        for step in 0..2 {
            setup.clock.set_monotonic(1_000 + step * ABSENCE_INTERVAL);
            let (result, _) = setup.sweep_with(true, &setup.panes, processes);
            assert_sweep_actions(&result.details, "pane_retention", &[]);
        }
        assert!(
            setup.pane_dir().join("claim.json").exists(),
            "the pane tree is kept"
        );
        assert_eq!(tree_bytes(&setup.root()), before);
    }
}

/// Readers report a vanished socket as unavailable, and write nothing. The
/// diagnostic says the server's socket is gone; no probe failed to answer.
#[test]
fn readers_report_a_vanished_socket_as_unavailable_and_change_nothing() {
    let setup = Setup::bound();
    setup.remove_socket();
    let before = tree_bytes(&setup.root());
    let (rows, diagnostics) = setup.read_bindings();
    assert_eq!(rows[0].pane_presence, PanePresence::Unavailable);
    assert_diagnostic(&diagnostics, DiagnosticCode::SocketGone);
    assert_no_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
    setup.doctor();
    setup.run_sweep_preview();
    assert_eq!(tree_bytes(&setup.root()), before);
}

#[test]
fn a_closed_panes_tree_is_removed_only_by_apply_after_two_observations() {
    let setup = Setup::bound();
    setup.end_long_ago();
    setup.processes.set(Presence::Absent);
    let (panes, under_lock) = lock_checking_panes(&setup);
    let pane = setup.pane_dir();
    let check = |now: u64, apply: bool, expected: &str| {
        setup.clock.set_monotonic(now);
        let (result, _) = setup.sweep_with(apply, &panes, Some(&setup.processes));
        assert_sweep_actions(&result.details, "pane_retention", &[expected]);
    };

    check(100, false, "first_absence");
    assert!(
        !pane.join("absence-probe.json").exists(),
        "a preview writes nothing"
    );
    check(1_000, true, "first_absence");
    assert!(pane.join("claim.json").exists());
    check(1_000 + ABSENCE_INTERVAL - 1, true, "too_soon");
    assert!(pane.exists());
    check(1_000 + ABSENCE_INTERVAL, false, "prune");
    assert!(pane.exists(), "a preview removes nothing");
    check(1_000 + ABSENCE_INTERVAL, true, "prune");
    assert!(!pane.exists(), "the whole pane tree is gone");
    assert_eq!(under_lock.load(Ordering::SeqCst), 0);
}

/// A preview decides nothing, so every step it takes is answered from one
/// pane listing per socket and one process listing: here the tab order and
/// the old pane's retention both ask about pane 42. An apply takes a fresh
/// look for each decision.
#[test]
fn a_preview_lists_each_socket_and_the_processes_once() {
    let setup = Setup::bound();
    setup.end_long_ago();
    write_tab_order(&setup.root(), 7, &[&setup.v2_marker("42")]);
    let count = |apply: bool| {
        let (panes, _) = lock_checking_panes(&setup);
        let processes = StubProcessProbe::listed("");
        let (result, _) = setup.sweep_with(apply, &panes, Some(&processes));
        assert_sweep_actions(&result.details, "pane_retention", &["first_absence"]);
        (
            panes.calls(),
            processes.listings() + processes.single_looks(),
        )
    };
    assert_eq!(count(false), (1, 1), "a preview lists once");
    assert_eq!(count(true), (2, 2), "an apply looks per decision");
}

#[test]
fn a_present_pane_is_never_pruned_however_old_its_binding() {
    let setup = Setup::bound();
    setup.end_long_ago();
    for step in 0..3 {
        setup.assert_sweep_at(
            1_000 + step * ABSENCE_INTERVAL,
            true,
            "pane_retention",
            &["present"],
        );
    }
    assert!(setup.pane_dir().join("claim.json").exists());
}

#[test]
fn a_binding_ended_recently_keeps_its_pane() {
    let setup = Setup::bound();
    setup.end_session_a(1);
    setup.clock.set_unix(RETENTION_AGE - 1);
    setup.pane_is_absent();
    for step in 0..2 {
        setup.assert_sweep_at(1_000 + step * ABSENCE_INTERVAL, true, "pane_retention", &[]);
    }
    assert!(setup.pane_dir().join("claim.json").exists());
}

/// An absence probe written before the binding ended belongs to the binding's
/// own absence, and a pane may have come back since without anything
/// clearing it. Removing the pane takes two sightings after the end.
#[test]
fn a_probe_from_before_the_end_does_not_count_toward_removal() {
    let setup = Setup::bound();
    setup.write_absence_probe(250);
    setup.end_long_ago();
    setup.pane_is_absent();
    setup.assert_sweep_at(
        1_000 + ABSENCE_INTERVAL,
        true,
        "pane_retention",
        &["first_absence"],
    );
    assert!(setup.pane_dir().exists());
}

/// A file sweep does not recognise stays, and so does the tree around it.
#[test]
fn an_unknown_file_keeps_the_pane_tree() {
    let setup = Setup::bound();
    setup.end_long_ago();
    setup.pane_is_absent();
    let unknown = setup.pane_dir().join("notes.txt");
    fs::write(&unknown, "keep me").expect("unknown file");
    let (result, diagnostics) = setup.two_sweeps();
    assert!(unknown.exists() && setup.pane_dir().join("claim.json").exists());
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
    assert_no_sweep_action(&result.details, "pane_retention", "prune");
}

/// Plugin builds that cleared reviews themselves moved a review aside to
/// `<review>.json.<session>.<ms>.clear` while they cleared it. One left by a crash is
/// the remains of a write, like a temporary file, and does not keep an old
/// pane's tree.
#[test]
fn a_review_left_mid_clear_does_not_keep_the_pane_tree() {
    let setup = Setup::bound();
    write_bytes(
        &setup
            .pane_dir()
            .join("reviews")
            .join(format!("{}.json.table0x600003a0c0c0.clear", "a".repeat(64))),
        "{}",
    );
    assert_aged_pane_pruned(&setup);
}

/// The monotonic clock restarts at boot. A probe taken before a restart reads
/// as later than now; it cannot be measured against, so the count starts
/// again rather than waiting for the new clock to pass the old one.
#[test]
fn a_probe_from_before_a_restart_starts_the_count_again() {
    let setup = Setup::bound();
    setup.write_absence_probe(9_000_000_000_000);
    setup.pane_is_absent();
    let (result, _) = setup.sweep_at(5_000, true);
    assert_sweep_actions(&result.details, "absence", &["first_absence"]);
    assert_json_subset(
        &read_json(&setup.pane_dir().join("absence-probe.json")),
        &json!({"observed_mono_ns": mono_ns(5_000), "operation_id": result.operation_id}),
    );
}

/// Each apply gets a fresh operation id, so two runs a minute apart are two
/// observations, also when the first was interrupted after writing its probe:
/// the second finishes the work.
#[test]
fn each_apply_uses_a_fresh_operation_id() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    let (first, _) = setup.sweep_at(1_000, true);
    let (second, _) = setup.sweep_at(1_000 + ABSENCE_INTERVAL, true);
    assert_sweep_actions(&second.details, "absence", &["end"]);
    assert_eq!(
        end_reason(&setup.binding_dir()),
        Some(json!("sweep_absent"))
    );
    let ids: Vec<String> = [first.operation_id, second.operation_id]
        .into_iter()
        .map(|id| id.expect("an apply reports its operation id"))
        .collect();
    assert_ne!(ids[0], ids[1]);
    for id in &ids {
        assert_eq!(Uuid::parse_str(id).expect("UUID").to_string(), *id);
    }
    // A preview has no operation.
    assert_eq!(setup.run_sweep_preview().0.operation_id, None);
}

/// A process that lives until dropped, running `program` with exactly
/// `environment` and waiting on stdin.
struct Carrier(std::process::Child);
impl Carrier {
    fn spawn(program: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        let child = Command::new(program)
            .args(args)
            .env_clear()
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn carrier");
        Self(child)
    }
}
impl Drop for Carrier {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// macOS hides the environment of its own system binaries from every reader,
/// so a pane where only a system program runs carries nothing the process
/// listing can see. With the pane's socket gone, not seeing it is not seeing
/// it gone: the listing could not read every process. The pane is kept, and
/// the gone socket is reported as the server's state, not as a probe that
/// did not answer.
#[test]
fn a_pane_whose_process_hides_its_environment_is_not_absent_when_its_socket_vanishes() {
    let setup = Setup::bound();
    let socket = fs::canonicalize(setup.socket()).expect("socket path");
    let _shell = Carrier::spawn(
        Path::new("/bin/sleep"),
        &["60"],
        &[
            ("WEZTERM_UNIX_SOCKET", socket.to_str().unwrap()),
            ("WEZTERM_PANE", "42"),
        ],
    );
    fs::remove_file(&socket).expect("remove socket");
    let (runs, diagnostics) = setup.two_applies(&setup.panes, &SystemProcessProbe);
    for details in &runs {
        assert_sweep_actions(details, "absence", &[]);
    }
    assert_eq!(end_reason(&setup.binding_dir()), None);
    assert!(!setup.pane_dir().join("absence-probe.json").exists());
    assert_no_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
    assert_diagnostic(&diagnostics, DiagnosticCode::SocketGone);
}

/// The realm record keeps the socket path resolved, and a process keeps it as
/// WezTerm was configured to spell it, which may pass through a symlinked
/// directory. The spelling does not decide whether the process is the pane's.
#[test]
fn a_process_naming_the_socket_through_a_symlinked_directory_keeps_its_pane() {
    let setup = Setup::bound();
    let linked = setup._scratch.0.join("linked");
    symlink(&setup._scratch.0, &linked).expect("link the socket directory");
    let spelled_path = linked.join("mux.sock");
    let spelled = spelled_path.to_str().expect("UTF-8 socket");
    let _agent = Carrier::spawn(
        Path::new(env!("CARGO_BIN_EXE_attention")),
        &["hooks", "event", "claude", "Stop"],
        &[("WEZTERM_UNIX_SOCKET", spelled), ("WEZTERM_PANE", "42")],
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while SystemProcessProbe.presence(spelled, "42") != Presence::Present {
        assert!(
            std::time::Instant::now() < deadline,
            "the carrier never showed up"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    setup.remove_socket();
    let (runs, _) = setup.two_applies(&setup.panes, &SystemProcessProbe);
    for details in &runs {
        assert_sweep_actions(details, "absence", &[]);
    }
    assert_eq!(end_reason(&setup.binding_dir()), None);
}

/// A socket file that is gone, with nothing to show its server gone, keeps
/// its panes' records. That is the recorded history, not a probe that failed
/// to answer, so doctor and sweep still give a complete answer and exit 0,
/// with the gone socket among their findings.
#[test]
fn a_gone_socket_leaves_doctor_and_sweep_complete() {
    let setup = Setup::bound();
    write_tab_order(&setup.root(), 5, &[&setup.v2_marker("42")]);
    setup.remove_socket();
    setup.for_each_maintenance_cli("printf '[]\\n'", "socket_gone", |cmd, response, _| {
        assert_eq!(response["status"], "findings", "{response}");
        if cmd == "doctor" {
            assert_probe(&response["result"], "socket", "finding");
        }
    });
    assert!(setup.root().join("tabs/5.json").exists());
}

/// `mark review`, `mark clear` and Pi's review events each take a lock beside
/// the review they write, `reviews/.<owner key>.lock`, and leave it there.
/// That lock is the writer's own, and does not keep an old pane's tree.
#[test]
fn a_pane_where_reviews_were_marked_and_cleared_is_removed_once_old() {
    let setup = Setup::bound();
    apply_mark_review(&setup.env, "build").expect("mark review");
    apply_mark_clear(&setup.env, "build", &mono_ns(250)).expect("mark clear");
    let lock = setup
        .pane_dir()
        .join("reviews")
        .join(format!(".{}.lock", sha256_hex(b"build")));
    assert!(lock.exists(), "the review lock stays behind");
    assert_aged_pane_pruned(&setup);
}

/// The user's mute is a record sweep recognises: a mute still standing goes
/// with the old pane it silences.
#[test]
fn a_pane_still_muted_is_removed_once_old() {
    let setup = Setup::bound();
    let claim = read_json(&setup.pane_dir().join("claim.json"));
    set_user_mute(
        &setup.root(),
        &setup.address(),
        claim["launch_id"].as_str().unwrap(),
    )
    .expect("mute");
    assert!(
        setup.pane_dir().join("mute.json").exists(),
        "the mute stands"
    );
    assert_aged_pane_pruned(&setup);
}

/// A review is a record sweep recognises, kept in the pane's own reviews
/// directory, so one still standing goes with the old pane it flags rather
/// than keeping its tree.
#[test]
fn a_pane_still_flagged_for_review_is_removed_once_old() {
    let setup = Setup::bound();
    apply_mark_review(&setup.env, "build").expect("mark review");
    let review = setup
        .pane_dir()
        .join("reviews")
        .join(format!("{}.json", sha256_hex(b"build")));
    assert!(review.exists(), "the review stands");
    assert_aged_pane_pruned(&setup);
}

/// Only the name the review writer uses is its lock. A lock-like file of any
/// other name, or in another directory, is unknown state and keeps the tree.
#[test]
fn a_lock_like_file_the_review_writer_does_not_leave_keeps_the_pane_tree() {
    let key = "a".repeat(64);
    for relative in [
        format!("reviews/.{}.lock", "A".repeat(64)),
        format!("reviews/.{}.lock", &key[..63]),
        format!("reviews/{key}.lock"),
        format!(".{key}.lock"),
        format!("reviews/nested/.{key}.lock"),
    ] {
        let setup = Setup::bound();
        setup.end_long_ago();
        setup.pane_is_absent();
        let planted = setup.pane_dir().join(&relative);
        write_bytes(&planted, "");
        let (result, _) = setup.two_sweeps();
        assert!(planted.exists(), "{relative} was removed");
        assert_no_sweep_action(&result.details, "pane_retention", "prune");
    }
}

/// The follower of a binding's Codex turns leaves its lock in the binding's
/// directory, `.follower.lock`. That lock is the writer's own, and does not
/// keep an old pane's tree; the same name anywhere else is unknown state.
#[test]
fn a_binding_s_turn_follower_lock_does_not_keep_an_old_pane_and_its_name_elsewhere_does() {
    for (planted_in_binding, prunes) in [(true, true), (false, false)] {
        let setup = Setup::bound();
        let lock = if planted_in_binding {
            setup.binding_dir()
        } else {
            setup.pane_dir()
        }
        .join(".follower.lock");
        fs::write(&lock, "turn-1").expect("plant the follower lock");
        setup.end_long_ago();
        setup.pane_is_absent();
        let (result, diagnostics) = setup.two_sweeps();
        assert_eq!(
            sweep_actions(&result.details, "pane_retention").contains(&&json!("prune")),
            prunes,
            "in the binding directory: {planted_in_binding}; {diagnostics:?}"
        );
        assert_eq!(setup.pane_dir().exists(), !prunes);
    }
}
