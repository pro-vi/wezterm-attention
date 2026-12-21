use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;
use wezterm_attention::identity::{PaneAddress, pane_address};
use wezterm_attention::lifecycle::{LifecycleResult, apply_provider_event, binding_id};
use wezterm_attention::maintenance::{
    ABSENCE_INTERVAL_NS, RETENTION_AGE_NS, SweepResult, binding_cap_paths_by_realm, sweep,
};
use wezterm_attention::protocol::{AttentionError, Diagnostic, DiagnosticCode};
use wezterm_attention::providers::parse_provider_event;
use wezterm_attention::query::{
    BindingHealth, BindingQueryScope, BindingRow, CheckedTabPublication, PaneFacts, PanePresence,
    PaneScope, ReaderConfidence, WindowCheck, WindowCheckReason,
    read_bindings_for_socket_with_ports, read_bindings_with_ports, read_checked_tab_publications,
    read_pane_facts_with_ports, read_tab_source,
};
use wezterm_attention::records::{
    FileRecords, atomic_replace, launch_dir, pane_dir, state_root, with_lock,
};
use wezterm_attention::wezterm::{
    Clock, GuiWindowLister, NoTurnFollowers, PaneLister, PaneProcessSet, PaneRow, Presence,
    ProcessFacts, ProcessInspector, ProcessListing, ProcessProbe, ProcessRead, RuntimePorts,
    SystemProcessInspector, TtyWriter,
};

#[path = "maintenance_spec/bindings_socket.rs"]
mod bindings_socket;
#[path = "support/pty.rs"]
mod pty;

const ABSENCE_INTERVAL: u64 = ABSENCE_INTERVAL_NS as u64;
const RETENTION_AGE: u64 = RETENTION_AGE_NS as u64;
const DEFAULT_LAUNCH: &str = "00000000-0000-4000-8000-000000000701";

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = PathBuf::from("/tmp").join(format!("wm-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&path).expect("create scratch directory");
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mono_ns(value: u64) -> String {
    format!("{value:020}")
}

struct MutableClock {
    monotonic: AtomicU64,
    unix: AtomicU64,
}
impl MutableClock {
    fn set_monotonic(&self, value: u64) {
        self.monotonic.store(value, Ordering::SeqCst);
    }
    fn set_unix(&self, value: u64) {
        self.unix.store(value, Ordering::SeqCst);
    }
}
impl Clock for MutableClock {
    fn monotonic_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(mono_ns(self.monotonic.load(Ordering::SeqCst)))
    }
    fn unix_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(mono_ns(self.unix.load(Ordering::SeqCst)))
    }
}

struct FakeTty;
impl TtyWriter for FakeTty {
    fn current_path(&self) -> wezterm_attention::protocol::Result<String> {
        Ok("/dev/ttys888".to_owned())
    }
    fn fingerprint(&self, _path: &str) -> wezterm_attention::protocol::Result<String> {
        Ok("f".repeat(64))
    }
    fn write(&self, _: &str, _: &[u8], _: &str) -> wezterm_attention::protocol::Result<()> {
        Ok(())
    }
}

struct FakePanes(Mutex<Vec<PaneRow>>);
impl FakePanes {
    fn set(&self, rows: Vec<PaneRow>) {
        *self.0.lock().expect("pane rows lock") = rows;
    }
}
impl PaneLister for FakePanes {
    fn list(&self, _socket_path: &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>> {
        Ok(self.0.lock().expect("pane rows lock").clone())
    }
}

type PaneListFn<'a> = Box<
    dyn Fn(usize, &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>> + Send + Sync + 'a,
>;

struct StubPanes<'a> {
    calls: AtomicUsize,
    handler: PaneListFn<'a>,
}
impl<'a> StubPanes<'a> {
    fn new(
        handler: impl Fn(usize, &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>>
        + Send
        + Sync
        + 'a,
    ) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            handler: Box::new(handler),
        }
    }
    /// A pane lister whose `wezterm cli list` fails with `code`.
    fn failing(code: DiagnosticCode) -> Self {
        Self::new(move |_, _| {
            Err(AttentionError::new(
                code,
                "wezterm cli list via /fake/wezterm exited with status 3",
            ))
        })
    }
    /// A pane lister whose `wezterm cli list` fails, as against an unanswered socket.
    fn unanswered() -> Self {
        Self::failing(DiagnosticCode::RealmUnavailable)
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}
impl PaneLister for StubPanes<'_> {
    fn list(&self, socket_path: &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>> {
        (self.handler)(self.calls.fetch_add(1, Ordering::SeqCst), socket_path)
    }
}

struct FakeProcesses {
    state: Mutex<Presence>,
    queries: Mutex<Vec<(String, String)>>,
}
impl FakeProcesses {
    fn set(&self, presence: Presence) {
        *self.state.lock().expect("process state") = presence;
    }
}
impl ProcessProbe for FakeProcesses {
    fn available(&self) -> bool {
        *self.state.lock().expect("process state") != Presence::Unavailable
    }
    fn presence(&self, socket_path: &str, pane_id: &str) -> Presence {
        self.queries
            .lock()
            .expect("process queries lock")
            .push((socket_path.to_owned(), pane_id.to_owned()));
        *self.state.lock().expect("process state")
    }
}

type AvailFn<'a> = Box<dyn Fn() -> bool + Send + Sync + 'a>;
type PresenceFn<'a> = Box<dyn Fn(&str, &str) -> Presence + Send + Sync + 'a>;

enum ProbeMode<'a> {
    Listed(String, Duration),
    Failed,
    Custom(AvailFn<'a>, PresenceFn<'a>),
}

struct StubProcessProbe<'a> {
    mode: ProbeMode<'a>,
    listings: AtomicUsize,
    single_looks: AtomicUsize,
}
impl<'a> StubProcessProbe<'a> {
    fn with_mode(mode: ProbeMode<'a>) -> Self {
        Self {
            mode,
            listings: AtomicUsize::new(0),
            single_looks: AtomicUsize::new(0),
        }
    }
    /// Offers one parsed process listing and derives `available()` by taking it,
    /// matching `SystemProcessProbe`.
    fn listed(listing: impl Into<String>) -> Self {
        Self::with_mode(ProbeMode::Listed(listing.into(), Duration::ZERO))
    }
    fn listed_after(listing: impl Into<String>, delay: Duration) -> Self {
        Self::with_mode(ProbeMode::Listed(listing.into(), delay))
    }
    fn failed() -> Self {
        Self::with_mode(ProbeMode::Failed)
    }
    fn custom(
        available: impl Fn() -> bool + Send + Sync + 'a,
        presence: impl Fn(&str, &str) -> Presence + Send + Sync + 'a,
    ) -> Self {
        Self::with_mode(ProbeMode::Custom(Box::new(available), Box::new(presence)))
    }
    fn listings(&self) -> usize {
        self.listings.load(Ordering::SeqCst)
    }
    fn single_looks(&self) -> usize {
        self.single_looks.load(Ordering::SeqCst)
    }
}
impl ProcessProbe for StubProcessProbe<'_> {
    fn available(&self) -> bool {
        match &self.mode {
            ProbeMode::Listed(..) => !matches!(self.pane_processes(), ProcessListing::Failed),
            ProbeMode::Failed => false,
            ProbeMode::Custom(available, _) => available(),
        }
    }
    fn presence(&self, socket_path: &str, pane_id: &str) -> Presence {
        self.single_looks.fetch_add(1, Ordering::SeqCst);
        match &self.mode {
            ProbeMode::Listed(listing, delay) => {
                if !delay.is_zero() {
                    std::thread::sleep(*delay);
                }
                PaneProcessSet::from_process_listing(listing).presence(socket_path, pane_id)
            }
            ProbeMode::Failed => Presence::Unavailable,
            ProbeMode::Custom(_, presence) => presence(socket_path, pane_id),
        }
    }
    fn pane_processes(&self) -> ProcessListing {
        match &self.mode {
            ProbeMode::Listed(listing, delay) => {
                self.listings.fetch_add(1, Ordering::SeqCst);
                if !delay.is_zero() {
                    std::thread::sleep(*delay);
                }
                ProcessListing::Listed(PaneProcessSet::from_process_listing(listing))
            }
            ProbeMode::Failed => ProcessListing::Failed,
            ProbeMode::Custom(..) => ProcessListing::NotOffered,
        }
    }
}

