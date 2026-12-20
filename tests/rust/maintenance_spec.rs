use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use serde_json::{Value, json};
use uuid::Uuid;
use wezterm_attention::identity::{PaneAddress, pane_address};
use wezterm_attention::lifecycle::{apply_provider_event, binding_id};
use wezterm_attention::maintenance::{
    ABSENCE_INTERVAL_NS, RETENTION_AGE_NS, SweepResult, binding_cap_paths_by_realm, sweep,
};
use wezterm_attention::protocol::{Diagnostic, DiagnosticCode};
use wezterm_attention::providers::parse_provider_event;
use wezterm_attention::query::{
    BindingHealth, BindingRow, PanePresence, ReaderConfidence, read_bindings_with_ports,
};
use wezterm_attention::query::{
    BindingQueryScope, PaneFacts, PaneScope, read_bindings_for_socket_with_ports,
    read_pane_facts_with_ports,
};
use wezterm_attention::records::{
    FileRecords, atomic_replace, launch_dir, pane_dir, state_root, with_lock,
};
use wezterm_attention::wezterm::{
    Clock, PaneLister, PaneRow, Presence, ProcessProbe, RuntimePorts, TtyWriter,
};

#[path = "support/pty.rs"]
mod pty;

#[path = "maintenance_spec/bindings_socket.rs"]
mod bindings_socket;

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
        Ok(format!("{:020}", self.monotonic.load(Ordering::SeqCst)))
    }

    fn unix_ns20(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(format!("{:020}", self.unix.load(Ordering::SeqCst)))
    }
}

struct FakeTty {
    path: String,
}

impl TtyWriter for FakeTty {
    fn current_path(&self) -> wezterm_attention::protocol::Result<String> {
        Ok(self.path.clone())
    }

    fn fingerprint(&self, _path: &str) -> wezterm_attention::protocol::Result<String> {
        Ok("f".repeat(64))
    }

    fn write(
        &self,
        _path: &str,
        _data: &[u8],
        _expected_fingerprint: &str,
    ) -> wezterm_attention::protocol::Result<()> {
        Ok(())
    }
}

struct FakePanes(Mutex<Vec<PaneRow>>);

fn pane_row(pane: impl ToString, tty: &str) -> PaneRow {
    PaneRow {
        pane_id: pane.to_string(),
        tty_name: Some(tty.to_owned()),
    }
}

#[track_caller]
fn assert_diagnostic(diagnostics: &[Diagnostic], code: DiagnosticCode) {
    assert!(
        diagnostics.iter().any(|item| item.code == code),
        "missing {code:?}: {diagnostics:?}"
    );
}

#[track_caller]
fn assert_no_diagnostic(diagnostics: &[Diagnostic], code: DiagnosticCode) {
    assert!(
        diagnostics.iter().all(|item| item.code != code),
        "unexpected {code:?}: {diagnostics:?}"
    );
}

#[track_caller]
fn read_json(path: &Path) -> Value {
    let data = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&data)
        .unwrap_or_else(|error| panic!("decode {}: {error}", path.display()))
}

/// Writes a resumed Claude binding without a claim or session-index entry.
#[track_caller]
fn write_resumed_binding(root: &Path, address: &PaneAddress, launch: &str, session: &str) -> Value {
    let binding = binding_id("claude", session, launch);
    let record = json!({
        "kind":"binding","schema":3,"address":address,"launch_id":launch,
        "binding_id":binding,"event_id":Uuid::new_v4().to_string(),
        "provider":"claude","provider_session_id":session,"start_source":"resume",
        "observed_mono_ns":"00000000000000000300",
        "written_at_unix_ns":"00000000001000000000","writer_version":"1.0.0"
    });
    let path = launch_dir(root, address, launch)
        .join("bindings")
        .join(binding)
        .join("binding.json");
    atomic_replace(&path, &record).expect("write resumed binding");
    record
}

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

struct FakeProcesses {
    state: AtomicU8,
    queries: Mutex<Vec<(String, String)>>,
}

impl FakeProcesses {
    fn set(&self, presence: Presence) {
        self.state.store(
            match presence {
                Presence::Present => 1,
                Presence::Absent => 2,
                Presence::Unavailable => 3,
                Presence::Unseen => 4,
            },
            Ordering::SeqCst,
        );
    }
}

impl ProcessProbe for FakeProcesses {
    fn available(&self) -> bool {
        self.state.load(Ordering::SeqCst) != 3
    }

    fn presence(&self, socket_path: &str, pane_id: &str) -> Presence {
        self.queries
            .lock()
            .expect("process queries lock")
            .push((socket_path.to_owned(), pane_id.to_owned()));
        match self.state.load(Ordering::SeqCst) {
            1 => Presence::Present,
            2 => Presence::Absent,
            4 => Presence::Unseen,
            _ => Presence::Unavailable,
        }
    }
}

