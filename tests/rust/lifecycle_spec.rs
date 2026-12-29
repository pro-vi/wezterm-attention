use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;
use wezterm_attention::identity::pane_address;
use wezterm_attention::lifecycle::{
    apply_mark_activity, apply_mark_clear, apply_mark_review, apply_provider_event, binding_id,
    prompt_return,
};
use wezterm_attention::observations::LifecycleSnapshot;
use wezterm_attention::protocol::DiagnosticCode;
use wezterm_attention::providers::{ProviderAction, ProviderEvent, parse_provider_event};
use wezterm_attention::query::{PaneScope, read_bindings};
use wezterm_attention::records::{atomic_replace, launch_dir, pane_dir, state_root, with_lock};
use wezterm_attention::turn_follower::FollowRequest;
use wezterm_attention::wezterm::{
    Clock, ControllingTerminal, PaneLister, PaneRow, ProcessFacts, ProcessInspector, ProcessRead,
    ProcessStart, RuntimePorts, TtyWriter, TurnFollowers,
};

#[path = "support/executables.rs"]
mod executables;

#[path = "support/pty.rs"]
mod pty;
#[path = "support/script.rs"]
mod script;
use script::write_script;

#[path = "support/snapshot_fixtures.rs"]
mod snapshot_fixtures;

#[path = "lifecycle_spec/hook_consumer.rs"]
mod hook_consumer;

#[path = "lifecycle_spec/check_chain.rs"]
mod check_chain;

#[path = "lifecycle_spec/pane_facts.rs"]
mod pane_facts;

#[path = "lifecycle_spec/latest_prompt.rs"]
mod latest_prompt;

#[path = "lifecycle_spec/consumer_recipes.rs"]
mod consumer_recipes;

#[path = "lifecycle_spec/untrusted_text.rs"]
mod untrusted_text;

#[path = "lifecycle_spec/session_starts.rs"]
mod session_starts;

#[path = "lifecycle_spec/review_resume.rs"]
mod review_resume;

#[path = "lifecycle_spec/turn_endings.rs"]
mod turn_endings;

#[path = "lifecycle_spec/child_presence.rs"]
mod child_presence;

#[path = "lifecycle_spec/child_lifecycle.rs"]
mod child_lifecycle;

#[path = "lifecycle_spec/metadata_fields.rs"]
mod metadata_fields;

#[path = "lifecycle_spec/mark_clear.rs"]
mod mark_clear;

#[path = "lifecycle_spec/mark_renewal.rs"]
mod mark_renewal;

#[path = "lifecycle_spec/self_claim.rs"]
mod self_claim;

#[path = "lifecycle_spec/claim_fence.rs"]
mod claim_fence;

#[path = "lifecycle_spec/plugin_writes.rs"]
mod plugin_writes;

#[path = "lifecycle_spec/agy.rs"]
mod agy;
#[path = "lifecycle_spec/claude_esc_turn_end.rs"]
mod claude_esc_turn_end;
#[path = "lifecycle_spec/claude_status.rs"]
mod claude_status;
#[path = "lifecycle_spec/errored_turn_end.rs"]
mod errored_turn_end;
#[path = "lifecycle_spec/host_facet.rs"]
mod host_facet;
#[path = "lifecycle_spec/inherited_host.rs"]
mod inherited_host;
#[cfg(target_os = "linux")]
#[path = "lifecycle_spec/namespaces.rs"]
mod namespaces;
#[path = "lifecycle_spec/observe.rs"]
mod observe;
#[path = "lifecycle_spec/turn_follower.rs"]
mod turn_follower;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("wl-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&path).expect("create scratch directory");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FixedClock {
    monotonic: &'static str,
    unix: &'static str,
}

impl Clock for FixedClock {
    fn monotonic_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(self.monotonic.to_owned())
    }
    fn unix_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(self.unix.to_owned())
    }
}

struct FakeTty {
    path: String,
    fingerprint: String,
    writes: Mutex<Vec<Vec<u8>>>,
    /// Whether a write fails, as one to a terminal whose queue stays full does.
    refuses_writes: std::sync::atomic::AtomicBool,
}

impl FakeTty {
    fn new() -> Self {
        Self {
            path: "/dev/ttys777".to_owned(),
            fingerprint: "f".repeat(64),
            writes: Mutex::new(Vec::new()),
            refuses_writes: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl TtyWriter for FakeTty {
    fn current_path(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(self.path.clone())
    }
    fn controlling_path(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(self.path.clone())
    }
    fn fingerprint(&self, _path: &str) -> wezterm_attention::protocol::Result<String> {
        Ok(self.fingerprint.clone())
    }
    fn write(
        &self,
        _path: &str,
        data: &[u8],
        _fp: &str,
    ) -> wezterm_attention::protocol::Result<()> {
        if self
            .refuses_writes
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(wezterm_attention::protocol::AttentionError::new(
                DiagnosticCode::UnsafeTty,
                "synthetic terminal write failure",
            ));
        }
        self.writes.lock().expect("writes lock").push(data.to_vec());
        Ok(())
    }
}

/// The panes a mux lists, or `None` for a listing that fails.
struct FakePanes {
    rows: Mutex<Option<Vec<PaneRow>>>,
    /// Runs as each listing is taken, before it answers.
    on_list: Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
}

impl FakePanes {
    fn new(rows: Vec<PaneRow>) -> Self {
        Self {
            rows: Mutex::new(Some(rows)),
            on_list: Mutex::new(None),
        }
    }
    fn set(&self, rows: Option<Vec<PaneRow>>) {
        *self.rows.lock().expect("rows lock") = rows;
    }
}

impl PaneLister for FakePanes {
    fn list(&self, _socket_path: &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>> {
        let hook = self.on_list.lock().expect("hook lock").clone();
        if let Some(hook) = hook {
            hook();
        }
        self.rows.lock().expect("rows lock").clone().ok_or_else(|| {
            wezterm_attention::protocol::AttentionError::new(
                DiagnosticCode::RealmUnavailable,
                "synthetic listing failure",
            )
        })
    }
}

/// The process ids a fake agent tree uses: the shell that started the agent,
/// the agent, and the hook the agent runs.
const SHELL_PID: i32 = 3000;
const AGENT_PID: i32 = 4000;
const HOOK_PID: i32 = 5000;
const USER_ID: u32 = 501;
const PANE_TTY_DEVICE: u64 = 0x1000_0777;
const BOOT_SESSION: &str = "0f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b";

fn process_facts(pid: i32, parent_pid: i32, terminal: ControllingTerminal) -> ProcessFacts {
    ProcessFacts {
        parent_pid,
        process_group: pid,
        terminal,
        terminal_foreground_group: AGENT_PID,
        uid: USER_ID,
        start: ProcessStart {
            seconds: 1_700_000_000,
            microseconds: u32::try_from(pid).unwrap(),
        },
        traced: false,
        zombie: false,
    }
}

type ReadHook = std::sync::Arc<dyn Fn(i32) -> Option<ProcessRead> + Send + Sync>;

/// A process table an agent's hook reads. By default the agent leads the
/// pane terminal's foreground job, and its hook runs detached from any
/// terminal, the way Claude Code starts one.
struct FakeProcesses {
    supported: Mutex<bool>,
    pid_namespace: Mutex<Option<u64>>,
    own: Mutex<i32>,
    table: Mutex<BTreeMap<i32, ProcessRead>>,
    boot: Mutex<Option<String>>,
    devices: Mutex<BTreeMap<String, u64>>,
    /// Runs on every process read, with the pid read; an answer it gives
    /// replaces the table's.
    on_read: Mutex<Option<ReadHook>>,
}

impl FakeProcesses {
    fn new(tty_path: &str) -> Self {
        let tty = ControllingTerminal::Device(PANE_TTY_DEVICE);
        let row = |pid, parent, t| (pid, ProcessRead::Found(process_facts(pid, parent, t)));
        let table = BTreeMap::from([
            row(SHELL_PID, 1, tty),
            row(AGENT_PID, SHELL_PID, tty),
            row(HOOK_PID, AGENT_PID, ControllingTerminal::Absent),
        ]);
        Self {
            supported: Mutex::new(true),
            pid_namespace: Mutex::new(None),
            own: Mutex::new(HOOK_PID),
            table: Mutex::new(table),
            boot: Mutex::new(Some(BOOT_SESSION.to_owned())),
            devices: Mutex::new(BTreeMap::from([(tty_path.to_owned(), PANE_TTY_DEVICE)])),
            on_read: Mutex::new(None),
        }
    }
    fn set(&self, pid: i32, read: ProcessRead) {
        self.table.lock().expect("table lock").insert(pid, read);
    }
    fn facts(&self, pid: i32) -> ProcessFacts {
        match self.table.lock().expect("table lock").get(&pid) {
            Some(ProcessRead::Found(facts)) => facts.clone(),
            other => panic!("pid {pid} is not a live process here: {other:?}"),
        }
    }
    fn change(&self, pid: i32, change: impl FnOnce(&mut ProcessFacts)) {
        let mut facts = self.facts(pid);
        change(&mut facts);
        self.set(pid, ProcessRead::Found(facts));
    }
}

impl ProcessInspector for FakeProcesses {
    fn pid_namespace(&self) -> Option<u64> {
        *self.pid_namespace.lock().expect("pid namespace lock")
    }
    fn self_claim_supported(&self) -> bool {
        *self.supported.lock().expect("supported lock")
    }
    fn own_pid(&self) -> i32 {
        *self.own.lock().expect("own lock")
    }
    fn process(&self, pid: i32) -> ProcessRead {
        let hook = self.on_read.lock().expect("hook lock").clone();
        if let Some(read) = hook.and_then(|h| h(pid)) {
            return read;
        }
        self.table
            .lock()
            .unwrap()
            .get(&pid)
            .cloned()
            .unwrap_or(ProcessRead::Gone)
    }
    fn boot_session(&self) -> Option<String> {
        self.boot.lock().expect("boot lock").clone()
    }
    fn terminal_device(&self, path: &str) -> Option<u64> {
        self.devices
            .lock()
            .expect("devices lock")
            .get(path)
            .copied()
    }
}

struct Setup {
    _scratch: Scratch,
    _socket: Option<UnixListener>,
    env: BTreeMap<String, String>,
    tty: FakeTty,
    panes: FakePanes,
    processes: FakeProcesses,
    followers: FakeFollowers,
    clock: FixedClock,
}

/// The turn followers a hook asked to start, which this fake never starts.
#[derive(Default)]
struct FakeFollowers {
    started: Mutex<Vec<FollowRequest>>,
    /// Whether a start fails, as one the system refuses to spawn does.
    refuses: std::sync::atomic::AtomicBool,
}

impl TurnFollowers for FakeFollowers {
    fn start(
        &self,
        request: &FollowRequest,
        _env: &BTreeMap<String, String>,
    ) -> wezterm_attention::protocol::Result<()> {
        if self.refuses.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(wezterm_attention::protocol::AttentionError::new(
                DiagnosticCode::ProbeUnavailable,
                "synthetic follower start failure",
            ));
        }
        self.started
            .lock()
            .expect("followers lock")
            .push(request.clone());
        Ok(())
    }
}

impl Setup {
    fn new() -> Self {
        let scratch = Scratch::new();
        let sock = scratch.0.join("mux.sock");
        let socket = UnixListener::bind(&sock).expect("bind disposable socket");
        let tty = FakeTty::new();
        let panes = FakePanes::new(vec![PaneRow {
            pane_id: "42".into(),
            tty_name: Some(tty.path.clone()),
        }]);
        let processes = FakeProcesses::new(&tty.path);
        let p = |path: &Path| path.to_string_lossy().into_owned();
        let env = BTreeMap::from([
            ("HOME".into(), p(&scratch.0)),
            ("WEZTERM_ATTENTION_DIR".into(), p(&scratch.0.join("state"))),
            ("WEZTERM_UNIX_SOCKET".into(), p(&sock)),
            ("WEZTERM_PANE".into(), "42".into()),
            (
                "WEZTERM_ATTENTION_LAUNCH_ID".into(),
                "00000000-0000-4000-8000-000000000401".into(),
            ),
        ]);
        Self {
            _scratch: scratch,
            _socket: Some(socket),
            env,
            tty,
            panes,
            processes,
            followers: FakeFollowers::default(),
            clock: FixedClock {
                monotonic: "00000000000000000100",
                unix: "00000000012345678900",
            },
        }
    }

    fn claimed() -> Self {
        let setup = Self::new();
        setup.claim();
        setup
    }

    fn started(provider: &str, session: &str) -> Self {
        let setup = Self::claimed();
        let (name, patch) = match provider {
            "pi" => ("session_start", json!({"start_source":"startup"})),
            "agy" => ("SessionStart", json!({})),
            _ => ("SessionStart", json!({"source":"startup"})),
        };
        setup.apply_hook(provider, name, session, patch, 200);
        setup
    }

    fn ports(&self) -> RuntimePorts<'_> {
        RuntimePorts {
            clock: &self.clock,
            tty: &self.tty,
            panes: &self.panes,
            processes: &self.processes,
            followers: &self.followers,
        }
    }

    /// The environment an agent's hook runs in when its agent was started
    /// without a claim: no launch id, and the agent's pid asserted by the
    /// hook entry.
    fn agent_env(&self) -> BTreeMap<String, String> {
        let mut env = self.naming(AGENT_PID);
        env.remove("WEZTERM_ATTENTION_LAUNCH_ID");
        env
    }

    /// The environment of a hook that inherited the pane's launch id and
    /// names the agent `host`, as a hook registered as
    /// `WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event ...` does.
    fn naming(&self, host: i32) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        env.insert("WEZTERM_ATTENTION_HOST_PID".into(), host.to_string());
        env
    }

