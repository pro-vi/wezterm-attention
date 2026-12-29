//! The agent process a binding's lead hooks proved, which the writer keeps in
//! the binding's `host.json` and `inspect` reports in its `host` facet after
//! checking it again.

use super::self_claim::{
    apply_as, binding_dir, change_boot_session, launch_of, reuse_agent_pid, start, start_agent,
    stored_claim,
};
use super::*;
use wezterm_attention::host::HostCheckPorts;
use wezterm_attention::query::{
    BindingFilter, BindingHealth, PaneFacts, PaneScope, ReaderConfidence,
    read_bindings_for_socket_timed, read_bindings_timed, read_pane_facts_checking_host,
};
use wezterm_attention::records::FileRecords;

const SESSION: &str = "s";
/// A second agent in the pane, and the hook it runs.
const SECOND_AGENT: i32 = 4100;
const SECOND_HOOK: i32 = 5100;
/// The agent of a session resumed in another pane.
const RESUMED_AGENT: i32 = 4200;

/// A pane its shell claimed, where `provider` started session "s" from a hook
/// that names its agent.
fn shell_session(provider: &str) -> Setup {
    let setup = Setup::claimed();
    let res = apply_named(&setup, &start(provider, SESSION), 200);
    assert_eq!(res.disposition, "applied", "{provider}: {res:?}");
    setup
}

fn apply_named(
    setup: &Setup,
    ev: &ProviderEvent,
    at: u64,
) -> wezterm_attention::lifecycle::LifecycleResult {
    apply_as(setup, &setup.naming(AGENT_PID), ev, &ns20(at))
}

fn codex_tool(call: Option<&str>) -> ProviderEvent {
    let patch = match call {
        Some(id) => json!({"tool_name": "shell", "tool_use_id": id}),
        None => json!({"tool_name": "shell"}),
    };
    event("codex", "PreToolUse", SESSION, patch)
}

fn codex_prompt() -> ProviderEvent {
    event(
        "codex",
        "UserPromptSubmit",
        SESSION,
        json!({"prompt": "go"}),
    )
}

pub(super) fn launch(setup: &Setup) -> String {
    launch_of(&stored_claim(setup).expect("the pane's claim"))
}

fn host_path(setup: &Setup, provider: &str) -> PathBuf {
    binding_dir(setup, provider, SESSION, &launch(setup)).join("host.json")
}

fn stored_host(setup: &Setup, provider: &str) -> Option<String> {
    fs::read_to_string(host_path(setup, provider)).ok()
}

fn scope(setup: &Setup, binding: &str) -> PaneScope {
    PaneScope::new(
        pane_address(&setup.env).unwrap().0,
        launch(setup),
        Some(binding.into()),
    )
    .unwrap()
}

/// The `host` facet `inspect` gives for the binding `binding`, checking the
/// terminal fingerprint with `tty`.
pub(super) fn facts_with(setup: &Setup, binding: &str, tty: &dyn TtyWriter) -> PaneFacts {
    let ports = HostCheckPorts {
        processes: &setup.processes,
        tty,
    };
    read_pane_facts_checking_host(
        &setup.state_root(),
        &scope(setup, binding),
        &FileRecords,
        &setup.clock,
        Some(&setup.panes),
        None,
        Some(&ports),
    )
    .expect("inspect answers")
}

fn facet_with(setup: &Setup, binding: &str, tty: &dyn TtyWriter) -> Value {
    serde_json::to_value(facts_with(setup, binding, tty).host).expect("facet JSON")
}

fn session_binding(setup: &Setup, provider: &str) -> String {
    binding_id(provider, SESSION, &launch(setup))
}

/// The `host` facet `inspect` gives for session "s" of `provider`.
fn facet(setup: &Setup, provider: &str) -> Value {
    facet_with(setup, &session_binding(setup, provider), &setup.tty)
}