#[derive(Default)]
struct StubProcesses {
    self_claim: bool,
    boot_session: Option<String>,
    host: Option<(i32, ProcessFacts)>,
    unknown_when_missing: bool,
    terminals: Vec<(&'static str, u64)>,
    #[cfg(target_os = "macos")]
    open_files_of: Option<i32>,
}
impl StubProcesses {
    fn self_claim(supported: bool) -> Self {
        Self {
            self_claim: supported,
            unknown_when_missing: true,
            ..Self::default()
        }
    }
    fn host(
        pid: i32,
        facts: Option<ProcessFacts>,
        boot: &str,
        terminals: Vec<(&'static str, u64)>,
    ) -> Self {
        Self {
            self_claim: true,
            boot_session: Some(boot.to_owned()),
            host: facts.map(|f| (pid, f)),
            terminals,
            ..Self::default()
        }
    }
    /// Delegates open-file reads to the real kernel for `files_of`, or returns `None` when absent.
    #[cfg(target_os = "macos")]
    fn with_open_files(mut self, files_of: Option<i32>) -> Self {
        self.open_files_of = files_of;
        self
    }
}
impl ProcessInspector for StubProcesses {
    fn self_claim_supported(&self) -> bool {
        self.self_claim
    }
    fn own_pid(&self) -> i32 {
        0
    }
    fn process(&self, pid: i32) -> ProcessRead {
        if let Some((host_pid, facts)) = &self.host
            && pid == *host_pid
        {
            return ProcessRead::Found(facts.clone());
        }
        if self.unknown_when_missing {
            ProcessRead::Unknown
        } else {
            ProcessRead::Gone
        }
    }
    fn boot_session(&self) -> Option<String> {
        self.boot_session.clone()
    }
    fn terminal_device(&self, path: &str) -> Option<u64> {
        self.terminals
            .iter()
            .find_map(|(tty, dev)| (*tty == path).then_some(*dev))
    }
    #[cfg(target_os = "macos")]
    fn open_files(&self, _pid: i32) -> Option<Vec<wezterm_attention::wezterm::OpenFile>> {
        SystemProcessInspector.open_files(self.open_files_of?)
    }
}

fn pane_row(pane: impl ToString, tty: &str) -> PaneRow {
    PaneRow {
        pane_id: pane.to_string(),
        tty_name: Some(tty.to_owned()),
    }
}

fn pane_row_no_tty(pane: impl ToString) -> PaneRow {
    PaneRow {
        pane_id: pane.to_string(),
        tty_name: None,
    }
}

fn diagnostic_codes(diagnostics: &[Diagnostic]) -> Vec<&str> {
    diagnostics.iter().map(|item| item.code.as_str()).collect()
}

fn diagnostics_of(diagnostics: &[Diagnostic], code: DiagnosticCode) -> Vec<&Diagnostic> {
    diagnostics
        .iter()
        .filter(|item| item.code == code)
        .collect()
}

fn cli_diagnostics_of<'a>(response: &'a Value, code: &str) -> Vec<&'a Value> {
    response["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter(|item| item["code"] == code)
        .collect()
}

#[track_caller]
fn assert_single_diagnostic(diagnostics: &[Diagnostic], code: DiagnosticCode) -> &Diagnostic {
    let found = diagnostics_of(diagnostics, code);
    assert_eq!(found.len(), 1, "expected 1 {code:?}: {diagnostics:?}");
    found[0]
}

#[track_caller]
fn assert_diagnostic(diagnostics: &[Diagnostic], code: DiagnosticCode) {
    assert_diag_for("check", diagnostics, code);
}

#[track_caller]
fn assert_no_diagnostic(diagnostics: &[Diagnostic], code: DiagnosticCode) {
    assert_no_diag_for("check", diagnostics, code);
}

#[track_caller]
fn assert_diag_for(case: &str, diags: &[Diagnostic], code: DiagnosticCode) {
    assert!(
        !diagnostics_of(diags, code).is_empty(),
        "{case}: missing {code:?}: {diags:?}"
    );
}

#[track_caller]
fn assert_no_diag_for(case: &str, diags: &[Diagnostic], code: DiagnosticCode) {
    assert!(
        diagnostics_of(diags, code).is_empty(),
        "{case}: unexpected {code:?}: {diags:?}"
    );
}

fn rel_path(root: &Path, path: &Path) -> Value {
    json!(path.strip_prefix(root).unwrap().to_str().unwrap())
}

#[track_caller]
fn assert_diagnostic_at(
    diagnostics: &[Diagnostic],
    code: DiagnosticCode,
    root: &Path,
    path: &Path,
) {
    let expected = rel_path(root, path);
    assert!(
        diagnostics_of(diagnostics, code)
            .iter()
            .any(|item| item.context.get("path") == Some(&expected)),
        "missing {code:?} at {expected}: {diagnostics:?}"
    );
}

#[track_caller]
fn assert_no_path_diagnostic(diagnostics: &[Diagnostic], root: &Path, path: &Path) {
    let expected = rel_path(root, path);
    assert!(
        !diagnostics
            .iter()
            .any(|item| item.context.get("path") == Some(&expected)),
        "unexpected diagnostic at {expected}: {diagnostics:?}"
    );
}

#[track_caller]
fn assert_json_subset(actual: &Value, expected: &Value) {
    if let (Value::Object(a), Value::Object(e)) = (actual, expected) {
        for (key, expected_val) in e {
            let actual_val = a
                .get(key)
                .unwrap_or_else(|| panic!("missing key {key:?} in {actual}"));
            assert_json_subset(actual_val, expected_val);
        }
    } else {
        assert_eq!(actual, expected, "JSON mismatch");
    }
}

fn sweep_actions<'a>(details: &'a [Value], kind: &str) -> Vec<&'a Value> {
    details
        .iter()
        .filter(|detail| detail["kind"] == kind)
        .map(|detail| &detail["action"])
        .collect()
}

fn sweep_action<'a>(result: &'a SweepResult, kind: &str, binding_id: &str) -> Option<&'a Value> {
    result
        .details
        .iter()
        .find(|d| d["kind"] == kind && d["binding_id"] == binding_id)
        .map(|d| &d["action"])
}

#[track_caller]
fn assert_sweep_actions(details: &[Value], kind: &str, expected: &[&str]) {
    assert_actions_for("check", details, kind, expected);
}

#[track_caller]
fn assert_no_sweep_action(details: &[Value], kind: &str, forbidden: &str) {
    assert_no_action_for("check", details, kind, forbidden);
}

#[track_caller]
fn assert_actions_for(case: &str, details: &[Value], kind: &str, expected: &[&str]) {
    let vals: Vec<Value> = expected.iter().map(|s| json!(s)).collect();
    let refs: Vec<&Value> = vals.iter().collect();
    assert_eq!(
        sweep_actions(details, kind),
        refs,
        "{case}: {kind}: {details:?}"
    );
}

#[track_caller]
fn assert_no_action_for(case: &str, details: &[Value], kind: &str, forbidden: &str) {
    let acts = sweep_actions(details, kind);
    assert!(
        !acts.contains(&&json!(forbidden)),
        "{case}: unexpected {kind}:{forbidden}: {details:?}"
    );
}

#[track_caller]
fn assert_probe(result: &Value, name: &str, expected: &str) {
    let status = &result["probes"]
        .as_array()
        .expect("probes")
        .iter()
        .find(|probe| probe["name"] == name)
        .unwrap_or_else(|| panic!("no {name} probe in {result}"))["status"];
    assert_eq!(status, expected, "{name}: {result}");
}

#[track_caller]
fn assert_window_unavailable(window: &CheckedTabPublication, expected: WindowCheckReason) {
    assert!(
        matches!(window.window_check, WindowCheck::Unavailable { reason, .. } if reason == expected),
        "expected {expected:?}, got {:?}",
        window.window_check
    );
}

fn read_json(path: &Path) -> Value {
    let data = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&data).unwrap_or_else(|e| panic!("decode {}: {e}", path.display()))
}

fn write_bytes(path: &Path, bytes: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, bytes).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

fn write_json(path: &Path, value: &Value) {
    write_bytes(path, serde_json::to_vec(value).expect("encode JSON"));
}

fn patch_json(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut value = read_json(path);
    edit(&mut value);
    write_json(path, &value);
}

fn patch_json_atomic(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut value = read_json(path);
    edit(&mut value);
    atomic_replace(path, &value).expect("atomic rewrite");
}

fn merge_json(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().expect("JSON object") {
        base[key] = value.clone();
    }
    base
}

fn binding_record(
    kind: &str,
    address: &PaneAddress,
    launch: &str,
    binding: &str,
    extra: Value,
) -> Value {
    merge_json(
        json!({
            "kind": kind, "schema": 3, "address": address,
            "launch_id": launch, "binding_id": binding
        }),
        extra,
    )
}

