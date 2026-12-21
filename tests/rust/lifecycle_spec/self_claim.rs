use super::*;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use wezterm_attention::hook_content::HookContent::NotRequested;
use wezterm_attention::lifecycle::outcome::Persistence::Confirmed;
use wezterm_attention::lifecycle::{
    HookOutcome, LifecycleResult, apply_provider_event_with_outcome, prompt_return_after_agent_exit,
};
use wezterm_attention::protocol::Diagnostic;
use wezterm_attention::protocol::DiagnosticCode::{
    ClaimStale, IncarnationChanged, ProbeUnavailable, RealmUnavailable, RecordInvalid,
    SelfClaimParentUnverified, SessionDetached, UnsafeTty,
};
use wezterm_attention::wezterm::ControllingTerminal::{Absent, Device, Unknown as TermUnknown};
use wezterm_attention::wezterm::ProcessRead::{Found, Gone, Unknown as ProcUnknown};

pub(super) const AGENT_LAUNCH: &str = "00000000-0000-4000-8000-0000000005a1";
const ENV_LAUNCH: &str = "WEZTERM_ATTENTION_LAUNCH_ID";
const ENV_HOST: &str = "WEZTERM_ATTENTION_HOST_PID";
const ENV_SELF: &str = "WEZTERM_ATTENTION_ENABLE_SELF_CLAIM";

type Arrangement = fn(&Setup);
type EnvArrangement = fn(&Setup, &mut BTreeMap<String, String>);
type ClaimedEnv = fn(&Setup) -> BTreeMap<String, String>;

fn env_with(base: &BTreeMap<String, String>, key: &str, value: &str) -> BTreeMap<String, String> {
    let mut env = base.clone();
    env.insert(key.into(), value.into());
    env
}

fn pane_row(id: &str, tty: Option<&str>) -> PaneRow {
    PaneRow {
        pane_id: id.into(),
        tty_name: tty.map(str::to_owned),
    }
}

fn bash(session: &str) -> ProviderEvent {
    event("claude", "PreToolUse", session, json!({"tool_name":"Bash"}))
}

fn prompt_go(session: &str) -> ProviderEvent {
    event(
        "claude",
        "UserPromptSubmit",
        session,
        json!({"prompt":"go"}),
    )
}

fn diag_code(result: &LifecycleResult) -> Option<DiagnosticCode> {
    result.diagnostic.as_ref().map(|d| d.code)
}

impl FakeProcesses {
    pub(super) fn set_terminal(&self, pid: i32, terminal: ControllingTerminal) {
        self.change(pid, |facts| facts.terminal = terminal);
    }
}

pub(super) fn claim_path(setup: &Setup) -> PathBuf {
    setup.pane_dir().join("claim.json")
}

pub(super) fn stored_claim(setup: &Setup) -> Option<Value> {
    fs::read(claim_path(setup))
        .ok()
        .map(|b| serde_json::from_slice(&b).expect("claim JSON"))
}