#[track_caller]
fn assert_refused(facet: &Value, avail: &str, reason: &str, label: &str) {
    assert_eq!(facet["availability"], avail, "{label}: {facet}");
    assert_eq!(facet["reason"], reason, "{label}: {facet}");
    assert!(facet.get("record").is_none(), "{label}: {facet}");
}

#[test]
fn a_shell_claimed_agent_that_names_itself_is_recorded_and_checked_as_the_host() {
    let setup = shell_session("codex");
    let agent = setup.processes.facts(AGENT_PID);
    assert_eq!(
        facet(&setup, "codex"),
        json!({
            "availability": "available",
            "checked_at_unix_ns": "00000000012345678900",
            "record": {
                "pid": AGENT_PID,
                "start": {"seconds": agent.start.seconds.to_string(), "microseconds": agent.start.microseconds},
                "boot_session_id": BOOT_SESSION,
                "terminal": {"path": setup.tty.path, "device": PANE_TTY_DEVICE.to_string(), "fingerprint": setup.tty.fingerprint},
                "admitted": {"source_event": "SessionStart", "written_at_unix_ns": "00000000012345678900"},
                "foreground": true,
            },
        })
    );
    let stored = json_record(&host_path(&setup, "codex"));
    assert_fields(
        &stored,
        json!({"kind": "host", "owner_pid": AGENT_PID.to_string()}),
    );
    assert!(stored.get("contested_at_unix_ns").is_none());

    // The host's process group is a fact read at the check, not a stored one.
    setup
        .processes
        .change(AGENT_PID, |a| a.terminal_foreground_group = SHELL_PID);
    assert_eq!(facet(&setup, "codex")["record"]["foreground"], false);
}

#[test]
fn an_agent_s_own_claim_records_its_owner_as_the_host() {
    for provider in ["claude", "codex", "pi"] {
        let setup = Setup::new();
        let res = apply_as(
            &setup,
            &setup.agent_env(),
            &start(provider, SESSION),
            &ns20(200),
        );
        assert_eq!(res.disposition, "applied", "{provider}: {res:?}");
        let claim = stored_claim(&setup).expect("the agent claimed the pane");
        let num = |k: &str| claim[k].as_str().unwrap().parse::<u64>().unwrap();
        assert_fields(
            &facet(&setup, provider),
            json!({
                "availability": "available",
                "record": {
                    "pid": num("owner_pid"),
                    "start": {"seconds": claim["owner_started_sec"], "microseconds": num("owner_started_usec")},
                    "boot_session_id": claim["owner_boot_session_id"],
                    "terminal": {"path": claim["tty_path"], "fingerprint": claim["tty_fingerprint"]},
                },
            }),
        );
    }
}

#[test]
fn a_hook_that_proves_the_same_host_or_names_none_rewrites_nothing() {
    let mut setup = shell_session("codex");
    let before = stored_host(&setup, "codex").expect("host.json");
    setup.clock.unix = "00000000099999999900";
    let (prompt, tool, named) = (
        codex_prompt(),
        codex_tool(Some("call-1")),
        setup.naming(AGENT_PID),
    );
    for (env, ev, at) in [
        (&named, &prompt, 300),
        (&named, &tool, 400),
        (&setup.env, &prompt, 500),
        (&setup.env, &tool, 600),
    ] {
        // A second prompt in a row repeats the badge, which is skipped.
        let r = apply_as(&setup, env, ev, &ns20(at));
        assert!(
            matches!(r.disposition.as_str(), "applied" | "skipped"),
            "{r:?}"
        );
        assert!(r.diagnostic.is_none(), "{r:?}");
    }
    assert_eq!(
        stored_host(&setup, "codex").as_deref(),
        Some(before.as_str())
    );
    assert_eq!(
        facet(&setup, "codex")["record"]["admitted"],
        json!({"source_event": "SessionStart", "written_at_unix_ns": "00000000012345678900"})
    );
}

#[test]
fn a_hook_that_names_no_agent_records_no_host() {
    let setup = Setup::claimed();
    setup.apply_at(&start("codex", SESSION), 200);
    assert!(stored_host(&setup, "codex").is_none());
    assert_refused(
        &facet(&setup, "codex"),
        "absent",
        "none_recorded",
        "unnamed",
    );
}