struct Setup {
    _scratch: Scratch,
    /// The mux server's socket, listening until [`Setup::stop_listening`].
    listener: Mutex<Option<UnixListener>>,
    env: BTreeMap<String, String>,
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
        let tty = FakeTty {
            path: "/dev/ttys888".to_owned(),
        };
        let env = BTreeMap::from([
            ("HOME".to_owned(), scratch.0.to_string_lossy().into_owned()),
            (
                "WEZTERM_ATTENTION_DIR".to_owned(),
                scratch.0.join("state").to_string_lossy().into_owned(),
            ),
            (
                "WEZTERM_UNIX_SOCKET".to_owned(),
                socket_path.to_string_lossy().into_owned(),
            ),
            ("WEZTERM_PANE".to_owned(), "42".to_owned()),
            (
                "WEZTERM_ATTENTION_LAUNCH_ID".to_owned(),
                "00000000-0000-4000-8000-000000000701".to_owned(),
            ),
        ]);
        Self {
            _scratch: scratch,
            listener: Mutex::new(Some(socket)),
            env,
            clock: MutableClock {
                monotonic: AtomicU64::new(100),
                unix: AtomicU64::new(1_000_000_000),
            },
            tty,
            panes: FakePanes(Mutex::new(vec![pane_row("42", "/dev/ttys888")])),
            processes: FakeProcesses {
                state: AtomicU8::new(1),
                queries: Mutex::new(Vec::new()),
            },
        }
    }

    /// Closes the mux socket and leaves its file behind, as a server that
    /// exited without removing its socket does.
    fn stop_listening(&self) {
        self.listener.lock().expect("listener lock").take();
    }

    fn ports(&self) -> RuntimePorts<'_> {
        RuntimePorts {
            clock: &self.clock,
            tty: &self.tty,
            panes: &self.panes,
            processes: &wezterm_attention::wezterm::SystemProcessInspector,
            followers: &wezterm_attention::wezterm::NoTurnFollowers,
        }
    }

    #[track_caller]
    fn claim(&self) {
        wezterm_attention::claim_launch(&self.env, &self.ports()).expect("claim");
    }

    fn claim_and_bind(&self) {
        self.claim();
        let payload = json!({
            "session_id":"session-a",
            "transcript_path":"/tmp/session-a.jsonl",
            "cwd":"/tmp/project",
            "hook_event_name":"SessionStart",
            "source":"startup"
        });
        let event = parse_provider_event("claude", "SessionStart", &payload, &BTreeMap::new());
        apply_provider_event(&event, &self.env, "00000000000000000200", &self.ports())
            .expect("bind");
    }

    fn provider_event(
        &self,
        name: &str,
        session: &str,
        patch: Value,
        observation: &str,
    ) -> wezterm_attention::lifecycle::LifecycleResult {
        let mut payload = json!({
            "session_id":session,
            "transcript_path":"/tmp/session.jsonl",
            "cwd":"/tmp/project",
            "hook_event_name":name
        });
        for (key, value) in patch.as_object().expect("event patch") {
            payload[key] = value.clone();
        }
        let event = parse_provider_event("claude", name, &payload, &BTreeMap::new());
        apply_provider_event(&event, &self.env, observation, &self.ports()).expect("provider event")
    }

    fn end_session_a(&self, written_at: u64) {
        self.clock.set_unix(written_at);
        self.provider_event(
            "SessionEnd",
            "session-a",
            json!({"reason":"other"}),
            "00000000000000000300",
        );
    }

    /// Ends the binding at unix time 1 and advances past the retention age.
    fn end_long_ago(&self) {
        self.end_session_a(1);
        self.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    }

    fn start_session(&self, session: &str, source: &str, observation: &str) {
        self.provider_event(
            "SessionStart",
            session,
            json!({"source":source}),
            observation,
        );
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

    fn command_outside_pane(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_attention"));
        command
            .env_clear()
            .env("HOME", &self.env["HOME"])
            .env("WEZTERM_ATTENTION_DIR", &self.env["WEZTERM_ATTENTION_DIR"]);
        command
    }

    /// Installs a fixture-local WezTerm CLI and returns the directory for PATH.
    #[track_caller]
    fn fake_wezterm(&self, directory: &str, script: &str) -> PathBuf {
        let directory = self._scratch.0.join(directory);
        fs::create_dir_all(&directory).expect("fake WezTerm directory");
        let executable = directory.join("wezterm");
        fs::write(&executable, format!("#!/bin/sh\n{script}\n")).expect("fake WezTerm script");
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).expect("chmod WezTerm");
        directory
    }

    fn root(&self) -> PathBuf {
        state_root(&self.env).expect("state root")
    }

    #[track_caller]
    fn address(&self) -> PaneAddress {
        pane_address(&self.env).expect("address").0
    }

    fn pane_dir(&self) -> PathBuf {
        pane_dir(&self.root(), &self.address())
    }

    #[track_caller]
    fn claude_scope(&self, session: &str) -> PaneScope {
        let launch = &self.env["WEZTERM_ATTENTION_LAUNCH_ID"];
        PaneScope::new(
            self.address(),
            launch.clone(),
            Some(binding_id("claude", session, launch)),
        )
        .expect("scope")
    }

    fn binding_dir(&self) -> PathBuf {
        self.binding_dir_for("claude", "session-a")
    }

    fn binding_dir_for(&self, provider: &str, session: &str) -> PathBuf {
        let launch_id = &self.env["WEZTERM_ATTENTION_LAUNCH_ID"];
        launch_dir(&self.root(), &self.address(), launch_id)
            .join("bindings")
            .join(binding_id(provider, session, launch_id))
    }

    #[track_caller]
    fn read_bindings(&self) -> (Vec<BindingRow>, Vec<Diagnostic>) {
        read_bindings_with_ports(&self.root(), Some(&self.panes), Some(&self.processes))
            .expect("bindings")
    }

    #[track_caller]
    fn read_socket_bindings(&self) -> (BindingQueryScope, Vec<BindingRow>, Vec<Diagnostic>) {
        read_bindings_for_socket_with_ports(
            &self.root(),
            &self.env["WEZTERM_UNIX_SOCKET"],
            Some(&self.panes),
            Some(&self.processes),
        )
        .expect("bindings --socket")
    }

    #[track_caller]
    fn inspect(&self, scope: &PaneScope) -> PaneFacts {
        self.inspect_with_panes(scope, &self.panes)
    }

    #[track_caller]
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

    /// Writes into session-a's binding the files a binding held while each
    /// sub-agent had its own record: one stopped child's record under
    /// `agents/`, written at unix time 1 so every age sweep measures has run
    /// out, a parent clear and a retention floor. Returns their paths.
    fn seed_per_child_records(&self) -> [PathBuf; 3] {
        let (address, _) = pane_address(&self.env).expect("address");
        let launch_id = &self.env["WEZTERM_ATTENTION_LAUNCH_ID"];
        let binding_id = binding_id("claude", "session-a", launch_id);
        let agent_key = wezterm_attention::protocol::sha256_hex(b"child-a");
        let dir = self.binding_dir();
        let records = [
            (
                dir.join("agents").join(format!("{agent_key}.json")),
                json!({
                    "kind":"subagent_presence","schema":3,"address":address,
                    "launch_id":launch_id,"binding_id":binding_id,"provider":"claude",
                    "agent_id":"child-a","agent_key":agent_key,"source":"worker",
                    "status":"stopped","event_id":Uuid::new_v4().to_string(),
                    "observed_mono_ns":"00000000000000000250",
                    "written_at_unix_ns":"00000000000000000001","ttl_ms":600000
                }),
            ),
            (
                dir.join("agents-clear.json"),
                json!({
                    "kind":"subagent_clear","schema":3,"address":address,
                    "launch_id":launch_id,"binding_id":binding_id,
                    "event_id":Uuid::new_v4().to_string(),
                    "observed_mono_ns":"00000000000000000240"
                }),
            ),
            (
                dir.join("agents-floor.json"),
                json!({
                    "kind":"subagent_retention_floor","schema":3,"address":address,
                    "launch_id":launch_id,"binding_id":binding_id,
                    "floor_mono_ns":"00000000000000000230",
                    "operation_id":Uuid::new_v4().to_string()
                }),
            ),
        ];
        records.map(|(path, record)| {
            atomic_replace(&path, &record).expect("write per-child record");
            path
        })
    }

    /// Doctor as run inside this fixture's pane, whatever pane runs the tests.
    #[track_caller]
    fn doctor(&self) -> (Value, Vec<Diagnostic>) {
        self.doctor_with(
            &self.env,
            &self.processes,
            &wezterm_attention::wezterm::SystemProcessInspector,
        )
    }

    #[track_caller]
    fn doctor_with(
        &self,
        env: &BTreeMap<String, String>,
        processes: &dyn ProcessProbe,
        inspector: &dyn wezterm_attention::wezterm::ProcessInspector,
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

    #[track_caller]
    fn run_sweep(&self, apply: bool) -> (SweepResult, Vec<Diagnostic>) {
        self.sweep_with(apply, &self.panes, Some(&self.processes))
    }

    #[track_caller]
    fn sweep_with(
        &self,
        apply: bool,
        panes: &dyn PaneLister,
        processes: Option<&dyn ProcessProbe>,
    ) -> (SweepResult, Vec<Diagnostic>) {
        sweep(&self.root(), None, apply, &self.clock, panes, processes).expect("sweep")
    }

    /// Applies sweep twice, one absence interval apart, using the chosen probes.
    fn two_applies(
        &self,
        panes: &dyn PaneLister,
        processes: &dyn ProcessProbe,
    ) -> (Vec<Vec<Value>>, Vec<Diagnostic>) {
        let mut runs = Vec::new();
        let mut diagnostics = Vec::new();
        for now in [1_000, 1_000 + ABSENCE_INTERVAL_NS as u64] {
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
    assert_eq!(result["manifest"]["matches"], true);
    assert_eq!(
        result["manifest"]["embedded_sha256"],
        result["manifest"]["on_disk_sha256"]
    );
    assert_eq!(result["bindings_scanned"], 1);
    let (rows, _) = setup.read_bindings();
    assert_eq!(rows[0].pane_presence, PanePresence::Present);
    assert_eq!(rows[0].reader_confidence, ReaderConfidence::Confirmed);
}

#[test]
fn doctor_reports_a_future_claim_without_any_binding() {
    let setup = Setup::new();
    setup.claim();
    let address = setup.address();
    let claim_path = pane_dir(&setup.root(), &address).join("claim.json");
    let mut claim = read_json(&claim_path);
    claim["schema"] = json!(999);
    fs::write(
        &claim_path,
        serde_json::to_vec(&claim).expect("future claim JSON"),
    )
    .expect("write future claim");
    let (result, diagnostics) = setup.doctor();
    assert_diagnostic(&diagnostics, DiagnosticCode::FutureSchema);
    assert!(
        result["probes"]
            .as_array()
            .expect("probes")
            .iter()
            .any(|probe| { probe["name"] == "versions" && probe["status"] == "finding" })
    );
}

#[test]
fn sweep_preview_writes_nothing_and_two_absences_end_one_binding() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    setup.clock.set_monotonic(300);
    let pane = setup.pane_dir();
    let probe = pane.join("absence-probe.json");
    let preview = setup.run_sweep(false).0;
    assert!(
        preview
            .details
            .iter()
            .any(|detail| detail["action"] == "first_absence")
    );
    assert!(!probe.exists());
    setup.run_sweep(true);
    assert!(probe.exists());
    setup
        .clock
        .set_monotonic(300 + ABSENCE_INTERVAL_NS as u64 - 1);
    let too_soon = setup.run_sweep(true).0;
    assert!(
        too_soon
            .details
            .iter()
            .any(|detail| detail["action"] == "too_soon")
    );
    assert!(!setup.binding_dir().join("end.json").exists());
    setup.clock.set_monotonic(300 + ABSENCE_INTERVAL_NS as u64);
    let ended = setup.run_sweep(true).0;
    assert!(ended.details.iter().any(|detail| detail["action"] == "end"));
    assert!(setup.binding_dir().join("end.json").exists());
}

#[test]
fn unavailable_process_probe_never_counts_as_absence() {
    let setup = Setup::bound();
    setup.panes.set(Vec::new());
    setup.processes.set(Presence::Unavailable);
    let (_, diagnostics) = setup.run_sweep(true);
    assert_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
    let pane = setup.pane_dir();
    assert!(!pane.join("absence-probe.json").exists());
}

#[test]
fn absence_process_negative_is_scoped_to_socket_and_pane() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    setup.run_sweep(false);
    let expected_socket = fs::canonicalize(&setup.env["WEZTERM_UNIX_SOCKET"])
        .expect("socket path")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        *setup
            .processes
            .queries
            .lock()
            .expect("process queries lock"),
        vec![(expected_socket, "42".to_owned())]
    );
}