fn run_json(command: &mut Command) -> (Option<i32>, Value, String) {
    let output = command.output().expect("run attention");
    let response = serde_json::from_slice(&output.stdout).expect("JSON envelope");
    (
        output.status.code(),
        response,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

struct Setup {
    _scratch: Scratch,
    /// The mux server's socket, listening until [`Setup::stop_listening`].
    listener: Mutex<Option<UnixListener>>,
    env: BTreeMap<String, String>,
    address: PaneAddress,
    clock: MutableClock,
    tty: FakeTty,
    panes: FakePanes,
    processes: FakeProcesses,
}

impl Setup {
    fn new() -> Self {
        Self::with_socket_name("mux.sock")
    }
    fn bound() -> Self {
        Self::bound_at("mux.sock")
    }
    fn bound_at(socket_name: &str) -> Self {
        let setup = Self::with_socket_name(socket_name);
        setup.claim_and_bind();
        setup
    }

    /// The fixture with its mux socket at `<scratch>/<name>`.
    fn with_socket_name(name: &str) -> Self {
        let scratch = Scratch::new();
        let socket_path = scratch.0.join(name);
        let socket = UnixListener::bind(&socket_path).expect("bind socket");
        let path_string = |path: &Path| path.to_string_lossy().into_owned();
        let env = BTreeMap::from([
            ("HOME".into(), path_string(&scratch.0)),
            (
                "WEZTERM_ATTENTION_DIR".into(),
                path_string(&scratch.0.join("state")),
            ),
            ("WEZTERM_UNIX_SOCKET".into(), path_string(&socket_path)),
            ("WEZTERM_PANE".into(), "42".into()),
            ("WEZTERM_ATTENTION_LAUNCH_ID".into(), DEFAULT_LAUNCH.into()),
        ]);
        let address = pane_address(&env).expect("address").0;
        Self {
            env,
            address,
            _scratch: scratch,
            listener: Mutex::new(Some(socket)),
            clock: MutableClock {
                monotonic: AtomicU64::new(100),
                unix: AtomicU64::new(1_000_000_000),
            },
            tty: FakeTty,
            panes: FakePanes(Mutex::new(vec![pane_row("42", "/dev/ttys888")])),
            processes: FakeProcesses {
                state: Mutex::new(Presence::Present),
                queries: Mutex::new(Vec::new()),
            },
        }
    }

    fn socket(&self) -> &str {
        &self.env["WEZTERM_UNIX_SOCKET"]
    }
    fn launch_id(&self) -> &str {
        &self.env["WEZTERM_ATTENTION_LAUNCH_ID"]
    }
    fn remove_socket(&self) {
        fs::remove_file(self.socket()).expect("remove socket");
    }
    /// Closes the mux socket and leaves its file behind, as an exited server does.
    fn stop_listening(&self) {
        self.listener.lock().expect("listener lock").take();
    }
    fn set_pane_ids(&self, panes: &[&str]) {
        self.panes
            .set(panes.iter().map(|p| pane_row(*p, "/dev/ttys888")).collect());
    }
    fn env_for(&self, pane: &str, launch: &str) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        env.insert("WEZTERM_PANE".into(), pane.into());
        env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), launch.into());
        env
    }

    fn ports(&self) -> RuntimePorts<'_> {
        RuntimePorts {
            clock: &self.clock,
            tty: &self.tty,
            panes: &self.panes,
            processes: &SystemProcessInspector,
            followers: &NoTurnFollowers,
        }
    }
    fn claim(&self) {
        wezterm_attention::claim_launch(&self.env, &self.ports()).expect("claim");
    }

    fn apply_event_in(
        &self,
        env: &BTreeMap<String, String>,
        provider: &str,
        name: &str,
        payload: &Value,
        extra_env: &BTreeMap<String, String>,
        observation: u64,
    ) -> wezterm_attention::protocol::Result<LifecycleResult> {
        let event = parse_provider_event(provider, name, payload, extra_env);
        apply_provider_event(&event, env, &mono_ns(observation), &self.ports())
    }

    fn claude_event_in(
        &self,
        env: &BTreeMap<String, String>,
        name: &str,
        session: &str,
        patch: Value,
        observation: u64,
    ) -> wezterm_attention::protocol::Result<LifecycleResult> {
        let payload = merge_json(
            json!({
                "session_id": session, "transcript_path": format!("/tmp/{session}.jsonl"),
                "cwd": "/tmp/project", "hook_event_name": name
            }),
            patch,
        );
        self.apply_event_in(env, "claude", name, &payload, &BTreeMap::new(), observation)
    }

    fn claim_and_bind_in(
        &self,
        env: &BTreeMap<String, String>,
        session: &str,
        source: &str,
        observation: u64,
    ) {
        wezterm_attention::claim_launch(env, &self.ports()).expect("claim");
        self.claude_event_in(
            env,
            "SessionStart",
            session,
            json!({"source": source}),
            observation,
        )
        .expect("bind");
    }
    fn claim_and_bind(&self) {
        self.claim_and_bind_in(&self.env, "session-a", "startup", 200);
    }
    fn provider_event(&self, name: &str, session: &str, patch: Value, observation: u64) {
        self.claude_event_in(&self.env, name, session, patch, observation)
            .expect("provider event");
    }
    fn end_session_a(&self, written_at: u64) {
        self.clock.set_unix(written_at);
        self.provider_event("SessionEnd", "session-a", json!({"reason": "other"}), 300);
    }
    fn end_long_ago(&self) {
        self.end_session_a(1);
        self.clock.set_unix(RETENTION_AGE + 2);
    }
    fn start_session(&self, session: &str, source: &str, observation: u64) {
        self.provider_event(
            "SessionStart",
            session,
            json!({"source": source}),
            observation,
        );
    }
    fn age_session_a_behind_b(&self) {
        self.end_session_a(1);
        self.start_session("session-b", "resume", 400);
        self.clock.set_unix(RETENTION_AGE + 2);
    }
    fn pane_is_absent(&self) {
        self.panes.set(Vec::new());
        self.processes.set(Presence::Absent);
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_attention"));
        command.env_clear().envs(&self.env);
        command
    }
    /// Installs a fixture-local WezTerm CLI and returns the directory for `PATH`.
    fn fake_wezterm(&self, directory: &str, script: &str) -> PathBuf {
        let dir = self._scratch.0.join(directory);
        let executable = dir.join("wezterm");
        write_bytes(&executable, format!("#!/bin/sh\n{script}\n"));
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).expect("chmod");
        dir
    }
    /// Installs a fake `wezterm` printing `rows` first on `PATH` so the CLI never reaches a real one.
    fn fake_wezterm_rows(&self, rows: &str) -> PathBuf {
        self.fake_wezterm("fake-bin", &format!("printf '%s\\n' '{rows}'"))
    }
    fn cli_json(&self, args: &[&str]) -> (Option<i32>, Value, String) {
        run_json(self.command().args(args))
    }
    fn cli_with_path(&self, path: &Path, args: &[&str]) -> (Option<i32>, Value, String) {
        run_json(self.command().env("PATH", path).args(args))
    }
    /// Runs the CLI outside any pane with a fake `wezterm` first on `PATH` executing `script`.
    fn cli_outside_with_script(&self, script: &str, args: &[&str]) -> (Option<i32>, Value) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_attention"));
        command
            .env_clear()
            .env("HOME", &self.env["HOME"])
            .env("WEZTERM_ATTENTION_DIR", &self.env["WEZTERM_ATTENTION_DIR"])
            .env("PATH", self.fake_wezterm("script-bin", script))
            .args(args);
        let (code, response, _) = run_json(&mut command);
        (code, response)
    }

    fn root(&self) -> PathBuf {
        state_root(&self.env).expect("state root")
    }
    fn address(&self) -> PaneAddress {
        self.address.clone()
    }
    fn live_address(&self) -> PaneAddress {
        pane_address(&self.env).expect("address").0
    }
    fn address_for(&self, pane: &str) -> PaneAddress {
        let mut address = self.address();
        address.pane_id = pane.to_owned();
        address
    }
    /// Writes a Claude binding on `pane` without a claim or session-index entry.
    fn write_binding_on(
        &self,
        pane: &str,
        launch: &str,
        binding: &str,
        session: &str,
        start_source: &str,
    ) -> Value {
        let address = self.address_for(pane);
        let record = binding_record(
            "binding",
            &address,
            launch,
            binding,
            json!({
                "event_id": Uuid::new_v4().to_string(),
                "provider": "claude", "provider_session_id": session, "start_source": start_source,
                "observed_mono_ns": mono_ns(300), "written_at_unix_ns": mono_ns(1_000_000_000),
                "writer_version": "1.0.0"
            }),
        );
        let path = launch_dir(&self.root(), &address, launch)
            .join("bindings")
            .join(binding)
            .join("binding.json");
        atomic_replace(&path, &record).expect("write binding");
        record
    }
    fn write_resumed_binding(&self, pane: &str, launch: &str, session: &str) -> Value {
        self.write_binding_on(
            pane,
            launch,
            &binding_id("claude", session, launch),
            session,
            "resume",
        )
    }
    fn pane_dir(&self) -> PathBuf {
        pane_dir(&self.root(), &self.address())
    }
    fn launch_dir(&self) -> PathBuf {
        launch_dir(&self.root(), &self.address(), self.launch_id())
    }
    fn realm_record_path(&self) -> PathBuf {
        self.root()
            .join("v2/realms")
            .join(self.address().realm_id)
            .join("realm.json")
    }
    fn incarnation_dir(&self, scope: &BindingQueryScope) -> PathBuf {
        self.root()
            .join("v2/realms")
            .join(&scope.realm_id)
            .join("incarnations")
            .join(&scope.incarnation_id)
    }
    fn write_invalid_binding(&self, id: &str) -> PathBuf {
        let path = self
            .launch_dir()
            .join("bindings")
            .join(id)
            .join("binding.json");
        write_bytes(&path, "invalid");
        path
    }
    fn v2_marker(&self, pane: &str) -> String {
        let address = self.address();
        format!("v2:{}:{}:{pane}", address.realm_id, address.incarnation_id)
    }
    fn incarnation_summary(&self, pane_count: usize) -> Value {
        let address = self.address();
        json!([{
            "realm_id": address.realm_id,
            "incarnation_id": address.incarnation_id,
            "path": format!("v2/realms/{}/incarnations/{}", address.realm_id, address.incarnation_id),
            "pane_count": pane_count,
        }])
    }
    fn claude_scope(&self, session: &str) -> PaneScope {
        let launch = self.launch_id();
        PaneScope::new(
            self.live_address(),
            launch.to_owned(),
            Some(binding_id("claude", session, launch)),
        )
        .expect("scope")
    }
    fn binding_dir(&self) -> PathBuf {
        self.binding_dir_for("claude", "session-a")
    }
    fn binding_dir_for(&self, provider: &str, session: &str) -> PathBuf {
        self.launch_dir()
            .join("bindings")
            .join(binding_id(provider, session, self.launch_id()))
    }

    fn bindings_with(
        &self,
        panes: &dyn PaneLister,
        processes: &dyn ProcessProbe,
    ) -> (Vec<BindingRow>, Vec<Diagnostic>) {
        read_bindings_with_ports(&self.root(), Some(panes), Some(processes)).expect("bindings")
    }
    fn read_bindings(&self) -> (Vec<BindingRow>, Vec<Diagnostic>) {
        self.bindings_with(&self.panes, &self.processes)
    }
    fn socket_bindings_with(
        &self,
        socket: &str,
        panes: &dyn PaneLister,
        processes: Option<&dyn ProcessProbe>,
    ) -> wezterm_attention::protocol::Result<(BindingQueryScope, Vec<BindingRow>, Vec<Diagnostic>)>
    {
        read_bindings_for_socket_with_ports(&self.root(), socket, Some(panes), processes)
    }
    fn read_socket_bindings(&self) -> (BindingQueryScope, Vec<BindingRow>, Vec<Diagnostic>) {
        self.socket_bindings_with(self.socket(), &self.panes, Some(&self.processes))
            .expect("bindings --socket")
    }
    fn inspect(&self, scope: &PaneScope) -> PaneFacts {
        self.inspect_with_panes(scope, &self.panes)
    }
    fn inspect_with_panes(&self, scope: &PaneScope, panes: &dyn PaneLister) -> PaneFacts {
        read_pane_facts_with_ports(
            &self.root(),
            scope,
            &FileRecords,
            &self.clock,
            Some(panes),
            Some(&self.processes),
        )
        .expect("inspect")
    }

    fn write_absence_probe(&self, observation: u64) {
        atomic_replace(
            &self.pane_dir().join("absence-probe.json"),
            &json!({
                "kind": "absence_probe", "schema": 3, "address": self.address(),
                "operation_id": "00000000-0000-4000-8000-000000000910",
                "observed_mono_ns": mono_ns(observation),
            }),
        )
        .expect("absence probe");
    }

    /// Writes into session-a's binding the files a binding held while each
    /// sub-agent had its own record: one stopped child's record under
    /// `agents/`, written at unix time 1 so every age sweep measures has run
    /// out, a parent clear and a retention floor. Returns their paths.
    fn seed_per_child_records(&self) -> [PathBuf; 3] {
        let address = self.address();
        let launch = self.launch_id();
        let bid = binding_id("claude", "session-a", launch);
        let key = wezterm_attention::protocol::sha256_hex(b"child-a");
        let dir = self.binding_dir();
        let rec = |kind, extra| binding_record(kind, &address, launch, &bid, extra);
        let id = || Uuid::new_v4().to_string();
        [
            (
                dir.join("agents").join(format!("{key}.json")),
                rec(
                    "subagent_presence",
                    json!({
                        "provider": "claude",
                        "agent_id": "child-a",
                        "agent_key": key,
                        "source": "worker",
                        "status": "stopped",
                        "event_id": id(),
                        "observed_mono_ns": mono_ns(250),
                        "written_at_unix_ns": mono_ns(1),
                        "ttl_ms": 600000,
                    }),
                ),
            ),
            (
                dir.join("agents-clear.json"),
                rec(
                    "subagent_clear",
                    json!({"event_id": id(), "observed_mono_ns": mono_ns(240)}),
                ),
            ),
            (
                dir.join("agents-floor.json"),
                rec(
                    "subagent_retention_floor",
                    json!({"floor_mono_ns": mono_ns(230), "operation_id": id()}),
                ),
            ),
        ]
        .map(|(path, record)| {
            atomic_replace(&path, &record).expect("write per-child record");
            path
        })
    }

    /// Doctor as run inside this fixture's pane, whatever pane runs the tests.
    fn doctor(&self) -> (Value, Vec<Diagnostic>) {
        self.doctor_with(&self.env, &self.processes, &SystemProcessInspector)
    }
    fn doctor_with_probe(&self, processes: &dyn ProcessProbe) -> (Value, Vec<Diagnostic>) {
        self.doctor_with(&self.env, processes, &SystemProcessInspector)
    }
    fn doctor_with_inspector(&self, inspector: &dyn ProcessInspector) -> (Value, Vec<Diagnostic>) {
        self.doctor_with(&self.env, &self.processes, inspector)
    }
    fn doctor_with(
        &self,
        env: &BTreeMap<String, String>,
        processes: &dyn ProcessProbe,
        inspector: &dyn ProcessInspector,
    ) -> (Value, Vec<Diagnostic>) {
        wezterm_attention::maintenance::doctor_with_environment(
            &self.root(),
            env,
            Some(&self.panes),
            Some(processes),
            inspector,
        )
        .expect("doctor")
    }

    fn run_sweep(&self, apply: bool) -> (SweepResult, Vec<Diagnostic>) {
        self.sweep_with(apply, &self.panes, Some(&self.processes))
    }
    fn run_sweep_preview(&self) -> (SweepResult, Vec<Diagnostic>) {
        self.run_sweep(false)
    }
    fn run_sweep_apply(&self) -> (SweepResult, Vec<Diagnostic>) {
        self.run_sweep(true)
    }
    fn sweep_at(&self, mono_ns: u64, apply: bool) -> (SweepResult, Vec<Diagnostic>) {
        self.clock.set_monotonic(mono_ns);
        self.run_sweep(apply)
    }
    #[track_caller]
    fn assert_sweep_at(&self, mono_ns: u64, apply: bool, kind: &str, expected: &[&str]) {
        assert_sweep_actions(&self.sweep_at(mono_ns, apply).0.details, kind, expected);
    }
    fn two_sweeps(&self) -> (SweepResult, Vec<Diagnostic>) {
        self.sweep_at(1_000, true);
        self.sweep_at(1_000 + ABSENCE_INTERVAL, true)
    }
    fn sweep_with(
        &self,
        apply: bool,
        panes: &dyn PaneLister,
        processes: Option<&dyn ProcessProbe>,
    ) -> (SweepResult, Vec<Diagnostic>) {
        sweep(&self.root(), None, apply, &self.clock, panes, processes).expect("sweep")
    }
    fn checked_tabs(
        &self,
        lister: &dyn GuiWindowLister,
    ) -> (Vec<CheckedTabPublication>, Vec<Diagnostic>) {
        read_checked_tab_publications(&self.root(), lister, &self.clock).expect("tabs")
    }
    #[track_caller]
    fn for_each_maintenance_cli(
        &self,
        script: &str,
        expected_code: &str,
        mut check: impl FnMut(&str, &Value, &[&Value]),
    ) {
        for arguments in [
            &["doctor", "--json"][..],
            &["sweep", "--json"],
            &["sweep", "--apply", "--json"],
        ] {
            let (code, response) = self.cli_outside_with_script(script, arguments);
            assert_eq!(code, Some(0), "{arguments:?}: {response}");
            assert_eq!(response["complete"], true, "{arguments:?}: {response}");
            let found = cli_diagnostics_of(&response, expected_code);
            assert!(!found.is_empty(), "{arguments:?}: {response}");
            check(arguments[0], &response, &found);
        }
    }
    /// Applies sweep twice, one absence interval apart, using the chosen probes.
    fn two_applies(
        &self,
        panes: &dyn PaneLister,
        processes: &dyn ProcessProbe,
    ) -> (Vec<Vec<Value>>, Vec<Diagnostic>) {
        let mut runs = Vec::new();
        let mut diagnostics = Vec::new();
        for now in [1_000, 1_000 + ABSENCE_INTERVAL] {
            self.clock.set_monotonic(now);
            let (result, found) = self.sweep_with(true, panes, Some(processes));
            runs.push(result.details);
            diagnostics.extend(found);
        }
        (runs, diagnostics)
    }
}

