use super::*;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use wezterm_attention::lifecycle::outcome::Persistence;
use wezterm_attention::lifecycle::{
    LifecycleResult, apply_provider_event_with_outcome, prompt_return_after_agent_exit,
};

pub(super) const AGENT_LAUNCH: &str = "00000000-0000-4000-8000-0000000005a1";

/// What one case changes about the fake machine before the event runs.
type Arrangement = fn(&Setup);
type EnvArrangement = fn(&Setup, &mut BTreeMap<String, String>);
/// How one case gets the pane claimed, giving the environment its hooks run in.
type ClaimedEnv = fn(&Setup) -> BTreeMap<String, String>;

impl FakeProcesses {
    pub(super) fn set_terminal(&self, pid: i32, terminal: ControllingTerminal) {
        self.change(pid, |facts| facts.terminal = terminal);
    }
}

pub(super) fn claim_path(setup: &Setup) -> PathBuf {
    let root = state_root(&setup.env).expect("state root");
    let (address, _) = pane_address(&setup.env).expect("address");
    pane_dir(&root, &address).join("claim.json")
}

pub(super) fn stored_claim(setup: &Setup) -> Option<Value> {
    fs::read(claim_path(setup))
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("claim JSON"))
}

/// A claim the agent process `owner` holds at the pane's terminal.
pub(super) fn self_owned_claim(setup: &Setup, launch_id: &str, owner: i32) -> Value {
    let (address, _) = pane_address(&setup.env).expect("address");
    let start = setup.processes.facts(owner).start;
    json!({
        "kind": "claim",
        "schema": wezterm_attention::protocol::manifest().expect("manifest").record_schema,
        "address": address,
        "launch_id": launch_id,
        "tty_path": setup.tty.path,
        "tty_fingerprint": setup.tty.fingerprint,
        "observed_mono_ns": "00000000000000000050",
        "owner_pid": owner.to_string(),
        "owner_started_sec": start.seconds.to_string(),
        "owner_started_usec": start.microseconds.to_string(),
        "owner_boot_session_id": BOOT_SESSION,
    })
}

pub(super) fn install(setup: &Setup, claim: &Value) {
    atomic_replace(&claim_path(setup), claim).expect("write claim");
}

/// A pane already claimed by its agent, without having sent any events.
pub(super) fn seeded_agent_claim() -> Setup {
    let setup = Setup::new();
    install(&setup, &self_owned_claim(&setup, AGENT_LAUNCH, AGENT_PID));
    setup
}

/// The shell has claimed the pane and both sessions "s" have started.
pub(super) fn shell_claim_with_sessions() -> Setup {
    let setup = Setup::claimed();
    setup.apply(&start("codex", "s"), "00000000000000000200");
    setup.apply(&start("pi", "s"), "00000000000000000210");
    setup
}

pub(super) fn setup_launch_dir(setup: &Setup, launch_id: &str) -> PathBuf {
    let root = state_root(&setup.env).expect("state root");
    let (address, _) = pane_address(&setup.env).expect("address");
    launch_dir(&root, &address, launch_id)
}

pub(super) fn binding_dir(setup: &Setup, provider: &str, session: &str, launch: &str) -> PathBuf {
    setup_launch_dir(setup, launch)
        .join("bindings")
        .join(binding_id(provider, session, launch))
}

/// Every record file under the state root and its bytes, lock files aside,
/// so a refusal can be shown to have written nothing.
pub(super) fn records(setup: &Setup) -> BTreeMap<PathBuf, String> {
    fn walk(directory: &std::path::Path, found: &mut BTreeMap<PathBuf, String>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                found.insert(
                    path.clone(),
                    fs::read_to_string(&path).expect("record text"),
                );
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(&state_root(&setup.env).expect("state root"), &mut found);
    found
}

/// One event for every action a provider event can take, in one session per
/// provider.
pub(super) fn every_action() -> Vec<ProviderEvent> {
    let events = vec![
        event("codex", "SessionStart", "s", json!({"source":"startup"})),
        event(
            "codex",
            "PostToolUse",
            "s",
            json!({"tool_name":"shell","tool_use_id":"call-1"}),
        ),
        event("codex", "PreToolUse", "s", json!({"tool_name":"shell"})),
        event("codex", "Stop", "s", json!({"stop_hook_active":false})),
        event(
            "codex",
            "PreToolUse",
            "s",
            json!({"tool_name":"shell","agent_id":"child-a","agent_type":"worker"}),
        ),
        event(
            "codex",
            "SubagentStop",
            "s",
            json!({"agent_id":"child-a","agent_type":"worker","stop_hook_active":false}),
        ),
        event("codex", "SessionEnd", "s", json!({"reason":"other"})),
        event("codex", "Interrupt", "s", json!({})),
        event("pi", "bus", "s", json!({"state":"review"})),
        event("pi", "bus", "s", json!({"state":"clear"})),
    ];
    let actions: BTreeSet<_> = events.iter().map(|event| event.action.as_str()).collect();
    let declared: BTreeSet<_> = ProviderAction::ALL
        .iter()
        .filter(|action| **action != ProviderAction::Ignored)
        .map(|action| action.as_str())
        .collect();
    assert_eq!(actions, declared, "one event per action");
    events
}

type MarkWriter =
    fn(&BTreeMap<String, String>, &str) -> wezterm_attention::protocol::Result<LifecycleResult>;

pub(super) const MARK_WRITERS: [(&str, MarkWriter); 3] = [
    ("mark activity", |env, observation| {
        apply_mark_activity(
            env,
            "notify",
            "tester",
            None,
            None,
            None,
            observation,
            "00000000012345678900",
        )
    }),
    ("mark review", |env, _| apply_mark_review(env, "tester")),
    ("mark clear", |env, observation| {
        apply_mark_clear(env, "tester", observation)
    }),
];

#[track_caller]
pub(super) fn refused(
    setup: &Setup,
    env: &BTreeMap<String, String>,
    event: &ProviderEvent,
) -> wezterm_attention::protocol::Diagnostic {
    let result = apply_provider_event(event, env, "00000000000000000900", &setup.ports())
        .expect("a refusal is a result, not an error");
    assert_eq!(
        result.disposition, "ignored",
        "{}: {result:?}",
        event.source_event
    );
    result.diagnostic.expect("a refusal says why")
}

#[test]
fn an_inherited_launch_id_needs_no_host_assertion_or_process_probe() {
    let setup = Setup::claimed();
    // Nothing about processes can be read, and the platform claims nothing
    // itself: the inherited path must not care.
    *setup.processes.supported.lock().unwrap() = false;
    *setup.processes.boot.lock().unwrap() = None;
    setup.processes.table.lock().unwrap().clear();
    let mut env = setup.env.clone();
    env.insert("WEZTERM_ATTENTION_ENABLE_SELF_CLAIM".into(), "0".into());
    let result = apply_as(&setup, &env, &start("codex", "s"), "00000000000000000200");
    assert_eq!(result.disposition, "applied");
    let tool = event(
        "codex",
        "PreToolUse",
        "s",
        json!({"tool_name":"shell","tool_use_id":"call-1"}),
    );
    let outcome =
        apply_provider_event_with_outcome(&tool, &env, "00000000000000000300", &setup.ports());
    assert_eq!(outcome.result.expect("tool applies").disposition, "applied");
    assert!(outcome.admission.is_some(), "rich admission stays with it");
    assert!(
        setup
            .binding_dir("codex", "s")
            .join("lifecycle.json")
            .exists()
    );
}

#[test]
fn a_stale_inherited_launch_id_never_falls_through_to_the_agent_s_own_claim() {
    let setup = seeded_agent_claim();
    let mut env = setup.agent_env();
    let before = records(&setup);
    for (launch, expected) in [
        (
            "00000000-0000-4000-8000-0000000005ff",
            DiagnosticCode::ClaimStale,
        ),
        ("not-a-uuid", DiagnosticCode::RecordInvalid),
    ] {
        env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), launch.into());
        for event in every_action() {
            let diagnostic = refused(&setup, &env, &event);
            assert_eq!(
                diagnostic.code, expected,
                "{launch}: {}: {diagnostic:?}",
                event.source_event
            );
        }
    }
    assert_eq!(records(&setup), before);
}

