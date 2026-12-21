//! What the socket at a realm's recorded path says about the server that held
//! an incarnation. A server shown to have exited -- its GUI process is gone,
//! or no process carries the pane -- leaves its panes absent, and the
//! two-observation rule reclaims them. A socket that is gone, replaced or
//! refusing with nothing to show the server gone keeps every record, and
//! doctor and sweep report that history once, however much of it there is. A
//! mux that did not answer leaves them incomplete.

use super::pane_retention::{end_reason, tree_bytes};
use super::*;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::AtomicBool;
use wezterm_attention::query::ScopeRelation;

const NON_ABSENT: [Presence; 3] = [Presence::Present, Presence::Unseen, Presence::Unavailable];

fn drain_probe_connections(setup: &Setup) -> usize {
    let guard = setup.listener.lock().unwrap();
    let listener = guard.as_ref().unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut accepted = 0;
    loop {
        match listener.accept() {
            Ok(_) => accepted += 1,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return accepted,
            Err(error) => panic!("accept: {error}"),
        }
    }
}

#[test]
fn failed_presence_checks_open_one_connection_per_socket_per_command() {
    let setup = Setup::bound();
    bind_panes(&setup, 16);
    assert_eq!(drain_probe_connections(&setup), 0);
    for arguments in [
        &["bindings", "--all", "--json"][..],
        &["doctor", "--json"],
        &["sweep", "--json"],
        &["sweep", "--apply", "--json"],
        &["bindings", "--all", "--json"],
    ] {
        let (_, response) = setup.cli_outside_with_script("exit 3", arguments);
        assert!(
            !cli_diagnostics_of(&response, "realm_unavailable").is_empty(),
            "{arguments:?}: {response}"
        );
        assert_eq!(drain_probe_connections(&setup), 1, "{arguments:?}");
    }
}

#[track_caller]
fn assert_ended_by_absence(runs: &[Vec<Value>], setup: &Setup, case: &str) {
    assert_actions_for(case, &runs[0], "absence", &["first_absence"]);
    assert_actions_for(case, &runs[1], "absence", &["end"]);
    assert_eq!(
        end_reason(&setup.binding_dir()),
        Some(json!("sweep_absent")),
        "{case}"
    );
}

#[track_caller]
fn assert_unended_with_no_absence(runs: &[Vec<Value>], setup: &Setup, case: &str) {
    assert_eq!(end_reason(&setup.binding_dir()), None, "{case}");
    assert!(
        !setup.pane_dir().join("absence-probe.json").exists(),
        "{case}"
    );
    for details in runs {
        assert_actions_for(case, details, "absence", &[]);
    }
}

/// Changes the socket file's metadata, and so its incarnation, while the same
/// listener keeps it open: what `chmod` or `touch` on a live socket does.
fn change_socket_metadata(setup: &Setup) {
    let socket = setup.socket();
    let before = setup.address();
    let mode = fs::metadata(socket).expect("socket").permissions().mode();
    std::thread::sleep(Duration::from_millis(5));
    fs::set_permissions(socket, fs::Permissions::from_mode(mode ^ 0o070)).expect("chmod");
    fs::set_permissions(socket, fs::Permissions::from_mode(mode)).expect("chmod back");
    assert_ne!(before.incarnation_id, setup.live_address().incarnation_id);
}

/// Claims and binds `count` more panes, 100 and up, on the fixture's socket.
fn bind_panes(setup: &Setup, count: u32) {
    setup.panes.set(
        std::iter::once(42)
            .chain(100..100 + count)
            .map(|pane| pane_row(pane, "/dev/ttys888"))
            .collect(),
    );
    for index in 0..count {
        let env = setup.env_for(
            &(100 + index).to_string(),
            &format!("00000000-0000-4000-8000-{:012}", 900 + index),
        );
        setup.claim_and_bind_in(&env, &format!("session-{index}"), "startup", 200);
    }
}

/// The pid of a process that has exited.
fn exited_pid() -> u32 {
    let mut child = Command::new("/usr/bin/true").spawn().expect("spawn");
    let pid = child.id();
    child.wait().expect("wait");
    pid
}