#[test]
fn a_sub_agent_s_hook_records_no_host() {
    let setup = shell_session("claude");
    fs::remove_file(host_path(&setup, "claude")).unwrap();
    let patch = json!({"agent_id": "child-a", "agent_type": "Explore", "tool_name": "Bash"});
    let child = event("claude", "PreToolUse", SESSION, patch);
    assert_eq!(apply_named(&setup, &child, 300).disposition, "applied");
    assert!(stored_host(&setup, "claude").is_none());
}

/// Put a second agent in the pane, on its terminal, running the hook that
/// reads the process table now, and give the environment its hooks run in.
pub(super) fn second_agent(setup: &Setup) -> BTreeMap<String, String> {
    let mut env = start_agent(setup, SECOND_AGENT, SECOND_HOOK);
    env.insert(
        "WEZTERM_ATTENTION_LAUNCH_ID".into(),
        setup.launch_id().to_owned(),
    );
    env
}

#[test]
fn a_second_live_agent_contests_the_host_until_the_first_is_gone() {
    let setup = shell_session("codex");
    let env = second_agent(&setup);
    let tool = codex_tool(Some("call-1"));
    assert_eq!(
        apply_as(&setup, &env, &tool, &ns20(300)).disposition,
        "applied"
    );
    assert_fields(
        &json_record(&host_path(&setup, "codex")),
        json!({"owner_pid": AGENT_PID.to_string(), "contested_at_unix_ns": "00000000012345678900"}),
    );
    assert_refused(
        &facet(&setup, "codex"),
        "unavailable",
        "host_contested",
        "both",
    );

    // A further proof by either process leaves the record contested.
    let before = stored_host(&setup, "codex");
    apply_as(&setup, &env, &tool, &ns20(400));
    *setup.processes.own.lock().unwrap() = HOOK_PID;
    apply_named(&setup, &tool, 500);
    assert_eq!(stored_host(&setup, "codex"), before);

    // Once the first has exited, the record no longer names a live host, and
    // the next proof replaces it.
    setup.processes.set(AGENT_PID, ProcessRead::Gone);
    assert_refused(
        &facet(&setup, "codex"),
        "unavailable",
        "host_exited",
        "exited",
    );
    *setup.processes.own.lock().unwrap() = SECOND_HOOK;
    apply_as(&setup, &env, &tool, &ns20(600));
    let replaced = json_record(&host_path(&setup, "codex"));
    assert_eq!(replaced["owner_pid"], SECOND_AGENT.to_string());
    assert!(replaced.get("contested_at_unix_ns").is_none());
    assert_fields(
        &facet(&setup, "codex"),
        json!({"availability": "available", "record": {"pid": SECOND_AGENT, "admitted": {"source_event": "PreToolUse"}}}),
    );
}

#[test]
fn a_hook_from_a_process_off_the_pane_terminal_leaves_the_host_as_it_is() {
    let setup = shell_session("codex");
    let before = stored_host(&setup, "codex");
    let env = second_agent(&setup);
    // A helper the agent started on a terminal of its own, as an
    // `app-server --stdio` child or a nested multiplexer has.
    let other_tty = ControllingTerminal::Device(PANE_TTY_DEVICE + 7);
    setup.processes.set_terminal(SECOND_AGENT, other_tty);
    assert_diag(
        &apply_as(&setup, &env, &codex_tool(None), &ns20(300)),
        "ignored",
        "unsafe_tty",
    );
    assert_eq!(stored_host(&setup, "codex"), before);
    *setup.processes.own.lock().unwrap() = HOOK_PID;
    assert_eq!(facet(&setup, "codex")["record"]["pid"], AGENT_PID);
}