#[test]
fn live_pane_clears_the_first_absence_probe() {
    let setup = Setup::bound();
    setup.pane_is_absent();
    setup.run_sweep(true);
    let pane = setup.pane_dir();
    assert!(pane.join("absence-probe.json").exists());
    setup.panes.set(vec![pane_row("42", "/dev/ttys888")]);
    setup.run_sweep(true);
    assert!(!pane.join("absence-probe.json").exists());
}

#[test]
fn binding_history_cap_is_calculated_per_realm() {
    let histories = |directory: &str, entries: usize| {
        (0..entries)
            .map(|index| {
                (
                    format!("{index:020}"),
                    PathBuf::from(format!("{directory}/{index}")),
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
fn old_noncurrent_binding_is_pruned_but_current_binding_is_preserved() {
    let setup = Setup::bound();
    setup.provider_event(
        "PreToolUse",
        "session-a",
        json!({"tool_name":"Bash","tool_use_id":"retained-fact"}),
        "00000000000000000250",
    );
    let old_dir = setup.binding_dir();
    assert!(old_dir.join("lifecycle.json").exists());
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    let current_dir = setup.binding_dir_for("claude", "session-b");
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    setup.run_sweep(true);
    assert!(!old_dir.exists());
    assert!(current_dir.exists());
}

#[test]
fn the_manifest_declares_exactly_the_diagnostic_codes_the_binary_can_emit() {
    let declared = &wezterm_attention::protocol::manifest()
        .expect("manifest")
        .enums
        .diagnostic_codes;
    let emitted = DiagnosticCode::ALL
        .iter()
        .map(|code| code.as_str().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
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
            serde_json::to_value(wezterm_attention::protocol::Diagnostic::new(code, ""))
                .expect("diagnostic serializes");
        assert_eq!(published["code"], expected.as_str(), "{name}");
    }
}

struct SignalingPanes {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
    calls: AtomicU8,
}

impl PaneLister for SignalingPanes {
    fn list(&self, _socket_path: &str) -> wezterm_attention::protocol::Result<Vec<PaneRow>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.wait();
            self.release.wait();
        }
        Ok(Vec::new())
    }
}

#[test]
fn sweep_apply_uses_the_binding_reread_after_selection() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let panes = SignalingPanes {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        calls: AtomicU8::new(0),
    };
    let binding_path = setup.binding_dir().join("binding.json");
    let root = setup.root();
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            sweep(
                &root,
                None,
                true,
                &setup.clock,
                &panes,
                Some(&setup.processes),
            )
            .expect("sweep")
        });
        entered.wait();
        let mut binding = read_json(&binding_path);
        binding["observed_mono_ns"] = json!("00000000000000000999");
        atomic_replace(&binding_path, &binding).expect("rewrite binding during selection window");
        release.wait();
        worker.join().expect("sweep worker")
    });
    let (result, diagnostics) = result;
    assert!(
        !pane_dir(&root, &setup.address())
            .join("absence-probe.json")
            .exists()
    );
    assert!(diagnostics.iter().any(|item| {
        item.code == DiagnosticCode::RecordInvalid
            && item.message.contains("changed before sweep apply")
    }));
    assert!(
        !result
            .details
            .iter()
            .any(|detail| detail["action"] == "first_absence")
    );
}