#[test]
fn a_shell_claim_refuses_every_event_that_lacks_its_launch_id() {
    let setup = shell_claim_with_sessions();
    let before = records(&setup);
    for event in every_action() {
        let diagnostic = refused(&setup, &setup.agent_env(), &event);
        assert_eq!(
            diagnostic.code,
            DiagnosticCode::ClaimStale,
            "{}",
            event.source_event
        );
        assert!(diagnostic.message.contains("shell claim"), "{diagnostic:?}");
    }
    assert_eq!(records(&setup), before);
}

/// The delivery a consumer would receive for `outcome`, if it would receive one.
pub(super) fn delivered(outcome: &wezterm_attention::lifecycle::HookOutcome) -> Option<Value> {
    wezterm_attention::consumer::delivery_bytes(
        outcome,
        wezterm_attention::hook_content::HookContent::NotRequested,
        wezterm_attention::hook_content::HookContent::NotRequested,
    )
    .ok()
    .map(|bytes| serde_json::from_slice(&bytes).expect("delivery JSON"))
}

#[test]
fn an_agent_s_own_claim_keeps_lifecycle_facts_and_delivers_its_events() {
    let setup = seeded_agent_claim();
    let env = setup.agent_env();
    let result = apply_as(&setup, &env, &start("codex", "s"), "00000000000000000200");
    assert_eq!(result.disposition, "applied");
    let bound = binding_id("codex", "s", AGENT_LAUNCH);
    let binding = binding_dir(&setup, "codex", "s", AGENT_LAUNCH);
    for (at, name, patch) in [
        (
            "00000000000000000300",
            "PreToolUse",
            json!({"tool_name":"shell","tool_use_id":"call-1"}),
        ),
        (
            "00000000000000000400",
            "Stop",
            json!({"stop_hook_active":false}),
        ),
    ] {
        let hook = event("codex", name, "s", patch);
        let outcome = apply_provider_event_with_outcome(&hook, &env, at, &setup.ports());
        let result = outcome.result.as_ref().expect("the event applies");
        assert_eq!(result.disposition, "applied", "{name}");
        assert!(
            result.diagnostic.is_none(),
            "{name}: {:?}",
            result.diagnostic
        );
        assert_eq!(
            outcome.persistence.activity,
            Persistence::Confirmed,
            "{name}"
        );
        let delivery = delivered(&outcome).expect("the event reaches its consumers");
        assert_eq!(
            delivery["scope"]["launch_id"],
            json!(AGENT_LAUNCH),
            "{name}"
        );
        assert_eq!(
            delivery["scope"]["target"]["binding_id"],
            json!(bound),
            "{name}"
        );
    }
    let snapshot: Value = serde_json::from_slice(
        &fs::read(binding.join("lifecycle.json")).expect("the lifecycle is written"),
    )
    .expect("lifecycle JSON");
    assert_eq!(snapshot["launch_id"], json!(AGENT_LAUNCH));
    assert_eq!(snapshot["binding_id"], json!(bound));
}

#[test]
fn a_session_its_agent_switched_away_from_keeps_no_lifecycle_fact_and_reaches_no_consumer() {
    let setup = seeded_agent_claim();
    let env = setup.agent_env();
    let lifecycle =
        |session: &str| binding_dir(&setup, "claude", session, AGENT_LAUNCH).join("lifecycle.json");
    assert_eq!(
        apply_as(&setup, &env, &start("claude", "s1"), "00000000000000000200").disposition,
        "applied"
    );
    let switch = event("claude", "SessionStart", "s2", json!({"source":"clear"}));
    let switched = apply_as(&setup, &env, &switch, "00000000000000000300");
    assert!(
        matches!(switched.disposition.as_str(), "applied" | "replaced"),
        "{switched:?}"
    );
    // The current session's tool result is kept, so a stale one that is not
    // was refused, not unwritable.
    let current = event(
        "claude",
        "PostToolUse",
        "s2",
        json!({"tool_name":"Bash","tool_use_id":"call-2"}),
    );
    let outcome =
        apply_provider_event_with_outcome(&current, &env, "00000000000000000400", &setup.ports());
    assert_eq!(outcome.persistence.lifecycle, Persistence::Confirmed);
    assert!(delivered(&outcome).is_some());
    let before = records(&setup);
    // PreToolUse and Stop are refused as activity before any lifecycle write;
    // PostToolUse records nothing but the observation, so only the lifecycle
    // write's own binding check stands between it and the old session.
    for (at, name, patch) in [
        (
            "00000000000000000500",
            "PreToolUse",
            json!({"tool_name":"Bash","tool_use_id":"call-1"}),
        ),
        (
            "00000000000000000600",
            "PostToolUse",
            json!({"tool_name":"Bash","tool_use_id":"call-1"}),
        ),
        (
            "00000000000000000700",
            "Stop",
            json!({"stop_hook_active":false}),
        ),
    ] {
        let stale = event("claude", name, "s1", patch);
        let outcome = apply_provider_event_with_outcome(&stale, &env, at, &setup.ports());
        assert_ne!(
            outcome.persistence.lifecycle,
            Persistence::Confirmed,
            "{name}"
        );
        assert!(delivered(&outcome).is_none(), "{name}");
        assert!(!lifecycle("s1").exists(), "{name}");
        assert_eq!(records(&setup), before, "{name}: nothing is written");
    }
}

#[test]
fn switched_off_or_unsupported_self_claim_never_takes_a_weaker_path() {
    let setup = seeded_agent_claim();
    let tool = event("codex", "PreToolUse", "s", json!({"tool_name":"shell"}));
    let before = records(&setup);
    for value in ["0", "", "no", "true"] {
        let mut env = setup.agent_env();
        env.insert("WEZTERM_ATTENTION_ENABLE_SELF_CLAIM".into(), value.into());
        for event in every_action() {
            let diagnostic = refused(&setup, &env, &event);
            assert_eq!(diagnostic.code, DiagnosticCode::ClaimStale, "{value:?}");
            assert!(
                diagnostic.message.contains("switched off"),
                "{diagnostic:?}"
            );
        }
    }
    *setup.processes.supported.lock().unwrap() = false;
    for event in every_action() {
        let diagnostic = refused(&setup, &setup.agent_env(), &event);
        assert!(diagnostic.message.contains("platform"), "{diagnostic:?}");
    }
    assert_eq!(records(&setup), before);
    *setup.processes.supported.lock().unwrap() = true;
    let mut env = setup.agent_env();
    env.insert("WEZTERM_ATTENTION_ENABLE_SELF_CLAIM".into(), "1".into());
    apply_as(&setup, &env, &start("codex", "s"), "00000000000000000200");
    let result = apply_as(&setup, &env, &tool, "00000000000000000300");
    assert_eq!(result.disposition, "applied", "1 leaves it on");
}