/// Connects to `socket` without accepting until a connection is refused, or
/// until the queue will take no more, as a server that stopped accepting
/// fills its own queue with each listing that timed out. Returns the queued
/// connections, which must stay open, and whether the last one was refused.
fn fill_accept_queue(socket: &str) -> (Vec<std::os::fd::OwnedFd>, bool) {
    use std::os::fd::FromRawFd;
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(socket.as_bytes()) {
        *slot = *byte as libc::c_char;
    }
    let mut queued = Vec::new();
    for _ in 0..4096 {
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "socket");
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        unsafe {
            libc::fcntl(
                fd,
                libc::F_SETFL,
                libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
            );
        }
        let connected = unsafe {
            libc::connect(
                fd,
                (&address as *const libc::sockaddr_un).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if connected != 0 {
            let refused =
                std::io::Error::last_os_error().raw_os_error() == Some(libc::ECONNREFUSED);
            return (queued, refused);
        }
        queued.push(owned);
    }
    (queued, false)
}

#[derive(Clone, Copy)]
enum Sock {
    Meta,
    Replaced,
    FullQueue,
    Stopped,
    Removed,
}

fn open_sock(
    state: Sock,
    gui_exited: Option<bool>,
    aged: bool,
    case: &str,
) -> (Setup, Box<dyn std::any::Any>, bool) {
    let setup = match gui_exited {
        Some(true) => Setup::bound_at(&format!("gui-sock-{}", exited_pid())),
        Some(false) => Setup::bound_at(&format!("gui-sock-{}", std::process::id())),
        None => Setup::bound(),
    };
    if aged {
        wezterm_attention::lifecycle::apply_mark_review(&setup.env, "build").expect("mark review");
        setup.end_long_ago();
    }
    let use_unans = matches!(state, Sock::FullQueue | Sock::Stopped);
    let guard: Box<dyn std::any::Any> = match state {
        Sock::Meta => {
            change_socket_metadata(&setup);
            Box::new(())
        }
        Sock::Replaced => {
            setup.stop_listening();
            setup.remove_socket();
            Box::new(UnixListener::bind(setup.socket()).expect("rebind"))
        }
        Sock::FullQueue => {
            let (queued, refused) = fill_accept_queue(setup.socket());
            if cfg!(target_os = "macos") {
                assert!(refused, "{case}: full queue must refuse");
            }
            Box::new(queued)
        }
        Sock::Stopped => {
            setup.stop_listening();
            Box::new(())
        }
        Sock::Removed => {
            setup.remove_socket();
            Box::new(())
        }
    };
    (setup, guard, use_unans)
}

/// Socket state × process presence decides binding reclamation vs history
/// retention and aged pane-tree survival:
/// - `chmod` on a live socket changes its incarnation while running on
///   (`incarnation_changed`, never `probe_unavailable`); a live mux with a full
///   accept queue refuses connections on macOS while running on.
/// - A replaced/refusing socket with no process carrying the pane, or a stale /
///   gone `gui-sock-<pid>` whose GUI exited, reclaims the binding cleanly.
/// - A refusing/gone GUI whose process runs, or a refusing mux with nothing
///   proving exit, keeps records as history.
#[test]
fn socket_state_and_process_presence_decide_binding_and_pane_retention() {
    #[derive(Clone, Copy)]
    enum Expect {
        Reclaim(bool),
        Kept(Option<DiagnosticCode>),
        NoEnd,
        Tree(bool),
    }
    use DiagnosticCode::*;
    use Expect::*;
    use Presence::*;
    use Sock::*;
    let all: &[Presence] = &NON_ABSENT;
    let abs: &[Presence] = &[Absent];
    let uns: &[Presence] = &[Unseen];
    let inc = Some(IncarnationChanged);
    let refu = Some(SocketRefused);
    let gone = Some(SocketGone);
    // (name, sock, gui_exited, presences, expect)
    let cases = [
        ("meta changed", Meta, None, all, Kept(inc)),
        ("meta tree", Meta, None, all, Tree(true)),
        ("replaced absent", Replaced, None, abs, Reclaim(false)),
        ("full queue", FullQueue, None, all, NoEnd),
        ("full queue tree", FullQueue, None, all, Tree(false)),
        ("exited gui stale", Stopped, Some(true), uns, Reclaim(true)),
        ("live gui refusing", Stopped, Some(false), uns, Kept(refu)),
        ("refusing mux", Stopped, None, all, Kept(None)),
        ("exited gui gone", Removed, Some(true), uns, Reclaim(true)),
        ("live gui gone", Removed, Some(false), uns, Kept(gone)),
        ("refusing absent", Stopped, None, abs, Reclaim(true)),
    ];
    for (name, state, gui, presences, expect) in cases {
        let aged = matches!(expect, Tree(_));
        for (idx, &presence) in presences.iter().enumerate() {
            let label = format!("{name} ({presence:?})");
            let (setup, _guard, use_unans) = open_sock(state, gui, aged, &label);
            let addr = setup.address();
            setup.processes.set(presence);
            let unans = StubPanes::unanswered();
            let panes: &dyn PaneLister = if use_unans { &unans } else { &setup.panes };
            if matches!((state, gui), (Stopped, Some(true))) {
                let (rows, diags) = setup.bindings_with(panes, &setup.processes);
                let pres = rows[0].pane_presence;
                assert_eq!(pres, PanePresence::VerifiedAbsent, "{label}");
                assert!(diags.is_empty(), "{label}: {diags:?}");
                let (_, doc) = wezterm_attention::maintenance::doctor_with_environment(
                    &setup.root(),
                    &BTreeMap::new(),
                    Some(panes),
                    Some(&setup.processes),
                    &SystemProcessInspector,
                )
                .expect("doctor");
                assert_no_diag_for(&label, &doc, RealmUnavailable);
            }
            let before = aged.then(|| tree_bytes(&setup.root()));
            let (runs, diags) = setup.two_applies(panes, &setup.processes);
            match expect {
                Reclaim(clean) => {
                    assert_ended_by_absence(&runs, &setup, &label);
                    if clean {
                        assert!(diags.is_empty(), "{label}: {diags:?}");
                    }
                }
                Kept(diag) => {
                    assert_unended_with_no_absence(&runs, &setup, &label);
                    match diag {
                        Some(IncarnationChanged) => {
                            assert_no_diag_for(&label, &diags, ProbeUnavailable);
                            assert_diag_for(&label, &diags, IncarnationChanged);
                        }
                        Some(SocketRefused) => {
                            let c = diagnostic_codes(&diags);
                            assert_eq!(c, ["socket_refused", "socket_refused"], "{label}");
                        }
                        Some(code) => assert_diag_for(&label, &diags, code),
                        None if idx + 1 == presences.len() => {
                            let want = json!(addr.incarnation_id);
                            setup.for_each_maintenance_cli(
                                "exit 3",
                                "socket_refused",
                                |_, _, r| {
                                    let inc = &r[0]["context"]["incarnations"][0]["incarnation_id"];
                                    assert_eq!(r.len(), 1, "{label}: {r:?}");
                                    assert_eq!(inc, &want, "{label}");
                                },
                            );
                            assert_eq!(end_reason(&setup.binding_dir()), None, "{label}");
                        }
                        None => {}
                    }
                }
                NoEnd => {
                    let probe = setup.pane_dir().join("absence-probe.json");
                    assert_eq!(end_reason(&setup.binding_dir()), None, "{label}: {diags:?}");
                    assert!(!probe.exists(), "{label}");
                    for d in &runs {
                        assert_no_action_for(&label, d, "absence", "end");
                    }
                }
                Tree(empty) => {
                    for d in &runs {
                        if empty {
                            assert_actions_for(&label, d, "pane_retention", &[]);
                        } else {
                            assert_no_action_for(&label, d, "pane_retention", "prune");
                        }
                    }
                    assert!(setup.pane_dir().join("reviews").exists(), "{label}");
                    assert_eq!(tree_bytes(&setup.root()), before.unwrap(), "{label}");
                }
            }
        }
    }
}

/// An unanswered mux leaves doctor and sweep incomplete with exit 1, whether
/// checking a bound pane or a tab-order file naming its pane.
#[test]
fn unanswered_mux_leaves_maintenance_cli_incomplete() {
    #[track_caller]
    fn check(name: &str, setup: &Setup, cmds: &[&[&str]], tab: Option<&Path>) {
        for args in cmds {
            let (code, resp) = setup.cli_outside_with_script("exit 3", args);
            assert_eq!(
                (code, &resp["complete"]),
                (Some(1), &json!(false)),
                "{name} {args:?}"
            );
            if let Some(p) = tab {
                assert!(p.exists(), "{name} {args:?}");
            } else {
                assert_eq!(resp["status"], "unavailable", "{name} {args:?}");
            }
        }
    }
    let s = Setup::new();
    s.claim();
    let p = write_tab_order(&s.root(), 5, &[&s.v2_marker("42")]);
    check(
        "tab order",
        &s,
        &[&["sweep", "--json"], &["sweep", "--apply", "--json"]],
        Some(&p),
    );
    check(
        "bound mux",
        &Setup::bound(),
        &[&["doctor", "--json"], &["sweep", "--json"]],
        None,
    );
}

/// However the pane listing fails -- no answer, or an answer that is not a
/// pane list -- the pane is undecided. A tab order naming it leaves sweep
/// incomplete exactly as the pane's binding does.
#[test]
fn a_failed_listing_leaves_a_tab_order_undecided_as_it_does_a_binding() {
    for code in [
        DiagnosticCode::RealmUnavailable,
        DiagnosticCode::RecordInvalid,
    ] {
        let setup = Setup::bound();
        let path = write_tab_order(&setup.root(), 5, &[&setup.v2_marker("42")]);
        for apply in [false, true] {
            let (_, diagnostics) =
                setup.sweep_with(apply, &StubPanes::failing(code), Some(&setup.processes));
            let probes = diagnostics_of(&diagnostics, DiagnosticCode::ProbeUnavailable);
            assert!(
                probes.iter().any(|d| d.context.contains_key("binding_id")),
                "{code}: {diagnostics:?}"
            );
            assert!(
                probes.iter().any(|d| d.context.contains_key("path")),
                "{code}: {diagnostics:?}"
            );
            assert!(path.exists());
        }
    }
}

/// A failed listing decides nothing, so an apply gives it to every later pane
/// of the same socket instead of waiting out another listing deadline per
/// pane against a mux that does not answer.
#[test]
fn an_apply_asks_an_unanswered_socket_once() {
    let setup = Setup::bound();
    bind_panes(&setup, 3);
    let panes = StubPanes::unanswered();
    let (result, diagnostics) = setup.sweep_with(true, &panes, Some(&setup.processes));
    assert_sweep_actions(
        &result.details,
        "absence",
        &["unavailable", "unavailable", "unavailable", "unavailable"],
    );
    assert_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
    assert_eq!(panes.calls(), 1);
}

/// Sixty panes under a socket that is gone, with nothing to show the server
/// gone, are sixty panes of kept history. Doctor and sweep report it as one
/// diagnostic that names the incarnation, where it lies, and how many panes
/// it holds, and stay complete.
#[test]
fn many_panes_under_a_gone_socket_leave_doctor_and_sweep_complete() {
    let setup = Setup::bound();
    bind_panes(&setup, 59);
    let expected_incarnation = setup.incarnation_summary(60);
    setup.remove_socket();
    setup.for_each_maintenance_cli("printf '[]\\n'", "socket_gone", |cmd, response, gone| {
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0]["context"]["incarnations"], expected_incarnation);
        if cmd == "sweep" {
            assert_sweep_actions(
                response["result"]["details"].as_array().expect("details"),
                "absence",
                &[],
            );
        }
    });
}

