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
fn a_session_run_by_a_server_with_no_terminal_writes_nothing_to_the_pane_it_inherited() {
    let setup = detached_shell_session();
    let env = setup.naming(AGENT_PID);
    let before = records(&setup);
    for event in every_action() {
        let diagnostic = refused(&setup, &env, &event);
        assert_eq!(
            diagnostic.code,
            DiagnosticCode::SessionDetached,
            "{}: {diagnostic:?}",
            event.source_event
        );
        for part in ["background", "--no-daemon"] {
            assert!(diagnostic.message.contains(part), "{part}: {diagnostic:?}");
        }
    }
    assert_eq!(records(&setup), before);
}

#[test]
fn a_session_start_from_a_server_with_no_terminal_binds_nothing() {
    let setup = detached_shell_session();
    let env = setup.naming(AGENT_PID);
    let result = apply_as(&setup, &env, &start("codex", "s"), "00000000000000000200");
    assert_eq!(result.disposition, "ignored");
    assert_eq!(
        result.diagnostic.expect("why").code,
        DiagnosticCode::SessionDetached
    );
    assert!(!setup.binding_dir("codex", "s").exists());
}

#[test]
fn an_agent_on_another_terminal_or_one_that_cannot_be_read_writes_nothing() {
    type Arrange = fn(&Setup);
    use ControllingTerminal::{Device, Unknown};
    let cases: [(&str, &str, Arrange); _] = [
        (
            "an agent inside a nested terminal, as in tmux",
            "unsafe_tty",
            |setup| {
                setup
                    .processes
                    .set_terminal(AGENT_PID, Device(PANE_TTY_DEVICE + 7))
            },
        ),
        ("a hook on another terminal", "unsafe_tty", |setup| {
            setup
                .processes
                .set_terminal(HOOK_PID, Device(PANE_TTY_DEVICE + 7))
        }),
        (
            "an agent whose terminal the kernel does not name",
            "probe_unavailable",
            |setup| setup.processes.set_terminal(AGENT_PID, Unknown),
        ),
        (
            "an agent that cannot be read",
            "self_claim_parent_unverified",
            |setup| setup.processes.set(AGENT_PID, ProcessRead::Unknown),
        ),
        (
            "a hook whose parent is not the agent it names",
            "self_claim_parent_unverified",
            interpose_helper_shell,
        ),
        (
            "a claim terminal that is no longer a terminal device",
            "unsafe_tty",
            |setup| setup.processes.devices.lock().unwrap().clear(),
        ),
    ];
    for (label, code, arrange) in cases {
        let setup = Setup::claimed();
        arrange(&setup);
        let env = setup.naming(AGENT_PID);
        let before = records(&setup);
        for event in [start("codex", "s"), start("claude", "c"), start("pi", "p")] {
            let result = apply_as(&setup, &env, &event, "00000000000000000900");
            assert_eq!(result.disposition, "ignored", "{label}");
            let diagnostic = result.diagnostic.expect("a refusal says why");
            assert_eq!(diagnostic.code.as_str(), code, "{label}: {diagnostic:?}");
        }
        assert_eq!(records(&setup), before, "{label}");
    }
}

/// Start a session and send one tool event, both as `env`, and require both
/// to be written with their lifecycle facts.
fn assert_session_accepted(setup: &Setup, env: &BTreeMap<String, String>, provider: &str) {
    let result = apply_as(setup, env, &start(provider, "s"), "00000000000000000200");
    assert_eq!(result.disposition, "applied", "{provider}: {result:?}");
    let next = match provider {
        "pi" => event("pi", "bus", "s", json!({"state":"review"})),
        _ => event(
            provider,
            "PreToolUse",
            "s",
            json!({"tool_name":"shell","tool_use_id":"call-1"}),
        ),
    };
    let outcome =
        apply_provider_event_with_outcome(&next, env, "00000000000000000300", &setup.ports());
    let result = outcome.result.expect("event applies");
    assert_eq!(result.disposition, "applied", "{provider}: {result:?}");
    assert!(result.diagnostic.is_none(), "{provider}: {result:?}");
    assert!(
        setup
            .binding_dir(provider, "s")
            .join("binding.json")
            .exists()
    );
}

#[test]
fn claude_and_codex_on_the_pane_terminal_are_accepted_with_the_hook_detached() {
    // Claude Code, and Codex run with `--no-daemon`, run the session in the
    // process on the pane's terminal and start each hook with no terminal.
    for provider in ["claude", "codex"] {
        let setup = Setup::claimed();
        assert_session_accepted(&setup, &setup.naming(AGENT_PID), provider);
        assert!(
            setup
                .binding_dir(provider, "s")
                .join("lifecycle.json")
                .exists(),
            "{provider}: an inherited launch keeps its lifecycle facts"
        );
    }
}

#[test]
fn pi_asserting_its_own_pid_is_accepted() {
    // Pi starts the writer itself, as its direct child on the pane's
    // terminal, and names its own pid.
    let setup = Setup::claimed();
    setup
        .processes
        .set_terminal(HOOK_PID, ControllingTerminal::Device(PANE_TTY_DEVICE));
    assert_session_accepted(&setup, &setup.naming(AGENT_PID), "pi");
}

#[test]
fn without_a_host_assertion_or_process_reads_an_inherited_launch_decides_alone() {
    // With nothing naming the agent, no process can be taken for it: the
    // server's own parent is the agent of the pane that started it, on that
    // pane's terminal. The event is accepted as the launch id says.
    let setup = detached_shell_session();
    assert_session_accepted(&setup, &setup.env, "codex");

    // Where the process table cannot be read, the check is not made.
    let setup = detached_shell_session();
    *setup.processes.supported.lock().unwrap() = false;
    assert_session_accepted(&setup, &setup.naming(AGENT_PID), "codex");
}