#[test]
fn a_hook_whose_origin_is_not_proven_changes_nothing() {
    for (label, pid) in [
        ("missing assertion, as a relay that drops it leaves", None),
        ("empty assertion", Some("")),
        ("zero", Some("0")),
        ("leading zero", Some("04000")),
        ("signed", Some("+4000")),
        ("negative", Some("-4000")),
        ("spaced", Some(" 4000")),
        ("not a number", Some("$PPID")),
        ("overflowing", Some("2147483648")),
        ("far overflowing", Some("99999999999999999999999")),
    ] {
        assert_origin_refused(label, |_, env| match pid {
            Some(pid) => {
                env.insert("WEZTERM_ATTENTION_HOST_PID".into(), pid.into());
            }
            None => {
                env.remove("WEZTERM_ATTENTION_HOST_PID");
            }
        });
    }
    let cases: [(&str, EnvArrangement); _] = [
        ("a relay forwarding the agent's assertion", |setup, _| {
            setup.processes.set(
                6000,
                ProcessRead::Found(process_facts(
                    6000,
                    SHELL_PID,
                    ControllingTerminal::Device(PANE_TTY_DEVICE),
                )),
            );
            setup
                .processes
                .change(HOOK_PID, |hook| hook.parent_pid = 6000);
        }),
        (
            "a retained helper shell between agent and hook",
            |setup, _| interpose_helper_shell(setup),
        ),
        ("a traced hook", |setup, _| {
            setup.processes.change(HOOK_PID, |hook| hook.traced = true)
        }),
        ("an orphaned hook", |setup, env| {
            setup.processes.change(HOOK_PID, |hook| hook.parent_pid = 1);
            env.insert("WEZTERM_ATTENTION_HOST_PID".into(), "1".into());
        }),
        ("a parent of another user", |setup, _| {
            setup.processes.change(AGENT_PID, |agent| agent.uid = 0)
        }),
        ("a parent that has exited", |setup, _| {
            setup
                .processes
                .change(AGENT_PID, |agent| agent.zombie = true)
        }),
        ("a parent that cannot be read", |setup, _| {
            setup.processes.set(AGENT_PID, ProcessRead::Unknown)
        }),
        ("a hook that cannot be read", |setup, _| {
            setup.processes.set(HOOK_PID, ProcessRead::Unknown)
        }),
        (
            "a parent pid given to another process while it is checked",
            |setup, _| {
                change_second_process_read(setup, AGENT_PID, |facts| facts.start.seconds += 1);
            },
        ),
        ("a hook reparented while it is checked", |setup, _| {
            change_second_process_read(setup, HOOK_PID, |facts| facts.parent_pid = 1);
        }),
    ];
    for (label, arrange) in cases {
        assert_origin_refused(label, arrange);
    }
}

/// Show the changed facts on the second read of each two-read proof.
fn change_second_process_read(setup: &Setup, pid: i32, change: impl FnOnce(&mut ProcessFacts)) {
    let mut changed = setup.processes.facts(pid);
    change(&mut changed);
    let reads = AtomicUsize::new(0);
    *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |requested| {
        if requested != pid {
            return None;
        }
        let read = reads.fetch_add(1, Ordering::SeqCst) + 1;
        read.is_multiple_of(2)
            .then(|| ProcessRead::Found(changed.clone()))
    }));
}

fn assert_origin_refused(label: &str, arrange: impl FnOnce(&Setup, &mut BTreeMap<String, String>)) {
    let setup = Setup::new();
    let claim = self_owned_claim(&setup, AGENT_LAUNCH, AGENT_PID);
    install(&setup, &claim);
    let mut env = setup.agent_env();
    apply_as(&setup, &env, &start("codex", "s"), "00000000000000000200");
    arrange(&setup, &mut env);
    let before = records(&setup);
    for event in every_action() {
        let diagnostic = refused(&setup, &env, &event);
        assert_eq!(
            diagnostic.code,
            DiagnosticCode::SelfClaimParentUnverified,
            "{label}: {}: {diagnostic:?}",
            event.source_event
        );
    }
    assert_eq!(records(&setup), before, "{label}");
    assert_eq!(stored_claim(&setup).as_ref(), Some(&claim), "{label}");
}

/// Leave a helper shell between the agent and the hook that names it.
pub(super) fn interpose_helper_shell(setup: &Setup) {
    setup.processes.set(
        4500,
        ProcessRead::Found(process_facts(4500, AGENT_PID, ControllingTerminal::Absent)),
    );
    setup
        .processes
        .change(HOOK_PID, |hook| hook.parent_pid = 4500);
}

#[test]
fn a_hook_under_another_parent_is_told_the_registration_that_works() {
    let setup = Setup::new();
    interpose_helper_shell(&setup);
    let diagnostic = refused(&setup, &setup.agent_env(), &start("claude", "s"));
    assert_eq!(diagnostic.code, DiagnosticCode::SelfClaimParentUnverified);
    for part in [
        "inherited",
        "register the hook as `WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event ...`",
    ] {
        assert!(diagnostic.message.contains(part), "{part}: {diagnostic:?}");
    }
}

#[test]
fn a_detached_hook_and_one_that_holds_the_terminal_both_prove_their_agent() {
    for (label, hook_terminal) in [
        (
            "detached, as Claude Code runs it",
            ControllingTerminal::Absent,
        ),
        (
            "on the pane terminal",
            ControllingTerminal::Device(PANE_TTY_DEVICE),
        ),
    ] {
        let setup = seeded_agent_claim();
        setup.processes.set_terminal(HOOK_PID, hook_terminal);
        let env = setup.agent_env();
        for (name, patch, observation) in [
            (
                "SessionStart",
                json!({"source":"startup"}),
                "00000000000000000300",
            ),
            (
                "UserPromptSubmit",
                json!({"prompt":"go"}),
                "00000000000000000400",
            ),
            (
                "Stop",
                json!({"stop_hook_active":false}),
                "00000000000000000500",
            ),
        ] {
            let result = apply_as(
                &setup,
                &env,
                &event("claude", name, "s", patch),
                observation,
            );
            assert_eq!(result.disposition, "applied", "{label}: {name}: {result:?}");
        }
    }
}

#[test]
fn only_a_known_absent_terminal_lets_the_parent_s_terminal_decide() {
    let tool = event("codex", "PreToolUse", "s", json!({"tool_name":"shell"}));
    let cases: [(&str, &str, Arrangement); _] = [
        (
            "a hook whose terminal cannot be read",
            "probe_unavailable",
            |setup| {
                setup
                    .processes
                    .set_terminal(HOOK_PID, ControllingTerminal::Unknown)
            },
        ),
        (
            "a hook on another terminal, with its agent on the pane's",
            "unsafe_tty",
            |setup| {
                setup
                    .processes
                    .set_terminal(HOOK_PID, ControllingTerminal::Device(PANE_TTY_DEVICE + 1))
            },
        ),
        (
            "an agent whose terminal cannot be read",
            "probe_unavailable",
            |setup| {
                setup
                    .processes
                    .set_terminal(AGENT_PID, ControllingTerminal::Unknown)
            },
        ),
        (
            "an agent with no terminal either",
            "session_detached",
            |setup| {
                setup
                    .processes
                    .set_terminal(AGENT_PID, ControllingTerminal::Absent)
            },
        ),
        ("an agent in tmux inside the pane", "unsafe_tty", |setup| {
            setup
                .processes
                .set_terminal(AGENT_PID, ControllingTerminal::Device(PANE_TTY_DEVICE + 7))
        }),
        (
            "a pane terminal that is not a terminal device",
            "unsafe_tty",
            |setup| setup.processes.devices.lock().unwrap().clear(),
        ),
        (
            "a boot session id that cannot be read",
            "probe_unavailable",
            |setup| *setup.processes.boot.lock().unwrap() = None,
        ),
    ];
    for (label, code, arrange) in cases {
        let setup = seeded_agent_claim();
        let before = records(&setup);
        arrange(&setup);
        let diagnostic = refused(&setup, &setup.agent_env(), &tool);
        assert_eq!(diagnostic.code.as_str(), code, "{label}: {diagnostic:?}");
        assert_eq!(records(&setup), before, "{label}");
    }
}