/// A pid is looked up only in the namespace it was recorded in, so an agent
/// seen from another one has neither exited nor been replaced.
#[test]
fn a_host_of_another_pid_namespace_is_not_checked() {
    use ProcessRead::{Found, Gone};
    let setup = Setup::claimed();
    let set_namespace = |id| *setup.processes.pid_namespace.lock().unwrap() = Some(id);
    set_namespace(1);
    let res = apply_named(&setup, &start("codex", SESSION), 200);
    assert_eq!(res.disposition, "applied", "{res:?}");
    assert_eq!(facet(&setup, "codex")["availability"], "available");
    let agent = setup.processes.facts(AGENT_PID);
    let mut stranger = agent.clone();
    stranger.start.seconds += 1;
    for (label, read, reason) in [
        ("no such pid", Gone, "host_exited"),
        ("another process", Found(stranger), "host_replaced"),
    ] {
        setup.processes.set(AGENT_PID, read);
        set_namespace(2);
        let seen = facet(&setup, "codex");
        assert_refused(&seen, "unavailable", "probe_unavailable", label);
        set_namespace(1);
        assert_refused(&facet(&setup, "codex"), "unavailable", reason, label);
    }
}

#[test]
fn inspect_refuses_a_recorded_host_that_no_longer_holds() {
    fn check(label: &str, avail: &str, reason: &str, arrange: impl FnOnce(&Setup)) {
        let setup = shell_session("codex");
        let before = stored_host(&setup, "codex");
        arrange(&setup);
        let f = facet(&setup, "codex");
        assert_refused(&f, avail, reason, label);
        assert_eq!(f["checked_at_unix_ns"], "00000000012345678900", "{label}");
        assert_eq!(stored_host(&setup, "codex"), before, "{label}: read wrote");
    }
    fn unavail(label: &str, reason: &str, arrange: impl FnOnce(&Setup)) {
        check(label, "unavailable", reason, arrange);
    }
    let term = |l, r, t| unavail(l, r, |s| s.processes.set_terminal(AGENT_PID, t));
    use ControllingTerminal as T;
    use ProcessRead as R;
    const OTHER: u64 = PANE_TTY_DEVICE + 7;
    unavail("exited", "host_exited", |s| {
        s.processes.set(AGENT_PID, R::Gone)
    });
    unavail("zombie", "host_exited", |s| {
        s.processes.change(AGENT_PID, |h| h.zombie = true)
    });
    unavail("reused", "host_replaced", reuse_agent_pid);
    unavail("other uid", "host_replaced", |s| {
        s.processes.change(AGENT_PID, |h| h.uid = 0)
    });
    unavail("rebooted", "boot_changed", change_boot_session);
    unavail("no boot", "probe_unavailable", |s| {
        *s.processes.boot.lock().unwrap() = None
    });
    unavail("host err", "probe_unavailable", |s| {
        s.processes.set(AGENT_PID, R::Unknown)
    });
    unavail("hook err", "probe_unavailable", |s| {
        s.processes.set(HOOK_PID, R::Unknown)
    });
    term("other tty", "terminal_changed", T::Device(OTHER));
    term("no tty", "terminal_changed", T::Absent);
    term("unknown tty", "probe_unavailable", T::Unknown);
    unavail("path changed", "terminal_changed", |s| {
        s.processes
            .devices
            .lock()
            .unwrap()
            .insert(s.tty.path.clone(), OTHER);
    });
    unavail("path gone", "terminal_changed", |s| {
        s.processes.devices.lock().unwrap().clear()
    });
    check("unsupported", "unsupported", "platform_unsupported", |s| {
        *s.processes.supported.lock().unwrap() = false
    });

    // The terminal at the recorded path is another device node with the
    // same number.
    let setup = shell_session("codex");
    let mut other = FakeTty::new();
    other.fingerprint = "e".repeat(64);
    let f = facet_with(&setup, &session_binding(&setup, "codex"), &other);
    assert_refused(&f, "unavailable", "terminal_changed", "fingerprint");
}