#[test]
fn missing_claim_preserves_old_binding_history() {
    let setup = Setup::bound();
    let old_dir = setup.binding_dir();
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    let address = setup.address();
    fs::remove_file(pane_dir(&setup.root(), &address).join("claim.json")).expect("remove claim");
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    let (result, _) = setup.run_sweep(true);
    assert!(old_dir.exists());
    assert!(result.details.iter().any(|detail| {
        detail["kind"] == "binding_selection" && detail["action"] == "unavailable"
    }));
}

#[test]
fn malformed_claim_is_contained_to_its_binding_selection() {
    let setup = Setup::bound();
    let address = setup.address();
    fs::write(
        pane_dir(&setup.root(), &address).join("claim.json"),
        b"not json",
    )
    .expect("corrupt claim");
    let (result, diagnostics) = setup.run_sweep(false);
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
    assert!(result.details.iter().any(|detail| {
        detail["kind"] == "binding_selection" && detail["action"] == "unavailable"
    }));
}

#[test]
fn doctor_rejects_a_valid_record_at_the_wrong_depth() {
    let setup = Setup::bound();
    let address = setup.address();
    let launch_id = &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"];
    let binding_id = binding_id("claude", "session-a", launch_id);
    let agent_key = wezterm_attention::protocol::sha256_hex(b"misplaced");
    atomic_replace(
        &pane_dir(&setup.root(), &address)
            .join("agents")
            .join(format!("{agent_key}.json")),
        &json!({
            "kind":"subagent_presence","schema":3,"address":address,
            "launch_id":launch_id,"binding_id":binding_id,"provider":"claude",
            "agent_id":"misplaced","agent_key":agent_key,"source":"worker","status":"stopped",
            "event_id":"00000000-0000-4000-8000-000000000726",
            "observed_mono_ns":"00000000000000000300",
            "written_at_unix_ns":"00000000001000000000","ttl_ms":600000
        }),
    )
    .expect("write misplaced record");
    let (_, diagnostics) = setup.doctor();
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
}

#[test]
fn sweep_never_follows_a_symlinked_binding_tree_outside_the_state_root() {
    use std::os::unix::fs::symlink;

    let setup = Setup::bound();
    let binding_dir = setup.binding_dir();
    let bindings = binding_dir
        .parent()
        .expect("bindings directory")
        .to_path_buf();
    let outside = setup._scratch.0.join("outside-bindings");
    fs::rename(&bindings, &outside).expect("move bindings outside state root");
    symlink(&outside, &bindings).expect("link bindings outside state root");
    let result = setup.run_sweep(true).0;
    assert_eq!(result.scanned, 0);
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
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    let unknown = old_dir.join("agents").join("unknown.state");
    fs::create_dir_all(unknown.parent().expect("agents directory")).expect("create agents");
    fs::write(&unknown, b"preserve").expect("write unknown state");
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    let (_, diagnostics) = setup.run_sweep(true);
    assert!(old_dir.exists());
    assert!(unknown.exists());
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
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    let root = setup.root();
    let (_, doctor) = setup.doctor();
    for path in &per_child {
        let relative = json!(path.strip_prefix(&root).unwrap().to_str().unwrap());
        assert!(
            !doctor
                .iter()
                .any(|item| item.context.get("path") == Some(&relative)),
            "doctor names {relative}: {doctor:?}"
        );
    }
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    let (result, diagnostics) = setup.run_sweep(true);
    assert!(!old_dir.exists(), "{diagnostics:?}");
    let old_id = old_dir.file_name().unwrap().to_str().unwrap();
    assert!(
        result.details.iter().any(|detail| {
            detail["kind"] == "binding_retention"
                && detail["binding_id"] == old_id
                && detail["action"] == "prune"
        }),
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
    let mut record = read_json(&presence);
    record["schema"] = json!(999);
    fs::write(&presence, serde_json::to_vec(&record).expect("future JSON"))
        .expect("write future presence");
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    let (_, diagnostics) = setup.run_sweep(true);
    assert!(old_dir.exists(), "{diagnostics:?}");
    assert!(presence.exists());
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
        json!({"agent_id":"child-a","agent_type":"Explore"}),
        "00000000000000000250",
    );
    assert!(old_dir.join("children.json").exists());
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    old_dir
}

// A binding's child set, and the invalid records a writer moved aside, go
// with their binding once it has aged out.
#[test]
fn an_old_binding_holding_a_child_set_and_moved_aside_records_is_pruned_whole() {
    let setup = Setup::new();
    let old_dir = aged_binding_with_a_child_set(&setup);
    for name in ["children.json", "lifecycle.json", "children-lifecycle.json"] {
        fs::write(
            old_dir.join(format!(
                ".{name}.invalid.00000000-0000-4000-8000-000000000001"
            )),
            b"{not json",
        )
        .expect("moved-aside record");
    }
    let (_, diagnostics) = setup.run_sweep(true);
    assert!(!old_dir.exists(), "{diagnostics:?}");
}