#[test]
fn a_session_start_needs_the_mux_to_list_the_pane_once_on_the_agent_s_terminal() {
    let cases: [(&str, &str, Arrangement); _] = [
        ("a listing that fails", "realm_unavailable", |setup| {
            setup.panes.set(None)
        }),
        ("a listing without the pane", "unsafe_tty", |setup| {
            setup.panes.set(Some(vec![PaneRow {
                pane_id: "43".into(),
                tty_name: Some(setup.tty.path.clone()),
            }]))
        }),
        ("a listing with the pane twice", "unsafe_tty", |setup| {
            let row = PaneRow {
                pane_id: "42".into(),
                tty_name: Some(setup.tty.path.clone()),
            };
            setup.panes.set(Some(vec![row.clone(), row]))
        }),
        ("a pane listed with no terminal", "unsafe_tty", |setup| {
            setup.panes.set(Some(vec![PaneRow {
                pane_id: "42".into(),
                tty_name: None,
            }]))
        }),
    ];
    for (label, code, arrange) in cases {
        let setup = seeded_agent_claim();
        arrange(&setup);
        let before = records(&setup);
        let diagnostic = refused(&setup, &setup.agent_env(), &start("codex", "s"));
        assert_eq!(diagnostic.code.as_str(), code, "{label}: {diagnostic:?}");
        assert_eq!(records(&setup), before, "{label}");
    }
}

#[test]
fn a_socket_replaced_while_the_agent_is_checked_proves_nothing() {
    let setup = seeded_agent_claim();
    let socket = PathBuf::from(&setup.env["WEZTERM_UNIX_SOCKET"]);
    let replacement = Mutex::new(None::<UnixListener>);
    *setup.panes.on_list.lock().unwrap() = Some(Arc::new(move || {
        *replacement.lock().unwrap() = Some(rebind_socket(&socket));
    }));
    let before = records(&setup);
    let diagnostic = refused(&setup, &setup.agent_env(), &start("codex", "s"));
    assert_eq!(
        diagnostic.code,
        DiagnosticCode::IncarnationChanged,
        "{diagnostic:?}"
    );
    assert_eq!(records(&setup), before);
}

fn rebind_socket(path: &Path) -> UnixListener {
    let _ = fs::remove_file(path);
    thread::sleep(Duration::from_millis(5));
    UnixListener::bind(path).expect("rebind socket")
}

pub(super) fn start(provider: &str, session: &str) -> ProviderEvent {
    start_from(provider, session, "startup")
}

/// A lead session start with source `source`, in the shape `provider` sends.
pub(super) fn start_from(provider: &str, session: &str, source: &str) -> ProviderEvent {
    match provider {
        "pi" => event(
            "pi",
            "session_start",
            session,
            json!({"start_source":source}),
        ),
        _ => event(provider, "SessionStart", session, json!({"source":source})),
    }
}

#[track_caller]
pub(super) fn apply_as(
    setup: &Setup,
    env: &BTreeMap<String, String>,
    event: &ProviderEvent,
    observation: &str,
) -> wezterm_attention::lifecycle::LifecycleResult {
    apply_provider_event(event, env, observation, &setup.ports()).expect("event applies")
}

pub(super) fn launch_of(claim: &Value) -> String {
    claim["launch_id"]
        .as_str()
        .expect("claim launch")
        .to_owned()
}

/// Put another agent in the pane: `agent` started by the shell, running the
/// hook `hook`, and leading the terminal's foreground job.
pub(super) fn start_agent(setup: &Setup, agent: i32, hook: i32) -> BTreeMap<String, String> {
    let mut facts = process_facts(
        agent,
        SHELL_PID,
        ControllingTerminal::Device(PANE_TTY_DEVICE),
    );
    facts.terminal_foreground_group = agent;
    setup.processes.set(agent, ProcessRead::Found(facts));
    setup.processes.set(
        hook,
        ProcessRead::Found(process_facts(hook, agent, ControllingTerminal::Absent)),
    );
    *setup.processes.own.lock().unwrap() = hook;
    let mut env = setup.agent_env();
    env.insert("WEZTERM_ATTENTION_HOST_PID".into(), agent.to_string());
    env
}

#[test]
fn an_agent_s_first_session_start_claims_the_pane_for_its_own_process() {
    for provider in ["claude", "codex", "pi"] {
        let setup = Setup::new();
        let env = setup.agent_env();
        assert_eq!(
            apply_as(&setup, &env, &start(provider, "s"), "00000000000000000200").disposition,
            "applied",
            "{provider}"
        );
        let claim = stored_claim(&setup).expect("the start claimed the pane");
        let agent = setup.processes.facts(AGENT_PID);
        assert_eq!(claim["owner_pid"], json!(AGENT_PID.to_string()));
        assert_eq!(
            claim["owner_started_sec"],
            json!(agent.start.seconds.to_string())
        );
        assert_eq!(
            claim["owner_started_usec"],
            json!(agent.start.microseconds.to_string())
        );
        assert_eq!(claim["owner_boot_session_id"], json!(BOOT_SESSION));
        assert_eq!(claim["tty_path"], json!(setup.tty.path));
        assert_eq!(claim["tty_fingerprint"], json!(setup.tty.fingerprint));
        let launch = launch_of(&claim);
        Uuid::parse_str(&launch).expect("a fresh launch id");
        assert!(!env.contains_key("WEZTERM_ATTENTION_LAUNCH_ID"));
        assert!(
            binding_dir(&setup, provider, "s", &launch)
                .join("binding.json")
                .exists()
        );
        let writes = setup.tty.writes.lock().unwrap();
        let published = writes.last().expect("the claim was published");
        let (address, _) = pane_address(&setup.env).expect("address");
        assert_eq!(
            published,
            &wezterm_attention::wezterm::publication_bytes(&address, Some(&launch))
                .expect("publication")
        );
    }
}

#[test]
fn a_claim_the_terminal_refused_is_kept_and_published_at_the_next_session_start() {
    let setup = Setup::new();
    let env = setup.agent_env();
    let refuse = |yes| setup.tty.refuses_writes.store(yes, Ordering::SeqCst);
    refuse(true);
    let result = apply_as(&setup, &env, &start("claude", "s"), "00000000000000000200");
    assert_eq!(result.disposition, "applied");
    assert_eq!(
        result.diagnostic.as_ref().map(|found| found.code.as_str()),
        Some("unsafe_tty"),
        "the publication failure is reported: {result:?}"
    );
    let claim = stored_claim(&setup).expect("the claim is kept");
    let launch = launch_of(&claim);
    assert!(setup.tty.writes.lock().unwrap().is_empty());

    // A dropped field says more about the event than the pending
    // publication does.
    let dropped = event(
        "claude",
        "SessionStart",
        "t",
        json!({"source":"clear","model":"m".repeat(300)}),
    );
    assert!(dropped.diagnostic.is_some(), "the parser drops the model");
    let result = apply_as(&setup, &env, &dropped, "00000000000000000300");
    assert_ne!(result.disposition, "ignored", "{result:?}");
    assert_eq!(
        result
            .diagnostic
            .as_ref()
            .and_then(|found| found.context.get("dropped_fields").cloned()),
        Some(json!(["model"])),
        "{result:?}"
    );

    let prompt = event("claude", "UserPromptSubmit", "t", json!({"prompt":"go"}));
    let result = apply_as(&setup, &env, &prompt, "00000000000000000400");
    assert_eq!(result.disposition, "applied", "later events still land");
    assert!(result.diagnostic.is_none(), "{result:?}");

    refuse(false);
    let resumed = event("claude", "SessionStart", "t", json!({"source":"resume"}));
    let result = apply_as(&setup, &env, &resumed, "00000000000000000500");
    assert_ne!(result.disposition, "ignored", "{result:?}");
    assert!(result.diagnostic.is_none(), "{result:?}");
    assert_eq!(stored_claim(&setup).as_ref(), Some(&claim));
    let (address, _) = pane_address(&setup.env).expect("address");
    assert_eq!(
        *setup.tty.writes.lock().unwrap(),
        [
            wezterm_attention::wezterm::publication_bytes(&address, Some(&launch))
                .expect("publication")
        ],
        "the next session start publishes the kept claim"
    );
}