/// A claim the agent process `owner` holds at the pane's terminal.
pub(super) fn self_owned_claim(setup: &Setup, launch_id: &str, owner: i32) -> Value {
    let (address, _) = pane_address(&setup.env).expect("address");
    let start = setup.processes.facts(owner).start;
    let schema = wezterm_attention::protocol::manifest()
        .expect("manifest")
        .record_schema;
    json!({
        "kind": "claim",
        "schema": schema,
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
    setup.apply(&start("codex", "s"), &mono_ns(200));
    setup.apply(&start("pi", "s"), &mono_ns(210));
    setup
}

pub(super) fn setup_launch_dir(setup: &Setup, launch_id: &str) -> PathBuf {
    let (address, _) = pane_address(&setup.env).expect("address");
    launch_dir(&setup.state_root(), &address, launch_id)
}

pub(super) fn binding_dir(setup: &Setup, provider: &str, session: &str, launch: &str) -> PathBuf {
    setup_launch_dir(setup, launch)
        .join("bindings")
        .join(binding_id(provider, session, launch))
}

/// Every JSON record file under the state root and its contents.
pub(super) fn records(setup: &Setup) -> BTreeMap<PathBuf, String> {
    fn walk(dir: &Path, found: &mut BTreeMap<PathBuf, String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|ext| ext == "json") {
                let text = fs::read_to_string(&path).expect("record text");
                found.insert(path, text);
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(&setup.state_root(), &mut found);
    found
}

/// One event for every action a provider event can take, in one session per provider.
pub(super) fn every_action() -> Vec<ProviderEvent> {
    let tool = json!({"tool_name":"shell","tool_use_id":"call-1"});
    let child_tool = json!({"tool_name":"shell","agent_id":"child-a","agent_type":"worker"});
    let child_stop = json!({
        "agent_id": "child-a",
        "agent_type": "worker",
        "stop_hook_active": false,
    });
    let events: Vec<_> = [
        ("codex", "SessionStart", json!({"source":"startup"})),
        ("codex", "PostToolUse", tool),
        ("codex", "PreToolUse", json!({"tool_name":"shell"})),
        ("codex", "Stop", json!({"stop_hook_active":false})),
        ("codex", "PreToolUse", child_tool),
        ("codex", "SubagentStop", child_stop),
        ("codex", "SessionEnd", json!({"reason":"other"})),
        ("codex", "Interrupt", json!({})),
        ("pi", "bus", json!({"state":"review"})),
        ("pi", "bus", json!({"state":"clear"})),
    ]
    .into_iter()
    .map(|(p, n, patch)| event(p, n, "s", patch))
    .collect();
    let actions: BTreeSet<_> = events.iter().map(|e| e.action.as_str()).collect();
    let declared: BTreeSet<_> = ProviderAction::ALL
        .iter()
        .filter(|a| **a != ProviderAction::Ignored)
        .map(|a| a.as_str())
        .collect();
    assert_eq!(actions, declared, "one event per action");
    events
}

type MarkWriter =
    fn(&BTreeMap<String, String>, &str) -> wezterm_attention::protocol::Result<LifecycleResult>;

pub(super) const MARK_WRITERS: [(&str, MarkWriter); 3] = [
    ("mark activity", |env, obs| {
        let unix = "00000000012345678900";
        apply_mark_activity(env, "notify", "tester", None, None, None, obs, unix)
    }),
    ("mark review", |env, _| apply_mark_review(env, "tester")),
    ("mark clear", |env, obs| {
        apply_mark_clear(env, "tester", obs)
    }),
];

#[track_caller]
pub(super) fn refused(
    setup: &Setup,
    env: &BTreeMap<String, String>,
    ev: &ProviderEvent,
) -> Diagnostic {
    let res = apply_provider_event(ev, env, &mono_ns(900), &setup.ports()).expect("refusal result");
    assert_eq!(res.disposition, "ignored", "{}: {res:?}", ev.source_event);
    res.diagnostic.expect("a refusal says why")
}

/// The delivery a consumer would receive for `outcome`, if it would receive one.
pub(super) fn delivered(outcome: &HookOutcome) -> Option<Value> {
    wezterm_attention::consumer::delivery_bytes(outcome, NotRequested, NotRequested)
        .ok()
        .map(|b| serde_json::from_slice(&b).expect("delivery JSON"))
}

/// Leave a helper shell between the agent and the hook that names it.
pub(super) fn interpose_helper_shell(setup: &Setup) {
    setup
        .processes
        .set(4500, Found(process_facts(4500, AGENT_PID, Absent)));
    setup
        .processes
        .change(HOOK_PID, |hook| hook.parent_pid = 4500);
}

pub(super) fn start(provider: &str, session: &str) -> ProviderEvent {
    start_from(provider, session, "startup")
}

/// A lead session start with source `source`, in the shape `provider` sends.
pub(super) fn start_from(provider: &str, session: &str, source: &str) -> ProviderEvent {
    if provider == "pi" {
        event(
            "pi",
            "session_start",
            session,
            json!({"start_source":source}),
        )
    } else {
        event(provider, "SessionStart", session, json!({"source":source}))
    }
}

#[track_caller]
pub(super) fn apply_as(
    setup: &Setup,
    env: &BTreeMap<String, String>,
    ev: &ProviderEvent,
    observation: &str,
) -> LifecycleResult {
    apply_provider_event(ev, env, observation, &setup.ports()).expect("event applies")
}

pub(super) fn launch_of(claim: &Value) -> String {
    claim["launch_id"]
        .as_str()
        .expect("claim launch")
        .to_owned()
}

/// Put another agent in the pane: `agent` started by the shell, running `hook`.
pub(super) fn start_agent(setup: &Setup, agent: i32, hook: i32) -> BTreeMap<String, String> {
    let mut facts = process_facts(agent, SHELL_PID, Device(PANE_TTY_DEVICE));
    facts.terminal_foreground_group = agent;
    setup.processes.set(agent, Found(facts));
    setup
        .processes
        .set(hook, Found(process_facts(hook, agent, Absent)));
    *setup.processes.own.lock().unwrap() = hook;
    env_with(&setup.agent_env(), ENV_HOST, &agent.to_string())
}

pub(super) fn reuse_agent_pid(setup: &Setup) {
    setup
        .processes
        .change(AGENT_PID, |agent| agent.start.microseconds += 1);
}

pub(super) fn change_boot_session(setup: &Setup) {
    *setup.processes.boot.lock().unwrap() = Some("1f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b".into());
}

const GONE_AGENT_CASES: [(&str, Arrangement); 3] = [
    ("killed without a session end", |s| {
        s.processes.set(AGENT_PID, Gone)
    }),
    ("its pid now another process's", reuse_agent_pid),
    ("started before the machine rebooted", change_boot_session),
];

fn rebind_socket(path: &Path) -> UnixListener {
    let _ = fs::remove_file(path);
    thread::sleep(Duration::from_millis(5));
    UnixListener::bind(path).expect("rebind socket")
}

fn count_listings(setup: &Setup) -> Arc<AtomicUsize> {
    let listings = Arc::new(AtomicUsize::new(0));
    let counted = listings.clone();
    *setup.panes.on_list.lock().unwrap() = Some(Arc::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    listings
}

fn publication_for(setup: &Setup, launch: &str) -> Vec<u8> {
    let (address, _) = pane_address(&setup.env).expect("address");
    wezterm_attention::wezterm::publication_bytes(&address, Some(launch)).expect("publication")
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
        read.is_multiple_of(2).then(|| Found(changed.clone()))
    }));
}

#[track_caller]
fn check_all_refused(
    setup: &Setup,
    env: &BTreeMap<String, String>,
    code: DiagnosticCode,
    needle: &str,
) {
    for ev in every_action() {
        let d = refused(setup, env, &ev);
        assert_eq!(d.code, code, "{}: {d:?}", ev.source_event);
        if !needle.is_empty() {
            assert!(d.message.contains(needle), "{needle}: {d:?}");
        }
    }
}

struct SelfClaimHarness {
    setup: Setup,
    env: BTreeMap<String, String>,
}

impl SelfClaimHarness {
    fn fresh() -> Self {
        let setup = Setup::new();
        let env = setup.agent_env();
        Self { setup, env }
    }

    fn seeded() -> Self {
        let setup = seeded_agent_claim();
        let env = setup.agent_env();
        Self { setup, env }
    }

    /// First agent claims session "a"; returns harness as successor (4100/5100) + first claim.
    fn successor() -> (Self, Value) {
        let h = Self::fresh();
        h.apply(&start("claude", "a"), 200);
        let first = h.claim().expect("first claim");
        let env = start_agent(&h.setup, 4100, 5100);
        let next = Self {
            setup: h.setup,
            env,
        };
        (next, first)
    }

    fn apply(&self, ev: &ProviderEvent, at: u128) -> LifecycleResult {
        apply_as(&self.setup, &self.env, ev, &mono_ns(at))
    }

    #[track_caller]
    fn apply_ok(&self, ev: &ProviderEvent, at: u128) {
        assert_eq!(self.apply(ev, at).disposition, "applied");
    }

    fn hook_outcome(&self, p: &str, name: &str, s: &str, patch: Value, at: u128) -> HookOutcome {
        let ev = event(p, name, s, patch);
        apply_provider_event_with_outcome(&ev, &self.env, &mono_ns(at), &self.setup.ports())
    }

    #[track_caller]
    fn refused(&self, ev: &ProviderEvent) -> Diagnostic {
        refused(&self.setup, &self.env, ev)
    }

    #[track_caller]
    fn expect_refused(&self, ev: &ProviderEvent, code: DiagnosticCode, label: &str) {
        let before = self.records();
        let d = self.refused(ev);
        assert_eq!(d.code, code, "{label}: {d:?}");
        assert_eq!(self.records(), before, "{label}");
    }

    fn claim(&self) -> Option<Value> {
        stored_claim(&self.setup)
    }

    fn launch(&self) -> String {
        launch_of(&self.claim().expect("claim"))
    }

    fn records(&self) -> BTreeMap<PathBuf, String> {
        records(&self.setup)
    }
}

/// Point the pane directory outside the state root with a sentinel under `relative`.
fn plant_outside_pane(setup: &Setup, relative: &Path) -> PathBuf {
    let pane = setup.pane_dir();
    let outside = setup._scratch.0.join("outside");
    let planted = outside.join(relative);
    fs::create_dir_all(&planted).expect("outside dir");
    let kept = planted.join("kept.txt");
    fs::write(&kept, "kept\n").expect("sentinel");
    fs::create_dir_all(pane.parent().unwrap()).expect("pane parent");
    std::os::unix::fs::symlink(&outside, pane).expect("link pane outside root");
    kept
}

/// An agent that claimed the pane for itself and is thinking in session "s".
fn thinking_agent(setup: &Setup) -> PathBuf {
    let env = setup.agent_env();
    apply_as(setup, &env, &start("claude", "s"), &mono_ns(200));
    apply_as(setup, &env, &prompt_go("s"), &mono_ns(300));
    let launch = launch_of(&stored_claim(setup).expect("agent claim"));
    let binding = binding_dir(setup, "claude", "s", &launch);
    let act: Value = read_json_file(binding.join("activity.json"));
    assert_eq!(act["type"], "thinking");
    binding
}

fn prompt_env(setup: &Setup) -> BTreeMap<String, String> {
    let mut env = setup.env.clone();
    env.remove(ENV_LAUNCH);
    env
}

fn return_to_prompt(setup: &Setup) -> Option<LifecycleResult> {
    prompt_return_after_agent_exit(&prompt_env(setup), &mono_ns(400), &setup.ports())
        .expect("prompt return")
}

#[test]
fn an_inherited_launch_id_needs_no_host_assertion_or_process_probe() {
    let setup = Setup::claimed();
    *setup.processes.supported.lock().unwrap() = false;
    *setup.processes.boot.lock().unwrap() = None;
    setup.processes.table.lock().unwrap().clear();
    let env = env_with(&setup.env, ENV_SELF, "0");
    let started = apply_as(&setup, &env, &start("codex", "s"), &mono_ns(200));
    assert_eq!(started.disposition, "applied");
    let patch = json!({"tool_name":"shell","tool_use_id":"call-1"});
    let tool = event("codex", "PreToolUse", "s", patch);
    let outcome = apply_provider_event_with_outcome(&tool, &env, &mono_ns(300), &setup.ports());
    assert_eq!(outcome.result.expect("tool applies").disposition, "applied");
    assert!(outcome.admission.is_some(), "rich admission stays with it");
    let dir = setup.binding_dir("codex", "s");
    assert!(dir.join("lifecycle.json").exists());
}

#[test]
fn a_stale_inherited_launch_id_never_falls_through_to_the_agent_s_own_claim() {
    let h = SelfClaimHarness::seeded();
    let before = h.records();
    for (launch, expected) in [
        ("00000000-0000-4000-8000-0000000005ff", ClaimStale),
        ("not-a-uuid", RecordInvalid),
    ] {
        let env = env_with(&h.env, ENV_LAUNCH, launch);
        check_all_refused(&h.setup, &env, expected, "");
    }
    assert_eq!(h.records(), before);
}

#[test]
fn a_shell_claim_refuses_every_event_that_lacks_its_launch_id() {
    let setup = shell_claim_with_sessions();
    let before = records(&setup);
    check_all_refused(&setup, &setup.agent_env(), ClaimStale, "shell claim");
    assert_eq!(records(&setup), before);
}

#[test]
fn an_agent_s_own_claim_keeps_lifecycle_facts_and_delivers_its_events() {
    let h = SelfClaimHarness::seeded();
    h.apply_ok(&start("codex", "s"), 200);
    let bound = binding_id("codex", "s", AGENT_LAUNCH);
    let binding = binding_dir(&h.setup, "codex", "s", AGENT_LAUNCH);
    let call = json!({"tool_name":"shell","tool_use_id":"call-1"});
    for (at, name, patch) in [
        (300, "PreToolUse", call),
        (400, "Stop", json!({"stop_hook_active":false})),
    ] {
        let outcome = h.hook_outcome("codex", name, "s", patch, at);
        let result = outcome.result.as_ref().expect("event applies");
        assert_eq!(result.disposition, "applied", "{name}");
        assert!(result.diagnostic.is_none(), "{name}");
        assert_eq!(outcome.persistence.activity, Confirmed, "{name}");
        let delivery = delivered(&outcome).expect("reaches consumers");
        assert_eq!(delivery["scope"]["launch_id"], AGENT_LAUNCH, "{name}");
        assert_eq!(delivery["scope"]["target"]["binding_id"], bound, "{name}");
    }
    let snapshot: Value = read_json_file(binding.join("lifecycle.json"));
    assert_eq!(snapshot["launch_id"], AGENT_LAUNCH);
    assert_eq!(snapshot["binding_id"], bound);
}

#[test]
fn a_session_its_agent_switched_away_from_keeps_no_lifecycle_fact_and_reaches_no_consumer() {
    let h = SelfClaimHarness::seeded();
    let lifecycle =
        |s: &str| binding_dir(&h.setup, "claude", s, AGENT_LAUNCH).join("lifecycle.json");
    h.apply_ok(&start("claude", "s1"), 200);
    let switched = h.apply(&start_from("claude", "s2", "clear"), 300);
    assert!(matches!(
        switched.disposition.as_str(),
        "applied" | "replaced"
    ));
    let c2 = json!({"tool_name":"Bash","tool_use_id":"call-2"});
    let cur = h.hook_outcome("claude", "PostToolUse", "s2", c2, 400);
    assert_eq!(cur.persistence.lifecycle, Confirmed);
    assert!(delivered(&cur).is_some());
    let before = h.records();
    let c1 = json!({"tool_name":"Bash","tool_use_id":"call-1"});
    // PreToolUse/Stop fail at the activity check; PostToolUse writes no activity,
    // so only lifecycle's own binding check guards it.
    for (at, name, patch) in [
        (500, "PreToolUse", c1.clone()),
        (600, "PostToolUse", c1),
        (700, "Stop", json!({"stop_hook_active":false})),
    ] {
        let outcome = h.hook_outcome("claude", name, "s1", patch, at);
        assert_ne!(outcome.persistence.lifecycle, Confirmed, "{name}");
        assert!(delivered(&outcome).is_none(), "{name}");
        assert!(!lifecycle("s1").exists(), "{name}");
        assert_eq!(h.records(), before, "{name}");
    }
}

#[test]
fn switched_off_or_unsupported_self_claim_never_takes_a_weaker_path() {
    let h = SelfClaimHarness::seeded();
    let before = h.records();
    for value in ["0", "", "no", "true"] {
        let env = env_with(&h.env, ENV_SELF, value);
        check_all_refused(&h.setup, &env, ClaimStale, "switched off");
    }
    *h.setup.processes.supported.lock().unwrap() = false;
    check_all_refused(&h.setup, &h.env, ClaimStale, "platform");
    assert_eq!(h.records(), before);
    *h.setup.processes.supported.lock().unwrap() = true;
    let env = env_with(&h.env, ENV_SELF, "1");
    apply_as(&h.setup, &env, &start("codex", "s"), &mono_ns(200));
    let tool = event("codex", "PreToolUse", "s", json!({"tool_name":"shell"}));
    let res = apply_as(&h.setup, &env, &tool, &mono_ns(300));
    assert_eq!(res.disposition, "applied");
}

#[track_caller]
fn assert_origin_refused(label: &str, arrange: impl FnOnce(&Setup, &mut BTreeMap<String, String>)) {
    let mut h = SelfClaimHarness::seeded();
    let claim = h.claim().unwrap();
    h.apply(&start("codex", "s"), 200);
    arrange(&h.setup, &mut h.env);
    let before = h.records();
    check_all_refused(&h.setup, &h.env, SelfClaimParentUnverified, "");
    assert_eq!(h.records(), before, "{label}");
    assert_eq!(h.claim().as_ref(), Some(&claim), "{label}");
}

#[test]
fn a_hook_whose_origin_is_not_proven_changes_nothing() {
    assert_origin_refused("missing", |_, e| {
        e.remove(ENV_HOST);
    });
    for pid in [
        "",
        "0",
        "04000",
        "+4000",
        "-4000",
        " 4000",
        "$PPID",
        "2147483648",
        "99999999999999999999999",
    ] {
        assert_origin_refused(pid, |_, e| {
            e.insert(ENV_HOST.into(), pid.into());
        });
    }
    assert_origin_refused("relay", |s, _| {
        let relay = process_facts(6000, SHELL_PID, Device(PANE_TTY_DEVICE));
        s.processes.set(6000, Found(relay));
        s.processes.change(HOOK_PID, |h| h.parent_pid = 6000);
    });
    assert_origin_refused("helper", |s, _| interpose_helper_shell(s));
    assert_origin_refused("traced", |s, _| {
        s.processes.change(HOOK_PID, |h| h.traced = true)
    });
    assert_origin_refused("orphaned", |s, e| {
        s.processes.change(HOOK_PID, |h| h.parent_pid = 1);
        e.insert(ENV_HOST.into(), "1".into());
    });
    assert_origin_refused("other uid", |s, _| {
        s.processes.change(AGENT_PID, |a| a.uid = 0)
    });
    assert_origin_refused("zombie", |s, _| {
        s.processes.change(AGENT_PID, |a| a.zombie = true)
    });
    assert_origin_refused("agent?", |s, _| s.processes.set(AGENT_PID, ProcUnknown));
    assert_origin_refused("hook?", |s, _| s.processes.set(HOOK_PID, ProcUnknown));
    assert_origin_refused("pid reused", |s, _| {
        change_second_process_read(s, AGENT_PID, |f| f.start.seconds += 1)
    });
    assert_origin_refused("reparented", |s, _| {
        change_second_process_read(s, HOOK_PID, |f| f.parent_pid = 1)
    });
}

#[test]
fn a_hook_under_another_parent_is_told_the_registration_that_works() {
    let h = SelfClaimHarness::fresh();
    interpose_helper_shell(&h.setup);
    let d = h.refused(&start("claude", "s"));
    assert_eq!(d.code, SelfClaimParentUnverified);
    let hint =
        "register the hook as `WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event ...`";
    assert!(d.message.contains("inherited"), "{d:?}");
    assert!(d.message.contains(hint), "{d:?}");
}

#[test]
fn a_detached_hook_and_one_that_holds_the_terminal_both_prove_their_agent() {
    for term in [Absent, Device(PANE_TTY_DEVICE)] {
        let h = SelfClaimHarness::seeded();
        h.setup.processes.set_terminal(HOOK_PID, term);
        let stop = event("claude", "Stop", "s", json!({"stop_hook_active":false}));
        for (ev, at) in [
            (start("claude", "s"), 300),
            (prompt_go("s"), 400),
            (stop, 500),
        ] {
            h.apply_ok(&ev, at);
        }
    }
}

#[test]
fn only_a_known_absent_terminal_lets_the_parent_s_terminal_decide() {
    let tool = event("codex", "PreToolUse", "s", json!({"tool_name":"shell"}));
    for (pid, term, code) in [
        (HOOK_PID, TermUnknown, ProbeUnavailable),
        (HOOK_PID, Device(PANE_TTY_DEVICE + 1), UnsafeTty),
        (AGENT_PID, TermUnknown, ProbeUnavailable),
        (AGENT_PID, Absent, SessionDetached),
        (AGENT_PID, Device(PANE_TTY_DEVICE + 7), UnsafeTty),
    ] {
        let h = SelfClaimHarness::seeded();
        h.setup.processes.set_terminal(pid, term);
        h.expect_refused(&tool, code, &format!("pid={pid} {term:?}"));
    }
    let h = SelfClaimHarness::seeded();
    h.setup.processes.devices.lock().unwrap().clear();
    h.expect_refused(&tool, UnsafeTty, "no device");

    let h = SelfClaimHarness::seeded();
    *h.setup.processes.boot.lock().unwrap() = None;
    h.expect_refused(&tool, ProbeUnavailable, "no boot id");
}

#[test]
fn a_session_start_needs_the_mux_to_list_the_pane_once_on_the_agent_s_terminal() {
    let check = |code: DiagnosticCode, rows: Option<Vec<PaneRow>>| {
        let h = SelfClaimHarness::seeded();
        h.setup.panes.set(rows);
        h.expect_refused(&start("codex", "s"), code, &format!("{code:?}"));
    };
    let r42 = pane_row("42", Some("/dev/ttys777"));
    check(RealmUnavailable, None);
    check(UnsafeTty, Some(vec![pane_row("43", Some("/dev/ttys777"))]));
    check(UnsafeTty, Some(vec![r42.clone(), r42]));
    check(UnsafeTty, Some(vec![pane_row("42", None)]));
}

#[test]
fn a_socket_replaced_while_the_agent_is_checked_proves_nothing() {
    let h = SelfClaimHarness::seeded();
    let socket = PathBuf::from(&h.setup.env["WEZTERM_UNIX_SOCKET"]);
    let replacement = Mutex::new(None::<UnixListener>);
    *h.setup.panes.on_list.lock().unwrap() = Some(Arc::new(move || {
        *replacement.lock().unwrap() = Some(rebind_socket(&socket));
    }));
    h.expect_refused(&start("codex", "s"), IncarnationChanged, "socket replaced");
}

#[test]
fn an_agent_s_first_session_start_claims_the_pane_for_its_own_process() {
    for provider in ["claude", "codex", "pi"] {
        let h = SelfClaimHarness::fresh();
        h.apply_ok(&start(provider, "s"), 200);
        let claim = h.claim().expect("start claimed pane");
        let agent = h.setup.processes.facts(AGENT_PID);
        assert_eq!(claim["owner_pid"], AGENT_PID.to_string());
        assert_eq!(claim["owner_started_sec"], agent.start.seconds.to_string());
        assert_eq!(
            claim["owner_started_usec"],
            agent.start.microseconds.to_string()
        );
        assert_eq!(claim["owner_boot_session_id"], BOOT_SESSION);
        assert_eq!(claim["tty_path"], h.setup.tty.path);
        assert_eq!(claim["tty_fingerprint"], h.setup.tty.fingerprint);
        let launch = launch_of(&claim);
        Uuid::parse_str(&launch).expect("fresh launch id");
        assert!(!h.env.contains_key(ENV_LAUNCH));
        let dir = binding_dir(&h.setup, provider, "s", &launch);
        assert!(dir.join("binding.json").exists());
        let expected = publication_for(&h.setup, &launch);
        assert_eq!(
            h.setup
                .tty
                .writes
                .lock()
                .unwrap()
                .last()
                .expect("published"),
            &expected
        );
    }
}

#[test]
fn a_claim_the_terminal_refused_is_kept_and_published_at_the_next_session_start() {
    let h = SelfClaimHarness::fresh();
    let refuse = |yes| h.setup.tty.refuses_writes.store(yes, Ordering::SeqCst);
    refuse(true);
    let result = h.apply(&start("claude", "s"), 200);
    assert_eq!(result.disposition, "applied");
    assert_eq!(diag_code(&result), Some(UnsafeTty));
    let claim = h.claim().expect("claim kept");
    let launch = launch_of(&claim);
    assert!(h.setup.tty.writes.lock().unwrap().is_empty());

    // Dropped-field diagnostic takes precedence over the pending TTY publication diagnostic.
    let patch = json!({"source":"clear","model":"m".repeat(300)});
    let dropped = event("claude", "SessionStart", "t", patch);
    assert!(dropped.diagnostic.is_some());
    let result = h.apply(&dropped, 300);
    assert_ne!(result.disposition, "ignored");
    let fields = result
        .diagnostic
        .as_ref()
        .and_then(|d| d.context.get("dropped_fields").cloned());
    assert_eq!(fields, Some(json!(["model"])));

    let result = h.apply(&prompt_go("t"), 400);
    assert_eq!(result.disposition, "applied");
    assert!(result.diagnostic.is_none());

    refuse(false);
    let result = h.apply(&start_from("claude", "t", "resume"), 500);
    assert_ne!(result.disposition, "ignored");
    assert!(result.diagnostic.is_none());
    assert_eq!(h.claim().as_ref(), Some(&claim));
    let expected = [publication_for(&h.setup, &launch)];
    assert_eq!(*h.setup.tty.writes.lock().unwrap(), expected);
}

#[test]
fn only_a_session_start_claims_a_pane() {
    let h = SelfClaimHarness::fresh();
    let listings = count_listings(&h.setup);
    for ev in every_action()
        .into_iter()
        .filter(|e| e.action != ProviderAction::Binding)
    {
        assert_eq!(h.refused(&ev).code, ClaimStale, "{}", ev.source_event);
    }
    assert!(h.claim().is_none());
    assert_eq!(listings.load(Ordering::SeqCst), 0);
}

#[test]
fn a_later_event_proves_its_agent_against_the_claim_without_asking_the_mux() {
    let h = SelfClaimHarness::fresh();
    let listings = count_listings(&h.setup);
    h.apply(&start("claude", "s"), 200);
    assert_eq!(listings.load(Ordering::SeqCst), 1);
    h.setup.panes.set(None);
    for (name, patch, at) in [
        ("UserPromptSubmit", json!({"prompt":"go"}), 300),
        ("PreToolUse", json!({"tool_name":"Bash"}), 400),
        ("PostToolUse", json!({"tool_name":"Bash"}), 500),
        ("Stop", json!({"stop_hook_active":false}), 600),
    ] {
        let result = h.apply(&event("claude", name, "s", patch), at);
        assert_ne!(result.disposition, "ignored", "{name}: {result:?}");
        assert!(result.diagnostic.is_none(), "{name}: {result:?}");
    }
    assert_eq!(listings.load(Ordering::SeqCst), 1);
}

#[test]
fn a_later_event_is_refused_unless_its_agent_still_runs_on_the_claim_s_terminal() {
    fn edit_claim(s: &Setup, key: &str, val: Value) {
        let mut claim = stored_claim(s).expect("claim");
        claim[key] = val;
        install(s, &claim);
    }
    let tool = bash("s");
    let check = |label: &str, code: DiagnosticCode, arrange: EnvArrangement| {
        let mut h = SelfClaimHarness::fresh();
        h.apply(&start("claude", "s"), 200);
        arrange(&h.setup, &mut h.env);
        let listings = count_listings(&h.setup);
        h.expect_refused(&tool, code, label);
        assert_eq!(listings.load(Ordering::SeqCst), 0, "{label}");
    };
    check("other tty", UnsafeTty, |s, _| {
        edit_claim(s, "tty_path", json!("/dev/ttys778"));
        s.processes
            .devices
            .lock()
            .unwrap()
            .insert("/dev/ttys778".into(), PANE_TTY_DEVICE + 1);
    });
    check("new fingerprint", UnsafeTty, |s, _| {
        edit_claim(s, "tty_fingerprint", json!("e".repeat(64)))
    });
    check("other agent", ClaimStale, |s, env| {
        *env = start_agent(s, 4100, 5100)
    });
    check("pid reused", ClaimStale, |s, _| reuse_agent_pid(s));
    check("other boot", ClaimStale, |s, _| change_boot_session(s));
    check("socket rebound", IncarnationChanged, |s, _| {
        let socket = PathBuf::from(&s.env["WEZTERM_UNIX_SOCKET"]);
        let replaced = AtomicBool::new(false);
        let holder = Mutex::new(None::<UnixListener>);
        *s.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
            if pid == AGENT_PID && !replaced.swap(true, Ordering::SeqCst) {
                *holder.lock().unwrap() = Some(rebind_socket(&socket));
            }
            None
        }));
    });
}