    fn claim(&self) {
        wezterm_attention::claim_launch(&self.env, &self.ports()).expect("claim succeeds");
    }

    #[track_caller]
    fn apply(
        &self,
        event: &ProviderEvent,
        observation: &str,
    ) -> wezterm_attention::lifecycle::LifecycleResult {
        apply_provider_event(event, &self.env, observation, &self.ports()).expect("event applies")
    }

    #[track_caller]
    fn apply_raw(
        &self,
        event: &ProviderEvent,
        at: u64,
    ) -> wezterm_attention::protocol::Result<wezterm_attention::lifecycle::LifecycleResult> {
        apply_provider_event(event, &self.env, &ns20(at), &self.ports())
    }

    #[track_caller]
    fn apply_hook(
        &self,
        provider: &str,
        name: &str,
        session: &str,
        patch: Value,
        observed: u64,
    ) -> wezterm_attention::lifecycle::LifecycleResult {
        self.apply(&event(provider, name, session, patch), &ns20(observed))
    }

    fn state_root(&self) -> PathBuf {
        state_root(&self.env).expect("state root")
    }

    fn launch_id(&self) -> &str {
        &self.env["WEZTERM_ATTENTION_LAUNCH_ID"]
    }

    fn scope(&self, binding: Option<String>) -> PaneScope {
        let (addr, _) = pane_address(&self.env).expect("address");
        PaneScope::new(addr, self.launch_id().to_owned(), binding).expect("pane scope")
    }

    fn binding_scope(&self, provider: &str, session: &str) -> PaneScope {
        self.scope(Some(binding_id(provider, session, self.launch_id())))
    }

    fn launch_dir(&self) -> PathBuf {
        let (addr, _) = pane_address(&self.env).expect("address");
        launch_dir(&self.state_root(), &addr, self.launch_id())
    }

    fn binding_dir(&self, provider: &str, session: &str) -> PathBuf {
        self.launch_dir()
            .join("bindings")
            .join(binding_id(provider, session, self.launch_id()))
    }

    fn pane_dir(&self) -> PathBuf {
        pane_dir(&self.state_root(), &pane_address(&self.env).unwrap().0)
    }

    fn review_path(&self, owner: &str) -> PathBuf {
        self.pane_dir()
            .join("reviews")
            .join(format!("{}.json", key_hex(owner)))
    }

    #[track_caller]
    fn apply_at(
        &self,
        ev: &ProviderEvent,
        at: u64,
    ) -> wezterm_attention::lifecycle::LifecycleResult {
        self.apply(ev, &ns20(at))
    }

    #[track_caller]
    fn pane_facts(&self, scope: &PaneScope) -> wezterm_attention::query::PaneFacts {
        wezterm_attention::query::read_pane_facts_with_ports(
            &self.state_root(),
            scope,
            &wezterm_attention::records::FileRecords,
            &self.clock,
            Some(&self.panes),
            None,
        )
        .expect("read pane facts")
    }

    #[track_caller]
    fn write_executable(&self, name: &str, body: &str) -> PathBuf {
        let path = self._scratch.0.join(name);
        write_script(&path, body);
        path
    }

    fn with_launch_id(&self, launch_id: impl Into<String>) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), launch_id.into());
        env
    }

    #[track_caller]
    fn apply_mark(
        &self,
        activity: &str,
        frame: Option<u64>,
        label: Option<&str>,
        ttl_ms: Option<u64>,
        at: u64,
    ) -> wezterm_attention::protocol::Result<wezterm_attention::lifecycle::LifecycleResult> {
        apply_mark_activity(
            &self.env,
            activity,
            "manual",
            frame,
            label,
            ttl_ms,
            &ns20(at),
            "00000000012345678900",
        )
    }
}

struct Fixture {
    setup: Setup,
    provider: String,
    session: String,
}

impl std::ops::Deref for Fixture {
    type Target = Setup;
    fn deref(&self) -> &Setup {
        &self.setup
    }
}

impl std::ops::DerefMut for Fixture {
    fn deref_mut(&mut self) -> &mut Setup {
        &mut self.setup
    }
}

impl Fixture {
    fn started(provider: &str, session: &str) -> Self {
        Self::on(Setup::started(provider, session), provider, session)
    }
    fn on(setup: Setup, provider: &str, session: &str) -> Self {
        Self {
            setup,
            provider: provider.into(),
            session: session.into(),
        }
    }
    fn ev(&self, name: &str, patch: Value) -> ProviderEvent {
        event(&self.provider, name, &self.session, patch)
    }
    #[track_caller]
    fn hook(
        &self,
        name: &str,
        patch: Value,
        at: u64,
    ) -> wezterm_attention::lifecycle::LifecycleResult {
        self.apply_hook(&self.provider, name, &self.session, patch, at)
    }
    #[track_caller]
    fn assert_disposition(&self, name: &str, patch: Value, at: u64, expected: &str) {
        assert_eq!(
            self.hook(name, patch, at).disposition,
            expected,
            "{} {name}",
            self.provider
        );
    }
    fn replay(&self, at: u64, events: Value) {
        for (t, row) in (at..).zip(events.as_array().unwrap()) {
            self.hook(row[0].as_str().unwrap(), row[1].clone(), t);
        }
    }
    #[track_caller]
    fn plain(&self, name: &str, at: u64) -> wezterm_attention::lifecycle::LifecycleResult {
        self.hook(name, json!({}), at)
    }
    #[track_caller]
    fn stop(&self, at: u64) -> wezterm_attention::lifecycle::LifecycleResult {
        self.hook("Stop", json!({"stop_hook_active": false}), at)
    }
    #[track_caller]
    fn end(&self, at: u64) -> wezterm_attention::lifecycle::LifecycleResult {
        self.hook("SessionEnd", json!({"reason": "other"}), at)
    }
    #[track_caller]
    fn outcome(
        &self,
        name: &str,
        patch: Value,
        at: u64,
    ) -> wezterm_attention::lifecycle::HookOutcome {
        wezterm_attention::lifecycle::apply_provider_event_with_outcome(
            &self.ev(name, patch),
            &self.env,
            &ns20(at),
            &self.ports(),
        )
    }
    #[track_caller]
    fn run_strict(&self, name: &str, patch: Value) -> Output {
        event_hook(
            self,
            &self.provider,
            name,
            &["--strict"],
            &payload(&self.provider, name, &self.session, patch),
        )
    }
    fn dir(&self) -> PathBuf {
        self.binding_dir(&self.provider, &self.session)
    }
    fn file(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }
    fn has(&self, name: &str) -> bool {
        self.file(name).exists()
    }
    #[track_caller]
    fn bytes(&self, name: &str) -> Vec<u8> {
        fs::read(self.file(name)).expect("read binding file")
    }
    #[track_caller]
    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.file(name)).expect("read binding text")
    }
    #[track_caller]
    fn json(&self, name: &str) -> Value {
        json_record(&self.file(name))
    }
    #[track_caller]
    fn read<T: DeserializeOwned>(&self, name: &str) -> T {
        read_json_file(self.file(name))
    }
    #[track_caller]
    fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.file(name);
        fs::write(&path, contents).expect("write binding file");
        path
    }
    fn scope(&self) -> PaneScope {
        self.binding_scope(&self.provider, &self.session)
    }
    #[track_caller]
    fn facts(&self) -> wezterm_attention::query::PaneFacts {
        self.pane_facts(&self.scope())
    }
    #[track_caller]
    fn shown(&self) -> String {
        self.json("activity.json")["type"]
            .as_str()
            .expect("activity type")
            .to_owned()
    }
}

fn mono_ns(value: u128) -> String {
    format!("{value:020}")
}

fn ns20(value: u64) -> String {
    mono_ns(u128::from(value))
}

fn key_hex(s: &str) -> String {
    wezterm_attention::protocol::sha256_hex(s.as_bytes())
}

fn sample_snapshot(id: &str) -> LifecycleSnapshot {
    serde_json::from_value(crate::snapshot_fixtures::sample(id).clone()).unwrap()
}

fn obj_keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[track_caller]
fn assert_quarantined(path: &Path, expected: Option<&[u8]>) -> PathBuf {
    let aside = child_presence::moved_aside(path);
    assert_eq!(aside.len(), 1, "moved aside for {}", path.display());
    if let Some(bytes) = expected {
        assert_eq!(fs::read(&aside[0]).expect("moved aside"), bytes);
    }
    aside.into_iter().next().unwrap()
}

#[track_caller]
fn assert_output_ok(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[track_caller]
fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout JSON")
}

#[track_caller]
fn stderr_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stderr).expect("stderr JSON")
}

#[track_caller]
fn assert_fields(actual: &impl serde::Serialize, expected: Value) {
    fn walk(actual: &Value, expected: &Value) {
        if let Some(map) = expected.as_object() {
            assert!(actual.is_object(), "expected object, got {actual}");
            for (k, v) in map {
                walk(&actual[k], v);
            }
        } else if let Some(items) = expected.as_array() {
            let got = actual
                .as_array()
                .unwrap_or_else(|| panic!("expected array, got {actual}"));
            assert_eq!(got.len(), items.len(), "{actual} vs {expected}");
            for (a, e) in got.iter().zip(items) {
                walk(a, e);
            }
        } else {
            assert_eq!(actual, expected);
        }
    }
    walk(&serde_json::to_value(actual).unwrap(), &expected);
}

#[track_caller]
fn assert_diag(r: &wezterm_attention::lifecycle::LifecycleResult, disp: &str, code: &str) {
    assert_eq!(r.disposition, disp, "{r:?}");
    assert_eq!(
        r.diagnostic.as_ref().map(|d| d.code.as_str()),
        Some(code),
        "{r:?}"
    );
}