#[test]
fn only_a_session_start_claims_a_pane() {
    let setup = Setup::new();
    // With no claim to prove it against, an event that cannot claim is
    // refused before the mux is asked.
    let listings = count_listings(&setup);
    for event in every_action() {
        if event.action == ProviderAction::Binding {
            continue;
        }
        let diagnostic = refused(&setup, &setup.agent_env(), &event);
        assert_eq!(
            diagnostic.code,
            DiagnosticCode::ClaimStale,
            "{}",
            event.source_event
        );
    }
    assert!(stored_claim(&setup).is_none());
    assert_eq!(listings.load(Ordering::SeqCst), 0);
}

/// Count the mux listings `setup` answers from here on.
fn count_listings(setup: &Setup) -> Arc<AtomicUsize> {
    let listings = Arc::new(AtomicUsize::new(0));
    let counted = listings.clone();
    *setup.panes.on_list.lock().unwrap() = Some(Arc::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    listings
}

#[test]
fn a_later_event_proves_its_agent_against_the_claim_without_asking_the_mux() {
    let setup = Setup::new();
    let env = setup.agent_env();
    let listings = count_listings(&setup);
    apply_as(&setup, &env, &start("claude", "s"), "00000000000000000200");
    assert_eq!(
        listings.load(Ordering::SeqCst),
        1,
        "making the claim lists the pane"
    );
    // The listing would fail from here on; nothing asks for it.
    setup.panes.set(None);
    for (name, patch, observation) in [
        (
            "UserPromptSubmit",
            json!({"prompt":"go"}),
            "00000000000000000300",
        ),
        (
            "PreToolUse",
            json!({"tool_name":"Bash"}),
            "00000000000000000400",
        ),
        (
            "PostToolUse",
            json!({"tool_name":"Bash"}),
            "00000000000000000500",
        ),
        (
            "Stop",
            json!({"stop_hook_active":false}),
            "00000000000000000600",
        ),
    ] {
        let result = apply_as(
            &setup,
            &env,
            &event("claude", name, "s", patch),
            observation,
        );
        assert_ne!(result.disposition, "ignored", "{name}: {result:?}");
        assert!(result.diagnostic.is_none(), "{name}: {result:?}");
    }
    assert_eq!(listings.load(Ordering::SeqCst), 1);
}

#[test]
fn a_later_event_is_refused_unless_its_agent_still_runs_on_the_claim_s_terminal() {
    let cases: [(&str, &str, EnvArrangement); _] = [
        (
            "a claim recorded at another terminal",
            "unsafe_tty",
            |setup, _| {
                let mut claim = stored_claim(setup).expect("claim");
                claim["tty_path"] = json!("/dev/ttys778");
                setup
                    .processes
                    .devices
                    .lock()
                    .unwrap()
                    .insert("/dev/ttys778".into(), PANE_TTY_DEVICE + 1);
                install(setup, &claim);
            },
        ),
        (
            "a claim whose terminal was replaced since",
            "unsafe_tty",
            |setup, _| {
                let mut claim = stored_claim(setup).expect("claim");
                claim["tty_fingerprint"] = json!("e".repeat(64));
                install(setup, &claim);
            },
        ),
        ("another agent in the pane", "claim_stale", |setup, env| {
            *env = start_agent(setup, 4100, 5100)
        }),
        (
            "the same pid, started at another time",
            "claim_stale",
            |setup, _| reuse_agent_pid(setup),
        ),
        ("another boot session", "claim_stale", |setup, _| {
            change_boot_session(setup)
        }),
        (
            "the socket replaced while the agent is checked",
            "incarnation_changed",
            |setup, _| {
                let socket = PathBuf::from(&setup.env["WEZTERM_UNIX_SOCKET"]);
                let replaced = AtomicBool::new(false);
                let holder = Mutex::new(None::<UnixListener>);
                *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
                    if pid == AGENT_PID && !replaced.swap(true, Ordering::SeqCst) {
                        *holder.lock().unwrap() = Some(rebind_socket(&socket));
                    }
                    None
                }));
            },
        ),
    ];
    for (label, code, arrange) in cases {
        let setup = Setup::new();
        let mut env = setup.agent_env();
        apply_as(&setup, &env, &start("claude", "s"), "00000000000000000200");
        arrange(&setup, &mut env);
        let listings = count_listings(&setup);
        let before = records(&setup);
        let tool = event("claude", "PreToolUse", "s", json!({"tool_name":"Bash"}));
        let diagnostic = refused(&setup, &env, &tool);
        assert_eq!(diagnostic.code.as_str(), code, "{label}: {diagnostic:?}");
        assert_eq!(records(&setup), before, "{label}");
        assert_eq!(listings.load(Ordering::SeqCst), 0, "{label}");
    }
}

#[test]
fn an_agent_that_is_not_the_foreground_job_does_not_claim_but_keeps_its_claim_when_backgrounded() {
    let setup = Setup::new();
    let env = setup.agent_env();
    setup.processes.change(AGENT_PID, |agent| {
        agent.terminal_foreground_group = SHELL_PID
    });
    let diagnostic = refused(&setup, &env, &start("claude", "s"));
    assert_eq!(diagnostic.code, DiagnosticCode::ClaimStale);
    assert!(diagnostic.message.contains("foreground"), "{diagnostic:?}");
    assert!(stored_claim(&setup).is_none());

    setup.processes.change(AGENT_PID, |agent| {
        agent.terminal_foreground_group = AGENT_PID
    });
    apply_as(&setup, &env, &start("claude", "s"), "00000000000000000200");
    let claim = stored_claim(&setup).expect("claimed in the foreground");
    // Suspended with Ctrl-Z, or put behind another job: the claim stays its.
    setup.processes.change(AGENT_PID, |agent| {
        agent.terminal_foreground_group = SHELL_PID
    });
    let prompt = event("claude", "UserPromptSubmit", "s", json!({"prompt":"go"}));
    assert_eq!(
        apply_as(&setup, &env, &prompt, "00000000000000000300").disposition,
        "applied"
    );
    let resumed = event("claude", "SessionStart", "s", json!({"source":"resume"}));
    assert_ne!(
        apply_as(&setup, &env, &resumed, "00000000000000000400").disposition,
        "ignored",
        "its own claim is reused without a foreground check"
    );
    assert_eq!(stored_claim(&setup).as_ref(), Some(&claim));
}

#[test]
fn an_agent_in_the_foreground_job_claims_without_leading_it() {
    // A launcher such as npm's `codex` leads the job and runs the native
    // agent inside it.
    let setup = Setup::new();
    setup.processes.change(AGENT_PID, |agent| {
        agent.process_group = SHELL_PID + 1;
        agent.terminal_foreground_group = SHELL_PID + 1;
    });
    assert_eq!(
        apply_as(
            &setup,
            &setup.agent_env(),
            &start("codex", "s"),
            "00000000000000000200"
        )
        .disposition,
        "applied"
    );
    let claim = stored_claim(&setup).expect("the agent claimed the pane");
    assert_eq!(claim["owner_pid"], json!(AGENT_PID.to_string()));
}

#[test]
fn the_same_agent_starting_again_keeps_its_claim_exactly() {
    let setup = Setup::new();
    let env = setup.agent_env();
    apply_as(&setup, &env, &start("claude", "s"), "00000000000000000200");
    let first = fs::read(claim_path(&setup)).expect("claim bytes");
    let clear = event("claude", "SessionStart", "t", json!({"source":"clear"}));
    assert_eq!(
        apply_as(&setup, &env, &clear, "00000000000000000300").disposition,
        "replaced"
    );
    assert_eq!(
        fs::read(claim_path(&setup)).expect("claim bytes"),
        first,
        "a reused claim is not rewritten, so callbacks resolved against it stay valid"
    );
}