#[test]
fn an_agent_that_is_not_the_foreground_job_does_not_claim_but_keeps_its_claim_when_backgrounded() {
    let h = SelfClaimHarness::fresh();
    let set_fg = |fg| {
        h.setup
            .processes
            .change(AGENT_PID, |a| a.terminal_foreground_group = fg)
    };
    set_fg(SHELL_PID);
    let d = h.refused(&start("claude", "s"));
    assert_eq!(d.code, ClaimStale);
    assert!(d.message.contains("foreground") && h.claim().is_none());

    set_fg(AGENT_PID);
    h.apply(&start("claude", "s"), 200);
    let claim = h.claim().expect("claimed in foreground");
    set_fg(SHELL_PID);
    h.apply_ok(&prompt_go("s"), 300);
    let resumed = h.apply(&start_from("claude", "s", "resume"), 400);
    assert_ne!(resumed.disposition, "ignored");
    assert_eq!(h.claim().as_ref(), Some(&claim));
}

// A launcher such as npm's `codex` leads the foreground process group and runs
// the native agent inside it.
#[test]
fn an_agent_in_the_foreground_job_claims_without_leading_it() {
    let h = SelfClaimHarness::fresh();
    h.setup.processes.change(AGENT_PID, |a| {
        a.process_group = SHELL_PID + 1;
        a.terminal_foreground_group = SHELL_PID + 1;
    });
    h.apply_ok(&start("codex", "s"), 200);
    let claim = h.claim().expect("claimed");
    assert_eq!(claim["owner_pid"], AGENT_PID.to_string());
}