#[test]
fn doctor_reports_embedded_manifest_digest_and_confirmed_binding() {
    let setup = Setup::bound();
    let (result, diagnostics) = setup.doctor();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_json_subset(
        &result,
        &json!({"manifest": {"matches": true}, "bindings_scanned": 1}),
    );
    assert_eq!(
        result["manifest"]["embedded_sha256"],
        result["manifest"]["on_disk_sha256"]
    );
    let (rows, _) = setup.read_bindings();
    assert_eq!(rows[0].pane_presence, PanePresence::Present);
    assert_eq!(rows[0].reader_confidence, ReaderConfidence::Confirmed);
}

#[test]
fn doctor_reports_a_future_claim_without_any_binding() {
    let setup = Setup::new();
    setup.claim();
    patch_json(&setup.pane_dir().join("claim.json"), |c| {
        c["schema"] = json!(999);
    });
    let (result, diagnostics) = setup.doctor();
    assert_diagnostic(&diagnostics, DiagnosticCode::FutureSchema);
    assert_probe(&result, "versions", "finding");
}

#[test]
fn sweep_preview_writes_nothing_and_two_absences_end_one_binding() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    let probe = setup.pane_dir().join("absence-probe.json");
    setup.assert_sweep_at(300, false, "absence", &["first_absence"]);
    assert!(!probe.exists());
    setup.run_sweep_apply();
    assert!(probe.exists());
    setup.assert_sweep_at(300 + ABSENCE_INTERVAL - 1, true, "absence", &["too_soon"]);
    assert!(!setup.binding_dir().join("end.json").exists());
    setup.assert_sweep_at(300 + ABSENCE_INTERVAL, true, "absence", &["end"]);
    assert!(setup.binding_dir().join("end.json").exists());
}