#[test]
fn sequential_agents_in_one_pane_get_distinct_launch_ids() {
    let setup = Setup::new();
    let first_env = setup.agent_env();
    apply_as(
        &setup,
        &first_env,
        &start("claude", "a"),
        "00000000000000000200",
    );
    let first = launch_of(&stored_claim(&setup).expect("first claim"));
    apply_as(
        &setup,
        &first_env,
        &event("claude", "SessionEnd", "a", json!({"reason":"other"})),
        "00000000000000000300",
    );
    setup.processes.set(AGENT_PID, ProcessRead::Gone);
    setup.processes.set(HOOK_PID, ProcessRead::Gone);
    let second_env = start_agent(&setup, 4100, 5100);
    assert_eq!(
        apply_as(
            &setup,
            &second_env,
            &start("codex", "b"),
            "00000000000000000400"
        )
        .disposition,
        "applied"
    );
    let claim = stored_claim(&setup).expect("second claim");
    let second = launch_of(&claim);
    assert_ne!(first, second);
    assert_eq!(claim["owner_pid"], json!("4100"));
    assert!(
        binding_dir(&setup, "claude", "a", &first)
            .join("end.json")
            .exists(),
        "the first agent's records stay where they were"
    );
}

const GONE_AGENT_CASES: [(&str, Arrangement); 3] = [
    ("killed without a session end", |setup| {
        setup.processes.set(AGENT_PID, ProcessRead::Gone)
    }),
    ("its pid now another process's", reuse_agent_pid),
    ("started before the machine rebooted", change_boot_session),
];

pub(super) fn reuse_agent_pid(setup: &Setup) {
    setup
        .processes
        .change(AGENT_PID, |agent| agent.start.microseconds += 1);
}

pub(super) fn change_boot_session(setup: &Setup) {
    *setup.processes.boot.lock().unwrap() = Some("1f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b".into());
}

/// The first agent claims the pane for session "a" before the next agent arrives.
fn start_successor() -> (Setup, Value, BTreeMap<String, String>) {
    let setup = Setup::new();
    apply_as(
        &setup,
        &setup.agent_env(),
        &start("claude", "a"),
        "00000000000000000200",
    );
    let first = stored_claim(&setup).expect("first claim");
    let successor = start_agent(&setup, 4100, 5100);
    (setup, first, successor)
}

#[test]
fn a_successor_binds_after_its_predecessor_is_proven_gone() {
    for (label, retire) in GONE_AGENT_CASES {
        let (setup, first, second_env) = start_successor();
        let first = launch_of(&first);
        retire(&setup);
        assert_eq!(
            apply_as(
                &setup,
                &second_env,
                &start("claude", "b"),
                "00000000000000000300"
            )
            .disposition,
            "applied",
            "{label}"
        );
        let second = launch_of(&stored_claim(&setup).expect("second claim"));
        assert_ne!(first, second, "{label}");
        let tool = event("claude", "PreToolUse", "b", json!({"tool_name":"Bash"}));
        assert_eq!(
            apply_as(&setup, &second_env, &tool, "00000000000000000400").disposition,
            "applied",
            "{label}"
        );
    }
}

#[test]
fn a_running_or_unreadable_owner_keeps_the_pane() {
    let cases: [(&str, &str, Arrangement); _] = [
        ("still running", "claim_stale", |_| {}),
        ("exited and not yet reaped", "probe_unavailable", |setup| {
            setup
                .processes
                .change(AGENT_PID, |agent| agent.zombie = true)
        }),
        ("unreadable", "probe_unavailable", |setup| {
            setup.processes.set(AGENT_PID, ProcessRead::Unknown)
        }),
    ];
    for (label, code, arrange) in cases {
        let (setup, claim, second_env) = start_successor();
        arrange(&setup);
        let before = records(&setup);
        let diagnostic = refused(&setup, &second_env, &start("claude", "b"));
        assert_eq!(diagnostic.code.as_str(), code, "{label}: {diagnostic:?}");
        assert_eq!(stored_claim(&setup).as_ref(), Some(&claim), "{label}");
        assert_eq!(records(&setup), before, "{label}");
    }
    // A boot id this machine cannot read proves nothing about any owner, and
    // leaves the new agent unproven too.
    let (setup, claim, second_env) = start_successor();
    setup.processes.set(AGENT_PID, ProcessRead::Gone);
    *setup.processes.boot.lock().unwrap() = None;
    assert_eq!(
        refused(&setup, &second_env, &start("claude", "b")).code,
        DiagnosticCode::ProbeUnavailable
    );
    assert_eq!(stored_claim(&setup).as_ref(), Some(&claim));
}

// A session whose own start never claimed the pane, because it was refused
// or stopped first, keeps finding the claim of the agent that ran there
// before. Only a session start claims, so its other events are refused even
// once that agent has exited; the next start it sends takes the pane, from
// whichever source.
#[test]
fn any_session_start_takes_the_pane_from_an_exited_agent_and_no_other_event_does() {
    let tool = event("claude", "PreToolUse", "b", json!({"tool_name":"Bash"}));
    for source in ["startup", "compact", "clear", "resume"] {
        let (setup, first, second_env) = start_successor();
        let first = launch_of(&first);
        let before = records(&setup);
        assert_eq!(
            refused(&setup, &second_env, &start_from("claude", "b", source)).code,
            DiagnosticCode::ClaimStale,
            "{source} while the first agent runs"
        );
        setup.processes.set(AGENT_PID, ProcessRead::Gone);
        assert_eq!(
            refused(&setup, &second_env, &tool).code,
            DiagnosticCode::ClaimStale,
            "a tool event before the {source}"
        );
        assert_eq!(records(&setup), before, "{source}");
        assert_eq!(
            apply_as(
                &setup,
                &second_env,
                &start_from("claude", "b", source),
                "00000000000000000300"
            )
            .disposition,
            "applied",
            "{source}"
        );
        assert_ne!(
            launch_of(&stored_claim(&setup).expect("second claim")),
            first,
            "{source}"
        );
        assert_eq!(
            apply_as(&setup, &second_env, &tool, "00000000000000000400").disposition,
            "applied",
            "a tool event after the {source}"
        );
    }
}

#[test]
fn two_racing_first_hooks_of_one_agent_end_with_one_claim_both_resolve_to() {
    let setup = Setup::new();
    let env = setup.agent_env();
    // Both hooks have proven their agent before either takes the claim lock.
    let proven = Arc::new(std::sync::Barrier::new(2));
    let gate = proven.clone();
    *setup.panes.on_list.lock().unwrap() = Some(Arc::new(move || {
        gate.wait();
    }));
    let results: Vec<_> = thread::scope(|scope| {
        // One callback delivered twice, as a retrying runner would.
        let hooks: Vec<_> = (0..2)
            .map(|_| {
                let (setup, env) = (&setup, &env);
                scope.spawn(move || {
                    apply_as(setup, env, &start("claude", "s"), "00000000000000000200")
                })
            })
            .collect();
        hooks.into_iter().map(|hook| hook.join().unwrap()).collect()
    });
    *setup.panes.on_list.lock().unwrap() = None;
    let dispositions: BTreeSet<_> = results
        .iter()
        .map(|result| result.disposition.as_str())
        .collect();
    assert_eq!(
        dispositions,
        BTreeSet::from(["applied", "confirmed"]),
        "{results:?}"
    );
    let launch = launch_of(&stored_claim(&setup).expect("one claim"));
    let launches: Vec<_> = fs::read_dir(setup_launch_dir(&setup, &launch).parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(launches, [launch], "both resolved to the one claim");
}

/// Run `command` the way an agent runs a registered hook command: through a
/// shell, with the callback JSON on stdin, from this test process standing in
/// for the agent. Returns the diagnostic code the writer printed.
#[cfg(target_os = "macos")]
fn run_registered(setup: &Setup, shell: &[&str], command: &str) -> String {
    let mut env = setup.env.clone();
    env.remove("WEZTERM_ATTENTION_LAUNCH_ID");
    let mut child = Command::new(shell[0])
        .args(&shell[1..])
        .arg(command)
        .env_clear()
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the hook shell");
    child
        .stdin
        .take()
        .expect("hook stdin")
        .write_all(
            serde_json::to_string(&payload(
                "claude",
                "SessionStart",
                "s",
                json!({"source":"startup"}),
            ))
            .expect("payload")
            .as_bytes(),
        )
        .expect("deliver the callback");
    let output = child.wait_with_output().expect("hook exits");
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("attention: "))
        .and_then(|line| line.split(':').next())
        .unwrap_or_else(|| panic!("the writer said nothing: {stderr}"))
        .to_owned()
}