#[test]
fn inspect_vouches_for_no_host_outside_a_live_matched_binding() {
    // Without a way to read the process table, nothing can be checked.
    let setup = shell_session("codex");
    let sc = scope(&setup, &session_binding(&setup, "codex"));
    let host = json!(setup.pane_facts(&sc).host);
    assert_refused(&host, "unavailable", "probe_unavailable", "no reader");

    // A scope naming another binding than the launch's current one.
    let other = binding_id("codex", "other", &launch(&setup));
    let host = facet_with(&setup, &other, &setup.tty);
    assert_refused(&host, "unavailable", "scope_not_matched", "other");
    assert!(host.get("checked_at_unix_ns").is_none());

    // An ended binding.
    let setup = shell_session("claude");
    let end = event("claude", "SessionEnd", SESSION, json!({"reason": "other"}));
    apply_named(&setup, &end, 300);
    assert_refused(
        &facet(&setup, "claude"),
        "unavailable",
        "binding_ended",
        "end",
    );
}

#[test]
fn an_invalid_host_record_is_refused_and_recorded_again_by_the_next_proof() {
    let check = |label: &str, spoil: fn(&mut Value)| {
        let setup = shell_session("codex");
        let path = host_path(&setup, "codex");
        let mut record = json_record(&path);
        spoil(&mut record);
        write_json_bytes(&path, &record);
        assert_refused(&facet(&setup, "codex"), "invalid", "record_invalid", label);
        let res = apply_named(&setup, &codex_prompt(), 300);
        assert_diag(&res, "applied", "record_invalid");
        assert_eq!(res.diagnostic.unwrap().context["facet"], "host", "{label}");
        assert_fields(
            &facet(&setup, "codex"),
            json!({"availability": "available", "record": {"admitted": {"source_event": "UserPromptSubmit"}}}),
        );
        assert_quarantined(&path, None);
    };
    check("not a host record", |r| *r = json!({"kind": "host"}));
    check("a pid no process has", |r| r["owner_pid"] = json!("0"));
}