#[track_caller]
fn write_json_bytes(path: &Path, value: &Value) -> Vec<u8> {
    let bytes = serde_json::to_vec(value).expect("serialize JSON");
    fs::write(path, &bytes).expect("write JSON");
    bytes
}

#[track_caller]
fn patch_json_file(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut value: Value = read_json_file(path);
    edit(&mut value);
    atomic_replace(path, &value).expect("rewrite JSON");
}

#[track_caller]
fn patch_raw_json_file(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut value: Value = read_json_file(path);
    edit(&mut value);
    fs::write(path, serde_json::to_vec(&value).expect("serialize JSON")).expect("write raw JSON");
}

#[track_caller]
fn make_dir_blocking_file(path: &Path) {
    let _ = fs::remove_file(path);
    fs::create_dir_all(path).expect("create blocking directory");
}

#[track_caller]
fn assert_no_sentinel_under(root: &Path, sentinel: &str) -> usize {
    let mut files = 0;
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files += assert_no_sentinel_under(&path, sentinel);
        } else {
            files += 1;
            let bytes = fs::read(&path).unwrap();
            assert!(
                !String::from_utf8_lossy(&bytes).contains(sentinel),
                "{} contains {sentinel}",
                path.display()
            );
        }
    }
    files
}

#[cfg(target_os = "macos")]
#[track_caller]
fn with_immutable_file<T>(path: &Path, f: impl FnOnce() -> T) -> T {
    let flag = |n: &str| {
        assert!(
            Command::new("chflags")
                .args([n])
                .arg(path)
                .status()
                .unwrap()
                .success()
        )
    };
    flag("uchg");
    let out = f();
    flag("nouchg");
    out
}

#[track_caller]
fn read_json_file<T: DeserializeOwned>(path: impl AsRef<Path>) -> T {
    let path = path.as_ref();
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[track_caller]
fn json_record(path: &Path) -> Value {
    read_json_file(path)
}

fn rust_command(setup: &Setup) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_attention"));
    cmd.env_clear().envs(&setup.env);
    cmd
}

#[track_caller]
fn run_with_json(command: &mut Command, value: &Value) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn command with JSON input");
    // A command that refuses its arguments exits without reading its input.
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(value.to_string().as_bytes());
    child.wait_with_output().expect("wait for command")
}

fn wezterm_smoke(wezterm: &Path, result: &Path) -> Command {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut cmd = Command::new(wezterm);
    cmd.env_clear()
        .env("WEZTERM_ATTENTION_SMOKE_RESULT", result)
        .env("WEZTERM_ATTENTION_TEST_ROOT", root)
        .arg("--config-file")
        .arg(root.join("tests/lua/wezterm_protocol_smoke.lua"))
        .args(["show-keys", "--lua"]);
    cmd
}

#[track_caller]
fn check_wezterm_smoke(command: &mut Command, result: &Path) -> String {
    let output = command.output().expect("run installed WezTerm");
    assert_output_ok(&output);
    let evidence = fs::read_to_string(result).expect("WezTerm smoke result");
    assert!(evidence.starts_with("ok -"), "{evidence}");
    evidence
}

#[track_caller]
fn check_lifecycle_smoke(setup: &Setup, result_name: &str, scenario: Option<&str>) {
    let (addr, _) = pane_address(&setup.env).unwrap();
    let wire = json!({"wire": 2, "address": addr, "launch_id": setup.launch_id()});
    let result = setup._scratch.0.join(result_name);
    let wezterm = executables::resolve("wezterm");
    let mut cmd = wezterm_smoke(&wezterm, &result);
    cmd.env("PATH", executables::child_path(&[], &[&wezterm]))
        .env(
            "WEZTERM_ATTENTION_LIFECYCLE_FIXTURE_DIR",
            &setup.env["WEZTERM_ATTENTION_DIR"],
        )
        .env("WEZTERM_ATTENTION_LIFECYCLE_FIXTURE_WIRE", wire.to_string());
    if let Some(s) = scenario {
        cmd.env("WEZTERM_ATTENTION_LIFECYCLE_SCENARIO", s);
    }
    check_wezterm_smoke(&mut cmd, &result);
}

#[track_caller]
fn bridge_dir(setup: &Setup, name: &str) -> PathBuf {
    let bridge = setup._scratch.0.join(name);
    fs::create_dir_all(bridge.join("bin")).unwrap();
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_attention"),
        bridge.join("bin/attention"),
    )
    .unwrap();
    bridge
}

#[test]
fn same_claim_event_reaches_snapshot() {
    let fx = Fixture::started("codex", "facts");
    let tool = fx.ev(
        "PreToolUse",
        json!({"tool_name":"shell", "tool_use_id":"call-1"}),
    );
    fx.apply_at(&tool, 300);
    let before = fx.json("activity.json");
    let first: LifecycleSnapshot = fx.read("lifecycle.json");
    assert_eq!(first.pools.general.observations.len(), 1);
    fx.apply_at(&tool, 400);
    assert_eq!(
        before,
        fx.json("activity.json"),
        "facts must not refresh an equal badge"
    );
    assert_eq!(
        first,
        fx.read("lifecycle.json"),
        "native retry retains observation identity"
    );
}

#[test]
fn lifecycle_manifest_and_typed_union_agree() {
    use wezterm_attention::protocol::{Verdict, manifest, parse_record_value};
    let fixture = crate::snapshot_fixtures::all();
    let protocol = manifest().unwrap();
    let mut kinds = BTreeSet::new();
    for case in fixture["raw_cases"].as_array().unwrap() {
        let v: Value = serde_json::from_str(case["raw"].as_str().unwrap()).unwrap();
        let got = parse_record_value(&v, protocol).as_str();
        assert_eq!(got, case["expected"], "{}", case["id"]);
    }
    for case in fixture["cases"].as_array().unwrap() {
        let verdict = parse_record_value(&case["value"], protocol);
        assert_eq!(verdict.as_str(), case["expected"], "{}", case["id"]);
        if verdict == Verdict::Valid {
            let typed: LifecycleSnapshot = serde_json::from_value(case["value"].clone()).unwrap();
            assert_eq!(json!(typed), case["value"]);
            let p = &typed.pools;
            for item in p
                .requests
                .observations
                .iter()
                .chain(&p.general.observations)
            {
                kinds.insert(item.body.kind().to_owned());
            }
        }
    }
    assert_eq!(kinds, protocol.lifecycle_variants.keys().cloned().collect());
    let l = &protocol.limits;
    assert_eq!(kinds.len(), 14);
    assert_eq!(l.lifecycle_pool_max_count, 64);
    assert_eq!(l.lifecycle_pool_max_bytes, 122_880);
    assert_eq!(l.lifecycle_native_observation_max_bytes, 2_048);
    assert_eq!(l.lifecycle_observation_max_bytes, 18_432);
    assert_eq!(l.lifecycle_max_json_bytes, 262_144);
    assert_eq!(l.lifecycle_envelope_max_bytes, 16_384);
    assert_eq!(l.lifecycle_max_depth, 9);
}

#[test]
fn observation_pools_preserve_each_other_and_fence_evicted_receipts() {
    let mut snap = sample_snapshot("blocking-tool_preflight");
    let reqs = snap.pools.requests.clone();
    let tmpl = sample_snapshot("tool_preflight").pools.general.observations[0].clone();
    for i in 0..130 {
        let mut item = tmpl.clone();
        item.observation_id = Uuid::new_v4().to_string();
        item.observed_mono_ns = ns20(1000 + i);
        assert!(snap.reduce(item, None).unwrap());
        assert_eq!(snap.pools.requests, reqs);
    }
    assert_eq!(snap.pools.general.observations.len(), 64);
    assert_eq!(
        snap.pools.general.retention_floor_mono_ns.as_deref(),
        Some("00000000000000001065")
    );
    let retained = snap.clone();
    let mut delayed = tmpl.clone();
    delayed.observed_mono_ns = ns20(1065);
    assert!(!snap.reduce(delayed, None).unwrap());
    assert_eq!(snap, retained);
    let mut big = tmpl;
    big.source_version = Some("x".repeat(2048));
    assert!(snap.reduce(big, None).is_err());
    assert_eq!(snap, retained);
}

#[test]
fn malformed_child_identity_never_becomes_lead() {
    for bad in [Value::Null, json!(17), json!(""), json!("bad\nchild")] {
        let p = event(
            "codex",
            "PreToolUse",
            "facts",
            json!({"tool_name":"shell", "agent_id":bad}),
        );
        assert_eq!(p.action, ProviderAction::Ignored);
        assert!(p.observation.is_none());
    }
}

#[test]
fn rich_rejection_preserves_legacy_contract() {
    let fx = Fixture::started("codex", "facts");
    fx.assert_disposition(
        "PreToolUse",
        json!({"tool_name":"shell", "tool_use_id":17}),
        300,
        "partial",
    );
    assert!(fx.has("activity.json") && !fx.has("lifecycle.json"));
}

#[test]
fn tty_presence_is_not_execution_identity() {
    let fx = Fixture::started("codex", "facts");
    let ev = fx.ev("PreToolUse", json!({"tool_name":"shell"}));
    let res = apply_provider_event(&ev, &fx.agent_env(), &ns20(300), &fx.ports()).expect("result");
    assert_diag(&res, "ignored", "claim_stale");
    assert!(!fx.has("activity.json") && !fx.has("lifecycle.json"));
}

#[test]
fn real_cli_tool_snapshot_reaches_installed_wezterm() {
    let fx = Fixture::on(Setup::claimed(), "codex", "cli-facts");
    assert_output_ok(&fx.run_strict("SessionStart", json!({"source":"startup"})));
    let tool = fx.run_strict(
        "PreToolUse",
        json!({"tool_name":"shell", "tool_use_id":"cli-call"}),
    );
    assert_output_ok(&tool);
    assert!(tool.stdout.is_empty());
    check_lifecycle_smoke(&fx, "wezterm-result", None);
}