#[test]
fn the_same_agent_starting_again_keeps_its_claim_exactly() {
    let h = SelfClaimHarness::fresh();
    h.apply(&start("claude", "s"), 200);
    let first = fs::read(claim_path(&h.setup)).expect("claim bytes");
    let res = h.apply(&start_from("claude", "t", "clear"), 300);
    assert_eq!(res.disposition, "replaced");
    assert_eq!(fs::read(claim_path(&h.setup)).expect("claim bytes"), first);
}

#[test]
fn sequential_agents_in_one_pane_get_distinct_launch_ids() {
    let h = SelfClaimHarness::fresh();
    h.apply(&start("claude", "a"), 200);
    let first = h.launch();
    let end = event("claude", "SessionEnd", "a", json!({"reason":"other"}));
    h.apply(&end, 300);
    h.setup.processes.set(AGENT_PID, Gone);
    h.setup.processes.set(HOOK_PID, Gone);
    let second_env = start_agent(&h.setup, 4100, 5100);
    let res = apply_as(&h.setup, &second_env, &start("codex", "b"), &mono_ns(400));
    assert_eq!(res.disposition, "applied");
    let claim = h.claim().expect("second claim");
    assert_ne!(first, launch_of(&claim));
    assert_eq!(claim["owner_pid"], "4100");
    let dir = binding_dir(&h.setup, "claude", "a", &first);
    assert!(dir.join("end.json").exists());
}