// Self-claim is macOS only; elsewhere the writer refuses before any parent check.
#[cfg(target_os = "macos")]
#[test]
fn the_registered_hook_command_hands_the_agent_s_own_pid_to_the_writer() {
    let setup = Setup::new();
    // A checkout as installed: the launcher, which execs the built writer.
    let checkout = setup._scratch.0.join("checkout");
    fs::create_dir_all(checkout.join("bin")).unwrap();
    fs::create_dir_all(checkout.join("libexec")).unwrap();
    fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bin/attention"),
        checkout.join("bin/attention"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_attention"),
        checkout.join("libexec/attention-rs"),
    )
    .unwrap();
    let attention = checkout.join("bin/attention");
    let attention = attention.to_str().unwrap();
    let registered = format!(
        "WEZTERM_ATTENTION_HOST_PID=$PPID exec {attention} hooks event claude SessionStart"
    );
    // Past the parent check, the writer goes on to the terminal and the mux,
    // which this test has neither of; any refusal from there on shows the
    // parent was accepted.
    let past_the_parent = ["unsafe_tty", "session_detached", "realm_unavailable"];
    let mut shells = vec![vec!["/bin/sh", "-c"], vec!["/bin/bash", "-c"]];
    if std::path::Path::new("/bin/zsh").exists() {
        shells.push(vec!["/bin/zsh", "-lc"]);
    }
    for shell in &shells {
        let code = run_registered(&setup, shell, &registered);
        assert!(
            past_the_parent.contains(&code.as_str()),
            "{shell:?}: the registered command was refused as {code}"
        );
    }
    // A shell that stays behind, and a relay that runs the command again
    // below itself, leave a parent that is not the asserted one, and a
    // command without the assignment asserts no pid at all.
    for command in [
        format!(
            "WEZTERM_ATTENTION_HOST_PID=$PPID {attention} hooks event claude SessionStart; true"
        ),
        format!(
            "export WEZTERM_ATTENTION_HOST_PID=$PPID; /bin/sh -c 'exec {attention} hooks event claude SessionStart'; true"
        ),
        format!("exec {attention} hooks event claude SessionStart"),
    ] {
        assert_eq!(
            run_registered(&setup, &["/bin/sh", "-c"], &command),
            "self_claim_parent_unverified",
            "{command}"
        );
    }
    assert!(stored_claim(&setup).is_none());
}

#[test]
fn a_claim_removes_a_stale_absence_probe_only_inside_the_state_root() {
    let claims: [(&str, Arrangement); _] = [
        ("a shell claim", |setup| setup.claim()),
        ("an agent's own claim", |setup| {
            apply_as(
                setup,
                &setup.agent_env(),
                &start("claude", "s"),
                "00000000000000000200",
            );
        }),
    ];
    for (label, claim) in claims {
        // Inside the state root, a new claim makes the probe stale and
        // removes it.
        let setup = Setup::new();
        let pane = claim_path(&setup).parent().unwrap().to_path_buf();
        fs::create_dir_all(&pane).unwrap();
        fs::write(pane.join("absence-probe.json"), "{}").unwrap();
        claim(&setup);
        assert!(stored_claim(&setup).is_some(), "{label}: the claim is made");
        assert!(!pane.join("absence-probe.json").exists(), "{label}");

        let setup = Setup::new();
        let kept = plant_outside_pane(&setup, Path::new("absence-probe.json"));
        claim(&setup);
        assert!(stored_claim(&setup).is_some(), "{label}: the claim is made");
        assert_eq!(
            fs::read_to_string(kept).ok(),
            Some("kept\n".to_owned()),
            "{label}: removed something outside the state root"
        );
    }
}

#[test]
fn a_claim_kept_as_it_stands_still_removes_a_stale_absence_probe() {
    // A sweep takes the probe as a first sighting of the pane gone. Keeping
    // a claim has just seen the pane, so the probe must not stay to pair
    // with a later sighting.
    let setup = Setup::claimed();
    let claim = stored_claim(&setup).expect("the claim is made");
    let probe = claim_path(&setup).with_file_name("absence-probe.json");
    fs::write(&probe, "{}").unwrap();
    let mut env = setup.env.clone();
    env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), launch_of(&claim));
    wezterm_attention::claim_launch(&env, &setup.ports()).expect("claim succeeds");
    assert_eq!(stored_claim(&setup), Some(claim), "a shell claim is kept");
    assert!(!probe.exists(), "a shell claim");

    let setup = Setup::new();
    let env = setup.agent_env();
    apply_as(&setup, &env, &start("claude", "s"), "00000000000000000200");
    let claim = stored_claim(&setup).expect("the claim is made");
    let probe = claim_path(&setup).with_file_name("absence-probe.json");
    fs::write(&probe, "{}").unwrap();
    let result = apply_as(&setup, &env, &start("claude", "s"), "00000000000000000300");
    assert_ne!(result.disposition, "ignored", "{result:?}");
    assert_eq!(
        stored_claim(&setup),
        Some(claim),
        "an agent's claim is kept"
    );
    assert!(!probe.exists(), "an agent's own claim");
}

#[test]
fn a_pi_clear_removes_its_review_only_inside_the_state_root() {
    let review_name = format!(
        "{}.json",
        wezterm_attention::protocol::sha256_hex(b"pi-bus")
    );
    let pi_env: [(&str, ClaimedEnv); _] = [
        ("a shell claim", |setup| {
            setup.claim();
            setup.env.clone()
        }),
        ("an agent's own claim", |setup| setup.agent_env()),
    ];
    let clear = event("pi", "bus", "s", json!({"state":"clear"}));
    let review_path = Path::new("reviews").join(review_name);
    for (label, env_for) in pi_env {
        // Inside the state root, the clear removes the review it ends.
        let setup = Setup::new();
        let env = env_for(&setup);
        let review = claim_path(&setup).parent().unwrap().join(&review_path);
        apply_as(&setup, &env, &start("pi", "s"), "00000000000000000200");
        let marked = event("pi", "bus", "s", json!({"state":"review"}));
        apply_as(&setup, &env, &marked, "00000000000000000300");
        assert!(review.exists(), "{label}: the review is written");
        apply_as(&setup, &env, &clear, "00000000000000000400");
        assert!(!review.exists(), "{label}: the clear removes the review");

        // Through a pane directory that links outside the root, whatever
        // stands at the review's name is kept and the clear still lands.
        let setup = Setup::new();
        let kept = plant_outside_pane(&setup, &review_path);
        let env = env_for(&setup);
        apply_as(&setup, &env, &start("pi", "s"), "00000000000000000200");
        let cleared = apply_as(&setup, &env, &clear, "00000000000000000300");
        assert_ne!(cleared.disposition, "ignored", "{label}");
        assert_eq!(
            fs::read_to_string(kept).ok(),
            Some("kept\n".to_owned()),
            "{label}: removed something outside the state root"
        );
    }
}