/// An agent that exits without running its session-end hook, as Codex 0.170.0
/// does on SIGTERM, leaves its binding active in a pane whose shell still
/// runs. When its session is held at another pane address too, a binding whose
/// recorded agent is proven gone does not conflict and reads unconfirmed, in
/// `bindings`, `bindings --socket` and `inspect` alike, so a reader resumes
/// the session only where it may still run.
#[test]
fn a_binding_whose_agent_is_gone_yields_its_session_to_another_pane() {
    let setup = shell_session("codex");
    let root = setup.state_root();
    let (mut resumed, _) = pane_address(&setup.env).expect("address");
    resumed.pane_id = "99".to_owned();
    let r_launch = "00000000-0000-4000-8000-000000000702";
    let r_binding = binding_id("codex", SESSION, r_launch);
    let bdir = launch_dir(&root, &resumed, r_launch)
        .join("bindings")
        .join(&r_binding);
    let record = json!({
        "kind": "binding", "schema": 3, "address": resumed, "launch_id": r_launch,
        "binding_id": r_binding, "event_id": Uuid::new_v4().to_string(),
        "provider": "codex", "provider_session_id": SESSION, "start_source": "resume",
        "observed_mono_ns": ns20(300), "written_at_unix_ns": "00000000001000000000", "writer_version": "1.0.0"
    });
    atomic_replace(&bdir.join("binding.json"), &record).unwrap();
    let (entry_path, entry) =
        wezterm_attention::records::binding_session_entry(&root, &record).unwrap();
    atomic_replace(&entry_path, &entry).unwrap();
    // The resumed pane's agent, recorded as pane 42's was.
    let mut host = json_record(&host_path(&setup, "codex"));
    let pid_str = RESUMED_AGENT.to_string();
    let patch = json!({"address": resumed, "launch_id": r_launch, "binding_id": r_binding, "owner_pid": pid_str, "owner_started_usec": pid_str});
    host.as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    atomic_replace(&bdir.join("host.json"), &host).unwrap();
    let running = |pid| {
        ProcessRead::Found(process_facts(
            pid,
            SHELL_PID,
            ControllingTerminal::Device(PANE_TTY_DEVICE),
        ))
    };
    setup.processes.set(RESUMED_AGENT, running(RESUMED_AGENT));
    let row = |id: &str| PaneRow {
        pane_id: id.into(),
        tty_name: Some(setup.tty.path.clone()),
    };
    setup.panes.set(Some(vec![row("42"), row("99")]));

    // Pane 42's row in each answer, `inspect`'s own row included, and whether
    // each `bindings` answer reported the conflict.
    let first = session_binding(&setup, "codex");
    let expect = |label: &str, row: (BindingHealth, ReaderConfidence), reported: bool| {
        let p = Some(&setup.panes as &dyn PaneLister);
        let pr = Some(&setup.processes as &dyn ProcessInspector);
        let realm = read_bindings_timed(&root, &BindingFilter::default(), p, None, pr).unwrap();
        let sock = &setup.env["WEZTERM_UNIX_SOCKET"];
        let (_, s_rows, s_diags, _) =
            read_bindings_for_socket_timed(&root, sock, None, p, None, pr).unwrap();
        let found = [&realm.diagnostics, &s_diags]
            .map(|d| d.iter().any(|i| i.code == DiagnosticCode::BindingConflict));
        let mut rows: Vec<_> = realm
            .rows
            .iter()
            .chain(&s_rows)
            .filter(|r| r.binding_id == first)
            .map(|r| (r.binding_health, r.reader_confidence))
            .collect();
        let facts = facts_with(&setup, &first, &setup.tty);
        let nested = facts.binding.expect("inspect's binding row");
        rows.extend([
            (facts.binding_health, facts.reader_confidence),
            (nested.binding_health, nested.reader_confidence),
        ]);
        assert_eq!(rows, [row; 4], "{label}");
        assert_eq!(found, [reported; 2], "{label}");
    };
    use BindingHealth::{Conflicted, Valid};
    use ReaderConfidence::{Confirmed, Unconfirmed};

    expect("both agents run", (Conflicted, Confirmed), true);
    let agent = running(AGENT_PID);
    setup.processes.set(AGENT_PID, ProcessRead::Gone);
    expect("pane 42's agent is gone", (Valid, Unconfirmed), false);
    setup.processes.set(AGENT_PID, agent);
    setup.processes.set(RESUMED_AGENT, ProcessRead::Gone);
    expect("pane 99's agent is gone", (Valid, Confirmed), false);
    setup.processes.set(AGENT_PID, ProcessRead::Gone);
    expect("both agents are gone", (Valid, Unconfirmed), false);
}

/// A real agent in a real pane: a shell made the session leader of a fresh
/// pseudo-terminal, a mux socket and a `wezterm` that lists that terminal as
/// pane 42, so the writer and `inspect` read the kernel's own process table.
pub(super) mod real_processes {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::time::Instant;

    pub(in super::super) struct Pane {
        scratch: Scratch,
        _socket: UnixListener,
        master: i32,
        slave: i32,
        tty_path: String,
        shell: Option<std::process::Child>,
    }

    impl Drop for Pane {
        fn drop(&mut self) {
            // The shell leads the process group of everything it started.
            if let Some(shell) = &mut self.shell {
                unsafe { libc::killpg(i32::try_from(shell.id()).unwrap(), libc::SIGKILL) };
                let _ = shell.wait();
            }
            unsafe {
                libc::close(self.slave);
                libc::close(self.master);
            }
        }
    }