#[test]
fn lifecycle_raw_read_is_bounded_before_decode() {
    use wezterm_attention::protocol::{bounded_lifecycle_json, manifest};
    use wezterm_attention::records::{RecordIdentity, read_record};
    let limit = manifest().unwrap().limits.lifecycle_max_json_bytes;
    assert!(!bounded_lifecycle_json(&vec![b' '; limit + 1]));
    assert!(bounded_lifecycle_json(b"[[[[[[[[[]]]]]]]]]"));
    assert!(!bounded_lifecycle_json(b"[[[[[[[[[[]]]]]]]]]]"));
    assert!(bounded_lifecycle_json(br#"{"quoted":"[[[[[[[[[[[[["}"#));
    let setup = Setup::new();
    let file = setup._scratch.0.join("lifecycle.json");
    fs::write(&file, vec![b' '; limit + 1]).unwrap();
    let id = RecordIdentity::pane(&pane_address(&setup.env).unwrap().0);
    assert!(read_record(&file, Some("lifecycle_snapshot"), &id).is_err());
}

#[test]
fn same_key_order_conflict_and_equal_time_eviction() {
    let mut snap = sample_snapshot("tool_preflight");
    let mut item = snap.pools.general.observations.remove(0);
    item.correlation = Some(wezterm_attention::observations::NativeCorrelation {
        tool_call_id: Some("stable".into()),
        ..Default::default()
    });
    assert!(snap.reduce(item.clone(), None).unwrap());
    let mut older = item.clone();
    older.observed_mono_ns = ns20(1);
    older.source_version = Some("old".into());
    assert!(!snap.reduce(older, None).unwrap());
    let mut conflict = item.clone();
    conflict.source_version = Some("conflict".into());
    assert!(snap.reduce(conflict, None).is_err());
    let sibling = || {
        let mut s = item.clone();
        s.observation_id = Uuid::new_v4().to_string();
        s.correlation = None;
        s
    };
    for _ in 0..63 {
        assert!(snap.reduce(sibling(), None).unwrap());
    }
    // A full pool evicts everything at its oldest instant. When that instant
    // is the candidate's own, the candidate goes too, so nothing is stored
    // and the full pool stays as it was.
    let full = snap.clone();
    assert!(!snap.reduce(sibling(), None).unwrap());
    assert_eq!(snap, full);
    assert_eq!(snap.pools.general.observations.len(), 64);
    assert!(snap.pools.general.retention_floor_mono_ns.is_none());
    assert!(snap.pools.requests.retention_floor_mono_ns.is_none());
}

#[test]
fn tool_post_failure_and_future_snapshot_preserve_badge_identity() {
    let fx = Fixture::started("claude", "tool-phases");
    fx.hook(
        "PreToolUse",
        json!({"tool_name":"Bash","tool_use_id":"tool-1"}),
        300,
    );
    let badge = fx.bytes("activity.json");
    let patch = json!({
        "tool_name": "Bash",
        "tool_use_id": "tool-1",
        "tool_response": "SYNTHETIC-PRIVATE-SENTINEL",
    });
    for (name, at) in [("PostToolUse", 400), ("PostToolUseFailure", 500)] {
        fx.assert_disposition(name, patch.clone(), at, "applied");
        assert_eq!(fx.bytes("activity.json"), badge);
    }
    let raw = fx.text("lifecycle.json");
    assert!(!raw.contains("SYNTHETIC-PRIVATE-SENTINEL"));
    let mut future: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        future["pools"]["general"]["observations"][1]["is_error"],
        true
    );
    future["schema"] = json!(4);
    let future_bytes = write_json_bytes(&fx.file("lifecycle.json"), &future);
    let p = json!({"tool_name":"Read","tool_use_id":"tool-2"});
    assert_diag(&fx.hook("PreToolUse", p, 600), "partial", "future_schema");
    assert_eq!(fx.bytes("lifecycle.json"), future_bytes);
    assert_eq!(fx.bytes("activity.json"), badge);
}

#[test]
fn a_stop_cannot_quarantine_an_unreadable_history() {
    let fx = Fixture::started("claude", "read-error");
    fx.plain("UserPromptSubmit", 300);
    let path = fx.file("lifecycle.json");
    let original = fs::read(&path).unwrap();
    make_dir_blocking_file(&path);
    fs::write(path.join("retained"), &original).unwrap();
    assert_diag(&fx.stop(400), "partial", "probe_unavailable");
    assert_eq!(fs::read(path.join("retained")).unwrap(), original);
}

#[test]
fn request_observations_are_passive_and_namespaced() {
    let fx = Fixture::started("claude", "requests");
    fx.hook("PermissionRequest", json!({"tool_name":"Bash"}), 300);
    let badge = fx.bytes("activity.json");
    let seq = json!([
        ["PermissionDenied", {"tool_name":"Bash","tool_use_id":"denied-1","permission_mode":"auto"}],
        ["Elicitation", {"mcp_server_name":"server-a","elicitation_id":"same-id","mode":"form"}],
        ["ElicitationResult", {"mcp_server_name":"server-b","elicitation_id":"same-id","action":"accept"}],
        ["Notification", {"notification_type":"elicitation_url_dialog","message":"SYNTHETIC-PRIVATE-SENTINEL"}],
    ]);
    for (i, row) in seq.as_array().unwrap().iter().enumerate() {
        fx.assert_disposition(
            row[0].as_str().unwrap(),
            row[1].clone(),
            400 + i as u64,
            "applied",
        );
        assert_eq!(fx.bytes("activity.json"), badge);
    }
    let raw = fx.text("lifecycle.json");
    assert!(!raw.contains("SYNTHETIC-PRIVATE-SENTINEL"));
    let snap: LifecycleSnapshot = serde_json::from_str(&raw).unwrap();
    assert_eq!(snap.pools.requests.observations.len(), 5);
}

#[test]
fn async_post_only_publication_requires_exact_success_receipt() {
    let fx = Fixture::started("codex", "async");
    let patch = json!({
        "tool_name": "request_user_input_async",
        "tool_use_id": "question-call",
        "turn_id": "turn-a",
        "tool_response": "{\"accepted\":true}",
    });
    fx.assert_disposition("PostToolUse", patch.clone(), 300, "applied");
    assert!(!fx.has("activity.json"));
    let before = fx.bytes("lifecycle.json");
    for receipt in [
        json!([{"type":"input_text","text":"{\"accepted\":true}"}]),
        json!("{\"accepted\":false}"),
        json!("{\"accepted\":true,\"answer\":\"private\"}"),
        json!(null),
    ] {
        let mut rejected = patch.clone();
        rejected["tool_response"] = receipt;
        fx.assert_disposition("PostToolUse", rejected, 400, "partial");
        assert_eq!(fx.bytes("lifecycle.json"), before);
    }
}

#[test]
fn attempt_failure_retry_and_settling_do_not_end_a_binding() {
    let sentinel = "SYNTHETIC-PRIVATE-SENTINEL";
    let check = |provider: &str, end_kind: &str, fail_kind: &str, cases: Value| {
        let fx = Fixture::started(provider, "run");
        for (i, row) in cases.as_array().unwrap().iter().enumerate() {
            let name = row[0].as_str().unwrap();
            let r = fx.hook(name, row[1].clone(), 300 + i as u64);
            // A prompt already tints the pane `thinking`, so the first tool call
            // of the same turn repeats it and is skipped rather than republished.
            assert!(
                matches!(r.disposition.as_str(), "applied" | "skipped"),
                "{provider}:{name}"
            );
            assert!(!fx.has("end.json"));
        }
        let raw = fx.text("lifecycle.json");
        assert!(!raw.contains(sentinel));
        for expected in ["prompt_submitted", end_kind, fail_kind] {
            assert!(raw.contains(expected), "{provider}: missing {expected}");
        }
    };
    check(
        "claude",
        "response_finished",
        "attempt_outcome",
        json!([
            ["UserPromptSubmit", {"prompt": sentinel}],
            ["StopFailure", {"error": "rate_limit", "error_details": sentinel}],
            ["PreToolUse", {"tool_name": "Read", "tool_use_id": "retry"}],
            ["Stop", {"stop_hook_active": true}],
        ]),
    );
    check(
        "codex",
        "response_finished",
        "user_interrupt",
        json!([
            ["UserPromptSubmit", {"turn_id": "turn-1", "prompt": sentinel}],
            ["Interrupt", {"turn_id": "turn-1"}],
            ["PreToolUse", {"tool_name": "shell", "tool_use_id": "retry", "turn_id": "turn-2"}],
            ["Stop", {"stop_hook_active": false, "turn_id": "turn-2"}],
        ]),
    );
    check(
        "pi",
        "run_settled",
        "attempt_outcome",
        json!([
            ["input", {"source": "extension"}],
            ["message_end", {"role": "assistant", "stop_reason": "aborted"}],
            ["agent_start", {}],
            ["agent_settled", {}],
        ]),
    );
    for p in [
        json!({"role":"user","stop_reason":"error"}),
        json!({"role":"assistant","stop_reason":"stop"}),
    ] {
        assert_eq!(
            event("pi", "message_end", "run", p).action,
            ProviderAction::Ignored
        );
    }
}

#[test]
fn actual_pi_runner_dispatches_through_the_real_writer() {
    let mut setup = Setup::new();
    // Pi runs on the terminal the pane's shell claimed from, as Pi started
    // from a claiming shell does: the writer it starts is checked against
    // that terminal in the kernel's process table.
    let (master, slave) = pty::open_pty();
    let tty_path = wezterm_attention::wezterm::tty_path_from_fd(slave).expect("terminal name");
    setup.tty.fingerprint = wezterm_attention::identity::tty_fingerprint(&tty_path).unwrap();
    setup.tty.path = tty_path.clone();
    let row = PaneRow {
        pane_id: "42".into(),
        tty_name: Some(tty_path),
    };
    setup.panes.set(Some(vec![row]));
    setup.claim();
    let bridge = bridge_dir(&setup, "bridge");
    let node = executables::resolve("node");
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/javascript/pi_lifecycle_runtime.mjs");
    let mut cmd = Command::new(&node);
    cmd.env_clear()
        .envs(&setup.env)
        .env("PATH", executables::child_path(&[], &[&node]))
        .env("WEZTERM_ATTENTION_ROOT", &bridge)
        .arg(script);
    if let Ok(runtime) = std::env::var("ATTENTION_PI_RUNTIME_ROOT") {
        cmd.env("ATTENTION_PI_RUNTIME_ROOT", runtime);
    }
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
            if libc::setsid() == -1 || libc::ioctl(slave, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = cmd.output().unwrap();
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
    assert_output_ok(&output);
    let fx = Fixture::on(setup, "pi", "pi-runtime");
    let raw = fx.text("lifecycle.json");
    assert!(!raw.contains("SYNTHETIC-PRIVATE-SENTINEL"));
    let snap: Value = serde_json::from_str(&raw).unwrap();
    let obs = snap["pools"]["general"]["observations"].as_array().unwrap();
    assert_eq!(obs.len(), 8);
    let expected = json!([
        {"kind": "compaction_attempted", "trigger": "threshold"},
        {"kind": "compaction_succeeded", "trigger": "manual"},
        {"kind": "tool_result", "is_error": true, "tool_class": "generic"},
        {"kind": "attempt_outcome", "outcome": "aborted"},
    ]);
    for want in expected.as_array().unwrap() {
        let map = want.as_object().unwrap();
        assert!(
            obs.iter()
                .any(|o| map.iter().all(|(k, v)| o.get(k) == Some(v))),
            "missing {want}"
        );
    }
    assert!(!fx.has("end.json"), "reload keeps the binding");
}

#[test]
fn compaction_is_not_agent_completion() {
    for provider in ["claude", "codex"] {
        let fx = Fixture::started(provider, "compact");
        fx.hook(
            "PreToolUse",
            json!({"tool_name":"Read", "tool_use_id":"work"}),
            300,
        );
        let badge = fx.bytes("activity.json");
        for (name, at) in [("PostCompact", 400), ("PreCompact", 500)] {
            fx.assert_disposition(name, json!({"trigger":"manual"}), at, "applied");
            assert_eq!(fx.bytes("activity.json"), badge);
            // A parent stop would write the child set, even with no child.
            assert!(!fx.has("end.json") && !fx.has("children.json"));
        }
        let before = fx.bytes("lifecycle.json");
        fx.hook("SessionStart", json!({"source":"compact"}), 600);
        assert_eq!(fx.bytes("lifecycle.json"), before, "compact keeps evidence");
        fx.assert_disposition("PreCompact", json!({"trigger":"overflow"}), 700, "partial");
        assert_eq!(fx.bytes("lifecycle.json"), before);
    }
    let ev = event("pi", "session_compact_failed", "compact", json!({}));
    assert_eq!(ev.action, ProviderAction::Ignored);
}

#[test]
fn byte_pressure_is_pool_local_with_maximal_valid_metadata() {
    use wezterm_attention::observations::{
        Actor, NativeCorrelation, ObservationBody, ResultSurface, ToolClass,
    };
    let s256 = |c: &str| c.repeat(256);
    for requests in [false, true] {
        let mut snap = sample_snapshot("tool_preflight");
        snap.provider = wezterm_attention::protocol::Provider::Claude;
        let mut item = snap.pools.general.observations[0].clone();
        item.source_version = Some(s256("v"));
        let agent_id = s256("a");
        item.actor = Actor::Child {
            agent_key: key_hex(&agent_id),
            agent_id,
        };
        item.correlation = Some(NativeCorrelation {
            tool_call_id: Some(s256("t")),
            turn_id: Some(s256("n")),
            message_id: Some(s256("m")),
            ..Default::default()
        });
        (item.source_event, item.body) = if requests {
            (
                "PermissionRequest".into(),
                ObservationBody::ApprovalRequested {
                    tool_name: Some(s256("x")),
                },
            )
        } else {
            (
                "PostToolUse".into(),
                ObservationBody::ToolResult {
                    tool_name: s256("x"),
                    tool_class: ToolClass::Generic,
                    question_mode: None,
                    result_surface: ResultSurface::SuccessHook,
                    is_error: Some(false),
                    interrupted: Some(false),
                },
            )
        };
        let size = serde_json::to_vec(&item).unwrap().len();
        assert!(
            size <= 2048 && size * 64 > 122880,
            "metadata must exercise bytes before count: {size}"
        );
        let other = if requests {
            snap.pools.general.clone()
        } else {
            snap.pools.requests.clone()
        };
        for i in 0..80 {
            let mut c = item.clone();
            c.observation_id = Uuid::new_v4().to_string();
            c.observed_mono_ns = ns20(1000 + i);
            c.correlation.as_mut().unwrap().tool_call_id =
                Some(format!("{}{:010}", "t".repeat(246), i));
            snap.reduce(c, None).unwrap();
        }
        let (changed, unchanged) = if requests {
            (&snap.pools.requests, &snap.pools.general)
        } else {
            (&snap.pools.general, &snap.pools.requests)
        };
        assert_eq!(unchanged, &other);
        assert!(changed.observations.len() < 64 && changed.retention_floor_mono_ns.is_some());
        wezterm_attention::protocol::validate_record(&json!(snap), Some("lifecycle_snapshot"))
            .unwrap();
    }
}

fn codex_source(test: &str) -> Option<String> {
    // An empty value is absent, matching the full gate's environment check.
    let source = std::env::var("ATTENTION_CODEX_SOURCE")
        .ok()
        .filter(|v| !v.is_empty());
    if source.is_none() {
        eprintln!("SKIPPED {test}: set ATTENTION_CODEX_SOURCE to a Codex checkout to run it");
    }
    source
}

fn codex_probe(setup: &Setup, bridge: &Path, source: &str) -> Command {
    let node = executables::resolve("node");
    let codex = executables::resolve("codex");
    let mut cmd = Command::new(&node);
    cmd.env_clear()
        .envs(&setup.env)
        .env("PATH", executables::child_path(&[], &[&node, &codex]))
        // Node and Codex may both exist in either directory on PATH.
        .env("ATTENTION_TEST_CODEX", &codex)
        .env("WEZTERM_ATTENTION_ROOT", bridge)
        .env("ATTENTION_CODEX_SOURCE", source)
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/javascript/lifecycle_contact_probe.mjs"),
        );
    cmd
}

#[track_caller]
fn codex_report(output: &Output) -> Value {
    assert_output_ok(output);
    stdout_json(output)
}

#[test]
fn native_codex_async_tool_hooks_reach_the_snapshot() {
    let Some(src) = codex_source("native_codex_async_tool_hooks_reach_the_snapshot") else {
        return;
    };
    let setup = Setup::claimed();
    let bridge = bridge_dir(&setup, "native-bridge");
    let report = codex_report(&codex_probe(&setup, &bridge, &src).output().unwrap());
    let fx = Fixture::on(setup, "codex", report["session_id"].as_str().unwrap());
    let obs = fx.json("lifecycle.json")["pools"]["requests"]["observations"].clone();
    assert!(
        obs.as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "tool_result" && i["question_mode"] == "nonblocking")
    );
    check_lifecycle_smoke(&fx, "native-consumer-smoke", Some("publication"));
}