/// Point the pane directory outside the state root, with a sentinel under the
/// path a writer would remove. Return the sentinel's actual path.
fn plant_outside_pane(setup: &Setup, relative: &Path) -> PathBuf {
    let claim = claim_path(setup);
    let pane = claim.parent().expect("pane directory");
    let outside = setup._scratch.0.join("outside");
    let planted = outside.join(relative);
    fs::create_dir_all(&planted).expect("prepare outside directory");
    let kept = planted.join("kept.txt");
    fs::write(&kept, "kept\n").expect("plant the sentinel");
    fs::create_dir_all(pane.parent().unwrap()).expect("prepare pane directory parent");
    std::os::unix::fs::symlink(&outside, pane).expect("link the pane outside the state root");
    kept
}

/// An agent that claimed the pane for itself and is thinking in session "s".
/// Returns its binding's directory.
fn thinking_agent(setup: &Setup) -> PathBuf {
    let env = setup.agent_env();
    apply_as(setup, &env, &start("claude", "s"), "00000000000000000200");
    let prompt = event("claude", "UserPromptSubmit", "s", json!({"prompt":"go"}));
    apply_as(setup, &env, &prompt, "00000000000000000300");
    let launch = launch_of(&stored_claim(setup).expect("the agent's claim"));
    let binding = binding_dir(setup, "claude", "s", &launch);
    let activity: Value =
        serde_json::from_slice(&fs::read(binding.join("activity.json")).expect("activity"))
            .expect("activity JSON");
    assert_eq!(activity["type"], "thinking");
    binding
}

/// The environment of the pane's shell at its prompt, which no agent
/// started: no launch id and no host assertion.
fn prompt_env(setup: &Setup) -> BTreeMap<String, String> {
    let mut env = setup.env.clone();
    env.remove("WEZTERM_ATTENTION_LAUNCH_ID");
    env
}

fn return_to_prompt(setup: &Setup) -> Option<wezterm_attention::lifecycle::LifecycleResult> {
    prompt_return_after_agent_exit(&prompt_env(setup), "00000000000000000400", &setup.ports())
        .expect("prompt return")
}

#[test]
fn the_prompt_clears_the_activity_of_an_agent_proven_gone() {
    for (label, retire) in GONE_AGENT_CASES {
        let setup = Setup::new();
        let binding = thinking_agent(&setup);
        let claim = stored_claim(&setup);
        retire(&setup);
        let result = return_to_prompt(&setup).expect("the prompt return ran");
        assert_eq!(result.disposition, "applied", "{label}: {result:?}");
        let clear: Value = serde_json::from_slice(
            &fs::read(binding.join("activity-clear.json")).expect("activity clear"),
        )
        .expect("clear JSON");
        assert_eq!(clear["observed_mono_ns"], json!("00000000000000000400"));
        assert_eq!(stored_claim(&setup), claim, "{label}: the claim is kept");
    }
}

#[test]
fn the_prompt_leaves_activity_whose_agent_is_not_proven_gone() {
    let cases: [(&str, Arrangement); _] = [
        ("still running, or suspended", |_| {}),
        ("exited and not yet reaped", |setup| {
            setup
                .processes
                .change(AGENT_PID, |agent| agent.zombie = true)
        }),
        ("unreadable", |setup| {
            setup.processes.set(AGENT_PID, ProcessRead::Unknown)
        }),
        ("gone, on a machine whose boot id cannot be read", |setup| {
            setup.processes.set(AGENT_PID, ProcessRead::Gone);
            *setup.processes.boot.lock().unwrap() = None;
        }),
    ];
    for (label, arrange) in cases {
        let setup = Setup::new();
        thinking_agent(&setup);
        arrange(&setup);
        let before = records(&setup);
        assert!(return_to_prompt(&setup).is_none(), "{label}");
        assert_eq!(records(&setup), before, "{label}");
    }

    // A shell claim's activity ends at the prompt through the launch id its
    // commands inherit, never without it.
    let setup = Setup::claimed();
    setup.apply(&start("claude", "s"), "00000000000000000200");
    setup.apply(
        &event("claude", "UserPromptSubmit", "s", json!({"prompt":"go"})),
        "00000000000000000300",
    );
    setup.processes.set(AGENT_PID, ProcessRead::Gone);
    let before = records(&setup);
    assert!(return_to_prompt(&setup).is_none(), "a shell claim");
    assert_eq!(records(&setup), before, "a shell claim");

    let setup = Setup::new();
    assert!(return_to_prompt(&setup).is_none(), "no claim");
    assert!(records(&setup).is_empty(), "no claim");
}

#[test]
fn a_claim_replaced_before_the_prompt_return_writes_keeps_its_activity() {
    let setup = Setup::new();
    let binding = thinking_agent(&setup);
    setup.processes.set(AGENT_PID, ProcessRead::Gone);
    start_agent(&setup, 4100, 5100);
    let successor = self_owned_claim(&setup, AGENT_LAUNCH, 4100);
    // Another agent takes the pane while the old owner is being read: after
    // the claim was read, before the locks are taken.
    let (path, replacement) = (claim_path(&setup), successor.clone());
    *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
        if pid == AGENT_PID {
            atomic_replace(&path, &replacement).expect("replace the claim");
        }
        None
    }));
    let result = return_to_prompt(&setup).expect("the prompt return ran");
    assert_eq!(result.disposition, "ignored");
    assert_eq!(
        result.diagnostic.as_ref().map(|found| found.code.as_str()),
        Some("claim_stale")
    );
    assert!(!binding.join("activity-clear.json").exists());
    assert_eq!(stored_claim(&setup), Some(successor));
}

#[test]
fn a_launch_id_an_agent_s_own_claim_made_is_never_inherited() {
    let setup = Setup::new();
    let binding = thinking_agent(&setup);
    let mut claim = stored_claim(&setup).expect("the agent's claim");
    let agent_launch = launch_of(&claim);
    // The agent's claim was committed after a shell in the pane read its
    // clock, so that shell's claim comes second and keeps the agent's.
    claim["observed_mono_ns"] = json!("00000000000000000500");
    install(&setup, &claim);
    let before = records(&setup);
    for (label, env) in [
        ("a shell with no launch id", prompt_env(&setup)),
        ("a shell holding the agent's launch id", {
            let mut env = prompt_env(&setup);
            env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), agent_launch.clone());
            env
        }),
    ] {
        let refusal = wezterm_attention::claim_launch(&env, &setup.ports())
            .expect_err("a shell never keeps an agent's own claim as its own");
        assert_eq!(
            refusal.diagnostic.code,
            DiagnosticCode::ClaimStale,
            "{label}"
        );
    }
    assert_eq!(records(&setup), before);

    // Whatever carries that launch id anyway is not the agent's process.
    let mut env = prompt_env(&setup);
    env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), agent_launch);
    for event in every_action() {
        assert_eq!(
            refused(&setup, &env, &event).code,
            DiagnosticCode::ClaimStale
        );
    }
    let prompt = prompt_return(&env, "00000000000000000600").expect("prompt return");
    assert_eq!(prompt.disposition, "ignored");
    let marks = MARK_WRITERS.map(|(label, write)| (label, write(&env, "00000000000000000600")));
    for (label, result) in marks {
        let error = result.expect_err(label);
        assert_eq!(error.diagnostic.code, DiagnosticCode::ClaimStale, "{label}");
    }
    assert!(!binding.join("activity-clear.json").exists());
    assert_eq!(records(&setup), before);
}

#[cfg(target_os = "macos")]
#[test]
fn hooks_publish_clears_the_activity_of_an_exited_agent_that_claimed_the_pane() {
    let setup = Setup::new();
    let binding = thinking_agent(&setup);
    // The fake agent started under another boot session than this machine's,
    // so the real process reader proves it gone.
    let mut master = 0;
    let mut slave = 0;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let stdin = unsafe { fs::File::from_raw_fd(libc::dup(slave)) };
    let output = rust_command(&setup)
        .env_remove("WEZTERM_ATTENTION_LAUNCH_ID")
        .args(["hooks", "publish", "--json"])
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("publish at the prompt");
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_slice(&output.stdout).expect("publish envelope");
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert!(binding.join("activity-clear.json").exists());
}