#[test]
fn unavailable_process_probe_never_counts_as_absence() {
    let setup = Setup::bound();
    setup.panes.set(Vec::new());
    setup.processes.set(Presence::Unavailable);
    let (_, diagnostics) = setup.run_sweep_apply();
    assert_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
    assert!(!setup.pane_dir().join("absence-probe.json").exists());
}

#[test]
fn absence_process_negative_is_scoped_to_socket_and_pane() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    setup.run_sweep_preview();
    let expected = fs::canonicalize(setup.socket())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        *setup
            .processes
            .queries
            .lock()
            .expect("process queries lock"),
        vec![(expected, "42".to_owned())]
    );
}

#[test]
fn live_pane_clears_the_first_absence_probe() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    setup.run_sweep_apply();
    let probe = setup.pane_dir().join("absence-probe.json");
    assert!(probe.exists());
    setup.set_pane_ids(&["42"]);
    setup.run_sweep_apply();
    assert!(!probe.exists());
}

#[test]
fn binding_history_cap_is_calculated_per_realm() {
    let histories = |directory: &str, entries: usize| {
        (0..entries)
            .map(|i| {
                (
                    mono_ns(i as u64),
                    PathBuf::from(format!("{directory}/{i}")),
                    false,
                )
            })
            .collect()
    };
    let two_realms = BTreeMap::from([
        ("realm-a".to_owned(), histories("/a", 251)),
        ("realm-b".to_owned(), histories("/b", 251)),
    ]);
    assert!(binding_cap_paths_by_realm(&two_realms).is_empty());
    let one_realm = BTreeMap::from([("realm-a".to_owned(), histories("/a", 501))]);
    assert_eq!(binding_cap_paths_by_realm(&one_realm).len(), 1);
}

#[test]
fn the_manifest_declares_exactly_the_diagnostic_codes_the_binary_can_emit() {
    let declared = &wezterm_attention::protocol::manifest()
        .expect("manifest")
        .enums
        .diagnostic_codes;
    let emitted: BTreeSet<String> = DiagnosticCode::ALL
        .iter()
        .map(|code| code.as_str().to_owned())
        .collect();
    assert_eq!(
        emitted.len(),
        DiagnosticCode::ALL.len(),
        "a spelling repeats"
    );
    assert_eq!(declared, &emitted);
}

/// The manifest test compares sets, so it passes when two variants trade
/// spellings. Tying each spelling to its variant's name catches that.
#[test]
fn each_diagnostic_code_is_published_as_its_variant_name_in_snake_case() {
    for &code in DiagnosticCode::ALL {
        let name = format!("{code:?}");
        let mut expected = String::new();
        for (index, letter) in name.char_indices() {
            if letter.is_ascii_uppercase() && index > 0 {
                expected.push('_');
            }
            expected.push(letter.to_ascii_lowercase());
        }
        let published =
            serde_json::to_value(Diagnostic::new(code, "")).expect("diagnostic serializes");
        assert_eq!(published["code"], expected.as_str(), "{name}");
    }
}

#[test]
fn sweep_apply_uses_the_binding_reread_after_selection() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let entered = Barrier::new(2);
    let release = Barrier::new(2);
    let panes = StubPanes::new(|call, _| {
        if call == 0 {
            entered.wait();
            release.wait();
        }
        Ok(Vec::new())
    });
    let binding_path = setup.binding_dir().join("binding.json");
    let (result, diagnostics) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| setup.sweep_with(true, &panes, Some(&setup.processes)));
        entered.wait();
        patch_json_atomic(&binding_path, |b| {
            b["observed_mono_ns"] = json!(mono_ns(999))
        });
        release.wait();
        worker.join().expect("sweep worker")
    });
    assert!(!setup.pane_dir().join("absence-probe.json").exists());
    assert!(diagnostics.iter().any(|item| {
        item.code == DiagnosticCode::RecordInvalid
            && item.message.contains("changed before sweep apply")
    }));
    assert!(
        !result
            .details
            .iter()
            .any(|d| d["action"] == "first_absence")
    );
}

#[test]
fn missing_or_malformed_claim_is_contained_to_binding_selection() {
    for (name, corrupt) in [("missing claim", false), ("malformed claim", true)] {
        let setup = Setup::bound();
        let claim = setup.pane_dir().join("claim.json");
        let (res, diags) = if corrupt {
            fs::write(&claim, b"not json").expect("corrupt claim");
            setup.run_sweep_preview()
        } else {
            setup.age_session_a_behind_b();
            fs::remove_file(&claim).expect("remove claim");
            setup.run_sweep_apply()
        };
        assert!(setup.binding_dir().exists(), "{name}");
        let sel = sweep_actions(&res.details, "binding_selection");
        assert!(sel.contains(&&json!("unavailable")), "{name}");
        if corrupt {
            assert_diag_for(name, &diags, DiagnosticCode::RecordInvalid);
        }
    }
}

#[test]
fn doctor_rejects_a_valid_record_at_the_wrong_depth() {
    let setup = Setup::bound();
    let launch = setup.launch_id();
    let key = wezterm_attention::protocol::sha256_hex(b"misplaced");
    let record = binding_record(
        "subagent_presence",
        &setup.address(),
        launch,
        &binding_id("claude", "session-a", launch),
        json!({
            "provider": "claude", "agent_id": "misplaced", "agent_key": key,
            "source": "worker", "status": "stopped",
            "event_id": "00000000-0000-4000-8000-000000000726",
            "observed_mono_ns": mono_ns(300), "written_at_unix_ns": mono_ns(1_000_000_000),
            "ttl_ms": 600000
        }),
    );
    atomic_replace(
        &setup.pane_dir().join("agents").join(format!("{key}.json")),
        &record,
    )
    .expect("write misplaced record");
    assert_diagnostic(&setup.doctor().1, DiagnosticCode::RecordInvalid);
}