    /// Read whatever reaches the terminal, as the mux does: a session leader
    /// that exits waits until its terminal's output has been read, and the
    /// claim's publication is written there.
    fn drain(master: i32) {
        let reader = unsafe { libc::dup(master) };
        thread::spawn(move || {
            let mut buf = [0_u8; 4096];
            while unsafe { libc::read(reader, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
            unsafe { libc::close(reader) };
        });
    }

    impl Pane {
        pub(in super::super) fn new() -> Self {
            let scratch = Scratch::new();
            let socket = UnixListener::bind(scratch.0.join("mux.sock")).expect("bind socket");
            let (master, slave) = crate::pty::open_pty();
            drain(master);
            let tty_path = wezterm_attention::wezterm::tty_path_from_fd(slave).expect("tty path");
            let panes = json!([{"pane_id": 42, "tty_name": tty_path}]);
            write_script(
                &scratch.0.join("wezterm"),
                &format!("printf '%s\\n' '{panes}'"),
            );
            let body = payload(
                "codex",
                "SessionStart",
                "real",
                json!({"source": "startup"}),
            );
            write_json_bytes(&scratch.0.join("payload.json"), &body);
            // The agent runs its hook as Codex does: a shell it starts runs
            // the registered command, which hands the agent's pid on.
            fs::write(
                scratch.0.join("agent.sh"),
                concat!(
                    "sh -c 'WEZTERM_ATTENTION_HOST_PID=$PPID exec \"$ATTENTION\" ",
                    "hooks event codex SessionStart --strict --debug' ",
                    "< \"$OUT/payload.json\" > \"$OUT/start.out\" 2> \"$OUT/start.err\"\n",
                    "echo $? > \"$OUT/start.status\"\n",
                    "echo $$ > \"$OUT/agent.tmp\" && mv \"$OUT/agent.tmp\" \"$OUT/agent.pid\"\n",
                    "sleep 60\n",
                ),
            )
            .unwrap();
            Self {
                scratch,
                _socket: socket,
                master,
                slave,
                tty_path,
                shell: None,
            }
        }

        /// The scratch directory the pane's scripts and records live in.
        pub(in super::super) fn dir(&self) -> &Path {
            &self.scratch.0
        }

        pub(in super::super) fn env(&self) -> Vec<(String, String)> {
            let d = self.scratch.0.display().to_string();
            [
                ("HOME", d.clone()),
                ("OUT", d.clone()),
                ("PATH", format!("{d}:/usr/bin:/bin")),
                ("WEZTERM_ATTENTION_DIR", format!("{d}/state")),
                ("WEZTERM_UNIX_SOCKET", format!("{d}/mux.sock")),
                ("WEZTERM_PANE", "42".into()),
                ("ATTENTION", env!("CARGO_BIN_EXE_attention").into()),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect()
        }

        /// The terminal the mux lists for the pane.
        #[cfg(target_os = "linux")]
        pub(in super::super) fn tty_path(&self) -> &str {
            &self.tty_path
        }

        #[cfg(target_os = "linux")]
        pub(in super::super) fn slave(&self) -> i32 {
            self.slave
        }

        /// Start the pane's shell running `script` on the terminal, as its
        /// controlling terminal.
        pub(in super::super) fn start_shell(&mut self, script: &str, launch: Option<&str>) {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]).env_clear().envs(self.env());
            if let Some(launch) = launch {
                cmd.env("WEZTERM_ATTENTION_LAUNCH_ID", launch);
            }
            let stdio = || unsafe { Stdio::from(fs::File::from_raw_fd(libc::dup(self.slave))) };
            cmd.stdin(stdio()).stdout(stdio()).stderr(stdio());
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            self.shell = Some(cmd.spawn().expect("start the pane's shell"));
        }

        /// The agent's pid, once its hook has run.
        pub(in super::super) fn agent(&self) -> i32 {
            let path = self.scratch.0.join("agent.pid");
            let read = |n: &str| {
                fs::read_to_string(self.scratch.0.join(n))
                    .unwrap_or_else(|_| format!("({n} absent)"))
            };
            let deadline = Instant::now() + Duration::from_secs(30);
            while !path.exists() {
                assert!(
                    Instant::now() < deadline,
                    "agent never ran hook: claim {} {} start {}",
                    read("claim.out"),
                    read("claim.err"),
                    read("start.err")
                );
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                read("start.status").trim(),
                "0",
                "hook failed: {}",
                read("start.err")
            );
            read("agent.pid").trim().parse().expect("agent pid")
        }

        fn inspect(&self) -> Value {
            let claim = self.claim();
            let launch = claim["launch_id"].as_str().unwrap();
            let scope = json!({"address": claim["address"], "launch_id": launch, "binding_id": binding_id("codex", "real", launch)});
            let out = run_with_json(
                Command::new(env!("CARGO_BIN_EXE_attention"))
                    .args(["inspect", "--scope", "-", "--json"])
                    .env_clear()
                    .envs(self.env()),
                &scope,
            );
            let env: Value =
                serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("inspect: {out:?}"));
            env["result"]["host"].clone()
        }

        /// The pane's claim, as the hook that made it stored it.
        pub(in super::super) fn claim(&self) -> Value {
            let env: BTreeMap<String, String> = self.env().into_iter().collect();
            let p = pane_dir(&state_root(&env).unwrap(), &pane_address(&env).unwrap().0);
            json_record(&p.join("claim.json"))
        }

        pub(in super::super) fn kill_shell(&mut self) {
            let mut shell = self.shell.take().expect("a shell runs");
            unsafe { libc::killpg(i32::try_from(shell.id()).unwrap(), libc::SIGKILL) };
            shell.wait().expect("reap the shell");
        }
    }