/// Every reader names a removed socket the same way: `socket_gone`.
#[test]
fn every_reader_calls_a_removed_socket_gone() {
    let setup = Setup::bound();
    let root = setup.root();
    write_sourced_tab_order(&root, setup.socket(), 0);
    let scope = setup.claude_scope("session-a");
    setup.remove_socket();
    let (rows, diagnostics) = setup.read_bindings();
    assert_eq!(rows[0].pane_presence, PanePresence::Unavailable);
    assert_eq!(diagnostic_codes(&diagnostics), ["socket_gone"]);
    let facts = setup.inspect(&scope);
    assert_eq!(facts.scope_relation, ScopeRelation::Unavailable);
    assert_eq!(diagnostic_codes(&facts.diagnostics), ["socket_gone"]);
    let error = setup
        .socket_bindings_with(setup.socket(), &setup.panes, Some(&setup.processes))
        .expect_err("bindings --socket");
    assert_eq!(error.diagnostic.code, DiagnosticCode::SocketGone);
    let lister = WindowLister::new(|_: &str| Ok(BTreeSet::from([0])));
    let (windows, _) = setup.checked_tabs(&lister);
    assert_window_unavailable(&windows[0], WindowCheckReason::SocketGone);
}

/// `inspect` agrees with `bindings` about stopped sockets: an exited GUI's
/// stale socket matches with an absent pane; a refusing mux socket leaves the
/// scope unavailable with a `scope`-facet `socket_refused`.
#[test]
fn inspect_reads_exited_and_refusing_sockets_consistently() {
    #[track_caller]
    fn check(name: &str, gui: Option<bool>, rel: ScopeRelation, pres: Option<PanePresence>) {
        let (setup, _g, _) = open_sock(Sock::Stopped, gui, false, name);
        let f =
            setup.inspect_with_panes(&setup.claude_scope("session-a"), &StubPanes::unanswered());
        assert_eq!(f.scope_relation, rel, "{name}: {:?}", f.diagnostics);
        if let Some(p) = pres {
            assert_eq!(f.pane_presence, p, "{name}");
            assert!(f.diagnostics.is_empty(), "{name}: {:?}", f.diagnostics);
        } else {
            assert_eq!(
                diagnostic_codes(&f.diagnostics),
                ["socket_refused"],
                "{name}"
            );
            assert_eq!(
                f.diagnostics[0].context.get("facet"),
                Some(&json!("scope")),
                "{name}"
            );
        }
    }
    check(
        "exited gui",
        Some(true),
        ScopeRelation::Matched,
        Some(PanePresence::VerifiedAbsent),
    );
    check("refusing mux", None, ScopeRelation::Unavailable, None);
}