#[test]
fn sweep_never_follows_a_symlinked_binding_tree_outside_the_state_root() {
    let setup = Setup::bound();
    let binding_dir = setup.binding_dir();
    let bindings = binding_dir
        .parent()
        .expect("bindings directory")
        .to_path_buf();
    let outside = setup._scratch.0.join("outside-bindings");
    fs::rename(&bindings, &outside).expect("move bindings outside state root");
    symlink(&outside, &bindings).expect("link bindings outside state root");
    assert_eq!(setup.run_sweep_apply().0.scanned, 0);
    assert!(
        outside
            .join(binding_dir.file_name().expect("binding id"))
            .exists()
    );
}

#[test]
fn retention_preserves_unknown_files_inside_an_old_binding() {
    let setup = Setup::bound();
    let old_dir = setup.binding_dir();
    setup.age_session_a_behind_b();
    let unknown = old_dir.join("agents/unknown.state");
    write_bytes(&unknown, b"preserve");
    let (_, diagnostics) = setup.run_sweep_apply();
    assert!(old_dir.exists() && unknown.exists());
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
}

/// Nothing writes per-child records any more, but bindings from before still
/// hold them. Doctor and sweep recognise every one of them, so such a binding,
/// once ended for longer than the retention age, is pruned whole rather than
/// kept for holding files sweep does not know.
#[test]
fn an_old_binding_holding_per_child_records_is_pruned_whole() {
    let setup = Setup::bound();
    let old_dir = setup.binding_dir();
    let per_child = setup.seed_per_child_records();
    setup.age_session_a_behind_b();
    let root = setup.root();
    let (_, doctor) = setup.doctor();
    for path in &per_child {
        assert_no_path_diagnostic(&doctor, &root, path);
    }
    let (result, diagnostics) = setup.run_sweep_apply();
    assert!(!old_dir.exists(), "{diagnostics:?}");
    let old_id = old_dir.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        sweep_action(&result, "binding_retention", old_id),
        Some(&json!("prune")),
        "{:?}",
        result.details
    );
}

// A record sweep cannot read, here one a later writer wrote, may be one a
// newer version still needs, so the binding holding it is kept however old.
#[test]
fn an_old_binding_holding_a_newer_per_child_record_is_kept() {
    let setup = Setup::bound();
    let old_dir = setup.binding_dir();
    let [presence, ..] = setup.seed_per_child_records();
    patch_json(&presence, |record| record["schema"] = json!(999));
    setup.age_session_a_behind_b();
    let (_, diagnostics) = setup.run_sweep_apply();
    assert!(old_dir.exists() && presence.exists(), "{diagnostics:?}");
}

/// Binds session-a, records one of its sub-agents in its child set, and ends
/// it at unix time 1 before session-b takes the pane, so the old binding has
/// aged out once the clock passes the retention age. Returns its directory.
fn aged_binding_with_a_child_set(setup: &Setup) -> PathBuf {
    setup.claim_and_bind();
    let old_dir = setup.binding_dir();
    setup.provider_event(
        "SubagentStart",
        "session-a",
        json!({"agent_id": "child-a", "agent_type": "Explore"}),
        250,
    );
    assert!(old_dir.join("children.json").exists());
    setup.age_session_a_behind_b();
    old_dir
}

/// Aged non-current bindings are pruned whole with their lifecycle, child-set,
/// prompt, moved-aside `.invalid.*`, and children-lifecycle records while the
/// current binding stays; a future-schema child set keeps the old binding so a
/// newer writer's state is not lost.
#[test]
fn aged_noncurrent_binding_retention_cases() {
    const MOVED: &[&str] = &["children.json", "lifecycle.json", "children-lifecycle.json"];
    const PROMPT_MOVED: &[&str] = &["prompts.json"];
    let suffix = "00000000-0000-4000-8000-000000000001";
    // (name, seed_file, moved_aside, pruned)
    let cases: [(&str, &str, &[&str], bool); 5] = [
        ("old noncurrent", "lifecycle.json", &[], true),
        ("child set moved-aside", "children.json", MOVED, true),
        ("prompt moved-aside", "children.json", PROMPT_MOVED, true),
        ("newer child set kept", "children.json", &[], false),
        ("childrens lifecycle", "children-lifecycle.json", &[], true),
    ];
    for (name, seed, moved, pruned) in cases {
        let setup = Setup::new();
        let old_dir = match seed {
            "children.json" => aged_binding_with_a_child_set(&setup),
            "children-lifecycle.json" => {
                let path = bound_with_child_lifecycle_evidence(&setup);
                setup.age_session_a_behind_b();
                let rel = rel_path(&setup.root(), &path);
                let (_, doc) = setup.doctor();
                assert!(
                    !doc.iter().any(|d| d.context.get("path") == Some(&rel)),
                    "{name}: {doc:?}"
                );
                setup.binding_dir()
            }
            _ => {
                setup.claim_and_bind();
                let ev = json!({"tool_name": "Bash", "tool_use_id": "retained-fact"});
                setup.provider_event("PreToolUse", "session-a", ev, 250);
                let dir = setup.binding_dir();
                assert!(dir.join(seed).exists(), "{name}");
                setup.age_session_a_behind_b();
                dir
            }
        };
        for file in moved {
            write_bytes(&old_dir.join(format!(".{file}.invalid.{suffix}")), b"{bad");
        }
        if moved == PROMPT_MOVED {
            let launch = setup.launch_id();
            let bid = binding_id("claude", "session-a", launch);
            let extra = json!({
                "latest": {"observation_id": "00000000-0000-4000-8000-000000000002", "observed_mono_ns": mono_ns(250), "written_at_unix_ns": mono_ns(1)},
                "answers": []
            });
            let rec = binding_record("lead_prompts", &setup.address(), launch, &bid, extra);
            write_json(&old_dir.join("prompts.json"), &rec);
        }
        let seeded = old_dir.join(seed);
        if !pruned {
            patch_json(&seeded, |set| set["schema"] = json!(999));
        }
        let (_, diags) = setup.run_sweep_apply();
        assert_eq!(!old_dir.exists(), pruned, "{name}: {diags:?}");
        assert_eq!(seeded.exists(), !pruned, "{name}: {diags:?}");
        let cur = setup.binding_dir_for("claude", "session-b");
        assert!(cur.exists(), "{name}");
    }
}

/// Binds session-a and records one tool call of one of its sub-agents, which
/// the writer keeps in the binding's `children-lifecycle.json`. Returns that
/// file's path.
fn bound_with_child_lifecycle_evidence(setup: &Setup) -> PathBuf {
    setup.claim_and_bind();
    setup.provider_event(
        "PreToolUse",
        "session-a",
        json!({"tool_name": "Bash", "agent_id": "child-a", "agent_type": "Explore"}),
        250,
    );
    let path = setup.binding_dir().join("children-lifecycle.json");
    assert!(path.exists());
    path
}

// The children's evidence is checked as a lifecycle record: a lead
// observation in it is an invalid record, not an unknown file.
#[test]
fn doctor_reports_a_lead_observation_among_the_childrens_evidence() {
    let setup = Setup::new();
    let path = bound_with_child_lifecycle_evidence(&setup);
    patch_json(&path, |snapshot| {
        snapshot["pools"]["general"]["observations"][0]["actor"] = json!({"kind": "lead"});
    });
    let relative = rel_path(&setup.root(), &path);
    let (_, diagnostics) = setup.doctor();
    assert!(
        diagnostics_of(&diagnostics, DiagnosticCode::RecordInvalid)
            .iter()
            .any(|item| item.message == "state record is invalid"
                && item.context.get("path") == Some(&relative)),
        "{diagnostics:?}"
    );
}

/// Sweep deletes nothing inside the binding a pane is on, per-child records
/// included, however old they are: they go only with their binding.
#[test]
fn a_current_binding_keeps_its_per_child_records() {
    let setup = Setup::bound();
    let per_child = setup.seed_per_child_records();
    let before: Vec<Vec<u8>> = per_child.iter().map(|p| fs::read(p).unwrap()).collect();
    setup.clock.set_unix(RETENTION_AGE + 2);
    let (result, _) = setup.run_sweep_apply();
    for (path, bytes) in per_child.iter().zip(&before) {
        assert_eq!(&fs::read(path).unwrap(), bytes, "{}", path.display());
    }
    let binding_dir = setup.binding_dir();
    let current_id = binding_dir.file_name().unwrap().to_str().unwrap();
    let kinds: Vec<&Value> = result
        .details
        .iter()
        .filter(|d| d["binding_id"] == current_id)
        .map(|d| &d["kind"])
        .collect();
    assert_eq!(kinds, [&json!("absence")], "{:?}", result.details);
}