// The lead's prompt record, and one a writer moved aside, go with their
// binding once it has aged out.
#[test]
fn an_old_binding_holding_a_prompt_record_is_pruned_whole() {
    let setup = Setup::new();
    let old_dir = aged_binding_with_a_child_set(&setup);
    let binding = read_json(&old_dir.join("binding.json"));
    let reference = json!({
        "observation_id": "00000000-0000-4000-8000-000000000002",
        "observed_mono_ns": "00000000000000000250",
        "written_at_unix_ns": "00000000000000000001",
    });
    fs::write(
        old_dir.join("prompts.json"),
        serde_json::to_vec(&json!({
            "kind": "lead_prompts",
            "schema": 3,
            "address": binding["address"],
            "launch_id": binding["launch_id"],
            "binding_id": binding["binding_id"],
            "latest": reference,
            "answers": [],
        }))
        .expect("prompts JSON"),
    )
    .expect("prompt record");
    fs::write(
        old_dir.join(".prompts.json.invalid.00000000-0000-4000-8000-000000000001"),
        b"{not json",
    )
    .expect("moved-aside prompt record");
    let (_, diagnostics) = setup.run_sweep(true);
    assert!(!old_dir.exists(), "{diagnostics:?}");
}

// A child set a later writer wrote may be one a newer version still needs,
// so the binding holding it is kept however old.
#[test]
fn an_old_binding_holding_a_newer_child_set_is_kept() {
    let setup = Setup::new();
    let old_dir = aged_binding_with_a_child_set(&setup);
    let path = old_dir.join("children.json");
    let mut set = read_json(&path);
    set["schema"] = json!(999);
    fs::write(&path, serde_json::to_vec(&set).expect("future JSON")).expect("write future set");
    let (_, diagnostics) = setup.run_sweep(true);
    assert!(path.exists(), "{diagnostics:?}");
}

/// Binds session-a and records one tool call of one of its sub-agents, which
/// the writer keeps in the binding's `children-lifecycle.json`. Returns that
/// file's path.
fn bound_with_child_lifecycle_evidence(setup: &Setup) -> PathBuf {
    setup.claim_and_bind();
    setup.provider_event(
        "PreToolUse",
        "session-a",
        json!({"tool_name":"Bash","agent_id":"child-a","agent_type":"Explore"}),
        "00000000000000000250",
    );
    let path = setup.binding_dir().join("children-lifecycle.json");
    assert!(path.exists());
    path
}

// Children's lifecycle evidence goes with its binding once the binding has
// aged out, and doctor does not call it unknown on the way.
#[test]
fn an_old_binding_holding_childrens_lifecycle_evidence_is_pruned_whole() {
    let setup = Setup::new();
    let path = bound_with_child_lifecycle_evidence(&setup);
    let old_dir = setup.binding_dir();
    setup.end_session_a(1);
    setup.start_session("session-b", "resume", "00000000000000000400");
    let relative = json!(path.strip_prefix(setup.root()).unwrap().to_str().unwrap());
    let (_, doctor) = setup.doctor();
    assert!(
        !doctor
            .iter()
            .any(|item| item.context.get("path") == Some(&relative)),
        "doctor names {relative}: {doctor:?}"
    );
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    let (_, diagnostics) = setup.run_sweep(true);
    assert!(!old_dir.exists(), "{diagnostics:?}");
}

// The children's evidence is checked as a lifecycle record: a lead
// observation in it is an invalid record, not an unknown file.
#[test]
fn doctor_reports_a_lead_observation_among_the_childrens_evidence() {
    let setup = Setup::new();
    let path = bound_with_child_lifecycle_evidence(&setup);
    let mut snapshot = read_json(&path);
    snapshot["pools"]["general"]["observations"][0]["actor"] = json!({"kind":"lead"});
    fs::write(&path, serde_json::to_vec(&snapshot).expect("JSON")).expect("rewrite");
    let relative = json!(path.strip_prefix(setup.root()).unwrap().to_str().unwrap());
    let (_, diagnostics) = setup.doctor();
    assert!(
        diagnostics
            .iter()
            .any(|item| item.code == DiagnosticCode::RecordInvalid
                && item.message == "state record is invalid"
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
    let before: Vec<Vec<u8>> = per_child
        .iter()
        .map(|path| fs::read(path).expect("per-child record"))
        .collect();
    setup.clock.set_unix(RETENTION_AGE_NS as u64 + 2);
    let (result, _) = setup.run_sweep(true);
    for (path, bytes) in per_child.iter().zip(&before) {
        assert_eq!(
            &fs::read(path).expect("per-child record"),
            bytes,
            "{}",
            path.display()
        );
    }
    let binding_dir = setup.binding_dir();
    let current_id = binding_dir.file_name().unwrap().to_str().unwrap();
    let kinds: Vec<&Value> = result
        .details
        .iter()
        .filter(|detail| detail["binding_id"] == current_id)
        .map(|detail| &detail["kind"])
        .collect();
    assert_eq!(kinds, [&json!("absence")], "{:?}", result.details);
}

#[test]
fn a_session_resumed_in_a_new_pane_conflicts_only_while_both_panes_live() {
    let setup = Setup::bound();
    let root = setup.root();
    let address = setup.address();
    let mut resumed = address.clone();
    resumed.pane_id = "99".to_owned();
    let launch_id = "00000000-0000-4000-8000-000000000702";
    write_resumed_binding(&root, &resumed, launch_id, "session-a");

    setup.panes.set(vec![
        pane_row("42", "/dev/ttys888"),
        pane_row("99", "/dev/ttys889"),
    ]);
    let (rows, diagnostics) =
        read_bindings_with_ports(&root, Some(&setup.panes), Some(&setup.processes))
            .expect("bindings with both panes live");
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row.binding_health == BindingHealth::Conflicted)
    );
    let conflict = diagnostics
        .iter()
        .find(|item| item.code == DiagnosticCode::BindingConflict)
        .expect("conflict diagnostic");
    // The diagnostic names the session and every address that holds it, so
    // a reader that dropped `binding_health` can still find the rows.
    assert_eq!(conflict.context["provider"], "claude");
    assert_eq!(conflict.context["provider_session_id"], "session-a");
    assert_eq!(conflict.context["addresses"], json!([address, resumed]));

    // The old pane is gone. One live claim remains, so it is not a conflict.
    setup.panes.set(vec![pane_row("42", "/dev/ttys888")]);
    setup.processes.set(Presence::Absent);
    let (rows, diagnostics) =
        read_bindings_with_ports(&root, Some(&setup.panes), Some(&setup.processes))
            .expect("bindings after the old pane is gone");
    assert_eq!(rows.len(), 2);
    let gone = rows
        .iter()
        .find(|row| row.address.pane_id == "99")
        .expect("resumed pane row");
    assert_eq!(gone.pane_presence, PanePresence::VerifiedAbsent);
    let live = rows
        .iter()
        .find(|row| row.address.pane_id == "42")
        .expect("live pane row");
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
    for name in ["42", "42.agents", "42.ack", "42.review"] {
        fs::write(root.join(name), "{}\n").expect("write top-level file");
    }
    let (preview, _) = setup.run_sweep(false);
    let (applied, _) = setup.run_sweep(true);
    for details in [&preview.details, &applied.details] {
        assert!(
            details
                .iter()
                .all(|detail| detail["kind"] != "projection_collection"),
            "{details:?}"
        );
    }
    for name in ["42", "42.agents", "42.ack", "42.review"] {
        assert!(root.join(name).exists(), "{name}");
    }
}