#[test]
#[ignore = "requires test-only xterm/headless; the full gate supplies its module path"]
fn native_codex_queued_input_is_not_blocked_by_a_pending_question() {
    let Some(src) = codex_source("native_codex_queued_input_is_not_blocked_by_a_pending_question")
    else {
        return;
    };
    let setup = Setup::claimed();
    let bridge = bridge_dir(&setup, "native-ui-bridge");
    let module = std::env::var("ATTENTION_XTERM_MODULE")
        .expect("set the disposable xterm/headless module path");
    let out = codex_probe(&setup, &bridge, &src)
        .env("ATTENTION_NATIVE_UI", "1")
        .env("ATTENTION_XTERM_MODULE", module)
        .output()
        .unwrap();
    assert_fields(
        &codex_report(&out),
        json!({"ui_question_and_queue": true, "queue_drained": true, "exact_prompt_deliveries": true}),
    );
}

#[test]
fn every_active_lifecycle_row_reaches_the_production_writer() {
    let registry: Value =
        serde_json::from_str(include_str!("../fixtures/lifecycle/contact-cases.json")).unwrap();
    let sentinel = "SYNTHETIC-PRIVATE-SENTINEL";
    for row in registry["rows"].as_array().unwrap() {
        for case in row["cases"].as_array().unwrap() {
            let provider = case["provider"].as_str().unwrap();
            let fx = Fixture::started(provider, "coverage");
            let name = case["event"].as_str().unwrap();
            let mut patch = case["patch"].clone();
            if provider == "agy" {
                if patch.get("lastUserInput").is_none() {
                    patch["lastUserInput"] = json!(sentinel);
                }
                if name == "PreInvocation" && patch.get("transcriptPath").is_none() {
                    let tx = fx._scratch.0.join("agy-coverage-transcript.jsonl");
                    let line = json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": sentinel});
                    fs::write(&tx, format!("{line}\n")).unwrap();
                    patch["transcriptPath"] = json!(tx.to_string_lossy());
                }
                if let Some(parent_id) = case.get("child_of").and_then(Value::as_str) {
                    let brain = fx._scratch.0.join("agy-contact").join("brain");
                    let cid = patch["conversationId"].as_str().unwrap();
                    let dir = write_agy_child_link(&brain, parent_id, cid, "worker", "self");
                    patch["artifactDirectoryPath"] = json!(dir.to_string_lossy());
                }
            } else {
                patch["prompt"] = json!(sentinel);
                patch["tool_input"] = json!({"private": sentinel});
            }
            let out = fx.run_strict(name, patch);
            assert!(
                out.status.success(),
                "{} {provider} {name}: {}",
                row["id"],
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stdout.is_empty());
            // A case with an agent id or child_of is a subagent's
            // event, and a subagent's observations have their own snapshot.
            let from_child =
                case["patch"].get("agent_id").is_some() || case.get("child_of").is_some();
            let raw = fx.text(if from_child {
                "children-lifecycle.json"
            } else {
                "lifecycle.json"
            });
            assert!(!raw.contains(sentinel));
            let snap: LifecycleSnapshot = serde_json::from_str(&raw).unwrap();
            let p = &snap.pools;
            let obs = p
                .requests
                .observations
                .iter()
                .chain(&p.general.observations)
                .find(|i| i.body.kind() == case["kind"].as_str().unwrap())
                .unwrap();
            assert_eq!(obs.source_event, name);
            if from_child && name == "PreToolUse" {
                assert!(!fx.has("activity.json"), "child work cannot become lead");
            }
            if from_child && name == "PermissionRequest" {
                assert_eq!(fx.shown(), "notify", "child waiting waits for user");
            }
            if case["patch"]["notification_type"] == "elicitation_url_dialog" {
                assert!(!fx.has("activity.json"), "URL notice creates no badge");
            }
        }
    }
}

#[test]
fn launch_rotation_after_resolution_cannot_add_old_execution_facts() {
    struct PausingClock(std::sync::Barrier, std::sync::Barrier);
    impl Clock for PausingClock {
        fn monotonic_ns20(&self) -> wezterm_attention::protocol::Result<String> {
            Ok(ns20(300))
        }
        fn unix_ns20(&self) -> wezterm_attention::protocol::Result<String> {
            self.0.wait();
            self.1.wait();
            Ok("00000000012345678900".into())
        }
    }
    let fx = Fixture::started("codex", "old");
    fx.hook(
        "PreToolUse",
        json!({"tool_name":"shell","tool_use_id":"first"}),
        250,
    );
    let (before, act_before) = (fx.bytes("lifecycle.json"), fx.bytes("activity.json"));
    let clock = PausingClock(std::sync::Barrier::new(2), std::sync::Barrier::new(2));
    let ev = fx.ev(
        "PreToolUse",
        json!({"tool_name":"shell","tool_use_id":"delayed"}),
    );
    thread::scope(|s| {
        let pending = s.spawn(|| {
            let ports = RuntimePorts {
                clock: &clock,
                ..fx.ports()
            };
            apply_provider_event(&ev, &fx.env, &ns20(300), &ports).unwrap()
        });
        clock.0.wait();
        let newer = fx.with_launch_id(Uuid::new_v4().to_string());
        let newer_clock = FixedClock {
            monotonic: "00000000000000001000",
            unix: "00000000012345678900",
        };
        let newer_ports = RuntimePorts {
            clock: &newer_clock,
            ..fx.ports()
        };
        let claimed = wezterm_attention::claim_launch(&newer, &newer_ports);
        clock.1.wait();
        claimed.unwrap();
        assert_diag(&pending.join().unwrap(), "ignored", "claim_stale");
    });
    assert_eq!(fx.bytes("lifecycle.json"), before);
    assert_eq!(
        fx.bytes("activity.json"),
        act_before,
        "refused event writes nothing"
    );
}

/// The agent ids in a binding's child set, in the set's order; none when the
/// binding has no set.
fn live_child_ids(setup: &Setup, provider: &str, session: &str) -> Vec<String> {
    let Ok(bytes) = fs::read(setup.binding_dir(provider, session).join("children.json")) else {
        return vec![];
    };
    let set: Value = serde_json::from_slice(&bytes).expect("child set JSON");
    set["live"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["agent_id"].as_str().unwrap().into())
        .collect()
}

fn write_agy_child_link(
    brain_root: &std::path::Path,
    parent_id: &str,
    child_id: &str,
    role: &str,
    type_name: &str,
) -> PathBuf {
    fs::create_dir_all(brain_root.join(parent_id)).unwrap();
    let child_dir = brain_root.join(child_id);
    let mdir = child_dir.join(".system_generated").join("messages");
    fs::create_dir_all(&mdir).unwrap();
    let args = json!({"Role": role, "TypeName": type_name}).to_string();
    write_json_bytes(
        &mdir.join("0001.json"),
        &json!({
            "sender": parent_id,
            "sourceMetadata": {
                "tool": {
                    "conversationId": parent_id,
                    "toolCall": {
                        "name": "invoke_subagent",
                        "argumentsJson": args,
                    },
                },
            },
        }),
    );
    child_dir
}

#[track_caller]
fn run_hook(setup: &Setup, arguments: &[&str], payload: &Value) -> Output {
    run_with_json(rust_command(setup).args(arguments), payload)
}

fn event_hook(
    setup: &Setup,
    provider: &str,
    name: &str,
    flags: &[&str],
    payload: &Value,
) -> Output {
    run_with_json(
        rust_command(setup)
            .args(["hooks", "event", provider, name])
            .args(flags),
        payload,
    )
}

fn payload(provider: &str, event: &str, session: &str, patch: Value) -> Value {
    let mut value = match provider {
        "pi" => json!({
            "session_id": session,
            "session_file": "/tmp/pi.jsonl",
            "cwd": "/tmp/project",
            "model": "model-a",
        }),
        "agy" => json!({
            "conversationId": session,
            "transcriptPath": "/tmp/agy.jsonl",
            "cwd": "/tmp/project",
            "hookEventName": event,
            "modelName": "gemini-3.8-flash-medium",
            "lastUserInput": "hello",
        }),
        _ => json!({
            "session_id": session,
            "transcript_path": "/tmp/session.jsonl",
            "cwd": "/tmp/project",
            "hook_event_name": event,
            "model": "model-a",
        }),
    };
    if let (Some(target), Some(source)) = (value.as_object_mut(), patch.as_object()) {
        target.extend(source.clone());
    }
    value
}