#[test]
fn a_session_resumed_in_a_new_pane_conflicts_only_while_both_panes_live() {
    let setup = Setup::bound();
    let address = setup.address();
    let resumed = setup.address_for("99");
    setup.write_resumed_binding("99", "00000000-0000-4000-8000-000000000702", "session-a");

    setup.panes.set(vec![
        pane_row("42", "/dev/ttys888"),
        pane_row("99", "/dev/ttys889"),
    ]);
    let (rows, diagnostics) = setup.read_bindings();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r.binding_health == BindingHealth::Conflicted)
    );
    let conflict = assert_single_diagnostic(&diagnostics, DiagnosticCode::BindingConflict);
    // The diagnostic names the session and every address that holds it, so
    // a reader that dropped `binding_health` can still find the rows.
    assert_json_subset(
        &json!(conflict.context),
        &json!({
            "provider": "claude",
            "provider_session_id": "session-a",
            "addresses": [address, resumed],
        }),
    );

    // The old pane is gone. One live claim remains, so it is not a conflict.
    setup.set_pane_ids(&["42"]);
    setup.processes.set(Presence::Absent);
    let (rows, diagnostics) = setup.read_bindings();
    assert_eq!(rows.len(), 2);
    let gone = rows.iter().find(|r| r.address.pane_id == "99").unwrap();
    let live = rows.iter().find(|r| r.address.pane_id == "42").unwrap();
    assert_eq!(gone.pane_presence, PanePresence::VerifiedAbsent);
    assert_eq!(live.pane_presence, PanePresence::Present);
    assert_eq!(live.binding_health, BindingHealth::Valid);
    assert_no_diagnostic(&diagnostics, DiagnosticCode::BindingConflict);
}

/// Nothing a sweep removes lies outside the record tree and the tab orders:
/// files at the top of the state root are not its to judge.
#[test]
fn sweep_leaves_files_at_the_top_of_the_root_alone() {
    let setup = Setup::bound();
    let root = setup.root();
    let names = ["42", "42.agents", "42.ack", "42.review"];
    for name in names {
        fs::write(root.join(name), "{}\n").expect("write top-level file");
    }
    assert_sweep_actions(
        &setup.run_sweep_preview().0.details,
        "projection_collection",
        &[],
    );
    assert_sweep_actions(
        &setup.run_sweep_apply().0.details,
        "projection_collection",
        &[],
    );
    for name in names {
        assert!(root.join(name).exists(), "{name}");
    }
}

fn write_tab_order(root: &Path, window_id: u64, marker_ids: &[&str]) -> PathBuf {
    let listed = if marker_ids.is_empty() {
        Vec::new()
    } else {
        vec![json!({"marker_ids": marker_ids, "number": 1, "text": "tab"})]
    };
    write_tab_order_tabs(root, window_id, listed)
}

fn write_tab_order_tabs(root: &Path, window_id: u64, listed: Vec<Value>) -> PathBuf {
    let path = root.join("tabs").join(format!("{window_id}.json"));
    write_json(
        &path,
        &json!({"published_at_ms": 1, "schema": 1, "tabs": listed, "window_id": window_id}),
    );
    path
}

fn write_sourced_tab_order(root: &Path, socket: &str, window_id: u64) -> PathBuf {
    let source = serde_json::to_value(read_tab_source(socket).unwrap()).unwrap();
    let file = root.join("tabs").join(format!(
        "{}-{window_id}.json",
        source["incarnation_id"].as_str().unwrap()
    ));
    write_json(
        &file,
        &json!({
            "schema": 2, "window_id": window_id, "published_at_ms": 7, "source": source,
            "tabs": [{"number": 11, "text": "drawn order", "marker_ids": ["42"]}]
        }),
    );
    file
}

struct WindowLister<F>(AtomicUsize, F);
impl<F> WindowLister<F>
where
    F: Fn(&str) -> wezterm_attention::protocol::Result<BTreeSet<u64>> + Send + Sync,
{
    fn new(handler: F) -> Self {
        Self(AtomicUsize::new(0), handler)
    }
    fn calls(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}
impl<F> GuiWindowLister for WindowLister<F>
where
    F: Fn(&str) -> wezterm_attention::protocol::Result<BTreeSet<u64>> + Send + Sync,
{
    fn list_windows(&self, socket: &str) -> wezterm_attention::protocol::Result<BTreeSet<u64>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        (self.1)(socket)
    }
}

#[test]
fn window_checks_share_exact_source_inventory_and_keep_legacy_unknown() {
    let setup = Setup::new();
    let root = setup.root();
    let socket = setup.socket();
    let first = write_sourced_tab_order(&root, socket, 0);
    let before = fs::read(&first).unwrap();
    write_sourced_tab_order(&root, socket, 1);
    write_tab_order(&root, 0, &["42"]);
    let canonical = fs::canonicalize(socket).unwrap();
    let lister = WindowLister::new(|selected: &str| {
        assert_eq!(selected, canonical.to_str().unwrap());
        Ok(BTreeSet::from([0]))
    });
    let (windows, diagnostics) = setup.checked_tabs(&lister);
    assert!(diagnostics.is_empty());
    assert_eq!(lister.calls(), 1);
    assert_eq!(windows.len(), 3);
    assert_window_unavailable(&windows[0], WindowCheckReason::SourceUnrecorded);
    assert!(matches!(
        windows[1].window_check,
        WindowCheck::Present { .. }
    ));
    assert!(matches!(
        windows[2].window_check,
        WindowCheck::NotListed { .. }
    ));
    assert_eq!(windows[1].publication.published_at_ms, 7);
    assert_eq!(fs::read(&first).unwrap(), before);
    setup.checked_tabs(&lister);
    assert_eq!(lister.calls(), 2, "the next invocation takes new evidence");
}

#[test]
fn failed_window_inventory_never_means_absence_or_hides_another_source() {
    let setup = Setup::new();
    let root = setup.root();
    let socket = setup.socket();
    let other = setup._scratch.0.join("other.sock");
    let _other_listener = UnixListener::bind(&other).unwrap();
    write_sourced_tab_order(&root, socket, 0);
    write_sourced_tab_order(&root, socket, 1);
    write_sourced_tab_order(&root, other.to_str().unwrap(), 0);
    let failing_socket = fs::canonicalize(socket).unwrap();
    for (code, reason) in [
        (
            DiagnosticCode::RealmUnavailable,
            WindowCheckReason::ProbeUnavailable,
        ),
        (
            DiagnosticCode::RecordInvalid,
            WindowCheckReason::InventoryInvalid,
        ),
    ] {
        let lister = WindowLister::new(|selected: &str| {
            if Path::new(selected) == failing_socket {
                Err(AttentionError::new(code, "synthetic inventory failure"))
            } else {
                Ok(BTreeSet::from([0]))
            }
        });
        let (windows, diagnostics) = setup.checked_tabs(&lister);
        assert!(diagnostics.is_empty());
        assert_eq!(lister.calls(), 2, "failure is cached too");
        let unavailable: Vec<_> = windows
            .iter()
            .filter(|w| !matches!(w.window_check, WindowCheck::Present { .. }))
            .collect();
        assert_eq!(windows.len() - unavailable.len(), 1);
        assert_eq!(unavailable.len(), 2);
        for window in unavailable {
            assert_window_unavailable(window, reason);
        }
    }
}

#[test]
fn window_check_rejects_source_replacement_before_and_during_listing() {
    for replace_during in [false, true] {
        let setup = Setup::new();
        let root = setup.root();
        let socket = setup.socket();
        write_sourced_tab_order(&root, socket, 0);
        let replacement = Mutex::new(None);
        let replace = |path: &str| {
            fs::remove_file(path).unwrap();
            *replacement.lock().unwrap() = Some(UnixListener::bind(path).unwrap());
        };
        if !replace_during {
            replace(socket);
        }
        let lister = WindowLister::new(|selected: &str| {
            replace(selected);
            Ok(BTreeSet::from([0]))
        });
        let (windows, diagnostics) = setup.checked_tabs(&lister);
        assert!(diagnostics.is_empty());
        assert_eq!(lister.calls(), usize::from(replace_during));
        assert_window_unavailable(&windows[0], WindowCheckReason::SourceChanged);
    }
}

#[test]
fn window_inventory_parser_rejects_any_invalid_identity_instead_of_partial_success() {
    use wezterm_attention::wezterm::parse_gui_window_ids;
    assert!(parse_gui_window_ids(b"[]").unwrap().is_empty());
    assert_eq!(
        parse_gui_window_ids(
            br#"[{"pane_id":1,"window_id":0,"ignored":true},{"pane_id":"2","window_id":0},{"pane_id":3,"window_id":7}]"#
        )
        .unwrap(),
        BTreeSet::from([0, 7])
    );
    for row in [
        json!({"pane_id": "01", "window_id": 0}),
        json!({"pane_id": "bad", "window_id": 0}),
        json!({"pane_id": 2}),
        json!({"window_id": 0}),
        json!({"pane_id": 2, "window_id": -1}),
        json!({"pane_id": 2, "window_id": "0"}),
        json!({"pane_id": 1, "window_id": 7}),
    ] {
        let input = serde_json::to_vec(&json!([{"pane_id": 1, "window_id": 0}, row])).unwrap();
        assert!(parse_gui_window_ids(&input).is_err(), "{row}");
    }
    for bytes in [b"{}".as_slice(), b"[", b"null"] {
        assert!(parse_gui_window_ids(bytes).is_err());
    }
    let max = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .max_json_bytes;
    assert!(parse_gui_window_ids(&vec![b' '; max + 1]).is_err());
}

