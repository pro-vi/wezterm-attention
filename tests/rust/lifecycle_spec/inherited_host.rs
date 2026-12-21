//! An event that inherited a shell claim's launch id, from a hook that names
//! its agent process: that process must hold the terminal the claim was made
//! at.

use super::self_claim::{apply_as, every_action, interpose_helper_shell, records, refused, start};
use super::*;
use wezterm_attention::lifecycle::apply_provider_event_with_outcome;

/// The agent runs its sessions in a server it started with no terminal, the
/// way Codex's shared app-server runs: the hook and the process that runs it
/// both have none, and the environment is the one of the pane that started
/// the server.
fn detached_shell_session() -> Setup {
    let setup = Setup::claimed();
    setup
        .processes
        .set_terminal(AGENT_PID, ControllingTerminal::Absent);
    setup
}

#[test]
fn a_session_run_by_a_server_with_no_terminal_writes_and_binds_nothing() {
    let setup = detached_shell_session();
    let env = setup.naming(AGENT_PID);
    let before = records(&setup);
    for event in every_action() {
        let diag = refused(&setup, &env, &event);
        assert_eq!(
            diag.code,
            DiagnosticCode::SessionDetached,
            "{}: {diag:?}",
            event.source_event
        );
        for part in ["background", "--no-daemon"] {
            assert!(diag.message.contains(part), "{part}: {diag:?}");
        }
    }
    let result = apply_as(&setup, &env, &start("codex", "s"), &mono_ns(200));
    assert_eq!(result.disposition, "ignored");
    assert_eq!(
        result.diagnostic.expect("why").code,
        DiagnosticCode::SessionDetached
    );
    assert!(!setup.binding_dir("codex", "s").exists());
    assert_eq!(records(&setup), before);
}

#[test]
fn an_agent_on_another_terminal_or_one_that_cannot_be_read_writes_nothing() {
    use ControllingTerminal::{Device, Unknown};
    type SetupStep = fn(&Setup);
    let cases: [(&str, &str, SetupStep); _] = [
        ("nested terminal, as in tmux", "unsafe_tty", |s| {
            s.processes
                .set_terminal(AGENT_PID, Device(PANE_TTY_DEVICE + 7));
        }),
        ("hook on another terminal", "unsafe_tty", |s| {
            s.processes
                .set_terminal(HOOK_PID, Device(PANE_TTY_DEVICE + 7));
        }),
        ("unknown agent terminal", "probe_unavailable", |s| {
            s.processes.set_terminal(AGENT_PID, Unknown);
        }),
        ("unreadable agent", "self_claim_parent_unverified", |s| {
            s.processes.set(AGENT_PID, ProcessRead::Unknown);
        }),
        (
            "interposed parent",
            "self_claim_parent_unverified",
            interpose_helper_shell,
        ),
        ("claim terminal not a device", "unsafe_tty", |s| {
            s.processes.devices.lock().unwrap().clear();
        }),
    ];
    for (label, code, arrange) in cases {
        let setup = Setup::claimed();
        arrange(&setup);
        let env = setup.naming(AGENT_PID);
        let before = records(&setup);
        for ev in [start("codex", "s"), start("claude", "c"), start("pi", "p")] {
            let res = apply_as(&setup, &env, &ev, &mono_ns(900));
            assert_eq!(res.disposition, "ignored", "{label}");
            let diag = res.diagnostic.expect("a refusal says why");
            assert_eq!(diag.code.as_str(), code, "{label}: {diag:?}");
        }
        assert_eq!(records(&setup), before, "{label}");
    }
}

/// Start a session and send one tool event, both as `env`, and require both
/// to be written with their lifecycle facts.
fn assert_session_accepted(
    case: &str,
    setup: &Setup,
    env: &BTreeMap<String, String>,
    provider: &str,
) {
    let res = apply_as(setup, env, &start(provider, "s"), &mono_ns(200));
    assert_eq!(res.disposition, "applied", "{case}: {res:?}");
    let next = match provider {
        "pi" => event("pi", "bus", "s", json!({"state":"review"})),
        _ => event(
            provider,
            "PreToolUse",
            "s",
            json!({"tool_name":"shell","tool_use_id":"call-1"}),
        ),
    };
    let outcome = apply_provider_event_with_outcome(&next, env, &mono_ns(300), &setup.ports());
    let res = outcome.result.expect("event applies");
    assert_eq!(res.disposition, "applied", "{case}: {res:?}");
    assert!(res.diagnostic.is_none(), "{case}: {res:?}");
    let dir = setup.binding_dir(provider, "s");
    assert!(dir.join("binding.json").exists(), "{case}: binding written");
}

#[test]
fn inherited_launch_accepts_same_terminal_agents_and_unverified_fallbacks() {
    // Claude Code, and Codex run with `--no-daemon`, run the session in the
    // process on the pane's terminal and start each hook with no terminal.
    for provider in ["claude", "codex"] {
        let setup = Setup::claimed();
        assert_session_accepted(provider, &setup, &setup.naming(AGENT_PID), provider);
        let dir = setup.binding_dir(provider, "s");
        assert!(
            dir.join("lifecycle.json").exists(),
            "{provider}: lifecycle facts"
        );
    }
    // Pi starts the writer itself, as its direct child on the pane's terminal, naming its own pid.
    let pi = Setup::claimed();
    pi.processes
        .set_terminal(HOOK_PID, ControllingTerminal::Device(PANE_TTY_DEVICE));
    assert_session_accepted("pi own pid", &pi, &pi.naming(AGENT_PID), "pi");
    // Without host assertion, the server's parent is the pane's agent; accepted as the launch id says.
    let no_host = detached_shell_session();
    assert_session_accepted("no host assertion", &no_host, &no_host.env, "codex");
    // Where the process table cannot be read, the check is not made.
    let no_proc = detached_shell_session();
    *no_proc.processes.supported.lock().unwrap() = false;
    assert_session_accepted(
        "no process reads",
        &no_proc,
        &no_proc.naming(AGENT_PID),
        "codex",
    );
}