fn write_tab_order(root: &Path, window_id: u64, marker_ids: &[&str]) -> PathBuf {
    let ids: Vec<Value> = marker_ids.iter().map(|id| json!(id)).collect();
    let listed: Vec<Value> = if ids.is_empty() {
        Vec::new()
    } else {
        vec![json!({"marker_ids": ids, "number": 1, "text": "tab"})]
    };
    write_tab_order_tabs(root, window_id, listed)
}

fn write_tab_order_tabs(root: &Path, window_id: u64, listed: Vec<Value>) -> PathBuf {
    let tabs = root.join("tabs");
    fs::create_dir_all(&tabs).expect("create tabs directory");
    let path = tabs.join(format!("{window_id}.json"));
    fs::write(
        &path,
        serde_json::to_vec(&json!({
            "published_at_ms": 1, "schema": 1, "tabs": listed, "window_id": window_id
        }))
        .expect("tab order JSON"),
    )
    .expect("write tab order");
    path
}

fn write_sourced_tab_order(root: &Path, socket: &str, window_id: u64) -> PathBuf {
    let source =
        serde_json::to_value(wezterm_attention::query::read_tab_source(socket).unwrap()).unwrap();
    fs::create_dir_all(root.join("tabs")).unwrap();
    let file = root.join("tabs").join(format!(
        "{}-{window_id}.json",
        source["incarnation_id"].as_str().unwrap()
    ));
    fs::write(&file, serde_json::to_vec(&json!({"schema":2,"window_id":window_id,"published_at_ms":7,"source":source,"tabs":[{"number":11,"text":"drawn order","marker_ids":["42"]}]})).unwrap()).unwrap();
    file
}

struct WindowLister<F>(F);
impl<F> wezterm_attention::wezterm::GuiWindowLister for WindowLister<F>
where
    F: Fn(&str) -> wezterm_attention::protocol::Result<std::collections::BTreeSet<u64>>
        + Send
        + Sync,
{
    fn list_windows(
        &self,
        socket: &str,
    ) -> wezterm_attention::protocol::Result<std::collections::BTreeSet<u64>> {
        (self.0)(socket)
    }
}

#[test]
fn window_checks_share_exact_source_inventory_and_keep_legacy_unknown() {
    use wezterm_attention::query::{WindowCheck, WindowCheckReason, read_checked_tab_publications};
    let setup = Setup::new();
    let root = state_root(&setup.env).unwrap();
    let socket = &setup.env["WEZTERM_UNIX_SOCKET"];
    let first = write_sourced_tab_order(&root, socket, 0);
    let before = fs::read(&first).unwrap();
    write_sourced_tab_order(&root, socket, 1);
    write_tab_order(&root, 0, &["42"]);
    let calls = AtomicU64::new(0);
    let lister = WindowLister(|selected: &str| {
        calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            selected,
            fs::canonicalize(socket).unwrap().to_str().unwrap()
        );
        Ok(std::collections::BTreeSet::from([0]))
    });
    let (windows, diagnostics) =
        read_checked_tab_publications(&root, &lister, &setup.clock).unwrap();
    assert!(diagnostics.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(windows.len(), 3);
    assert!(matches!(
        windows[0].window_check,
        WindowCheck::Unavailable {
            reason: WindowCheckReason::SourceUnrecorded,
            ..
        }
    ));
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
    read_checked_tab_publications(&root, &lister, &setup.clock).unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the next invocation takes new evidence"
    );
}

#[test]
fn failed_window_inventory_never_means_absence_or_hides_another_source() {
    use wezterm_attention::query::{WindowCheck, WindowCheckReason, read_checked_tab_publications};
    let setup = Setup::new();
    let root = state_root(&setup.env).unwrap();
    let socket = &setup.env["WEZTERM_UNIX_SOCKET"];
    let other = setup._scratch.0.join("other.sock");
    let _other_listener = UnixListener::bind(&other).unwrap();
    write_sourced_tab_order(&root, socket, 0);
    write_sourced_tab_order(&root, socket, 1);
    write_sourced_tab_order(&root, other.to_str().unwrap(), 0);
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
        let calls = AtomicU64::new(0);
        let failing_socket = fs::canonicalize(socket).unwrap();
        let lister = WindowLister(|selected: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            if Path::new(selected) == failing_socket {
                Err(wezterm_attention::protocol::AttentionError::new(
                    code,
                    "synthetic inventory failure",
                ))
            } else {
                Ok(std::collections::BTreeSet::from([0]))
            }
        });
        let (windows, diagnostics) =
            read_checked_tab_publications(&root, &lister, &setup.clock).unwrap();
        assert!(diagnostics.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "failure is cached too");
        assert_eq!(
            windows
                .iter()
                .filter(|w| matches!(w.window_check, WindowCheck::Present { .. }))
                .count(),
            1
        );
        assert_eq!(windows.iter().filter(|w| matches!(w.window_check, WindowCheck::Unavailable { reason:r, .. } if r == reason)).count(),2);
    }
}