#[test]
fn a_successor_binds_after_its_predecessor_is_proven_gone() {
    let tool = bash("b");
    for (label, retire) in GONE_AGENT_CASES {
        let (h, first) = SelfClaimHarness::successor();
        retire(&h.setup);
        h.apply_ok(&start("claude", "b"), 300);
        assert_ne!(launch_of(&first), h.launch(), "{label}");
        h.apply_ok(&tool, 400);
    }
}

#[test]
fn a_running_or_unreadable_owner_keeps_the_pane() {
    let check = |label: &str, code: DiagnosticCode, arrange: Arrangement| {
        let (h, claim) = SelfClaimHarness::successor();
        arrange(&h.setup);
        h.expect_refused(&start("claude", "b"), code, label);
        assert_eq!(h.claim().as_ref(), Some(&claim), "{label}");
    };
    check("running", ClaimStale, |_| {});
    check("zombie", ProbeUnavailable, |s| {
        s.processes.change(AGENT_PID, |a| a.zombie = true)
    });
    check("unreadable", ProbeUnavailable, |s| {
        s.processes.set(AGENT_PID, ProcUnknown)
    });
    // An unreadable boot id proves neither the prior owner gone nor the new agent's identity.
    let (h, claim) = SelfClaimHarness::successor();
    h.setup.processes.set(AGENT_PID, Gone);
    *h.setup.processes.boot.lock().unwrap() = None;
    assert_eq!(h.refused(&start("claude", "b")).code, ProbeUnavailable);
    assert_eq!(h.claim().as_ref(), Some(&claim));
}

