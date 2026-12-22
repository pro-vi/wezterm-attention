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

/// A vanished socket alone never proves the server exited: only a process probe
/// proving no process carries the socket and pane id counts as absence (ending
/// after two observations a minute apart). A present process or unavailable /
/// missing probe keeps active bindings and aged pane trees untouched, reporting
/// `socket_gone` rather than `probe_unavailable`.
#[test]
fn vanished_socket_absence_and_retention_depend_on_process_probe() {
    use Presence::*;
    #[track_caller]
    fn check(name: &str, presence: Presence, steps: &[&[&str]]) {
        use Presence::*;
        let setup = Setup::bound();
        setup.remove_socket();
        setup.processes.set(presence);
        let alt = presence == Unavailable;
        for (step, &expected) in steps.iter().enumerate() {
            let now = 1_000 + step as u64 * ABSENCE_INTERVAL;
            setup.clock.set_monotonic(now);
            let p = (!alt || step % 2 == 0).then_some(&setup.processes as &dyn ProcessProbe);
            let (res, diags) = setup.sweep_with(true, &setup.panes, p);
            assert_actions_for(name, &res.details, "absence", expected);
            if alt {
                assert_no_diag_for(name, &diags, DiagnosticCode::ProbeUnavailable);
                assert_diag_for(name, &diags, DiagnosticCode::SocketGone);
            }
            if presence == Absent && step == 0 {
                assert_eq!(end_reason(&setup.binding_dir()), None, "{name}");
            }
        }
        let want = (presence == Absent).then(|| json!("sweep_absent"));
        assert_eq!(end_reason(&setup.binding_dir()), want, "{name}");
        if presence != Absent {
            let probe = setup.pane_dir().join("absence-probe.json");
            assert!(!probe.exists(), "{name}");
        }
    }
    check(
        "absent ends after two",
        Absent,
        &[&["first_absence"], &["end"]],
    );
    check("present not absence", Present, &[&[]]);
    check("unavailable never ends", Unavailable, &[&[], &[], &[], &[]]);

    // The same holds for an aged pane tree across unavailable or missing probes.
    let name = "unavailable keeps old tree";
    let setup = Setup::bound();
    setup.end_long_ago();
    setup.remove_socket();
    setup.processes.set(Unavailable);
    for probe in [Some(&setup.processes as &dyn ProcessProbe), None] {
        let before = tree_bytes(&setup.root());
        for step in 0..2 {
            setup.clock.set_monotonic(1_000 + step * ABSENCE_INTERVAL);
            let (res, _) = setup.sweep_with(true, &setup.panes, probe);
            assert_actions_for(name, &res.details, "pane_retention", &[]);
        }
        assert!(setup.pane_dir().join("claim.json").exists(), "{name}");
        assert_eq!(tree_bytes(&setup.root()), before, "{name}");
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

/// Eligibility guards before an aged pane tree may be pruned: a present pane
/// is never pruned, a recently ended binding keeps its pane, and an absence
/// probe written before the binding ended does not count toward removal.
#[test]
fn pane_retention_eligibility_guards() {
    let t0 = 1_000;
    let t1 = t0 + ABSENCE_INTERVAL;
    let t2 = t0 + 2 * ABSENCE_INTERVAL;
    #[track_caller]
    fn check(name: &str, setup: Setup, times: &[u64], expected: &[&str]) {
        for &now in times {
            let details = setup.sweep_at(now, true).0.details;
            assert_actions_for(name, &details, "pane_retention", expected);
        }
        assert!(setup.pane_dir().join("claim.json").exists(), "{name}");
    }
    let s = Setup::bound();
    s.end_long_ago();
    check("present never pruned", s, &[t0, t1, t2], &["present"]);

    let s = Setup::bound();
    s.end_session_a(1);
    s.clock.set_unix(RETENTION_AGE - 1);
    s.pane_is_absent();
    check("recently ended kept", s, &[t0, t1], &[]);

    let s = Setup::bound();
    s.write_absence_probe(250);
    s.end_long_ago();
    s.pane_is_absent();
    check("probe before end", s, &[t1], &["first_absence"]);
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

/// A process that carries an unlisted pane may run in a pane of no tab, or have
/// outlived the pane. Only the server saying it has no such pane shows the
/// pane gone; any other answer leaves it present.
#[test]
fn an_unlisted_pane_a_process_carries_is_absent_only_when_the_server_lacks_it() {
    let setup = Setup::bound();
    let socket = fs::canonicalize(setup.socket()).expect("socket path");
    let spelled = socket.to_str().expect("UTF-8 socket");
    let _leftover = Carrier::spawn(
        Path::new(env!("CARGO_BIN_EXE_attention")),
        &["hooks", "event", "claude", "Stop"],
        &[("WEZTERM_UNIX_SOCKET", spelled), ("WEZTERM_PANE", "42")],
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while SystemProcessProbe.presence(spelled, "42") != Presence::Present {
        assert!(std::time::Instant::now() < deadline, "no carrier");
        std::thread::sleep(Duration::from_millis(20));
    }
    let asked = setup._scratch.0.join("asked");
    let missing = |pane: &str| {
        format!(
            "printf '%s\\n' 'ERROR wezterm > unexpected response Ok(ErrorResponse(ErrorResponse \
             {{ reason: \"Error: no such pane {pane}\" }})); terminating' >&2; exit 1"
        )
    };
    for (name, answer, want) in [
        ("lacks it", missing("42"), "verified_absent"),
        ("lacks a longer id", missing("421"), "present"),
        ("holds it", "printf 'no such pane 42'".into(), "present"),
        (
            "shows that text and fails",
            "printf 'no such pane 42'; exit 1".into(),
            "present",
        ),
        (
            "cannot connect",
            "echo 'failed to connect' >&2; exit 1".into(),
            "present",
        ),
        ("says nothing", "exit 1".into(), "present"),
    ] {
        write_bytes(&asked, "");
        let script = format!(
            "case \"$*\" in *' list '*) printf '[]\\n' ;; *) printf '%s\\n' \"$*\" >> '{}'; {answer} ;; esac",
            asked.display()
        );
        let (_, response) = setup.cli_outside_with_script(&script, &["bindings", "--json"]);
        let row = &response["result"]["rows"][0];
        assert_eq!(row["pane_presence"], want, "{name}: {response}");
        assert_eq!(
            fs::read_to_string(&asked).unwrap(),
            "--skip-config cli --prefer-mux --no-auto-start get-text --pane-id 42\n",
            "{name}"
        );
    }
}

/// A pane lister that lists nothing and says which panes the server lacks.
struct Lacking {
    lacks: Option<bool>,
    asked: std::sync::atomic::AtomicUsize,
}

impl Lacking {
    fn new(lacks: Option<bool>) -> Self {
        let asked = std::sync::atomic::AtomicUsize::new(0);
        Self { lacks, asked }
    }
    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl PaneLister for Lacking {
    fn list(&self, _: &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>> {
        Ok(Vec::new())
    }
    fn lacks(&self, _: &str, _: &str) -> Option<bool> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.lacks
    }
}

#[test]
fn a_read_asks_once_per_pane_and_only_for_one_a_process_carries() {
    let setup = Setup::bound();
    setup.write_resumed_binding("42", "00000000-0000-4000-8000-0000000000aa", "session-b");
    for (carried, want) in [(Presence::Present, 1), (Presence::Absent, 0)] {
        setup.processes.set(carried);
        let panes = Lacking::new(Some(true));
        let (rows, _) = setup.bindings_with(&panes, &setup.processes);
        assert_eq!(rows.len(), 2, "{carried:?}");
        assert!(
            rows.iter()
                .all(|row| row.pane_presence == PanePresence::VerifiedAbsent),
            "{carried:?}: {rows:?}"
        );
        assert_eq!(panes.asked(), want, "{carried:?}");
    }
}

#[test]
fn a_server_that_does_not_answer_is_asked_about_one_pane_only() {
    let setup = Setup::bound();
    for pane in ["98", "99"] {
        setup.write_resumed_binding(pane, "00000000-0000-4000-8000-0000000000aa", pane);
    }
    setup.processes.set(Presence::Present);
    let panes = Lacking::new(None);
    let (rows, _) = setup.bindings_with(&panes, &setup.processes);
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|row| row.pane_presence == PanePresence::Present),
        "{rows:?}"
    );
    assert_eq!(panes.asked(), 1);
}

#[test]
fn sweep_ends_a_carried_pane_after_two_sightings_that_the_server_lacks_it() {
    for (lacks, ended) in [
        (Some(true), Some(json!("sweep_absent"))),
        (Some(false), None),
        (None, None),
    ] {
        let setup = Setup::bound();
        setup.processes.set(Presence::Present);
        let panes = Lacking::new(lacks);
        setup.two_applies(&panes, &setup.processes);
        assert_eq!(end_reason(&setup.binding_dir()), ended, "lacks: {lacks:?}");
        assert!(panes.asked() >= 2, "each sighting asks the server again");
    }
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

/// Recognised writer artifacts go with an aged absent pane tree; any unknown
/// file keeps the tree around it. Covers standing mutes/reviews, review locks
/// (`reviews/.<owner key>.lock` left by `mark review`/`mark clear`/Pi), plugin
/// mid-clear `<review>.json.<session>.<ms>.clear` leftovers, Codex binding
/// `.follower.lock` (binding dir only), and lock-like or unknown files.
#[test]
fn pane_retention_recognized_vs_unknown_files() {
    enum Artifact {
        Pane(String),
        Binding(&'static str),
        ClearedReview,
        Mute,
        Review,
    }
    use Artifact::*;
    let (key, upper, build) = ("a".repeat(64), "A".repeat(64), sha256_hex(b"build"));
    let mid_clear = format!("reviews/{key}.json.table0x600003a0c0c0.clear");
    let lock = |sub: String| Pane(format!("reviews/{sub}.lock"));
    // (name, artifact, prunes)
    let cases = [
        ("unknown file", Pane("notes.txt".into()), false),
        ("mid-clear review", Pane(mid_clear), true),
        ("marked and cleared", ClearedReview, true),
        ("standing mute", Mute, true),
        ("standing review", Review, true),
        ("lock uppercase", lock(format!(".{upper}")), false),
        ("lock short hex", lock(format!(".{}", &key[..63])), false),
        ("lock no dot", lock(key.clone()), false),
        ("lock pane root", Pane(format!(".{key}.lock")), false),
        ("lock nested", lock(format!("nested/.{key}")), false),
        ("follower in binding", Binding(".follower.lock"), true),
        ("follower in pane", Pane(".follower.lock".into()), false),
    ];
    for (name, artifact, prunes) in cases {
        let setup = Setup::bound();
        let pane = setup.pane_dir();
        let planted = match artifact {
            Pane(rel) => {
                let p = pane.join(rel);
                write_bytes(&p, "{}");
                Some(p)
            }
            Binding(rel) => {
                let p = setup.binding_dir().join(rel);
                write_bytes(&p, "t");
                Some(p)
            }
            ClearedReview => {
                apply_mark_review(&setup.env, "build").expect("mark review");
                apply_mark_clear(&setup.env, "build", &mono_ns(250)).expect("mark clear");
                assert!(
                    pane.join(format!("reviews/.{build}.lock")).exists(),
                    "{name}"
                );
                None
            }
            Mute => {
                let claim = read_json(&pane.join("claim.json"));
                set_user_mute(
                    &setup.root(),
                    &setup.address(),
                    claim["launch_id"].as_str().unwrap(),
                )
                .expect("mute");
                assert!(pane.join("mute.json").exists(), "{name}");
                None
            }
            Review => {
                apply_mark_review(&setup.env, "build").expect("mark review");
                assert!(
                    pane.join(format!("reviews/{build}.json")).exists(),
                    "{name}"
                );
                None
            }
        };
        setup.end_long_ago();
        setup.pane_is_absent();
        let (res, diags) = setup.two_sweeps();
        if prunes {
            assert_actions_for(name, &res.details, "pane_retention", &["prune"]);
            assert!(!pane.exists(), "{name}: {diags:?}");
        } else {
            assert_no_action_for(name, &res.details, "pane_retention", "prune");
            assert!(pane.join("claim.json").exists(), "{name}");
            if let Some(p) = planted {
                assert!(p.exists(), "{name}: removed");
            }
            if name == "unknown file" {
                assert_diag_for(name, &diags, DiagnosticCode::RecordInvalid);
            }
        }
    }
}