#[test]
fn window_check_rejects_source_replacement_before_and_during_listing() {
    use wezterm_attention::query::{WindowCheck, WindowCheckReason, read_checked_tab_publications};
    for replace_during in [false, true] {
        let setup = Setup::new();
        let root = state_root(&setup.env).unwrap();
        let socket = &setup.env["WEZTERM_UNIX_SOCKET"];
        write_sourced_tab_order(&root, socket, 0);
        let replacement = Mutex::new(None);
        if !replace_during {
            fs::remove_file(socket).unwrap();
            *replacement.lock().unwrap() = Some(UnixListener::bind(socket).unwrap());
        }
        let calls = AtomicU64::new(0);
        let lister = WindowLister(|selected: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            fs::remove_file(selected).unwrap();
            *replacement.lock().unwrap() = Some(UnixListener::bind(selected).unwrap());
            Ok(std::collections::BTreeSet::from([0]))
        });
        let (windows, diagnostics) =
            read_checked_tab_publications(&root, &lister, &setup.clock).unwrap();
        assert!(diagnostics.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), u64::from(replace_during));
        assert!(matches!(
            windows[0].window_check,
            WindowCheck::Unavailable {
                reason: WindowCheckReason::SourceChanged,
                ..
            }
        ));
    }
}

#[test]
fn window_inventory_parser_rejects_any_invalid_identity_instead_of_partial_success() {
    use wezterm_attention::wezterm::parse_gui_window_ids;
    assert!(parse_gui_window_ids(b"[]").unwrap().is_empty());
    assert_eq!(parse_gui_window_ids(br#"[{"pane_id":1,"window_id":0,"ignored":true},{"pane_id":"2","window_id":0},{"pane_id":3,"window_id":7}]"#).unwrap(),std::collections::BTreeSet::from([0,7]));
    for row in [
        json!({"pane_id":"01","window_id":0}),
        json!({"pane_id":"bad","window_id":0}),
        json!({"pane_id":2}),
        json!({"window_id":0}),
        json!({"pane_id":2,"window_id":-1}),
        json!({"pane_id":2,"window_id":"0"}),
        json!({"pane_id":1,"window_id":7}),
    ] {
        let input = serde_json::to_vec(&json!([{"pane_id":1,"window_id":0},row])).unwrap();
        assert!(parse_gui_window_ids(&input).is_err(), "{row}");
    }
    for bytes in [b"{}".as_slice(), b"[", b"null"] {
        assert!(parse_gui_window_ids(bytes).is_err());
    }
    let oversized = vec![
        b' ';
        wezterm_attention::protocol::manifest()
            .unwrap()
            .limits
            .max_json_bytes
            + 1
    ];
    assert!(parse_gui_window_ids(&oversized).is_err());
}

#[test]
fn sweep_uses_validated_tab_publication_path() {
    let setup = Setup::new();
    let root = state_root(&setup.env).unwrap();
    fs::create_dir_all(root.join("tabs")).unwrap();
    let source = serde_json::to_value(
        wezterm_attention::query::read_tab_source(&setup.env["WEZTERM_UNIX_SOCKET"]).unwrap(),
    )
    .unwrap();
    let relative = format!("tabs/{}-7.json", source["incarnation_id"].as_str().unwrap());
    let file = root.join(&relative);
    fs::write(
        &file,
        serde_json::to_vec(
            &json!({"schema":2,"window_id":7,"published_at_ms":1,"source":source,"tabs":[]}),
        )
        .unwrap(),
    )
    .unwrap();
    let legacy = write_tab_order(&root, 7, &["17"]);
    let (preview, _) = setup.run_sweep(false);
    assert!(
        preview
            .details
            .iter()
            .any(|row| row["path"] == relative && row["action"] == "collect")
    );
    assert!(file.exists() && legacy.exists());
    let (applied, _) = setup.run_sweep(true);
    assert!(
        applied
            .details
            .iter()
            .any(|row| row["path"] == relative && row["action"] == "collected")
    );
    assert!(!file.exists() && legacy.exists());
}

fn tab_order_detail(details: &[Value], window_id: u64) -> &Value {
    details
        .iter()
        .find(|detail| detail["kind"] == "tab_order_collection" && detail["window_id"] == window_id)
        .unwrap_or_else(|| panic!("no tab order detail for window {window_id}"))
}

#[test]
fn sweep_collects_a_tab_order_only_when_every_pane_it_names_is_verified_absent() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let root = setup.root();
    let address = setup.address();
    let v2 = |pane: &str| format!("v2:{}:{}:{pane}", address.realm_id, address.incarnation_id);

    // Pane 42 is in the mux listing; 43 and 44 are not, and the process probe
    // says they are gone.
    let live = write_tab_order(&root, 7, &[&v2("42"), &v2("43")]);
    let dead = write_tab_order(&root, 8, &[&v2("43"), &v2("44")]);
    let unclaimed = write_tab_order(&root, 9, &["17"]);
    let empty = write_tab_order(&root, 10, &[]);

    let (preview, _) = setup.run_sweep(false);
    assert_eq!(tab_order_detail(&preview.details, 7)["action"], "keep");
    assert_eq!(tab_order_detail(&preview.details, 7)["reason"], "present");
    assert_eq!(tab_order_detail(&preview.details, 8)["action"], "collect");
    assert_eq!(tab_order_detail(&preview.details, 8)["path"], "tabs/8.json");
    assert_eq!(
        tab_order_detail(&preview.details, 9)["reason"],
        "no_address"
    );
    // A window with no tabs has closed; an empty order is the bar's last draw.
    assert_eq!(tab_order_detail(&preview.details, 10)["action"], "collect");
    assert!(
        live.exists() && dead.exists() && unclaimed.exists() && empty.exists(),
        "a preview writes nothing"
    );

    let (applied, _) = setup.run_sweep(true);
    assert_eq!(tab_order_detail(&applied.details, 8)["action"], "collected");
    assert_eq!(
        tab_order_detail(&applied.details, 10)["action"],
        "collected"
    );
    assert!(
        !dead.exists() && !empty.exists(),
        "the dead windows' orders are collected"
    );
    assert!(live.exists() && unclaimed.exists(), "everything else stays");
}

#[test]
fn sweep_keeps_a_tab_order_whose_tabs_name_no_pane() {
    let setup = Setup::new();
    let root = setup.root();
    // A window holding only remote-domain panes that publish no id draws its
    // tabs with empty pane lists; nothing in the file can show it closed.
    let unnamed = write_tab_order_tabs(
        &root,
        11,
        vec![json!({"marker_ids": [], "number": 1, "text": "remote"})],
    );

    let (applied, _) = setup.run_sweep(true);
    let detail = tab_order_detail(&applied.details, 11);
    assert_eq!(detail["action"], "keep");
    assert_eq!(detail["reason"], "no_pane_named");
    assert!(unnamed.exists());
}

#[test]
fn sweep_keeps_a_tab_order_whose_panes_could_not_be_probed() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Unavailable);
    let root = setup.root();
    let address = setup.address();
    let unknown = write_tab_order(
        &root,
        11,
        &[&format!(
            "v2:{}:{}:43",
            address.realm_id, address.incarnation_id
        )],
    );
    let (applied, _) = setup.run_sweep(true);
    assert_eq!(tab_order_detail(&applied.details, 11)["action"], "keep");
    assert_eq!(
        tab_order_detail(&applied.details, 11)["reason"],
        "unavailable"
    );
    assert!(unknown.exists());
}