    /// The followers of the pane in `directory`: pid and process group.
    pub(in super::super) fn followers(directory: &Path) -> Vec<(i32, i32)> {
        let out = Command::new("/bin/ps")
            .args(["-axo", "pid=,pgid=,command="])
            .output()
            .unwrap();
        let needle = directory.to_string_lossy();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|r| r.contains("hooks follow-turn") && r.contains(&*needle))
            .filter_map(|r| {
                let mut f = r.split_whitespace();
                Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
            })
            .collect()
    }

    pub(in super::super) fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// What `ps` says of `pid`, independently of the reads under test.
    fn ps(pid: i32, field: &str) -> String {
        let out = Command::new("/bin/ps")
            .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn assert_host_lifecycle(mut pane: Pane, agent: i32) {
        let device = {
            use std::os::unix::fs::MetadataExt;
            u64::from(fs::metadata(&pane.tty_path).unwrap().rdev() as u32)
        };
        assert_fields(
            &pane.inspect(),
            json!({
                "availability": "available",
                "record": {
                    "pid": agent, "foreground": true,
                    "terminal": {"path": pane.tty_path, "device": device.to_string()},
                },
            }),
        );
        // The process the record names is the agent this test started, on
        // this terminal.
        assert_eq!(format!("/dev/{}", ps(agent, "tty")), pane.tty_path);
        pane.kill_shell();
        assert_fields(
            &pane.inspect(),
            json!({"availability": "unavailable", "reason": "host_exited"}),
        );
    }

    #[test]
    fn a_real_agent_started_by_the_pane_s_claiming_shell_is_its_binding_s_host() {
        let mut pane = Pane::new();
        let cmd = "\"$ATTENTION\" hooks claim --json > \"$OUT/claim.out\" 2> \"$OUT/claim.err\" && sh \"$OUT/agent.sh\"";
        pane.start_shell(cmd, Some("00000000-0000-4000-8000-000000000a01"));
        let agent = pane.agent();
        let shell = i32::try_from(pane.shell.as_ref().unwrap().id()).unwrap();
        assert_eq!(
            ps(agent, "ppid"),
            shell.to_string(),
            "the shell started the agent"
        );
        let claim = pane.claim();
        assert!(claim.get("owner_pid").is_none(), "a shell claim: {claim}");
        assert_host_lifecycle(pane, agent);
    }

    #[test]
    fn a_real_agent_that_claimed_the_pane_itself_is_its_binding_s_host() {
        let mut pane = Pane::new();
        pane.start_shell("sh \"$OUT/agent.sh\"", None);
        let agent = pane.agent();
        let claim = pane.claim();
        assert_eq!(claim["owner_pid"], agent.to_string(), "{claim}");
        assert_host_lifecycle(pane, agent);
    }
}