#[test]
fn sweep_uses_validated_tab_publication_path() {
    let setup = Setup::new();
    let root = setup.root();
    let file = write_sourced_tab_order(&root, setup.socket(), 7);
    patch_json(&file, |order| {
        order["published_at_ms"] = json!(1);
        order["tabs"] = json!([]);
    });
    let relative = rel_path(&root, &file);
    let legacy = write_tab_order(&root, 7, &["17"]);
    let has = |details: &[Value], action| {
        details
            .iter()
            .any(|r| r["path"] == relative && r["action"] == action)
    };
    assert!(has(&setup.run_sweep_preview().0.details, "collect"));
    assert!(file.exists() && legacy.exists());
    assert!(has(&setup.run_sweep_apply().0.details, "collected"));
    assert!(!file.exists() && legacy.exists());
}

fn tab_order_detail(details: &[Value], window_id: u64) -> &Value {
    details
        .iter()
        .find(|d| d["kind"] == "tab_order_collection" && d["window_id"] == window_id)
        .unwrap_or_else(|| panic!("no tab order detail for window {window_id}"))
}

#[track_caller]
fn assert_tab_detail(details: &[Value], window_id: u64, expected: &Value) {
    assert_json_subset(tab_order_detail(details, window_id), expected);
}

/// Tab-order collection removes a file only when empty (a closed window's last
/// draw) or every pane it names is verified absent. Live panes, bare legacy
/// ids, remote tabs naming no pane, unprobed panes, and unrecorded servers
/// (e.g. removed incarnation records, still keeping sweep complete) are kept.
#[test]
fn sweep_tab_order_collection_rules() {
    #[track_caller]
    fn check_keep(name: &str, setup: &Setup, win: u64, path: &Path, reason: &str, n: usize) {
        for _ in 0..n {
            let (applied, diags) = setup.run_sweep_apply();
            let got = tab_order_detail(&applied.details, win);
            assert_eq!(got["action"], "keep", "{name}: {got}");
            assert_eq!(got["reason"], reason, "{name}: {got}");
            if n > 1 {
                assert_no_diag_for(name, &diags, DiagnosticCode::ProbeUnavailable);
                assert_eq!(applied.failed_steps, 0, "{name}");
            }
        }
        assert!(path.exists(), "{name}");
    }

    // Pane 42 is in the mux listing; 43 and 44 are not, and the process probe says gone.
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let root = setup.root();
    let (m42, m43) = (setup.v2_marker("42"), setup.v2_marker("43"));
    let live = write_tab_order(&root, 7, &[&m42, &m43]);
    let dead = write_tab_order(&root, 8, &[&m43, &setup.v2_marker("44")]);
    let unclaimed = write_tab_order(&root, 9, &["17"]);
    // A window with no tabs has closed; an empty order is the bar's last draw.
    let empty = write_tab_order(&root, 10, &[]);
    let (preview, _) = setup.run_sweep_preview();
    for (name, win, action, reason) in [
        ("mixed live/dead", 7, "keep", Some("present")),
        ("all absent", 8, "collect", None),
        ("legacy id", 9, "keep", Some("no_address")),
        ("empty order", 10, "collect", None),
    ] {
        let pd = tab_order_detail(&preview.details, win);
        assert_eq!(pd["action"], action, "{name}: {pd}");
        if let Some(r) = reason {
            assert_eq!(pd["reason"], r, "{name}: {pd}");
        }
    }
    let d8 = tab_order_detail(&preview.details, 8);
    assert_eq!(d8["path"], "tabs/8.json", "all absent");
    assert!(
        live.exists() && dead.exists() && unclaimed.exists() && empty.exists(),
        "preview writes nothing"
    );
    let (applied, _) = setup.run_sweep_apply();
    for (name, win) in [("all absent", 8), ("empty order", 10)] {
        let ad = tab_order_detail(&applied.details, win);
        assert_eq!(ad["action"], "collected", "{name}: {ad}");
    }
    assert!(
        !dead.exists() && !empty.exists() && live.exists() && unclaimed.exists(),
        "only dead/empty orders collected"
    );

    // Remote-domain panes publish no id; empty pane lists cannot show the window closed.
    let s = Setup::new();
    let tabs = vec![json!({"marker_ids": [], "number": 1, "text": "remote"})];
    let p = write_tab_order_tabs(&s.root(), 11, tabs);
    check_keep("remote no pane", &s, 11, &p, "no_pane_named", 1);

    let s = Setup::bound();
    s.processes.set(Presence::Unavailable);
    let p = write_tab_order(&s.root(), 11, &[&s.v2_marker("43")]);
    check_keep("unprobed pane", &s, 11, &p, "unavailable", 1);

    // Unrecorded servers stay without marking sweep incomplete; sorts before listed pane.
    let s = Setup::bound();
    let addr = s.address();
    let unrec_i = format!("v2:{}:{}:7", addr.realm_id, "b".repeat(64));
    let unrec_r = format!("v2:{}:{}:7", "c".repeat(64), addr.incarnation_id);
    let before = format!("v2:{}:{}:7", addr.realm_id, "0".repeat(64));
    let p9 = write_tab_order(&s.root(), 9, &[&unrec_i, &unrec_r]);
    let p10 = write_tab_order(&s.root(), 10, &[&before, &s.v2_marker("42")]);
    check_keep("unrecorded server", &s, 9, &p9, "not_recorded", 2);
    check_keep("unrecorded before live", &s, 10, &p10, "present", 1);
}

#[test]
fn a_realm_filtered_sweep_leaves_tab_orders_alone() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let dead = write_tab_order(&setup.root(), 12, &[&setup.v2_marker("43")]);
    let (result, _) = sweep(
        &setup.root(),
        Some(&setup.address().realm_id),
        true,
        &setup.clock,
        &setup.panes,
        Some(&setup.processes),
    )
    .expect("sweep");
    assert_sweep_actions(&result.details, "tab_order_collection", &[]);
    assert!(dead.exists());
}

#[test]
fn an_empty_state_root_answers_completely() {
    let setup = Setup::new();
    fs::create_dir_all(setup.root()).expect("create state root");
    let (result, diagnostics) = setup.run_sweep_preview();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(result.details.is_empty());
}

#[test]
fn a_present_row_from_an_incomplete_bindings_answer_inspects_completely() {
    let setup = Setup::bound();
    setup.write_binding_on(
        "42",
        setup.launch_id(),
        &"d".repeat(64),
        "session-b",
        "startup",
    );
    let (_, envelope, _) = setup.cli_json(&["bindings", "--json", "--limit", "1"]);
    assert_json_subset(
        &envelope,
        &json!({"complete": false, "result": {"truncated": true}}),
    );
    let (rows, _) = setup.read_bindings();
    let present = rows
        .iter()
        .find(|row| row.current && row.pane_presence == PanePresence::Present)
        .expect("present current row");
    let scope = PaneScope::new(
        present.address.clone(),
        present.launch_id.clone(),
        Some(present.binding_id.clone()),
    )
    .expect("inspect scope");
    let facts = setup.inspect(&scope);
    assert!(facts.complete());
    assert_eq!(facts.pane_presence, PanePresence::Present);
}

#[path = "maintenance_spec/binding_retention.rs"]
mod binding_retention;
#[path = "maintenance_spec/destructive_guards.rs"]
mod destructive_guards;
#[path = "maintenance_spec/diagnostic_context.rs"]
mod diagnostic_context;
#[path = "maintenance_spec/doctor_probes.rs"]
mod doctor_probes;
#[path = "maintenance_spec/lock_scope.rs"]
mod lock_scope;
#[path = "maintenance_spec/missing_root.rs"]
mod missing_root;
#[path = "maintenance_spec/pane_retention.rs"]
mod pane_retention;
#[path = "maintenance_spec/realm_filters.rs"]
mod realm_filters;
#[path = "maintenance_spec/reboot_ends.rs"]
mod reboot_ends;
#[path = "maintenance_spec/recorded_servers.rs"]
mod recorded_servers;
#[path = "maintenance_spec/row_agreement.rs"]
mod row_agreement;
#[path = "maintenance_spec/session_index.rs"]
mod session_index;
#[path = "maintenance_spec/tab_orders.rs"]
mod tab_orders;
#[path = "maintenance_spec/unreadable_state.rs"]
mod unreadable_state;