fn event(provider: &str, name: &str, session: &str, patch: Value) -> ProviderEvent {
    parse_provider_event(
        provider,
        name,
        &payload(provider, name, session, patch),
        &BTreeMap::new(),
    )
}

fn load_fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/providers")
        .join(format!("{name}.json"));
    read_json_file(path)
}

fn provider_fixture_payload(provider: &str, fixture: &Value, case: &Value) -> Value {
    let mut payload = fixture["base"].clone();
    match provider {
        "agy" => payload["hookEventName"] = case["event"].clone(),
        "pi" => {}
        _ => payload["hook_event_name"] = case["event"].clone(),
    }
    if let (Some(target), Some(patch)) = (payload.as_object_mut(), case["patch"].as_object()) {
        target.extend(patch.clone());
    }
    payload
}

#[test]
fn provider_fixtures_equal_the_closed_action_vocabulary() {
    let scratch = Scratch::new();
    let mut seen = BTreeSet::new();
    for provider in ["claude", "codex", "pi", "agy"] {
        let fixture = load_fixture(provider);
        for case in fixture["cases"].as_array().expect("fixture cases") {
            let mut body = provider_fixture_payload(provider, &fixture, case);
            if provider == "agy"
                && let Some(parent_id) = case.get("child_of").and_then(Value::as_str)
            {
                let brain = scratch.0.join("agy-provider").join("brain");
                let dir = write_agy_child_link(
                    &brain,
                    parent_id,
                    body["conversationId"].as_str().unwrap(),
                    "worker",
                    "self",
                );
                body["artifactDirectoryPath"] = json!(dir.to_string_lossy());
            }
            let env: BTreeMap<String, String> = case
                .get("env")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
                .collect();
            let parsed =
                parse_provider_event(provider, case["event"].as_str().unwrap(), &body, &env);
            let id = format!("{provider}:{}", case["id"]);
            assert_eq!(parsed.action.as_str(), case["expected"], "{id}");
            assert_eq!(
                parsed.activity_type.as_deref(),
                case.get("activity_type").and_then(Value::as_str),
                "{id}"
            );
            assert_eq!(
                parsed.diagnostic.as_ref().map(|i| i.code.as_str()),
                case.get("diagnostic").and_then(Value::as_str),
                "{id}"
            );
            // An ignored event either names what went wrong or was skipped on
            // purpose and says why; never both, never neither.
            assert_eq!(
                parsed.skip_reason.is_some(),
                parsed.action == ProviderAction::Ignored && parsed.diagnostic.is_none(),
                "{id}"
            );
            seen.insert(parsed.action.as_str());
        }
    }
    let declared: BTreeSet<_> = ProviderAction::ALL
        .into_iter()
        .map(ProviderAction::as_str)
        .collect();
    assert_eq!(seen, declared);
}