/// A tab order can outlive the records of the server it names, as when a
/// server's incarnation records are removed by hand. There is no socket to
/// ask, so the file is kept, but no probe failed and no later sweep could
/// decide more, so the sweep stays complete.
#[test]
fn sweep_keeps_a_tab_order_naming_an_unrecorded_pane_without_calling_it_unprobed() {
    let setup = Setup::bound();
    let root = setup.root();
    let address = setup.address();
    let unrecorded_incarnation = format!("v2:{}:{}:7", address.realm_id, "b".repeat(64));
    let unrecorded_realm = format!("v2:{}:{}:7", "c".repeat(64), address.incarnation_id);
    let only_unrecorded = write_tab_order(&root, 9, &[&unrecorded_incarnation, &unrecorded_realm]);
    // Sorts before the listed pane, so it is looked at first.
    let before_present = format!("v2:{}:{}:7", address.realm_id, "0".repeat(64));
    let present = format!("v2:{}:{}:42", address.realm_id, address.incarnation_id);
    let with_present = write_tab_order(&root, 10, &[&before_present, &present]);
    for _ in 0..2 {
        let (applied, diagnostics) = setup.run_sweep(true);
        assert_eq!(tab_order_detail(&applied.details, 9)["action"], "keep");
        assert_eq!(
            tab_order_detail(&applied.details, 9)["reason"],
            "not_recorded"
        );
        assert_eq!(tab_order_detail(&applied.details, 10)["reason"], "present");
        assert!(
            diagnostics
                .iter()
                .all(|d| d.code != DiagnosticCode::ProbeUnavailable),
            "{diagnostics:?}"
        );
        assert_eq!(applied.failed_steps, 0);
    }
    assert!(only_unrecorded.exists() && with_present.exists());
}

#[test]
fn a_realm_filtered_sweep_leaves_tab_orders_alone() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let root = setup.root();
    let address = setup.address();
    let dead = write_tab_order(
        &root,
        12,
        &[&format!(
            "v2:{}:{}:43",
            address.realm_id, address.incarnation_id
        )],
    );
    let (result, _) = sweep(
        &root,
        Some(&address.realm_id),
        true,
        &setup.clock,
        &setup.panes,
        Some(&setup.processes),
    )
    .expect("sweep");
    assert!(
        result
            .details
            .iter()
            .all(|detail| detail["kind"] != "tab_order_collection")
    );
    assert!(dead.exists());
}

#[test]
fn an_empty_state_root_answers_completely() {
    let setup = Setup::new();
    fs::create_dir_all(setup.root()).expect("create state root");
    let (result, diagnostics) = setup.run_sweep(false);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(result.details.is_empty());
}

#[test]
fn a_present_row_from_an_incomplete_bindings_answer_inspects_completely() {
    let setup = Setup::bound();
    let root = setup.root();
    let address = setup.address();
    let launch_id = setup.env["WEZTERM_ATTENTION_LAUNCH_ID"].clone();
    let other_id = "d".repeat(64);
    let other_dir = launch_dir(&root, &address, &launch_id)
        .join("bindings")
        .join(&other_id);
    fs::create_dir_all(&other_dir).expect("create extra binding");
    atomic_replace(
        &other_dir.join("binding.json"),
        &json!({
            "kind":"binding","schema":3,"address":address,"launch_id":launch_id,
            "binding_id":other_id,"event_id":"00000000-0000-4000-8000-000000000702",
            "provider":"claude","provider_session_id":"session-b",
            "start_source":"startup","observed_mono_ns":"00000000000000000702",
            "written_at_unix_ns":"00000000001000000000","writer_version":"1.0.0"
        }),
    )
    .expect("write extra binding");
    let bindings = setup
        .command()
        .args(["bindings", "--json", "--limit", "1"])
        .output()
        .expect("run bindings");
    let envelope: Value = serde_json::from_slice(&bindings.stdout).expect("bindings JSON");
    assert_eq!(envelope["complete"], false);
    assert_eq!(envelope["result"]["truncated"], true);
    let (rows, _) =
        read_bindings_with_ports(&root, Some(&setup.panes), Some(&setup.processes)).expect("rows");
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
    assert_eq!(
        facts.pane_presence,
        wezterm_attention::query::PanePresence::Present
    );
}

#[path = "maintenance_spec/tab_orders.rs"]
mod tab_orders;

#[path = "maintenance_spec/row_agreement.rs"]
mod row_agreement;

#[path = "maintenance_spec/unreadable_state.rs"]
mod unreadable_state;

#[path = "maintenance_spec/missing_root.rs"]
mod missing_root;

#[path = "maintenance_spec/diagnostic_context.rs"]
mod diagnostic_context;

#[path = "maintenance_spec/realm_filters.rs"]
mod realm_filters;

#[path = "maintenance_spec/doctor_probes.rs"]
mod doctor_probes;

#[path = "maintenance_spec/lock_scope.rs"]
mod lock_scope;

#[path = "maintenance_spec/pane_retention.rs"]
mod pane_retention;

#[path = "maintenance_spec/binding_retention.rs"]
mod binding_retention;

#[path = "maintenance_spec/destructive_guards.rs"]
mod destructive_guards;

#[path = "maintenance_spec/recorded_servers.rs"]
mod recorded_servers;

#[path = "maintenance_spec/reboot_ends.rs"]
mod reboot_ends;

#[path = "maintenance_spec/session_index.rs"]
mod session_index;