/// What sweep could not decide about a pane names that pane and its binding,
/// once per run, although an apply looks at the pane twice.
#[test]
fn sweep_names_each_pane_it_could_not_decide_once() {
    let setup = Setup::bound();
    let address = setup.address();
    let binding = binding_id("claude", "session-a", setup.launch_id());
    let expected = BTreeMap::from([
        ("realm_id".into(), json!(address.realm_id)),
        ("incarnation_id".into(), json!(address.incarnation_id)),
        ("pane_id".into(), json!("42")),
        ("binding_id".into(), json!(binding)),
    ]);
    for apply in [false, true] {
        let (_, diagnostics) =
            setup.sweep_with(apply, &StubPanes::unanswered(), Some(&setup.processes));
        assert_eq!(
            diagnostic_codes(&diagnostics),
            ["realm_unavailable", "probe_unavailable"],
            "{diagnostics:?}"
        );
        for item in &diagnostics {
            assert_eq!(item.context, expected, "{item:?}");
        }
    }
}

/// The same session bound under a refusing server and a live one is not a
/// conflict in `bindings`, and `inspect` of the refusing server's row does
/// not call it one either.
#[test]
fn a_binding_under_a_refusing_socket_is_no_rival_in_inspect() {
    let setup = Setup::bound();
    let (_live, _) =
        super::realm_filters::bind_on_another_socket(&setup, "second.sock", "session-a");
    let refusing = fs::canonicalize(setup.socket())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    setup.stop_listening();
    // Simulate `wezterm cli list` failing on the refusing socket while still listing pane 42 on the live one.
    let panes = StubPanes::new(|_, socket_path| {
        if socket_path == refusing {
            Err(AttentionError::new(
                DiagnosticCode::RealmUnavailable,
                "refused",
            ))
        } else {
            Ok(vec![pane_row("42", "/dev/ttys888")])
        }
    });
    let (rows, _) = setup.bindings_with(&panes, &setup.processes);
    assert!(
        rows.iter()
            .all(|r| r.binding_health == BindingHealth::Valid),
        "{rows:?}"
    );
    let facts = setup.inspect_with_panes(&setup.claude_scope("session-a"), &panes);
    assert_eq!(
        facts.binding_health,
        BindingHealth::Valid,
        "{:?}",
        facts.diagnostics
    );
}

