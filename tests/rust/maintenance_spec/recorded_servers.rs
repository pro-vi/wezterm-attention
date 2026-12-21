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
fn assert_ended_by_absence(runs: &[Vec<Value>], binding_dir: &Path) {
    assert_sweep_actions(&runs[0], "absence", &["first_absence"]);
    assert_sweep_actions(&runs[1], "absence", &["end"]);
    assert_eq!(end_reason(binding_dir), Some(json!("sweep_absent")));
}

#[track_caller]
fn assert_unended_with_no_absence(runs: &[Vec<Value>], binding_dir: &Path, pane: &Path) {
    assert_eq!(end_reason(binding_dir), None);
    assert!(!pane.join("absence-probe.json").exists());
    for details in runs {
        assert_sweep_actions(details, "absence", &[]);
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

/// `chmod` on a live socket changes its incarnation, and the server and its
/// panes run on. Whatever the process probe says, that shows nothing gone,
/// so two applies a minute apart end nothing, and the change is reported once
/// as history rather than as a probe that did not answer.
#[test]
fn a_live_socket_whose_metadata_changed_ends_nothing() {
    for presence in NON_ABSENT {
        let setup = Setup::bound();
        change_socket_metadata(&setup);
        setup.processes.set(presence);
        let (runs, diagnostics) = setup.two_applies(&setup.panes, &setup.processes);
        assert_unended_with_no_absence(&runs, &setup.binding_dir(), &setup.pane_dir());
        assert_no_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
        assert_diagnostic(&diagnostics, DiagnosticCode::IncarnationChanged);
    }
}

#[track_caller]
fn assert_old_pane_tree_kept(
    setup: &Setup,
    panes: &dyn PaneLister,
    presence: Presence,
    require_empty_actions: bool,
) {
    setup.processes.set(presence);
    let before = tree_bytes(&setup.root());
    let (runs, _) = setup.two_applies(panes, &setup.processes);
    for details in &runs {
        if require_empty_actions {
            assert_sweep_actions(details, "pane_retention", &[]);
        } else {
            assert_no_sweep_action(details, "pane_retention", "prune");
        }
    }
    assert!(setup.pane_dir().join("reviews").exists(), "{presence:?}");
    assert_eq!(tree_bytes(&setup.root()), before, "{presence:?}");
}

/// The same for an old pane's whole tree: its reviews survive.
#[test]
fn a_live_socket_whose_metadata_changed_keeps_an_old_panes_tree() {
    for presence in NON_ABSENT {
        let setup = Setup::bound();
        wezterm_attention::lifecycle::apply_mark_review(&setup.env, "build").expect("mark review");
        setup.end_long_ago();
        change_socket_metadata(&setup);
        assert_old_pane_tree_kept(&setup, &setup.panes, presence, true);
    }
}

/// A new server bound the old path, and the process listing read every
/// process and found none carrying the old pane: that pane is gone.
#[test]
fn a_replaced_socket_with_no_process_left_on_the_pane_is_reclaimed() {
    let setup = Setup::bound();
    setup.stop_listening();
    setup.remove_socket();
    let _new_server = UnixListener::bind(setup.socket()).expect("rebind socket");
    setup.processes.set(Presence::Absent);
    let (runs, _) = setup.two_applies(&setup.panes, &setup.processes);
    assert_ended_by_absence(&runs, &setup.binding_dir());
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

/// A live mux whose accept queue is full: its listing fails, and a new
/// connection is refused on macOS although the server and its panes run on.
/// Whatever the process probe says, two applies a minute apart end nothing.
#[test]
fn a_live_mux_with_a_full_accept_queue_ends_nothing() {
    for presence in NON_ABSENT {
        let setup = Setup::bound();
        let (_queued, refused) = fill_accept_queue(setup.socket());
        if cfg!(target_os = "macos") {
            assert!(refused, "the full queue must refuse a connection");
        }
        setup.processes.set(presence);
        let (runs, diagnostics) = setup.two_applies(&StubPanes::unanswered(), &setup.processes);
        assert_eq!(
            end_reason(&setup.binding_dir()),
            None,
            "{presence:?}: {diagnostics:?}"
        );
        assert!(
            !setup.pane_dir().join("absence-probe.json").exists(),
            "{presence:?}"
        );
        for details in &runs {
            assert_no_sweep_action(details, "absence", "end");
        }
    }
}

/// The same for an old pane's whole tree: it survives with its reviews.
#[test]
fn a_live_mux_with_a_full_accept_queue_keeps_an_old_panes_tree() {
    for presence in NON_ABSENT {
        let setup = Setup::bound();
        wezterm_attention::lifecycle::apply_mark_review(&setup.env, "build").expect("mark review");
        setup.end_long_ago();
        let (_queued, _) = fill_accept_queue(setup.socket());
        assert_old_pane_tree_kept(&setup, &StubPanes::unanswered(), presence, false);
    }
}

/// A GUI that quit and left its socket file behind: its `gui-sock-<pid>`
/// process no longer exists, so its local panes ended with it. The pane reads
/// absent, the binding ends after two sightings, and every answer is complete.
#[test]
fn an_exited_guis_stale_socket_file_is_reclaimed() {
    let setup = Setup::bound_at(&format!("gui-sock-{}", exited_pid()));
    setup.stop_listening();
    setup.processes.set(Presence::Unseen);
    let unanswered = StubPanes::unanswered();
    let (rows, diagnostics) = setup.bindings_with(&unanswered, &setup.processes);
    assert_eq!(
        rows[0].pane_presence,
        PanePresence::VerifiedAbsent,
        "{diagnostics:?}"
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let (_, doctor_diags) = wezterm_attention::maintenance::doctor_with_environment(
        &setup.root(),
        &BTreeMap::new(),
        Some(&unanswered),
        Some(&setup.processes),
        &SystemProcessInspector,
    )
    .expect("doctor");
    assert_no_diagnostic(&doctor_diags, DiagnosticCode::RealmUnavailable);
    let (runs, diagnostics) = setup.two_applies(&unanswered, &setup.processes);
    assert_ended_by_absence(&runs, &setup.binding_dir());
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// A GUI socket that refuses while its process still runs shows nothing gone:
/// the records are kept, and reported as history.
#[test]
fn a_refusing_gui_socket_whose_process_runs_is_kept() {
    let setup = Setup::bound_at(&format!("gui-sock-{}", std::process::id()));
    setup.stop_listening();
    setup.processes.set(Presence::Unseen);
    let (runs, diagnostics) = setup.two_applies(&StubPanes::unanswered(), &setup.processes);
    for details in &runs {
        assert_sweep_actions(details, "absence", &[]);
    }
    assert_eq!(end_reason(&setup.binding_dir()), None);
    assert_eq!(
        diagnostic_codes(&diagnostics),
        ["socket_refused", "socket_refused"]
    );
}

/// A mux socket that refuses, with nothing to show its server gone: every
/// record is kept, and doctor and sweep report it once as history and stay
/// complete.
#[test]
fn a_refusing_mux_socket_is_kept_as_history() {
    let setup = Setup::bound();
    let address = setup.address();
    setup.stop_listening();
    for presence in NON_ABSENT {
        setup.processes.set(presence);
        let (runs, _) = setup.two_applies(&StubPanes::unanswered(), &setup.processes);
        assert_unended_with_no_absence(&runs, &setup.binding_dir(), &setup.pane_dir());
    }
    setup.for_each_maintenance_cli("exit 3", "socket_refused", |_, _, refused| {
        assert_eq!(refused.len(), 1);
        assert_eq!(
            refused[0]["context"]["incarnations"][0]["incarnation_id"],
            json!(address.incarnation_id)
        );
    });
    assert_eq!(end_reason(&setup.binding_dir()), None);
}

/// A tab-order file naming a pane whose mux did not answer is kept, and its
/// fate is undecided, so sweep is incomplete, as it is for a binding.
#[test]
fn a_tab_order_pane_whose_mux_does_not_answer_leaves_sweep_incomplete() {
    let setup = Setup::new();
    setup.claim();
    let path = write_tab_order(&setup.root(), 5, &[&setup.v2_marker("42")]);
    for arguments in [&["sweep", "--json"][..], &["sweep", "--apply", "--json"]] {
        let (code, response) = setup.cli_outside_with_script("exit 3", arguments);
        assert_eq!(code, Some(1), "{arguments:?}: {response}");
        assert_eq!(response["complete"], false, "{arguments:?}: {response}");
        assert!(path.exists());
    }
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

/// A missing `gui-sock-<pid>` socket whose GUI process has exited: the GUI's
/// local panes ended with it, so the pane is absent, and the binding ends
/// after two sightings although the process listing could not read every
/// process.
#[test]
fn a_gone_gui_socket_whose_process_exited_is_reclaimed() {
    let setup = Setup::bound_at(&format!("gui-sock-{}", exited_pid()));
    setup.remove_socket();
    setup.processes.set(Presence::Unseen);
    let (runs, diagnostics) = setup.two_applies(&setup.panes, &setup.processes);
    assert_ended_by_absence(&runs, &setup.binding_dir());
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// The same name with a process that still runs proves nothing: the GUI may
/// still run with its socket removed.
#[test]
fn a_gone_gui_socket_whose_process_runs_is_kept() {
    let setup = Setup::bound_at(&format!("gui-sock-{}", std::process::id()));
    setup.remove_socket();
    setup.processes.set(Presence::Unseen);
    let (runs, diagnostics) = setup.two_applies(&setup.panes, &setup.processes);
    assert_unended_with_no_absence(&runs, &setup.binding_dir(), &setup.pane_dir());
    assert_diagnostic(&diagnostics, DiagnosticCode::SocketGone);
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

/// A mux whose socket carries the incarnation and does not answer leaves its
/// panes unknown: doctor and sweep both say so and exit 1.
#[test]
fn a_mux_that_does_not_answer_leaves_doctor_and_sweep_incomplete() {
    let setup = Setup::bound();
    for arguments in [&["doctor", "--json"][..], &["sweep", "--json"]] {
        let (code, response) = setup.cli_outside_with_script("exit 3", arguments);
        assert_eq!(code, Some(1), "{arguments:?}: {response}");
        assert_json_subset(
            &response,
            &json!({"complete": false, "status": "unavailable"}),
        );
    }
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

/// Inspect agrees with bindings about a server shown to have exited: the
/// scope matches and the pane is absent.
#[test]
fn inspect_reads_a_pane_of_an_exited_server_as_absent() {
    let setup = Setup::bound_at(&format!("gui-sock-{}", exited_pid()));
    setup.stop_listening();
    let facts =
        setup.inspect_with_panes(&setup.claude_scope("session-a"), &StubPanes::unanswered());
    assert_eq!(facts.scope_relation, ScopeRelation::Matched);
    assert_eq!(facts.pane_presence, PanePresence::VerifiedAbsent);
    assert!(facts.diagnostics.is_empty(), "{:?}", facts.diagnostics);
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

/// A refusing socket is read as a gone one is: when the process listing read
/// every process and none carries the pane, the pane is absent, and two
/// applies end its binding.
#[test]
fn a_refusing_socket_with_no_process_left_on_the_pane_is_reclaimed() {
    let setup = Setup::bound();
    setup.stop_listening();
    setup.processes.set(Presence::Absent);
    let (runs, diagnostics) = setup.two_applies(&StubPanes::unanswered(), &setup.processes);
    assert_ended_by_absence(&runs, &setup.binding_dir());
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// `inspect` answers a scope whose socket refuses as it answers one whose
/// socket is gone or replaced: the scope is unavailable, and the scope facet
/// says why.
#[test]
fn inspect_answers_a_refusing_scope_as_a_gone_one() {
    let setup = Setup::bound();
    setup.stop_listening();
    let facts =
        setup.inspect_with_panes(&setup.claude_scope("session-a"), &StubPanes::unanswered());
    assert_eq!(facts.scope_relation, ScopeRelation::Unavailable);
    assert_eq!(diagnostic_codes(&facts.diagnostics), ["socket_refused"]);
    assert_eq!(
        facts.diagnostics[0].context.get("facet"),
        Some(&json!("scope"))
    );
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

/// A `WEZTERM_ATTENTION_DIR` that is not UTF-8 names no root this command can
/// use, and is refused as a relative one is, rather than ignored in favour of
/// the default root.
#[test]
fn a_state_directory_that_is_not_utf8_is_refused() {
    let setup = Setup::new();
    let refused = run_bindings_env(&setup, &[("WEZTERM_ATTENTION_DIR", b"/tmp/state-\xe9")]);
    let relative = run_bindings_env(&setup, &[("WEZTERM_ATTENTION_DIR", b"relative")]);
    assert_eq!(refused.0, relative.0);
    assert_eq!(refused.1[0]["code"], relative.1[0]["code"]);
    assert_json_subset(
        &refused.1[0],
        &json!({"code": "record_invalid", "message": "WEZTERM_ATTENTION_DIR is not UTF-8"}),
    );
}

/// An `XDG_STATE_HOME` that is not UTF-8 is refused the same way when it is
/// what decides the root, rather than skipped for the root under `HOME`,
/// which the plugin would not read. A `WEZTERM_ATTENTION_DIR` that decides
/// the root makes it irrelevant.
#[test]
fn a_state_home_that_is_not_utf8_is_refused_where_it_decides_the_root() {
    let setup = Setup::new();
    let not_utf8 = b"/tmp/state-\xe9";
    let refused = run_bindings_env(&setup, &[("XDG_STATE_HOME", not_utf8)]);
    assert_eq!(refused.0, Some(1), "{refused:?}");
    assert_json_subset(
        &refused.1[0],
        &json!({"code": "record_invalid", "message": "XDG_STATE_HOME is not UTF-8"}),
    );
    let decided = run_bindings_env(
        &setup,
        &[
            ("XDG_STATE_HOME", not_utf8),
            (
                "WEZTERM_ATTENTION_DIR",
                setup.env["WEZTERM_ATTENTION_DIR"].as_bytes(),
            ),
        ],
    );
    assert_eq!(decided.0, Some(0), "{decided:?}");
}

/// A relative `XDG_STATE_HOME` never decides the root, since the XDG spec
/// says to ignore it, so one that is also not UTF-8 is ignored as a relative
/// one that is UTF-8 is, and the root under `HOME` answers.
#[test]
fn a_relative_state_home_that_is_not_utf8_is_ignored() {
    let setup = Setup::new();
    let not_utf8 = run_bindings_env(&setup, &[("XDG_STATE_HOME", b"state-\xe9")]);
    let relative = run_bindings_env(&setup, &[("XDG_STATE_HOME", b"state-e")]);
    assert_eq!(not_utf8.0, Some(0), "{not_utf8:?}");
    assert_eq!(not_utf8, relative);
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
            assert_ended_by_absence(&runs, &setup.binding_dir());
        } else {
            for run in &runs {
                assert_no_sweep_action(run, "absence", "end");
            }
            assert_eq!(end_reason(&setup.binding_dir()), None);
        }
    }
}