#[test]
fn any_session_start_takes_the_pane_from_an_exited_agent_and_no_other_event_does() {
    let tool = bash("b");
    for source in ["startup", "compact", "clear", "resume"] {
        let (h, first) = SelfClaimHarness::successor();
        let before = h.records();
        let ev = start_from("claude", "b", source);
        assert_eq!(h.refused(&ev).code, ClaimStale, "{source}");
        h.setup.processes.set(AGENT_PID, Gone);
        assert_eq!(h.refused(&tool).code, ClaimStale, "{source}");
        assert_eq!(h.records(), before, "{source}");
        h.apply_ok(&ev, 300);
        assert_ne!(h.launch(), launch_of(&first), "{source}");
        h.apply_ok(&tool, 400);
    }
}

#[test]
fn two_racing_first_hooks_of_one_agent_end_with_one_claim_both_resolve_to() {
    let h = SelfClaimHarness::fresh();
    // Barrier aligns both threads after proving the agent and before taking the claim lock.
    let gate = Arc::new(std::sync::Barrier::new(2));
    *h.setup.panes.on_list.lock().unwrap() = Some(Arc::new(move || {
        gate.wait();
    }));
    let results: Vec<_> = thread::scope(|scope| {
        let hooks: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| h.apply(&start("claude", "s"), 200)))
            .collect();
        hooks.into_iter().map(|t| t.join().unwrap()).collect()
    });
    *h.setup.panes.on_list.lock().unwrap() = None;
    let dispositions: BTreeSet<_> = results.iter().map(|r| r.disposition.as_str()).collect();
    assert_eq!(dispositions, BTreeSet::from(["applied", "confirmed"]));
    let launch = h.launch();
    let launches: Vec<_> = fs::read_dir(setup_launch_dir(&h.setup, &launch).parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(launches, [launch], "both resolved to the one claim");
}