/// A GUI whose `gui-sock-<pid>` process is gone has exited, also when it left
/// its socket file behind: `tabs` says so as `bindings` does. The same file
/// refusing while its process runs is an inventory that did not answer.
#[test]
fn tabs_reads_an_exited_guis_stale_socket_as_gone() {
    for (pid, reason) in [
        (exited_pid(), WindowCheckReason::SocketGone),
        (std::process::id(), WindowCheckReason::ProbeUnavailable),
    ] {
        let setup = Setup::with_socket_name(&format!("gui-sock-{pid}"));
        let root = setup.root();
        write_sourced_tab_order(&root, setup.socket(), 0);
        setup.stop_listening();
        let lister = WindowLister::new(|_: &str| {
            Err(AttentionError::new(
                DiagnosticCode::RealmUnavailable,
                "refused",
            ))
        });
        let (windows, _) = setup.checked_tabs(&lister);
        assert_window_unavailable(&windows[0], reason);
    }
}

fn run_bindings_env(setup: &Setup, extra: &[(&str, &[u8])]) -> (Option<i32>, Value) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_attention"));
    command.env_clear().env("HOME", &setup.env["HOME"]);
    for (key, value) in extra {
        command.env(key, OsStr::from_bytes(value));
    }
    let (code, response, _) = run_json(command.args(["bindings", "--json"]));
    (code, response["diagnostics"].clone())
}