#[test]
fn hook_description_is_exhaustive_read_only_and_pins_public_fields() {
    use wezterm_attention::providers::{HookRegistration, describe_hooks};
    let contact: Value =
        serde_json::from_str(include_str!("../fixtures/lifecycle/contact-cases.json")).unwrap();
    let contact_cases: Vec<&Value> = contact["rows"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["cases"].as_array().unwrap())
        .collect();
    for provider in ["claude", "codex", "pi", "agy"] {
        let fixture = load_fixture(provider);
        let desc = describe_hooks(provider).unwrap();
        for hook in &desc.native_hooks {
            let cb = &hook.arguments[3];
            let mut cases: Vec<_> = fixture["cases"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["event"] == *cb)
                .map(|c| {
                    let body = provider_fixture_payload(provider, &fixture, c);
                    parse_provider_event(provider, cb, &body, &BTreeMap::new())
                })
                .collect();
            cases.extend(
                contact_cases
                    .iter()
                    .filter(|c| c["provider"] == provider && c["event"] == *cb)
                    .map(|c| event(provider, cb, "description-fixture", c["patch"].clone())),
            );
            assert!(!cases.is_empty(), "missing {provider}/{cb} fixture");
            let active = cases.iter().any(|c| c.action != ProviderAction::Ignored);
            assert_eq!(
                active,
                hook.registration == HookRegistration::Register,
                "{provider}/{cb}"
            );
            assert_eq!(&hook.arguments[..3], &["hooks", "event", provider]);
        }
        let out = Command::new(env!("CARGO_BIN_EXE_attention"))
            .env_clear()
            .env("WEZTERM_ATTENTION_DIR", "invalid-relative-root")
            .args(["hooks", "describe", "--provider", provider, "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let res = stdout_json(&out);
        assert_fields(&res, json!({"schema": 1, "complete": true}));
        assert_eq!(res["result"], json!(desc));
        assert_eq!(
            res["result"].get("extension_entrypoint").is_some(),
            provider == "pi"
        );
        for row in res["result"]["native_hooks"].as_array().unwrap() {
            assert_eq!(obj_keys(row), ["arguments", "native_event", "registration"]);
        }
    }
    assert!(describe_hooks("unknown").is_err());
    let pi_hooks = describe_hooks("pi").unwrap().native_hooks;
    assert!(
        pi_hooks
            .iter()
            .any(|r| r.native_event == "wezterm-attention:mark" && r.arguments[3] == "bus")
    );
    for (p, cb) in [
        ("claude", "Interrupt"),
        ("codex", "StopFailure"),
        ("pi", "Stop"),
    ] {
        assert_eq!(
            event(p, cb, "unsupported", json!({})).action,
            ProviderAction::Ignored
        );
    }
}

/// The first JSON code block in the setup guide's section headed `heading`.
fn setup_json_block(heading: &str) -> Value {
    let section = include_str!("../../docs/setup.md")
        .split("\n## ")
        .find(|s| s.starts_with(&format!("{heading}\n")))
        .unwrap_or_else(|| panic!("docs/setup.md has no section headed {heading:?}"));
    let block = section
        .split_once("```json\n")
        .and_then(|(_, rest)| rest.split_once("\n```"))
        .map(|(b, _)| b)
        .unwrap_or_else(|| panic!("docs/setup.md section {heading:?} has no JSON block"));
    serde_json::from_str(block).unwrap_or_else(|e| panic!("docs/setup.md section {heading:?}: {e}"))
}

// A consumer switches on the codes the consumer guide lists, so the list holds
// every code the manifest defines and no other.
#[test]
fn consumer_guide_lists_every_diagnostic_code() {
    let list = include_str!("../../docs/consumer-guide.md")
        .lines()
        .find_map(|l| l.strip_prefix("**Diagnostic codes.**"))
        .and_then(|p| p.split_once(" emits these `code` values: "))
        .and_then(|(_, r)| r.split_once(". The set is open"))
        .map(|(list, _)| list)
        .expect("consumer guide has a Diagnostic codes paragraph");
    let listed: BTreeSet<String> = list
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect();
    let expected = &wezterm_attention::protocol::manifest()
        .unwrap()
        .enums
        .diagnostic_codes;
    assert_eq!(&listed, expected);
}

// The setup guide's hook blocks are what users paste into their agent's settings,
// so each registers exactly the rows `hooks describe` marks `register`, each
// as one command hook in the documented form. The block holds nothing else;
// `async` in particular would let a hook run after the agent has gone on
// (Claude Code 2.1.283, Codex at source `985cf47a4`), and one child's events
// could then reach the writer out of order.
#[test]
fn setup_guide_hook_blocks_register_exactly_the_described_rows() {
    for (provider, heading) in [("claude", "Claude Code hooks"), ("codex", "Codex hooks")] {
        let registered: BTreeMap<String, String> = setup_json_block(heading)["hooks"]
            .as_object()
            .unwrap_or_else(|| panic!("{heading}: no hooks object"))
            .iter()
            .map(|(ev, groups)| {
                let [group] = groups.as_array().map(Vec::as_slice).unwrap_or_default() else {
                    panic!("{heading}/{ev}: expected one matcher group");
                };
                let hook = only_grouped_hook(group, &["hooks"], &format!("{heading}/{ev}"));
                assert_eq!(obj_keys(hook), ["command", "type"], "{heading}/{ev}");
                assert_eq!(hook["type"], "command", "{heading}/{ev}");
                (
                    ev.clone(),
                    hook["command"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        assert_eq!(registered, described_commands(provider), "{heading}");
    }

    // `agy` nests its events under one named hook. A tool event takes a matcher
    // group, every other event a flat handler list, and each handler carries a
    // timeout.
    let heading = "Antigravity CLI (`agy`) hooks";
    let block = setup_json_block(heading);
    assert_eq!(obj_keys(&block), ["wezterm-attention"], "{heading}");
    let registered: BTreeMap<String, String> = block["wezterm-attention"]
        .as_object()
        .unwrap_or_else(|| panic!("{heading}: no named hook object"))
        .iter()
        .map(|(ev, entries)| {
            let context = format!("{heading}/{ev}");
            let [entry] = entries.as_array().map(Vec::as_slice).unwrap_or_default() else {
                panic!("{context}: expected one entry");
            };
            let hook = if matches!(ev.as_str(), "PreToolUse" | "PostToolUse") {
                let hook = only_grouped_hook(entry, &["hooks", "matcher"], &context);
                assert_eq!(entry["matcher"], "*", "{context}");
                hook
            } else {
                entry
            };
            assert_eq!(obj_keys(hook), ["command", "timeout", "type"], "{context}");
            assert_eq!(hook["type"], "command", "{context}");
            assert_eq!(hook["timeout"], 15, "{context}");
            (
                ev.clone(),
                hook["command"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(registered, described_commands("agy"), "{heading}");
}

/// Each event `provider` is to register, with the command the guide gives it.
fn described_commands(provider: &str) -> BTreeMap<String, String> {
    use wezterm_attention::providers::{HookRegistration, describe_hooks};
    describe_hooks(provider)
        .unwrap()
        .native_hooks
        .into_iter()
        .filter(|r| r.registration == HookRegistration::Register)
        .map(|r| {
            let args = r.arguments.join(" ");
            (
                r.native_event,
                format!("WEZTERM_ATTENTION_HOST_PID=$PPID exec attention {args}"),
            )
        })
        .collect()
}

/// The one hook of a matcher group that holds `keys` and nothing else.
#[track_caller]
fn only_grouped_hook<'a>(group: &'a Value, keys: &[&str], context: &str) -> &'a Value {
    assert_eq!(obj_keys(group), keys, "{context}");
    let [hook] = group["hooks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    else {
        panic!("{context}: expected one hook and nothing else");
    };
    hook
}

#[test]
fn nested_startup_conflicts_and_nested_resume_replaces() {
    let setup = Setup::claimed();
    let start =
        |s, src, at| setup.apply_hook("claude", "SessionStart", s, json!({"source": src}), at);
    assert_eq!(start("session-a", "startup", 200).disposition, "applied");
    assert_diag(
        &start("session-b", "startup", 300),
        "conflict",
        "binding_conflict",
    );
    assert_eq!(start("session-b", "resume", 400).disposition, "replaced");
    let (rows, _) = read_bindings(&setup.state_root()).unwrap();
    assert!(
        rows.iter()
            .any(|r| r.provider_session_id == "session-b" && r.current)
    );
}

#[test]
fn prompt_return_clears_lead_only_and_newer_hook_reactivates() {
    let fx = Fixture::started("claude", "session-a");
    fx.hook("PreToolUse", json!({"tool_name":"Bash"}), 300);
    let child = json!({"tool_name":"Bash","agent_id":"child-a","agent_type":"Explore"});
    fx.hook("PreToolUse", child, 350);
    assert_eq!(fx.shown(), "thinking");
    assert_eq!(live_child_ids(&fx, "claude", "session-a"), ["child-a"]);
    let ret = prompt_return(&fx.env, &ns20(400)).unwrap();
    assert_eq!(ret.disposition, "applied");
    assert!(fx.has("activity-clear.json") && !fx.has("end.json"));
    assert_eq!(live_child_ids(&fx, "claude", "session-a"), ["child-a"]);
    let next = fx.hook("PreToolUse", json!({"tool_name":"Bash"}), 500);
    assert_eq!(next.disposition, "applied");
    assert!(fx.json("activity.json").get("publication_id").is_none());
}

#[test]
fn codex_parent_stop_child_clearing_uses_surviving_activity_order() {
    let child = |fx: &Fixture, agent, at| {
        let p = json!({"tool_name":"shell","agent_id":agent,"agent_type":"worker"});
        fx.hook("PreToolUse", p, at);
    };
    // Parent stop clears children older than its observation.
    let fx = Fixture::started("codex", "thread-a");
    for (agent, at) in [("child-a", 300), ("child-b", 350)] {
        child(&fx, agent, at);
    }
    assert_eq!(fx.stop(400).disposition, "applied");
    let exp =
        json!({"parent_clear": {"observed_mono_ns": ns20(400), "removed": ["child-a", "child-b"]}});
    assert_fields(&fx.json("children.json"), exp);
    assert!(live_child_ids(&fx, "codex", "thread-a").is_empty());

    // Duplicate stop keeps a child newer than the surviving activity.
    let fx = Fixture::started("codex", "thread-a");
    fx.stop(300);
    child(&fx, "child-a", 400);
    fx.stop(500);
    assert_eq!(
        fx.json("children.json")["parent_clear"]["observed_mono_ns"],
        ns20(300)
    );
    assert_eq!(live_child_ids(&fx, "codex", "thread-a"), ["child-a"]);
}

#[test]
fn malformed_agent_type_is_ignored_and_long_paths_use_the_path_limit() {
    let claude = |name, patch| event("claude", name, "session-a", patch);
    let act = claude("PreToolUse", json!({"tool_name":"Bash","agent_type":7}));
    assert_eq!(act.action, ProviderAction::Activity);
    let ch = claude(
        "PreToolUse",
        json!({"tool_name":"Bash","agent_id":"child-a","agent_type":""}),
    );
    assert_eq!(
        (ch.action, ch.agent_type),
        (ProviderAction::ChildActive, None)
    );
    let cwd = format!("/tmp/{}", "d".repeat(300));
    let st = claude("SessionStart", json!({"source":"startup","cwd":cwd}));
    assert_eq!(
        (st.action, st.cwd.as_ref().map(String::len)),
        (ProviderAction::Binding, Some(305))
    );
}

#[test]
fn pi_clear_fences_stale_events_and_shares_binding_with_review() {
    let pi = || Fixture::started("pi", "pi-a");
    // Stale clear preserves newer activity and review.
    let fx = pi();
    let clear = fx.ev("bus", json!({"state":"clear"}));
    fx.apply_at(&clear, 300);
    fx.plain("agent_start", 400);
    fx.hook("bus", json!({"state":"review"}), 450);
    assert_eq!(fx.apply_at(&clear, 250).disposition, "ignored");
    assert!(fx.review_path("pi-bus").exists());

    // Settle covered by a later clear is ignored.
    let fx = pi();
    fx.plain("agent_start", 300);
    fx.hook("bus", json!({"state":"clear"}), 500);
    assert_eq!(fx.plain("agent_settled", 400).disposition, "ignored");

    // Fresh manual activity is fenced by an existing clear.
    let fx = pi();
    fx.hook("bus", json!({"state":"clear"}), 400);
    let res = fx.apply_mark("thinking", None, None, None, 300).unwrap();
    assert_eq!(res.disposition, "ignored");
    assert!(!fx.has("activity.json"));

    // Review and clear share the current binding without ending it.
    let fx = pi();
    let review = fx.review_path("pi-bus");
    fx.assert_disposition("bus", json!({"state":"review"}), 300, "applied");
    assert!(review.exists());
    fx.assert_disposition("bus", json!({"state":"clear"}), 400, "applied");
    assert!(!review.exists() && fx.has("activity-clear.json") && !fx.has("end.json"));
}

#[test]
fn delayed_pi_clear_cannot_remove_a_new_launch_review() {
    let setup = Setup::started("pi", "pi-a");
    let (pane, launch) = (setup.pane_dir(), setup.launch_dir());
    let old_payload = payload("pi", "bus", "pi-a", json!({"state":"clear"}));
    let review_path = setup.review_path("pi-bus");
    let (child, review_before) = with_lock(&launch.join(".lock"), Duration::from_secs(2), || {
        let mut child = rust_command(&setup)
            .args(["hooks", "event", "pi", "bus", "--strict", "--debug"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(old_payload.to_string().as_bytes()).unwrap();
        drop(stdin);
        let lock = fs::canonicalize(launch.join(".lock")).unwrap();
        let opened = (0..60).any(|_| {
            process_has_open(child.id(), &lock) || {
                thread::sleep(Duration::from_millis(20));
                false
            }
        });
        assert!(opened, "delayed clear opened the held launch lock");
        let next = "00000000-0000-4000-8000-000000000499";
        patch_json_file(&pane.join("claim.json"), |c| {
            c["launch_id"] = json!(next);
            c["observed_mono_ns"] = json!(ns20(300));
        });
        let next_env = setup.with_launch_id(next);
        for (name, patch, at) in [
            ("session_start", json!({"start_source":"startup"}), 400),
            ("bus", json!({"state":"review"}), 500),
        ] {
            let ev = event("pi", name, "pi-b", patch);
            apply_provider_event(&ev, &next_env, &ns20(at), &setup.ports()).unwrap();
        }
        Ok((child, fs::read(&review_path).unwrap()))
    })
    .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let exp = json!({"result": {"disposition": "ignored", "diagnostic": {"code": "claim_stale"}}});
    assert_fields(&stderr_json(&out), exp);
    assert_eq!(fs::read(&review_path).unwrap(), review_before);
}

#[test]
fn future_review_is_never_deleted_or_replaced() {
    let setup = Setup::started("pi", "pi-a");
    let (addr, _) = pane_address(&setup.env).unwrap();
    let review = setup.review_path("pi-bus");
    fs::create_dir_all(review.parent().unwrap()).unwrap();
    let body = json!({
        "kind": "review", "schema": 999, "address": addr,
        "owner_id": "pi-bus", "owner_key": key_hex("pi-bus"),
        "event_id": "00000000-0000-4000-8000-000000000498",
    });
    let future = write_json_bytes(&review, &body);
    let rev = event("pi", "bus", "pi-a", json!({"state":"review"}));
    for (name, res) in [
        ("pi review", setup.apply_raw(&rev, 300)),
        (
            "mark clear",
            apply_mark_clear(&setup.env, "pi-bus", &ns20(400)),
        ),
    ] {
        assert_eq!(
            res.unwrap_err().diagnostic.code,
            DiagnosticCode::FutureSchema,
            "{name}"
        );
        assert_eq!(fs::read(&review).unwrap(), future, "{name}");
    }
}

/// Whether process `pid` holds `path` open. Linux lists a process's
/// descriptors under /proc; macOS has no /proc, so there lsof answers.
fn process_has_open(pid: u32, path: &std::path::Path) -> bool {
    let fds = PathBuf::from(format!("/proc/{pid}/fd"));
    if fds.is_dir() {
        return fs::read_dir(fds).is_ok_and(|es| {
            es.flatten()
                .any(|e| fs::read_link(e.path()).is_ok_and(|t| t == path))
        });
    }
    // `-b` has lsof avoid the kernel calls that can block (`lstat`, `readlink`
    // and `stat`, per its manual), and `-w` drops the warnings that brings.
    // Without them one call took 2.4 s on one machine and read the process's
    // descriptors only at the end of that time (lsof 4.91, macOS 26.7.1,
    // measured 2026-11-24), after a hook had given up its 2 s wait for a held
    // lock and closed the file. With them the same call took 0.03 s.
    let out = Command::new(executables::resolve("lsof"))
        .args(["-b", "-w", "-a", "-p", &pid.to_string(), "-Fn"])
        .output()
        .expect("inspect open files");
    let name = format!("n{}", path.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|line| line == name)
}

// macOS answers ttyname on an open /dev/tty with "/dev/tty" itself, a clone
// device owned by root, which must not become a pane identity. Linux answers
// with the real /dev/pts path, so the case this test guards does not arise
// there, and util-linux script takes different arguments.
#[cfg(target_os = "macos")]
#[test]
fn real_macos_controlling_tty_path_is_rejected_in_a_pty_child() {
    const CHILD: &str = "WEZTERM_ATTENTION_REAL_TTY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let w = wezterm_attention::wezterm::SystemTtyWriter;
        let path = w.controlling_path().expect("/dev/tty opens in pty child");
        assert_eq!(
            w.fingerprint(&path).unwrap_err().diagnostic.code,
            DiagnosticCode::UnsafeTty
        );
        return;
    }
    let exe = std::env::current_exe().unwrap();
    // The child needs the pty `script` allocates, never the harness's own stdin:
    // inheriting it makes this test depend on whatever else is reading the
    // terminal. `script` still allocates the pty with stdin closed.
    let out = Command::new("/usr/bin/script")
        .args([
            "-q",
            "/dev/null",
            exe.to_str().unwrap(),
            "--exact",
            "real_macos_controlling_tty_path_is_rejected_in_a_pty_child",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::null())
        .output()
        .expect("run pty child");
    assert!(
        out.status.success(),
        "pty child failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn every_review_writer_obeys_claim_and_owner_locks() {
    let setup = Setup::started("pi", "pi-a");
    let pane = setup.pane_dir();
    let owner_lock = pane
        .join("reviews")
        .join(format!(".{}.lock", key_hex("pi-bus")));
    let review = event("pi", "bus", "pi-a", json!({"state":"review"}));
    let review_path = setup.review_path("pi-bus");
    let e1 = with_lock(&owner_lock, Duration::from_secs(1), || {
        setup.apply_raw(&review, 300)
    })
    .unwrap_err();
    let e2 = with_lock(&pane.join(".claim.lock"), Duration::from_secs(1), || {
        apply_mark_review(&setup.env, "pi-bus")
    })
    .unwrap_err();
    assert_eq!(e1.diagnostic.code, DiagnosticCode::ProbeUnavailable);
    assert_eq!(e2.diagnostic.code, DiagnosticCode::ProbeUnavailable);
    assert!(!review_path.exists());
}

#[test]
fn same_session_resume_reopens_an_older_end() {
    let fx = Fixture::started("claude", "session-a");
    let phase = || {
        read_bindings(&fx.state_root()).unwrap().0[0]
            .binding_phase
            .clone()
    };
    fx.end(300);
    fx.hook("SessionStart", json!({"source":"resume"}), 400);
    assert_eq!(phase(), "active");
    assert_eq!(fx.end(500).disposition, "applied");
    assert_eq!(phase(), "ended");
}

#[test]
fn non_start_without_a_claim_is_stale_for_every_provider() {
    let mut setup = Setup::new();
    setup.env = setup.agent_env();
    for (p, ev, s, patch) in [
        (
            "claude",
            "PreToolUse",
            "session-a",
            json!({"tool_name": "Bash"}),
        ),
        (
            "codex",
            "PreToolUse",
            "thread-a",
            json!({"tool_name": "shell"}),
        ),
        ("pi", "agent_start", "pi-a", json!({})),
    ] {
        assert_diag(
            &setup.apply_hook(p, ev, s, patch, 200),
            "ignored",
            "claim_stale",
        );
    }
}

#[test]
fn manual_mark_targets_launch_renews_ttl_and_enforces_limits() {
    let setup = Setup::claimed();
    let notify = |at| {
        setup
            .apply_mark("notify", Some(7), Some("ready"), Some(60_000), at)
            .unwrap()
    };
    let first = notify(200);
    assert_eq!(first.disposition, "applied");
    let unchanged = notify(250);
    assert_eq!(unchanged.disposition, "renewed");
    assert_eq!(unchanged.event_id, first.event_id);
    assert_eq!(notify(300).disposition, "renewed");
    assert_eq!(
        setup
            .apply_mark("stop", None, None, None, 400)
            .unwrap()
            .disposition,
        "applied"
    );
    assert_eq!(
        apply_mark_review(&setup.env, "manual").unwrap().disposition,
        "applied"
    );
    let review = setup.review_path("manual");
    assert!(review.exists());
    apply_mark_clear(&setup.env, "manual", &ns20(500)).unwrap();
    assert!(!review.exists());

    // Frame and TTL bounds: past limit is refused, exact limit applies.
    let setup = Setup::claimed();
    let l = &wezterm_attention::protocol::manifest().unwrap().limits;
    let mark = |frame, ttl| setup.apply_mark("notify", frame, None, ttl, 200);
    for (frame, ttl, msg) in [
        (Some(l.frame_max + 1), None, "frame is out of range"),
        (None, Some(0), "ttl_ms must be positive"),
        (None, Some(l.ttl_ms_max + 1), "ttl_ms must be positive"),
    ] {
        assert_eq!(mark(frame, ttl).unwrap_err().diagnostic.message, msg);
    }
    assert_eq!(
        mark(Some(l.frame_max), Some(l.ttl_ms_max))
            .unwrap()
            .disposition,
        "applied"
    );
}

#[track_caller]
fn write_foreign_pointer(setup: &Setup) {
    patch_json_file(&setup.launch_dir().join("current-binding.json"), |f| {
        f["address"]["pane_id"] = json!("99")
    });
}

#[test]
fn hooks_event_debug_uses_stderr_and_lifecycle_errors_are_non_strict() {
    let setup = Setup::started("claude", "session-a");
    let body = payload(
        "claude",
        "PreToolUse",
        "session-a",
        json!({"tool_name":"Bash"}),
    );
    let run = |flags: &[&str]| event_hook(&setup, "claude", "PreToolUse", flags, &body);
    let debug = run(&["--debug"]);
    assert!(debug.status.success() && debug.stdout.is_empty());
    assert_eq!(stderr_json(&debug)["status"], "ok");
    write_foreign_pointer(&setup);
    let non_strict = run(&[]);
    assert!(non_strict.status.success());
    assert!(String::from_utf8_lossy(&non_strict.stderr).contains("record_invalid"));
    assert_eq!(run(&["--strict"]).status.code(), Some(1));
}

/// Only an event skipped on purpose owes its consumers nothing. A second end
/// of a binding the launch has moved on from is skipped too, as a repeat, and
/// admits no scope; its undelivered consumer still fails `--strict`.
#[test]
fn a_repeated_end_with_an_undelivered_consumer_still_fails_strict() {
    let setup = Setup::claimed();
    for (name, s, patch, at) in [
        ("SessionStart", "ended", json!({"source":"startup"}), 200),
        ("SessionEnd", "ended", json!({"reason":"other"}), 300),
        ("SessionStart", "next", json!({"source":"startup"}), 400),
    ] {
        setup.apply_hook("claude", name, s, patch, at);
    }
    let flags = [
        "--strict",
        "--consumer",
        "/nonexistent/consumer",
        "--consumer-timeout-ms",
        "1000",
    ];
    let body = payload("claude", "SessionEnd", "ended", json!({"reason":"other"}));
    let repeated = event_hook(&setup, "claude", "SessionEnd", &flags, &body);
    assert_eq!(repeated.status.code(), Some(1), "{repeated:?}");
    let env = stderr_json(&repeated);
    let want = json!({"complete": false, "result": {"native": {"disposition": "skipped"}, "consumers": [{"reason": "no_admitted_scope"}]}});
    assert_fields(&env, want);
}

#[test]
fn a_known_event_skipped_on_purpose_passes_strict_and_says_why_only_under_debug() {
    let setup = Setup::claimed();
    let flags = [
        "--strict",
        "--consumer",
        "/nonexistent/consumer",
        "--consumer-timeout-ms",
        "1000",
    ];
    let cases = json!([
        ["claude", "Notification", {"notification_type":"idle_prompt"}, "idle prompt does not replace terminal activity"],
        ["pi", "agent_end", {}, "Pi agent_end is not terminal"],
        ["pi", "session_shutdown", {"reason":"reload"}, "Pi reload keeps the current binding"],
        ["pi", "message_end", {"role":"assistant","stop_reason":"stop"}, "Pi message is not a failed or aborted reply"],
    ]);
    for row in cases.as_array().unwrap() {
        let (provider, name, why) = (
            row[0].as_str().unwrap(),
            row[1].as_str().unwrap(),
            row[3].as_str().unwrap(),
        );
        let body = payload(provider, name, "skipped", row[2].clone());
        let run_ok = |f: &[&str]| {
            let out = event_hook(&setup, provider, name, f, &body);
            assert_eq!(out.status.code(), Some(0), "{name}: {out:?}");
            out
        };
        let strict = run_ok(&["--strict"]);
        assert!(
            strict.stdout.is_empty() && strict.stderr.is_empty(),
            "{name}: {strict:?}"
        );
        let dbg_want = json!({"status": "ok", "diagnostics": [], "result": {"disposition": "skipped", "diagnostic": null, "message": why}});
        assert_fields(&stderr_json(&run_ok(&["--strict", "--debug"])), dbg_want);
        // The event admits no scope, so a consumer is owed no delivery and its absence is not a failure.
        let cons_want = json!({
            "status": "ok", "complete": true,
            "result": {
                "native": {"disposition": "skipped"},
                "consumers": [{"executable": "/nonexistent/consumer", "stage": "not_dispatched", "effect": "none", "reason": "no_admitted_scope", "exit_code": null}],
            },
        });
        assert_fields(&stderr_json(&run_ok(&flags)), cons_want);
    }
    // A value this build does not know is still a version mismatch.
    let body = payload(
        "pi",
        "session_shutdown",
        "unknown",
        json!({"reason":"mystery"}),
    );
    let unknown = event_hook(&setup, "pi", "session_shutdown", &["--strict"], &body);
    assert_eq!(unknown.status.code(), Some(1), "{unknown:?}");
    let err = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        err.starts_with("attention: integration_version_mismatch: "),
        "{unknown:?}"
    );
}

#[test]
fn hook_observation_is_captured_before_waiting_for_stdin() {
    let fx = Fixture::started("claude", "session-a");
    let body = payload(
        "claude",
        "PreToolUse",
        "session-a",
        json!({"tool_name":"Bash"}),
    );
    let mono_now = || {
        wezterm_attention::identity::monotonic_ns20()
            .unwrap()
            .parse::<u128>()
            .unwrap()
    };
    let before = mono_now();
    let mut child = rust_command(&fx)
        .args(["hooks", "event", "claude", "PreToolUse"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(800));
    let delivered = mono_now();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(body.to_string().as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait_with_output().unwrap().status.success());
    let obs = fx.json("activity.json")["observed_mono_ns"]
        .as_str()
        .unwrap()
        .parse::<u128>()
        .unwrap();
    assert!(obs >= before && obs + 400_000_000 < delivered);
}

#[test]
fn prompt_return_failure_does_not_block_tty_publication() {
    let setup = Setup::started("claude", "session-a");
    write_foreign_pointer(&setup);
    let (master, slave) = pty::open_pty();
    let stdin = unsafe { fs::File::from_raw_fd(libc::dup(slave)) };
    let out = rust_command(&setup)
        .args(["hooks", "publish", "--json"])
        .stdin(Stdio::from(stdin))
        .output()
        .unwrap();
    assert!(out.status.success());
    let env = stdout_json(&out);
    assert_eq!(env["result"]["published"], 1);
    let diags = env["diagnostics"].as_array().unwrap();
    assert!(diags.iter().any(|x| x["code"] == "record_invalid"));
    let mut buf = [0_u8; 8192];
    let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
    assert!(n > 0);
    let wrote = &buf[..n as usize];
    assert!(
        wrote
            .windows(b"WEZTERM_PANE".len())
            .any(|w| w == b"WEZTERM_PANE")
    );
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
}

#[test]
fn bindings_rejects_invalid_realm_and_provider_filters() {
    let setup = Setup::new();
    for args in [
        ["bindings", "--realm", "NOTHEX", "--json"],
        ["bindings", "--provider", "bogus", "--json"],
    ] {
        let out = rust_command(&setup).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        let env = stdout_json(&out);
        assert_fields(&env, json!({"status": "usage_error"}));
        assert_eq!(env["diagnostics"][0]["code"], "bad_usage");
    }
}

// The plugin acknowledges a focused pane by naming the publication it showed.
#[track_caller]
fn acknowledge(directory: &Path, activity_event_id: &str, event_id: &str) {
    let a: Value = read_json_file(directory.join("activity.json"));
    atomic_replace(
        &directory.join("ack.json"),
        &json!({
            "kind": "acknowledgement",
            "schema": a["schema"],
            "address": a["address"],
            "launch_id": a["launch_id"],
            "target": a["target"],
            "activity_event_id": activity_event_id,
            "event_id": event_id,
        }),
    )
    .expect("write acknowledgement");
}

#[test]
fn stop_and_manual_mark_after_acknowledged_activity_publish_fresh_event_id() {
    let fx = Fixture::started("claude", "relight");
    let first = fx.plain("Stop", 300);
    acknowledge(
        &fx.dir(),
        first.event_id.as_deref().unwrap(),
        "00000000-0000-4000-8000-000000000501",
    );
    let second = fx.plain("Stop", 400);
    assert_eq!(
        (first.disposition.as_str(), second.disposition.as_str()),
        ("applied", "applied")
    );
    assert_ne!(second.event_id, first.event_id);
    assert!(!fx.has("activity-clear.json"));

    let setup = Setup::claimed();
    let mark = |at| setup.apply_mark("notify", None, None, None, at).unwrap();
    let first = mark(200);
    acknowledge(
        &setup.launch_dir(),
        first.event_id.as_deref().unwrap(),
        "00000000-0000-4000-8000-000000000502",
    );
    let second = mark(300);
    assert_eq!(
        (first.disposition.as_str(), second.disposition.as_str()),
        ("applied", "applied")
    );
    assert_ne!(second.event_id, first.event_id);
}

// A repeated activity keeps its timestamp, which also controls child clears.
// The recorded prompt still fences an older Stop that commits afterwards.
#[test]
fn a_recorded_prompt_fences_stop_even_when_activity_is_deduplicated() {
    let fx = Fixture::started("claude", "fence");
    fx.hook("PreToolUse", json!({"tool_name":"Bash"}), 300);
    assert_eq!(fx.plain("UserPromptSubmit", 500).disposition, "skipped");
    let fenced = fx.json("activity.json");
    assert_eq!(fenced["observed_mono_ns"], ns20(300));
    // The lifecycle event supplies the newer order without refreshing the badge.
    assert_eq!(fx.plain("Stop", 400).disposition, "ignored");
    let final_act = fx.json("activity.json");
    assert_eq!(final_act["type"], "thinking");
    assert_eq!(final_act, fenced);
}