#[cfg(target_os = "macos")]
fn run_registered(setup: &Setup, shell: &[&str], command: &str) -> String {
    let mut cmd = Command::new(shell[0]);
    cmd.args(&shell[1..])
        .arg(command)
        .env_clear()
        .envs(&prompt_env(setup));
    let body = payload("claude", "SessionStart", "s", json!({"source":"startup"}));
    let output = run_with_json(&mut cmd, &body);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("attention: "))
        .and_then(|line| line.split(':').next())
        .unwrap_or_else(|| panic!("the writer said nothing: {stderr}"))
        .to_owned()
}

// Self-claim is macOS-only; reaching terminal/mux errors proves $PPID matched.
#[cfg(target_os = "macos")]
#[test]
fn the_registered_hook_command_hands_the_agent_s_own_pid_to_the_writer() {
    let setup = Setup::new();
    let checkout = setup._scratch.0.join("checkout");
    fs::create_dir_all(checkout.join("bin")).unwrap();
    fs::create_dir_all(checkout.join("libexec")).unwrap();
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bin/attention");
    let bin = checkout.join("bin/attention");
    fs::copy(src, &bin).unwrap();
    let libexec = checkout.join("libexec/attention-rs");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_attention"), libexec).unwrap();
    let invoke = format!("{} hooks event claude SessionStart", bin.to_str().unwrap());
    let registered = format!("{ENV_HOST}=$PPID exec {invoke}");
    let past_parent = ["unsafe_tty", "session_detached", "realm_unavailable"];
    let mut shells = vec![vec!["/bin/sh", "-c"], vec!["/bin/bash", "-c"]];
    if Path::new("/bin/zsh").exists() {
        shells.push(vec!["/bin/zsh", "-lc"]);
    }
    for shell in &shells {
        let code = run_registered(&setup, shell, &registered);
        assert!(past_parent.contains(&code.as_str()), "{shell:?}: {code}");
    }
    // A lingering shell, relay subshell, or missing assignment fails parent verification.
    for command in [
        format!("{ENV_HOST}=$PPID {invoke}; true"),
        format!("export {ENV_HOST}=$PPID; /bin/sh -c 'exec {invoke}'; true"),
        format!("exec {invoke}"),
    ] {
        let code = run_registered(&setup, &["/bin/sh", "-c"], &command);
        assert_eq!(code, "self_claim_parent_unverified", "{command}");
    }
    assert!(stored_claim(&setup).is_none());
}

#[test]
fn a_claim_removes_a_stale_absence_probe_only_inside_the_state_root() {
    let claims: [(&str, Arrangement); 2] = [
        ("shell claim", |s| s.claim()),
        ("agent claim", |s| {
            apply_as(s, &s.agent_env(), &start("claude", "s"), &mono_ns(200));
        }),
    ];
    for (label, claim) in claims {
        let setup = Setup::new();
        let pane = setup.pane_dir();
        fs::create_dir_all(&pane).unwrap();
        let probe = pane.join("absence-probe.json");
        fs::write(&probe, "{}").unwrap();
        claim(&setup);
        assert!(stored_claim(&setup).is_some() && !probe.exists(), "{label}");

        let setup = Setup::new();
        let kept = plant_outside_pane(&setup, Path::new("absence-probe.json"));
        claim(&setup);
        assert!(stored_claim(&setup).is_some(), "{label}");
        assert_eq!(
            fs::read_to_string(kept).ok().as_deref(),
            Some("kept\n"),
            "{label}"
        );
    }
}

// Reasserting an existing claim proves the pane is live, so any prior absence
// probe must not remain to pair with a later sweep.
#[test]
fn a_claim_kept_as_it_stands_still_removes_a_stale_absence_probe() {
    fn check(label: &str, setup: &Setup, reassert: impl FnOnce(&Setup, &Value)) {
        let claim = stored_claim(setup).expect("claim");
        let probe = claim_path(setup).with_file_name("absence-probe.json");
        fs::write(&probe, "{}").unwrap();
        reassert(setup, &claim);
        assert_eq!(stored_claim(setup), Some(claim), "{label}");
        assert!(!probe.exists(), "{label}");
    }
    let setup = Setup::claimed();
    check("shell", &setup, |s, claim| {
        let env = env_with(&s.env, ENV_LAUNCH, &launch_of(claim));
        wezterm_attention::claim_launch(&env, &s.ports()).expect("claim succeeds");
    });
    let h = SelfClaimHarness::fresh();
    h.apply(&start("claude", "s"), 200);
    check("agent", &h.setup, |s, _| {
        let res = apply_as(s, &s.agent_env(), &start("claude", "s"), &mono_ns(300));
        assert_ne!(res.disposition, "ignored");
    });
}