/// Non-UTF-8 `WEZTERM_ATTENTION_DIR` or deciding `XDG_STATE_HOME` is refused
/// rather than falling back to `HOME`. Per the XDG spec, a relative
/// `XDG_STATE_HOME` is ignored (even non-UTF-8), and `WEZTERM_ATTENTION_DIR`
/// overrides `XDG_STATE_HOME`.
#[test]
fn non_utf8_state_dir_and_xdg_state_home_matrix() {
    const DIR: &str = "WEZTERM_ATTENTION_DIR";
    const XDG: &str = "XDG_STATE_HOME";
    let setup = Setup::new();
    let (bad, valid) = (b"/tmp/state-\xe9".as_slice(), setup.env[DIR].as_bytes());
    #[track_caller]
    fn check(
        setup: &Setup,
        name: &str,
        env: &[(&str, &[u8])],
        exit: i32,
        var: Option<&str>,
    ) -> (Option<i32>, Value) {
        let got = run_bindings_env(setup, env);
        assert_eq!(got.0, Some(exit), "{name}: {got:?}");
        if let Some(v) = var {
            assert_eq!(got.1[0]["code"], "record_invalid", "{name}");
            assert_eq!(got.1[0]["message"], format!("{v} is not UTF-8"), "{name}");
        }
        got
    }
    let dir_bad = check(&setup, "dir non-utf8", &[(DIR, bad)], 1, Some(DIR));
    let dir_rel = run_bindings_env(&setup, &[(DIR, b"relative")]);
    assert_eq!(
        (dir_bad.0, &dir_bad.1[0]["code"]),
        (dir_rel.0, &dir_rel.1[0]["code"]),
        "dir non-utf8 vs relative"
    );
    check(&setup, "xdg non-utf8", &[(XDG, bad)], 1, Some(XDG));
    check(
        &setup,
        "xdg overridden",
        &[(XDG, bad), (DIR, valid)],
        0,
        None,
    );
    let xdg_rel = check(
        &setup,
        "relative xdg non-utf8",
        &[(XDG, b"state-\xe9")],
        0,
        None,
    );
    assert_eq!(
        xdg_rel,
        run_bindings_env(&setup, &[(XDG, b"state-e")]),
        "relative xdg non-utf8 vs utf8"
    );
}

/// Removes the socket file and, when `rebind`, binds a new server at its path:
/// a mux that exits, or is replaced, in the middle of a reader's look.
fn change_socket(setup: &Setup, socket_path: &str, rebind: bool) {
    fs::remove_file(socket_path).expect("remove socket");
    if rebind {
        *setup.listener.lock().expect("listener lock") =
            Some(UnixListener::bind(socket_path).expect("rebind socket"));
    }
}

/// A pane lister whose socket changes before its `on_call`-th listing answers.
/// Lists what the setup's panes list when `answers` (a replacement reusing pane
/// ids), or fails when not (a socket change cutting `wezterm cli list` off).
fn replacing_panes(setup: &Setup, rebind: bool, answers: bool, on_call: usize) -> StubPanes<'_> {
    StubPanes::new(move |call, socket_path| {
        if call + 1 == on_call {
            change_socket(setup, socket_path, rebind);
            if !answers {
                return Err(AttentionError::new(
                    DiagnosticCode::RealmUnavailable,
                    "wezterm cli list failed",
                ));
            }
        }
        setup.panes.list(socket_path)
    })
}

/// The presence of the one row `bindings` reads with these ports, and the code
/// of every diagnostic it reports.
fn bindings_presence(
    setup: &Setup,
    panes: &dyn PaneLister,
    processes: &dyn ProcessProbe,
) -> (PanePresence, Vec<String>) {
    let (rows, diagnostics) = setup.bindings_with(panes, processes);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let codes = diagnostics.iter().map(|item| item.code.as_str().to_owned());
    (rows[0].pane_presence, codes.collect())
}

/// A pane looked at while its socket changed reads as it does when the change
/// came before the look: whether the change came during the listing, cut the
/// listing off, or came after it, while the process listing was asked.
#[test]
fn a_socket_changed_during_a_bindings_look_reads_as_one_changed_before() {
    for (probe, expected) in [
        (Presence::Absent, PanePresence::VerifiedAbsent),
        (Presence::Present, PanePresence::Unavailable),
    ] {
        for (rebind, answers) in [(true, true), (false, true), (true, false), (false, false)] {
            let setup = Setup::bound();
            setup.processes.set(probe);
            let lister = replacing_panes(&setup, rebind, answers, 1);
            let during = bindings_presence(&setup, &lister, &setup.processes);
            let before = bindings_presence(&setup, &setup.panes, &setup.processes);
            let case = format!("{probe:?} rebind={rebind} answers={answers}");
            assert_eq!(during.0, expected, "{case}");
            assert_eq!(during, before, "{case}");
        }
        // The old server lists no such pane, and a replacement takes the
        // socket before the process listing is asked whether one carries it.
        let setup = Setup::bound();
        setup.processes.set(probe);
        setup.panes.set(Vec::new());
        let replaced = AtomicBool::new(false);
        let probing = StubProcessProbe::custom(
            || setup.processes.available(),
            |socket_path, pane_id| {
                if !replaced.swap(true, Ordering::SeqCst) {
                    change_socket(&setup, socket_path, true);
                }
                setup.processes.presence(socket_path, pane_id)
            },
        );
        let during = bindings_presence(&setup, &setup.panes, &probing);
        let before = bindings_presence(&setup, &setup.panes, &setup.processes);
        assert_eq!(during.0, expected, "{probe:?} while probing");
        assert_eq!(during, before, "{probe:?} while probing");
    }
}

/// A sweep apply decides on a fresh look taken after its first. When a
/// replacement answers that fresh look's listing, the pane counts absent only
/// on the proof a replacement before the listing needs: the binding ends when
/// no process carries the pane, and never while one does.
#[test]
fn a_server_replaced_while_sweep_lists_ends_only_on_proof() {
    for (probe, ends) in [(Presence::Absent, true), (Presence::Present, false)] {
        let setup = Setup::bound();
        setup.processes.set(probe);
        let lister = replacing_panes(&setup, true, true, 2);
        let (runs, _) = setup.two_applies(&lister, &setup.processes);
        assert!(
            lister.calls() >= 2,
            "the fresh look listed: {}",
            lister.calls()
        );
        if ends {
            assert_ended_by_absence(&runs, &setup, "server replaced");
        } else {
            for run in &runs {
                assert_no_sweep_action(run, "absence", "end");
            }
            assert_eq!(end_reason(&setup.binding_dir()), None);
        }
    }
}