#[test]
fn a_pi_clear_removes_its_review_only_inside_the_state_root() {
    let hash = wezterm_attention::protocol::sha256_hex(b"pi-bus");
    let review_path = Path::new("reviews").join(format!("{hash}.json"));
    let pi_env: [(&str, ClaimedEnv); 2] = [
        ("shell claim", |s| {
            s.claim();
            s.env.clone()
        }),
        ("agent claim", |s| s.agent_env()),
    ];
    let clear = event("pi", "bus", "s", json!({"state":"clear"}));
    let marked = event("pi", "bus", "s", json!({"state":"review"}));
    for (label, env_for) in pi_env {
        let setup = Setup::new();
        let env = env_for(&setup);
        let review = setup.pane_dir().join(&review_path);
        apply_as(&setup, &env, &start("pi", "s"), &mono_ns(200));
        apply_as(&setup, &env, &marked, &mono_ns(300));
        assert!(review.exists(), "{label}");
        apply_as(&setup, &env, &clear, &mono_ns(400));
        assert!(!review.exists(), "{label}");

        let setup = Setup::new();
        let kept = plant_outside_pane(&setup, &review_path);
        let env = env_for(&setup);
        apply_as(&setup, &env, &start("pi", "s"), &mono_ns(200));
        let cleared = apply_as(&setup, &env, &clear, &mono_ns(300));
        assert_ne!(cleared.disposition, "ignored", "{label}");
        assert_eq!(
            fs::read_to_string(kept).ok().as_deref(),
            Some("kept\n"),
            "{label}"
        );
    }
}

#[test]
fn the_prompt_clears_the_activity_of_an_agent_proven_gone() {
    for (label, retire) in GONE_AGENT_CASES {
        let setup = Setup::new();
        let binding = thinking_agent(&setup);
        let claim = stored_claim(&setup);
        retire(&setup);
        let result = return_to_prompt(&setup).expect("prompt return ran");
        assert_eq!(result.disposition, "applied", "{label}: {result:?}");
        let clear: Value = read_json_file(binding.join("activity-clear.json"));
        assert_eq!(clear["observed_mono_ns"], mono_ns(400));
        assert_eq!(stored_claim(&setup), claim, "{label}");
    }
}

#[test]
fn the_prompt_leaves_activity_whose_agent_is_not_proven_gone() {
    let check = |label: &str, arrange: Arrangement| {
        let setup = Setup::new();
        thinking_agent(&setup);
        arrange(&setup);
        let before = records(&setup);
        assert!(return_to_prompt(&setup).is_none(), "{label}");
        assert_eq!(records(&setup), before, "{label}");
    };
    check("running", |_| {});
    check("zombie", |s| {
        s.processes.change(AGENT_PID, |a| a.zombie = true)
    });
    check("unreadable", |s| s.processes.set(AGENT_PID, ProcUnknown));
    check("no boot id", |s| {
        s.processes.set(AGENT_PID, Gone);
        *s.processes.boot.lock().unwrap() = None;
    });

    // A shell claim clears via its inherited launch id, never via the no-launch-id path.
    let setup = Setup::claimed();
    setup.apply(&start("claude", "s"), &mono_ns(200));
    setup.apply(&prompt_go("s"), &mono_ns(300));
    setup.processes.set(AGENT_PID, Gone);
    let before = records(&setup);
    assert!(return_to_prompt(&setup).is_none());
    assert_eq!(records(&setup), before);

    let setup = Setup::new();
    assert!(return_to_prompt(&setup).is_none());
    assert!(records(&setup).is_empty());
}

// Successor replaces claim.json after the old claim was read and before locks are acquired.
#[test]
fn a_claim_replaced_before_the_prompt_return_writes_keeps_its_activity() {
    let setup = Setup::new();
    let binding = thinking_agent(&setup);
    setup.processes.set(AGENT_PID, Gone);
    start_agent(&setup, 4100, 5100);
    let successor = self_owned_claim(&setup, AGENT_LAUNCH, 4100);
    let (path, replacement) = (claim_path(&setup), successor.clone());
    *setup.processes.on_read.lock().unwrap() = Some(Arc::new(move |pid| {
        if pid == AGENT_PID {
            atomic_replace(&path, &replacement).expect("replace claim");
        }
        None
    }));
    let result = return_to_prompt(&setup).expect("prompt return ran");
    assert_eq!(result.disposition, "ignored");
    assert_eq!(diag_code(&result), Some(ClaimStale));
    assert!(!binding.join("activity-clear.json").exists());
    assert_eq!(stored_claim(&setup), Some(successor));
}

// Agent claim is stamped newer (500) than the shell's clock (100), so shell claims
// keep it; no caller may inherit an agent-owned launch id.
#[test]
fn a_launch_id_an_agent_s_own_claim_made_is_never_inherited() {
    let setup = Setup::new();
    let binding = thinking_agent(&setup);
    let mut claim = stored_claim(&setup).expect("agent claim");
    let agent_launch = launch_of(&claim);
    claim["observed_mono_ns"] = json!(mono_ns(500));
    install(&setup, &claim);
    let before = records(&setup);
    let with_launch = env_with(&prompt_env(&setup), ENV_LAUNCH, &agent_launch);
    for env in [prompt_env(&setup), with_launch.clone()] {
        let err = wezterm_attention::claim_launch(&env, &setup.ports()).expect_err("shell claim");
        assert_eq!(err.diagnostic.code, ClaimStale);
    }
    assert_eq!(records(&setup), before);

    check_all_refused(&setup, &with_launch, ClaimStale, "");
    let ret = prompt_return(&with_launch, &mono_ns(600)).expect("prompt return");
    assert_eq!(ret.disposition, "ignored");
    for (label, write) in MARK_WRITERS {
        let err = write(&with_launch, &mono_ns(600)).expect_err(label);
        assert_eq!(err.diagnostic.code, ClaimStale, "{label}");
    }
    assert!(!binding.join("activity-clear.json").exists());
    assert_eq!(records(&setup), before);
}

// Seeded agent claim carries a synthetic boot session, so the real process reader proves it gone.
#[cfg(target_os = "macos")]
#[test]
fn hooks_publish_clears_the_activity_of_an_exited_agent_that_claimed_the_pane() {
    let setup = Setup::new();
    let binding = thinking_agent(&setup);
    let (master, slave) = crate::pty::open_pty();
    let stdin = unsafe { fs::File::from_raw_fd(libc::dup(slave)) };
    let output = rust_command(&setup)
        .env_remove(ENV_LAUNCH)
        .args(["hooks", "publish", "--json"])
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("publish at prompt");
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_slice(&output.stdout).expect("publish envelope");
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert!(binding.join("activity-clear.json").exists());
}
