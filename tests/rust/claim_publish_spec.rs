#[path = "support/executables.rs"]
mod executables;
#[path = "support/pty.rs"]
mod pty;
#[path = "support/trusted_scratch.rs"]
mod trusted_scratch;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use pty::open_pty;
use serde_json::{Value, json};
use trusted_scratch::TrustedScratch;
use uuid::Uuid;
use wezterm_attention::{
    ApplyResult, PublicationExclusions, PublishReport, claim_launch,
    identity::{PaneAddress, length_prefixed_digest, pane_address},
    protocol::{
        AttentionError, DiagnosticCode, EMBEDDED_MANIFEST, Result, manifest, parse_manifest,
        parse_record_value, parse_wire_value,
    },
    publish_realm,
    query::{
        BindingHealth, PanePresence, ReaderConfidence, read_bindings, read_bindings_with_ports,
    },
    records::{
        RecordIdentity, RecordRead, atomic_replace, ends_binding, launch_dir, pane_dir,
        read_record_typed, state_root, with_lock,
    },
    wezterm::{
        Clock, PaneLister, PaneRow, Presence, ProcessListing, ProcessProbe, RuntimePorts,
        SystemProcessInspector, SystemProcessProbe, SystemTtyWriter, TtyWriter, parse_pane_rows,
        publication_bytes, resolve_wezterm_executable, tty_path_from_fd,
    },
};

type Env = BTreeMap<String, String>;

const INITIAL_CLOCK: TestClock<'static> = TestClock::fixed("00000000000000000100");
const INITIAL_LAUNCH: &str = "00000000-0000-4000-8000-000000000101";
const NEWER_LAUNCH: &str = "00000000-0000-4000-8000-0000000009b2";
const FAKE_TTY_PATH: &str = "/dev/ttys999";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = PathBuf::from("/tmp").join(format!("wa-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&path).expect("create scratch");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Pty(Option<libc::c_int>, Option<libc::c_int>);

impl Pty {
    fn open() -> Self {
        let (master, slave) = open_pty();
        Self(Some(master), Some(slave))
    }

    fn slave(&self) -> libc::c_int {
        self.1.expect("slave fd")
    }

    fn path(&self) -> String {
        tty_path_from_fd(self.slave()).expect("tty path")
    }

    fn dup_slave(&self) -> fs::File {
        unsafe { fs::File::from_raw_fd(libc::dup(self.slave())) }
    }

    fn take_master(&mut self) -> fs::File {
        unsafe { fs::File::from_raw_fd(self.0.take().expect("master fd")) }
    }

    fn take_slave(&mut self) -> fs::File {
        unsafe { fs::File::from_raw_fd(self.1.take().expect("slave fd")) }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        for fd in [self.0.take(), self.1.take()].into_iter().flatten() {
            unsafe { libc::close(fd) };
        }
    }
}

struct TestClock<'a>(&'static str, Option<(&'a Barrier, &'a Barrier)>);

impl<'a> TestClock<'a> {
    const fn fixed(ns: &'static str) -> Self {
        Self(ns, None)
    }

    const fn blocking(ns: &'static str, entered: &'a Barrier, release: &'a Barrier) -> Self {
        Self(ns, Some((entered, release)))
    }
}

impl Clock for TestClock<'_> {
    fn monotonic_ns20(&self) -> Result<String> {
        if let Some((entered, release)) = self.1 {
            entered.wait();
            release.wait();
        }
        Ok(self.0.to_owned())
    }

    fn unix_ns20(&self) -> Result<String> {
        Ok("00000000001000000000".to_owned())
    }
}

fn pane_row(id: &str, tty: Option<&str>) -> PaneRow {
    PaneRow {
        pane_id: id.into(),
        tty_name: tty.map(str::to_owned),
    }
}

fn replace_socket(socket: &Path) -> UnixListener {
    fs::remove_file(socket).expect("remove old socket");
    UnixListener::bind(socket).expect("bind replacement socket")
}

#[derive(Default)]
struct StubPanes {
    rows: Option<Vec<PaneRow>>,
    calls: AtomicUsize,
    replace: Option<(PathBuf, Mutex<Option<UnixListener>>)>,
}

impl StubPanes {
    fn rows(rows: Vec<PaneRow>) -> Self {
        Self {
            rows: Some(rows),
            ..Self::default()
        }
    }

    fn this_pane() -> Self {
        Self::rows(vec![pane_row("42", Some(FAKE_TTY_PATH))])
    }

    fn replacing(socket: PathBuf, rows: Vec<PaneRow>) -> Self {
        Self {
            replace: Some((socket, Mutex::default())),
            ..Self::rows(rows)
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PaneLister for StubPanes {
    fn list(&self, _socket: &str) -> Result<Vec<PaneRow>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some((socket, slot)) = &self.replace {
            *slot.lock().unwrap() = Some(replace_socket(socket));
        }
        let err = || AttentionError::new(DiagnosticCode::RealmUnavailable, "test listing failure");
        self.rows.clone().ok_or_else(err)
    }
}

enum TtyMode {
    Record,
    Fail,
    /// Replaces the socket during `fingerprint` so publication must reject before any tty write.
    Rebirth(PathBuf, Mutex<Option<UnixListener>>),
    /// Blocks the first tty write until released, recording every write in landing order.
    Hold(
        AtomicBool,
        Mutex<mpsc::Sender<()>>,
        Mutex<mpsc::Receiver<()>>,
    ),
}

struct StubTty {
    path: String,
    writes: Mutex<Vec<Vec<u8>>>,
    mode: TtyMode,
}

impl StubTty {
    fn with_mode(mode: TtyMode) -> Self {
        Self {
            path: FAKE_TTY_PATH.into(),
            writes: Mutex::default(),
            mode,
        }
    }

    fn new() -> Self {
        Self::with_mode(TtyMode::Record)
    }

    fn failing() -> Self {
        Self::with_mode(TtyMode::Fail)
    }

    fn rebirth(socket: PathBuf) -> Self {
        Self::with_mode(TtyMode::Rebirth(socket, Mutex::default()))
    }

    fn held(entered: mpsc::Sender<()>, release: mpsc::Receiver<()>) -> Self {
        let mode = TtyMode::Hold(
            AtomicBool::new(true),
            Mutex::new(entered),
            Mutex::new(release),
        );
        Self::with_mode(mode)
    }

    fn write_count(&self) -> usize {
        self.writes.lock().unwrap().len()
    }

    fn into_writes(self) -> Vec<Vec<u8>> {
        self.writes.into_inner().unwrap()
    }
}

impl TtyWriter for StubTty {
    fn current_path(&self) -> Result<String> {
        Ok(self.path.clone())
    }

    fn fingerprint(&self, _path: &str) -> Result<String> {
        match &self.mode {
            TtyMode::Rebirth(socket, slot) => {
                *slot.lock().unwrap() = Some(replace_socket(socket));
                Ok("e".repeat(64))
            }
            TtyMode::Record | TtyMode::Fail | TtyMode::Hold(..) => Ok("f".repeat(64)),
        }
    }

    fn write(&self, _path: &str, data: &[u8], _fp: &str) -> Result<()> {
        match &self.mode {
            TtyMode::Record => {}
            TtyMode::Fail => {
                return Err(AttentionError::new(
                    DiagnosticCode::UnsafeTty,
                    "test failure",
                ));
            }
            TtyMode::Rebirth(..) => panic!("incarnation change must reject before tty write"),
            TtyMode::Hold(held, entered, release) => {
                if held.swap(false, Ordering::SeqCst) {
                    entered.lock().unwrap().send(()).unwrap();
                    let rx = release.lock().unwrap();
                    rx.recv_timeout(Duration::from_secs(5)).expect("release");
                }
            }
        }
        self.writes.lock().unwrap().push(data.to_vec());
        Ok(())
    }
}

struct Fixture {
    scratch: Scratch,
    _listener: UnixListener,
    env: Env,
}

impl Fixture {
    fn new() -> Self {
        let scratch = Scratch::new();
        let socket = scratch.0.join("mux.sock");
        let _listener = UnixListener::bind(&socket).expect("bind socket");
        let path_string = |path: &Path| path.to_string_lossy().into_owned();
        let mut env = Env::new();
        for (key, value) in [
            ("HOME", path_string(&scratch.0)),
            (
                "WEZTERM_ATTENTION_DIR",
                path_string(&scratch.0.join("state")),
            ),
            ("WEZTERM_UNIX_SOCKET", path_string(&socket)),
            ("WEZTERM_PANE", "42".into()),
            ("WEZTERM_ATTENTION_LAUNCH_ID", INITIAL_LAUNCH.into()),
        ] {
            env.insert(key.to_owned(), value);
        }
        Self {
            scratch,
            _listener,
            env,
        }
    }

    fn claimed() -> Self {
        let f = Self::new();
        f.claim(&INITIAL_CLOCK, &StubTty::new()).unwrap();
        f
    }

    fn without(mut self, key: &str) -> Self {
        self.env.remove(key);
        self
    }

    fn socket(&self) -> PathBuf {
        self.scratch.0.join("mux.sock")
    }

    fn address(&self) -> PaneAddress {
        pane_address(&self.env).unwrap().0
    }

    fn root(&self) -> PathBuf {
        state_root(&self.env).unwrap()
    }

    fn pane_dir(&self) -> PathBuf {
        pane_dir(&self.root(), &self.address())
    }

    fn claim_file(&self) -> PathBuf {
        self.pane_dir().join("claim.json")
    }

    fn launch_dir(&self) -> PathBuf {
        launch_dir(&self.root(), &self.address(), INITIAL_LAUNCH)
    }

    fn binding_dir(&self, id: &str) -> PathBuf {
        self.launch_dir().join("bindings").join(id)
    }

    fn write_binding(&self, id: &str) {
        self.write_binding_at(id, id);
    }

    fn write_binding_at(&self, file_id: &str, record_id: &str) {
        let record = json!({
            "kind": "binding",
            "schema": 3,
            "address": self.address(),
            "launch_id": INITIAL_LAUNCH,
            "binding_id": record_id,
            "event_id": "00000000-0000-4000-8000-000000000301",
            "provider": "claude",
            "provider_session_id": "session-42",
            "start_source": "startup",
            "observed_mono_ns": "00000000000000000300",
            "written_at_unix_ns": "00000000001000000000",
            "writer_version": "1.0.0",
        });
        atomic_replace(&self.binding_dir(file_id).join("binding.json"), &record).unwrap();
    }

    fn write_current(&self, id: &str) {
        let pointer = json!({
            "kind": "current_binding",
            "schema": 3,
            "address": self.address(),
            "launch_id": INITIAL_LAUNCH,
            "binding_id": id,
        });
        atomic_replace(&self.launch_dir().join("current-binding.json"), &pointer).unwrap();
    }

    fn claim(&self, clock: &dyn Clock, tty: &dyn TtyWriter) -> Result<ApplyResult> {
        claim_own_pane(&self.env, clock, tty)
    }

    fn claim_with(&self, tty: &dyn TtyWriter, panes: &dyn PaneLister) -> Result<ApplyResult> {
        claim_launch(&self.env, &ports(&INITIAL_CLOCK, tty, panes))
    }

    fn publish(
        &self,
        exclusions: Option<&PublicationExclusions>,
        tty: &dyn TtyWriter,
        panes: &dyn PaneLister,
    ) -> Result<PublishReport> {
        publish_socket(&self.env, exclusions, &ports(&INITIAL_CLOCK, tty, panes))
    }
}

fn ports<'a>(
    clock: &'a dyn Clock,
    tty: &'a dyn TtyWriter,
    panes: &'a dyn PaneLister,
) -> RuntimePorts<'a> {
    RuntimePorts {
        clock,
        tty,
        panes,
        processes: &SystemProcessInspector,
        followers: &wezterm_attention::wezterm::NoTurnFollowers,
    }
}

fn claim_own_pane(env: &Env, clock: &dyn Clock, tty: &dyn TtyWriter) -> Result<ApplyResult> {
    claim_launch(env, &ports(clock, tty, &StubPanes::this_pane()))
}

fn publish_socket(
    env: &Env,
    exclusions: Option<&PublicationExclusions>,
    runtime_ports: &RuntimePorts<'_>,
) -> Result<PublishReport> {
    publish_realm(&env["WEZTERM_UNIX_SOCKET"], exclusions, env, runtime_ports)
}

#[track_caller]
fn read_json(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("JSON {}: {e}", path.display()))
}

#[track_caller]
fn assert_json_subset(actual: &Value, expected: &Value) {
    if let (Some(a), Some(e)) = (actual.as_object(), expected.as_object()) {
        for (k, v) in e {
            let got = a.get(k).unwrap_or_else(|| panic!("missing {k:?}"));
            assert_json_subset(got, v);
        }
    } else if let (Some(a), Some(e)) = (actual.as_array(), expected.as_array()) {
        assert_eq!(a.len(), e.len(), "array len: {actual} vs {expected}");
        for (got, want) in a.iter().zip(e) {
            assert_json_subset(got, want);
        }
    } else {
        assert_eq!(actual, expected, "JSON mismatch");
    }
}

#[track_caller]
fn assert_err<T: std::fmt::Debug>(res: Result<T>, code: DiagnosticCode) {
    assert_err_for("check", res, code);
}

#[track_caller]
fn assert_err_for<T: std::fmt::Debug>(case: &str, res: Result<T>, code: DiagnosticCode) {
    assert_eq!(res.expect_err(case).diagnostic.code, code, "{case}");
}

#[track_caller]
fn assert_pending_unsafe(res: &ApplyResult) {
    assert_eq!(res.publication, "pending");
    let code = res.publication_diagnostic.as_ref().map(|d| d.code);
    assert_eq!(code, Some(DiagnosticCode::UnsafeTty));
}

#[track_caller]
fn assert_has_bytes(haystack: &[u8], needle: &[u8]) {
    assert!(haystack.windows(needle.len()).any(|w| w == needle));
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn file_mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn resolve_exe(
    path_env: Option<&Path>,
    executable_dir: Option<&Path>,
    executable: Option<&Path>,
    fallbacks: &[PathBuf],
) -> Result<PathBuf> {
    resolve_wezterm_executable(
        path_env.map(Path::as_os_str),
        executable_dir.map(Path::as_os_str),
        executable.map(Path::as_os_str),
        fallbacks,
    )
}

fn incarnation_manifest(root: &Path, addr: &PaneAddress) -> PathBuf {
    let rel = format!(
        "v2/realms/{}/incarnations/{}/incarnation.json",
        addr.realm_id, addr.incarnation_id
    );
    root.join(rel)
}

fn fill_tty_output_queue(fd: libc::c_int) -> usize {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert_ne!(flags, -1);
    assert_ne!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        -1
    );
    let block = [b'x'; 1024];
    let mut filled = 0_usize;
    loop {
        let n = unsafe { libc::write(fd, block.as_ptr().cast(), block.len()) };
        if n > 0 {
            filled += n as usize;
            assert!(filled <= 1024 * 1024, "pty output queue did not fill");
        } else if n == 0 {
            return filled;
        } else {
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
            return filled;
        }
    }
}

#[test]
fn realm_publication_rebirth_exclusions_and_missing_tty_skipping() {
    use DiagnosticCode::{IncarnationChanged, RecordInvalid, UnsafeTty};
    // Socket rebirth during tty fingerprinting rejects publication without writing.
    let f = Fixture::new();
    let r = f
        .publish(None, &StubTty::rebirth(f.socket()), &StubPanes::this_pane())
        .unwrap();
    assert_eq!(
        (r.published, r.diagnostics[0].code),
        (0, IncarnationChanged),
        "rebirth"
    );

    // Selective publication still refuses socket replacement when all rows are excluded.
    let f = Fixture::new();
    let excl = PublicationExclusions {
        incarnation_id: f.address().incarnation_id,
        pane_ids: ["42".to_owned()].into(),
    };
    let panes = StubPanes::replacing(f.socket(), vec![pane_row("42", None)]);
    let tty = StubTty::new();
    assert_err_for(
        "selective rebirth",
        f.publish(Some(&excl), &tty, &panes),
        IncarnationChanged,
    );
    assert_eq!(tty.write_count(), 0, "selective rebirth");

    // Invalid exclusion fields are refused before pane enumeration or tty writes.
    let f = Fixture::new();
    let (panes, tty, hex) = (StubPanes::this_pane(), StubTty::new(), "a".repeat(64));
    for (name, inc, id) in [
        ("bad inc", "wrong", "42"),
        ("bad pane", hex.as_str(), "042"),
    ] {
        let excl = PublicationExclusions {
            incarnation_id: inc.into(),
            pane_ids: [id.to_owned()].into(),
        };
        assert_err_for(name, f.publish(Some(&excl), &tty, &panes), RecordInvalid);
    }
    assert_eq!(
        (panes.calls(), tty.write_count()),
        (0, 0),
        "invalid exclusions"
    );

    // Missing tty on one pane skips only that pane.
    let f = Fixture::new();
    let tty = StubTty::new();
    f.claim(&INITIAL_CLOCK, &tty).unwrap();
    let panes = StubPanes::rows(vec![pane_row("42", Some(&tty.path)), pane_row("43", None)]);
    let r = f.publish(None, &tty, &panes).unwrap();
    assert_eq!(
        (r.attempted, r.published, r.launches_published, r.skipped),
        (2, 1, 1, 1),
        "skip missing tty"
    );
    assert_eq!(r.diagnostics[0].code, UnsafeTty, "skip missing tty");
}

#[test]
fn embedded_manifest_equals_protocol_file_byte_for_byte() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("protocol/v2.json");
    assert_eq!(
        EMBEDDED_MANIFEST.as_bytes(),
        fs::read_to_string(p).unwrap().as_bytes()
    );
}

#[test]
fn durable_record_writes_use_posix_fsync_instead_of_apple_fullfsync() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/records.rs");
    let src = fs::read_to_string(p).unwrap();
    assert!(src.contains("libc::fsync") && !src.contains(".sync_all()"));
}

#[test]
fn manifest_rejects_unknown_field_type_at_load() {
    let mut val: Value = serde_json::from_str(EMBEDDED_MANIFEST).unwrap();
    val["records"]["claim"]["types"]["kind"] = json!("unknown_type");
    let res = parse_manifest(&serde_json::to_string(&val).unwrap());
    assert_err(res, DiagnosticCode::IntegrationVersionMismatch);
}

fn assign_path(mut cur: &mut Value, dotted: &str, rep: Value) {
    let (head, tail) = dotted.rsplit_once('.').unwrap_or(("", dotted));
    for p in head.split('.').filter(|p| !p.is_empty()) {
        if !cur.get(p).is_some_and(Value::is_object) {
            cur[p] = json!({});
        }
        cur = &mut cur[p];
    }
    cur[tail] = rep;
}

fn remove_path(mut cur: &mut Value, dotted: &str) {
    let (head, tail) = dotted.rsplit_once('.').unwrap_or(("", dotted));
    for p in head.split('.').filter(|p| !p.is_empty()) {
        let Some(next) = cur.get_mut(p) else { return };
        cur = next;
    }
    if let Some(obj) = cur.as_object_mut() {
        obj.remove(tail);
    }
}

fn case_value(case: &Value, fixture: &Value) -> Value {
    let mut val = if let Some(raw) = case.get("raw").and_then(Value::as_str) {
        serde_json::from_str(raw).unwrap()
    } else if let Some(v) = case.get("value") {
        v.clone()
    } else if case["parser"] == "wire" {
        fixture["wire_sample"].clone()
    } else {
        fixture["record_samples"][case["sample"].as_str().unwrap()].clone()
    };
    if let Some(patches) = case.get("patch").and_then(Value::as_object) {
        for (p, r) in patches {
            assign_path(&mut val, p, r.clone());
        }
    }
    if let Some(patches) = case.get("repeat_patch").and_then(Value::as_object) {
        for (p, rep) in patches {
            let pre = rep.get("prefix").and_then(Value::as_str).unwrap_or("");
            let n = rep["count"].as_u64().unwrap() as usize;
            let s = rep["text"].as_str().unwrap().repeat(n);
            assign_path(&mut val, p, json!(format!("{pre}{s}")));
        }
    }
    if let Some(paths) = case.get("remove").and_then(Value::as_array) {
        for p in paths {
            remove_path(&mut val, p.as_str().unwrap());
        }
    }
    val
}

#[test]
fn shared_protocol_rows_match_the_independent_checker_verdicts() {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/v2/protocol-cases.json")).unwrap();
    let protocol = manifest().unwrap();
    for case in fixture["parse_cases"].as_array().unwrap() {
        let val = case_value(case, &fixture);
        let is_wire = matches!(case["parser"].as_str(), Some("wire" | "wire_json"));
        let actual = if is_wire {
            parse_wire_value(&val, protocol)
        } else {
            parse_record_value(&val, protocol)
        };
        let want = case["expected"].as_str().unwrap();
        assert_eq!(actual.as_str(), want, "case {}", case["id"]);
    }
    let patched = |sample: &str, patch: &Value| {
        let mut val = fixture["record_samples"][sample].clone();
        for (k, v) in patch.as_object().unwrap() {
            val[k] = v.clone();
        }
        val
    };
    let ends = fixture["ends_binding_cases"].as_array().unwrap();
    assert!(!ends.is_empty());
    for case in ends {
        let end = patched("binding_end", &case["end"]);
        let bind = patched("binding", &case["binding"]);
        assert_eq!(
            ends_binding(&end, &bind),
            case["expected"].as_bool().unwrap(),
            "case {}",
            case["id"]
        );
    }
    let scratch = Scratch::new();
    for entry in fixture["state_case"]["files"].as_array().unwrap() {
        let rel = entry["path"].as_str().unwrap();
        let val = &fixture["record_samples"][entry["sample"].as_str().unwrap()];
        let kind = val["kind"].as_str().unwrap();
        let id = RecordIdentity::from_state_path(&scratch.0, &scratch.0.join(rel), kind).unwrap();
        id.validate(val).unwrap();
    }
    let checker = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v2/check.py");
    let status = Command::new("python3").arg(checker).status().unwrap();
    assert!(status.success());
}

#[test]
fn identity_digest_recipes_match_python_known_answers() {
    let realm = wezterm_attention::protocol::sha256_hex(b"/tmp/attention-v2/socket");
    let d1 = length_prefixed_digest([realm.as_str(), "16777234", "1234567", "1788401900000000000"]);
    let d2 = length_prefixed_digest(["16777234", "1234567", "34816"]);
    let bid = wezterm_attention::lifecycle::binding_id(
        "claude",
        "session-42",
        "00000000-0000-4000-8000-000000000001",
    );
    assert_eq!(
        realm,
        "d1fcc834e451eb07ca08dbc16dce35932ba7a6e2477dd9f4bed2f797a4beea5e"
    );
    assert_eq!(
        d1,
        "5fc8f0a15e059c122d08065433bf566c5d15ab9c9b11c3781b6395d359c24fa5"
    );
    assert_eq!(
        d2,
        "25280626fae1c4f4948c0257f770a10ddfcef8571204ace40886b70090cfe1b5"
    );
    assert_eq!(
        bid,
        "db88df84885f12868b6bb1ee44b9886b085fd5d526a8ad7e4e99ba58903cf4c9"
    );
}

#[test]
fn an_unreadable_record_is_diagnosed_as_a_failed_probe_not_as_invalid_bytes() {
    // `record_invalid` means bytes were read and failed to parse; an unreadable file had no
    // bytes read, so `RecordRead::Unavailable` must travel with `probe_unavailable`.
    let scratch = Scratch::new();
    let path = scratch.0.join("claim.json");
    fs::write(&path, b"{}").unwrap();
    set_mode(&path, 0o000);
    let read = read_record_typed(&path, Some("claim"), &RecordIdentity::unscoped());
    set_mode(&path, 0o600);
    let RecordRead::Unavailable(err) = read else {
        panic!("expected unavailable")
    };
    assert_eq!(err.diagnostic.code, DiagnosticCode::ProbeUnavailable);
}

#[test]
fn pane_enumeration_parsing_matrix() {
    let num = br#"[{"pane_id":42,"tty_name":"/dev/ttys042"}]"#.as_slice();
    let null =
        br#"[{"pane_id":42,"tty_name":"/dev/ttys042"},{"pane_id":43,"tty_name":null}]"#.as_slice();
    let bad = br#"[{"pane_id":42,"tty_name":7}]"#.as_slice();
    for (name, raw, len) in [
        ("numeric id", num, Some(1)),
        ("null tty", null, Some(2)),
        ("bad tty", bad, None),
    ] {
        match len {
            Some(n) => {
                let rows = parse_pane_rows(raw).expect(name);
                assert_eq!((rows.len(), rows[0].pane_id.as_str()), (n, "42"), "{name}");
            }
            None => assert_err_for(name, parse_pane_rows(raw), DiagnosticCode::RecordInvalid),
        }
    }
}

#[test]
fn executable_resolution_matrix() {
    #[track_caller]
    fn check_ok(
        name: &str,
        p: Option<&Path>,
        d: Option<&Path>,
        e: Option<&Path>,
        fb: &[PathBuf],
        want: &Path,
    ) {
        assert_eq!(resolve_exe(p, d, e, fb).expect(name), want, "{name}");
    }
    #[track_caller]
    fn check_err(name: &str, p: Option<&Path>, d: Option<&Path>, e: Option<&Path>, fb: &[PathBuf]) {
        let res = resolve_exe(p, d, e, fb);
        assert_err_for(name, res, DiagnosticCode::RealmUnavailable);
    }
    let scratch = TrustedScratch::new();
    let exe = scratch.executable("wezterm", "exit 0");
    let fb = std::slice::from_ref(&exe);
    check_ok("explicit fallback", None, None, None, fb, &exe);

    // Fallback below a group-writable directory is rejected; private 0700 succeeds.
    let shared = scratch.0.join("shared");
    fs::create_dir(&shared).unwrap();
    let sub = trusted_scratch::write_script(&shared.join("wezterm"), "exit 0");
    set_mode(&shared, 0o700);
    let sfb = std::slice::from_ref(&sub);
    check_ok("0700 dir", None, None, None, sfb, &sub);
    set_mode(&shared, 0o770);
    check_err("0770 dir", None, None, None, &[sub]);

    // CLI beside a running mux server is used; the mux server itself never is.
    let srv = TrustedScratch::new();
    let server = srv.executable("wezterm-mux-server", "exit 0");
    let cli = srv.executable("wezterm", "exit 0");
    let empty = Scratch::new();
    let ep = Some(empty.0.as_path());
    check_ok("cli beside server", ep, None, Some(&server), &[], &cli);
    check_ok("cli in server dir", ep, Some(&srv.0), None, &[], &cli);
    fs::remove_file(&cli).unwrap();
    let srv_fb = std::slice::from_ref(&server);
    check_err("server never used", ep, Some(&srv.0), Some(&server), srv_fb);

    // Relative PATH entries are skipped; absolute ones resolve.
    let here = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let mut rel: PathBuf = here.components().skip(1).map(|_| "..").collect();
    rel.push(scratch.0.strip_prefix("/").unwrap());
    assert!(rel.is_relative() && rel.join("wezterm").exists());
    check_err("relative path", Some(&rel), None, None, &[]);
    check_ok("absolute path", Some(&scratch.0), None, None, &[], &exe);
}

#[test]
fn claim_is_private_durable_and_published() {
    let f = Fixture::new();
    let tty = StubTty::new();
    let res = f.claim(&INITIAL_CLOCK, &tty).unwrap();
    let addr = f.address();
    let root = f.root();
    let claim = f.claim_file();
    assert_eq!(res.disposition, "applied");
    assert_eq!(res.publication, "published");
    assert_eq!(res.launch_id, INITIAL_LAUNCH);
    let want = json!({"address": addr, "launch_id": INITIAL_LAUNCH});
    assert_json_subset(&read_json(&claim), &want);
    let realm = read_json(&root.join(format!("v2/realms/{}/realm.json", addr.realm_id)));
    assert_eq!(realm["realm_id"], addr.realm_id);
    let inc = read_json(&incarnation_manifest(&root, &addr));
    assert_eq!(inc["incarnation_id"], addr.incarnation_id);
    assert_eq!(file_mode(&claim), 0o600);
    assert_eq!(file_mode(&f.pane_dir().join("reviews")), 0o700);
    let writes = tty.into_writes();
    assert_eq!(writes.len(), 1);
    assert_has_bytes(&writes[0], b"WEZTERM_PANE");
    assert_has_bytes(&writes[0], b"WEZTERM_ATTENTION");
}

#[test]
fn claim_mint_pending_duplicate_and_rebirth_cases() {
    // Mints a UUID launch id when the shell provides none.
    let f = Fixture::new().without("WEZTERM_ATTENTION_LAUNCH_ID");
    let res = f.claim(&INITIAL_CLOCK, &StubTty::new()).unwrap();
    Uuid::parse_str(&res.launch_id).expect("minted UUID");
    assert_eq!(res.publication, "published", "mint launch id");

    // Committed claim reports pending when tty publication fails.
    let f = Fixture::new().without("WEZTERM_ATTENTION_LAUNCH_ID");
    let res = f.claim(&INITIAL_CLOCK, &StubTty::failing()).unwrap();
    assert_pending_unsafe(&res);
    let got_id = read_json(&f.claim_file())["launch_id"].clone();
    assert_eq!(got_id, res.launch_id, "pending claim");

    // Duplicate claim republishes without rewriting claim.json.
    let f = Fixture::new();
    let tty = StubTty::new();
    f.claim(&INITIAL_CLOCK, &tty).unwrap();
    let claim = f.claim_file();
    let bytes = fs::read(&claim).unwrap();
    let mtime = fs::metadata(&claim).unwrap().modified().unwrap();
    let clock = TestClock::fixed("00000000000000000200");
    let res = f.claim(&clock, &tty).unwrap();
    let after_mtime = fs::metadata(&claim).unwrap().modified().unwrap();
    assert_eq!(
        (res.disposition.as_str(), tty.write_count()),
        ("confirmed", 2),
        "duplicate claim"
    );
    assert_eq!(fs::read(&claim).unwrap(), bytes, "duplicate claim");
    assert_eq!(after_mtime, mtime, "duplicate claim");

    // Socket rebirth before commit is rejected without writing claim.json.
    let f = Fixture::new();
    let res = f.claim(&INITIAL_CLOCK, &StubTty::rebirth(f.socket()));
    assert_err_for("rebirth", res, DiagnosticCode::IncarnationChanged);
    assert!(!f.claim_file().exists(), "rebirth");
}

#[test]
fn delayed_older_claim_loses() {
    let f = Fixture::new();
    let mut older_env = f.env.clone();
    let mut newer_env = f.env.clone();
    let old_id = "00000000-0000-4000-8000-000000000102";
    let new_id = "00000000-0000-4000-8000-000000000103";
    older_env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), old_id.into());
    newer_env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), new_id.into());
    let tty = StubTty::new();
    let entered = Barrier::new(2);
    let release = Barrier::new(2);
    let older_clock = TestClock::blocking("00000000000000000150", &entered, &release);
    let newer_clock = TestClock::fixed("00000000000000000200");
    let res = thread::scope(|s| {
        let older = s.spawn(|| claim_own_pane(&older_env, &older_clock, &tty).unwrap());
        entered.wait();
        claim_own_pane(&newer_env, &newer_clock, &tty).unwrap();
        release.wait();
        older.join().unwrap()
    });
    assert_eq!(res.disposition, "ignored");
    assert_eq!(res.launch_id, new_id);
    assert_eq!(read_json(&f.claim_file())["launch_id"], new_id);
}

#[test]
fn equal_pane_numbers_in_two_sockets_have_distinct_addresses() {
    let f = Fixture::new();
    let second_socket = f.scratch.0.join("second.sock");
    let _second_listener = UnixListener::bind(&second_socket).unwrap();
    let mut env2 = f.env.clone();
    env2.insert(
        "WEZTERM_UNIX_SOCKET".into(),
        second_socket.to_string_lossy().into_owned(),
    );
    let first = f.address();
    let second = pane_address(&env2).unwrap().0;
    assert_eq!(first.pane_id, second.pane_id);
    assert_ne!(first.realm_id, second.realm_id);
    assert_ne!(first.incarnation_id, second.incarnation_id);
}

#[test]
fn an_environment_without_either_pane_variable_is_outside_a_pane() {
    let f = Fixture::new();
    for var in ["WEZTERM_UNIX_SOCKET", "WEZTERM_PANE"] {
        let mut outside = f.env.clone();
        outside.remove(var);
        let err = pane_address(&outside).expect_err(var);
        assert_eq!(err.diagnostic.code, DiagnosticCode::OutsidePane, "{var}");
        assert_eq!(err.diagnostic.message, format!("{var} is missing"));
    }
    // A pane id that is set, even to empty, is malformed rather than missing.
    for value in ["042", ""] {
        let mut bad = f.env.clone();
        bad.insert("WEZTERM_PANE".into(), value.into());
        assert_err(pane_address(&bad), DiagnosticCode::RecordInvalid);
    }
}

/// Outside a pane `mark`, `hooks publish` and `hooks event` say so, and
/// exit as they do for any other failure. `hooks claim` is not run here: it
/// checks its stdin first, and here stdin is a pipe.
#[test]
fn commands_run_outside_a_pane_report_outside_pane() {
    let scratch = Scratch::new();
    let state = scratch.0.join("state");
    let check = |args: &str, exit: i32| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_attention"));
        cmd.args(args.split_whitespace()).env_clear();
        cmd.env("HOME", &scratch.0)
            .env("WEZTERM_ATTENTION_DIR", &state);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.stderr(Stdio::piped()).spawn().unwrap();
        let body = br#"{"session_id":"outside","hook_event_name":"Stop"}"#;
        // `mark` and `hooks publish` never read stdin, so this write can meet a closed pipe.
        let _ = child.stdin.take().unwrap().write_all(body);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(exit), "{args}: {out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.starts_with("attention: outside_pane: WEZTERM_UNIX_SOCKET is missing\n"));
    };
    check("mark thinking", 1);
    check("hooks publish", 1);
    check("hooks event claude Stop", 0);
    check("hooks event claude Stop --strict", 1);
}

#[test]
fn lock_contention_is_bounded_and_diagnosed() {
    let scratch = Scratch::new();
    let path = Arc::new(scratch.0.join("contended.lock"));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let thread_path = Arc::clone(&path);
    let thread_entered = Arc::clone(&entered);
    let thread_release = Arc::clone(&release);
    let holder = thread::spawn(move || {
        with_lock(&thread_path, Duration::from_secs(1), || {
            thread_entered.wait();
            thread_release.wait();
            Ok(())
        })
        .unwrap();
    });
    entered.wait();
    let res = with_lock(&path, Duration::from_millis(25), || Ok(()));
    assert_err(res, DiagnosticCode::ProbeUnavailable);
    release.wait();
    holder.join().unwrap();
}

#[test]
fn opened_tty_descriptor_is_revalidated() {
    let first = Pty::open();
    let mut second = Pty::open();
    let expected = wezterm_attention::identity::tty_fingerprint(&first.path()).unwrap();
    let res = SystemTtyWriter::validate_opened(&second.take_slave(), &expected);
    assert_err(res, DiagnosticCode::UnsafeTty);
}

#[test]
fn real_disposable_pty_receives_osc_output() {
    let mut pty = Pty::open();
    let path = pty.path();
    let fp = SystemTtyWriter.fingerprint(&path).unwrap();
    let addr = PaneAddress {
        realm_id: "a".repeat(64),
        incarnation_id: "b".repeat(64),
        pane_id: "42".into(),
    };
    let bytes = publication_bytes(&addr, Some("00000000-0000-4000-8000-000000000001")).unwrap();
    SystemTtyWriter.write(&path, &bytes, &fp).unwrap();
    let mut got = vec![0; bytes.len()];
    pty.take_master().read_exact(&mut got).unwrap();
    assert_eq!(got, bytes);
}

#[test]
fn tty_input_guard_records_zero_stdin_bytes_during_a_real_claim() {
    let f = Fixture::new().without("WEZTERM_ATTENTION_LAUNCH_ID");
    let pty = Pty::open();
    let guard_out = f.scratch.0.join("tty-guard.json");
    let guard_py = std::env::var_os("WEZTERM_ATTENTION_TTY_INPUT_GUARD")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/python/tty_input_guard.py")
        });
    let python = executables::resolve("python3");
    let mut guard_cmd = Command::new(&python);
    guard_cmd.arg(guard_py).arg(&guard_out).env_clear();
    guard_cmd.env("PATH", executables::child_path(&[], &[&python]));
    guard_cmd
        .stdin(Stdio::from(pty.dup_slave()))
        .stdout(Stdio::null());
    let mut guard = guard_cmd.stderr(Stdio::null()).spawn().unwrap();
    thread::sleep(Duration::from_millis(200));

    let mut claim_cmd = Command::new(env!("CARGO_BIN_EXE_attention"));
    claim_cmd.args(["hooks", "claim"]).env_clear().envs(&f.env);
    let claim = claim_cmd
        .stdin(Stdio::from(pty.dup_slave()))
        .output()
        .unwrap();
    assert!(
        claim.status.success(),
        "{}",
        String::from_utf8_lossy(&claim.stderr)
    );
    let selected = String::from_utf8(claim.stdout).unwrap().trim().to_owned();
    Uuid::parse_str(&selected).expect("claim stdout is a UUID");
    assert_eq!(read_json(&f.claim_file())["launch_id"], selected);

    // Wait for parseable JSON, not file existence: `write_text` creates an empty file before writing.
    let deadline = Instant::now() + Duration::from_secs(10);
    let result: Value = loop {
        if let Ok(b) = fs::read(&guard_out)
            && let Ok(v) = serde_json::from_slice(&b)
        {
            break v;
        }
        assert!(Instant::now() < deadline, "tty input guard timed out");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(result["bytes"], 0);
    let _ = guard.kill();
    let _ = guard.wait();
}

#[test]
fn full_tty_output_queue_returns_a_pending_claim_within_the_deadline() {
    let f = Fixture::new();
    let pty = Pty::open();
    assert!(fill_tty_output_queue(pty.slave()) > 0);
    let panes = StubPanes::rows(vec![]);
    let started = Instant::now();
    let rt = ports(&INITIAL_CLOCK, &SystemTtyWriter, &panes);
    let res = wezterm_attention::claim_launch_at_tty(&f.env, &rt, &pty.path()).unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_pending_unsafe(&res);
}

#[test]
fn full_tty_output_queue_does_not_block_later_realm_panes() {
    let fixture = Fixture::new();
    let first = Pty::open();
    let mut second = Pty::open();
    assert!(fill_tty_output_queue(first.slave()) > 0);
    let rows = vec![
        pane_row("42", Some(&first.path())),
        pane_row("43", Some(&second.path())),
    ];
    let panes = StubPanes::rows(rows);
    let started = Instant::now();
    let report = fixture.publish(None, &SystemTtyWriter, &panes).unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(report.attempted, 2);
    assert_eq!(report.published, 1);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.diagnostics[0].code, DiagnosticCode::UnsafeTty);
    let mut buf = [0_u8; 4096];
    let n = second.take_master().read(&mut buf).unwrap();
    assert_has_bytes(&buf[..n], b"SetUserVar=WEZTERM_PANE");
}

#[test]
fn bindings_query_identity_foreign_presence_and_manifest_cases() {
    let (bid, other) = ("c".repeat(64), "d".repeat(64));

    // Claimed pane with no bindings returns empty rows and diagnostics.
    let f = Fixture::claimed();
    let (rows, diags) = read_bindings(&f.root()).unwrap();
    assert!(rows.is_empty() && diags.is_empty(), "claimed pane empty");

    // Returns all identity axes and diagnoses a binding filed under another id.
    let f = Fixture::claimed();
    f.write_binding(&bid);
    f.write_current(&bid);
    f.write_binding_at(&other, &bid);
    let (rows, diags) = read_bindings(&f.root()).unwrap();
    assert_eq!(rows.len(), 1, "identity axes");
    let r = &rows[0];
    assert_eq!(r.address, f.address(), "identity axes");
    assert_eq!(
        (
            r.launch_id.as_str(),
            &r.binding_id,
            r.provider_session_id.as_str(),
            r.current,
        ),
        (INITIAL_LAUNCH, &bid, "session-42", true),
        "identity axes"
    );
    let has_inv = diags
        .iter()
        .any(|d| d.code == DiagnosticCode::RecordInvalid);
    assert!(has_inv, "path mismatch diag");

    // Rejects foreign current-binding pointer, foreign end record, and mismatched claim pane.
    let f = Fixture::claimed();
    let (addr, foreign) = (f.address(), "00000000-0000-4000-8000-000000000999");
    f.write_binding(&bid);
    let ptr = json!({"kind": "current_binding", "schema": 3, "address": addr, "launch_id": foreign, "binding_id": bid});
    atomic_replace(&f.launch_dir().join("current-binding.json"), &ptr).unwrap();
    let end = json!({
        "kind": "binding_end", "schema": 3, "address": addr,
        "launch_id": foreign, "binding_id": "f".repeat(64), "reason": "session_end",
        "event_id": "00000000-0000-4000-8000-000000000998",
        "observed_mono_ns": "00000000000000000999", "written_at_unix_ns": "00000000001000000000",
    });
    atomic_replace(&f.binding_dir(&bid).join("end.json"), &end).unwrap();
    let mut claim = read_json(&f.claim_file());
    claim["address"]["pane_id"] = json!("99");
    atomic_replace(&f.claim_file(), &claim).unwrap();
    let (rows, diags) = read_bindings(&f.root()).unwrap();
    assert_eq!(rows.len(), 1, "foreign records");
    let r = &rows[0];
    assert_eq!(
        (r.binding_phase.as_str(), r.current, r.binding_health),
        ("active", false, BindingHealth::Invalid),
        "foreign records"
    );
    let inv = diags
        .iter()
        .filter(|d| d.code == DiagnosticCode::RecordInvalid);
    assert!(inv.count() >= 3, "foreign records");

    // Probes presence once per pane across multiple bindings on that pane.
    let f = Fixture::claimed();
    f.write_binding(&bid);
    f.write_binding(&other);
    let panes = StubPanes::this_pane();
    let (rows, _) = read_bindings_with_ports(&f.root(), Some(&panes), None).unwrap();
    assert_eq!((rows.len(), panes.calls()), (2, 1), "probe once per pane");
    let all_present = rows
        .iter()
        .all(|r| r.pane_presence == PanePresence::Present);
    assert!(all_present, "probe once per pane");

    // Missing incarnation manifest fails presence closed without listing panes.
    let f = Fixture::claimed();
    f.write_binding(&bid);
    f.write_current(&bid);
    fs::remove_file(incarnation_manifest(&f.root(), &f.address())).unwrap();
    let panes = StubPanes::this_pane();
    let (rows, _) = read_bindings_with_ports(&f.root(), Some(&panes), None).unwrap();
    assert_eq!(
        (
            rows[0].pane_presence,
            rows[0].reader_confidence,
            panes.calls()
        ),
        (PanePresence::Unavailable, ReaderConfidence::Unconfirmed, 0),
        "missing incarnation manifest"
    );
}

/// A child that lives until killed, with `WEZTERM_UNIX_SOCKET` and `WEZTERM_PANE`.
///
/// Uses this crate's own binary waiting on stdin rather than `/bin/sh`: macOS
/// withholds platform binaries' environments from every reader, `ps` included.
struct Waiting(std::process::Child);

impl Waiting {
    fn pane(provider: &str, sock: &str, pane: &str) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_attention"));
        cmd.args(["hooks", "event", provider, "Stop"]).env_clear();
        cmd.env("WEZTERM_UNIX_SOCKET", sock)
            .env("WEZTERM_PANE", pane);
        cmd.stdin(Stdio::piped()).stdout(Stdio::null());
        Self(cmd.stderr(Stdio::null()).spawn().unwrap())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Poll up to 2 s: a freshly spawned child may not have exec'd its own program yet.
#[track_caller]
fn assert_present(socket: &str, pane: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let p = SystemProcessProbe.presence(socket, pane);
        if p == Presence::Present {
            return;
        }
        assert!(Instant::now() < deadline, "expected Present, got {p:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// On macOS some system processes always hide their environment, so an unread
/// pane reports `Unseen`; where every process is readable it reports `Absent`.
#[track_caller]
fn assert_not_seen(presence: Presence) {
    assert!(
        matches!(presence, Presence::Absent | Presence::Unseen),
        "{presence:?}"
    );
}

/// `SystemProcessProbe` matches live process environments (not argv), resolves
/// symlinked socket directories even after socket deletion, and reports
/// availability matching its process listing.
#[test]
fn system_process_probe_environment_matching() {
    let probe = SystemProcessProbe;
    assert!(matches!(probe.pane_processes(), ProcessListing::Listed(_)) && probe.available());

    let sock = format!("/tmp/wa-probe-{}.sock", Uuid::new_v4().simple());
    assert_not_seen(probe.presence(&sock, "4242"));
    let w = Waiting::pane("claude", &sock, "4242");
    assert_present(&sock, "4242");
    assert_not_seen(probe.presence(&sock, "424"));
    drop(w);
    assert_not_seen(probe.presence(&sock, "4242"));

    // Pane variables in argv are not the process environment.
    let arg = format!("WEZTERM_PANE=4343 WEZTERM_UNIX_SOCKET={sock}");
    let _w = Waiting::pane(&arg, &sock, "4444");
    assert_present(&sock, "4444");
    assert_not_seen(probe.presence(&sock, "4343"));

    // A process carries its configured (possibly symlinked) socket path while realm records store
    // it resolved; both name the same socket, even after the socket file itself is deleted.
    let s = Scratch::new();
    let real = s.0.join("real");
    fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, s.0.join("link")).unwrap();
    let spelled = s.0.join("link/mux.sock");
    let resolved = fs::canonicalize(&real).unwrap().join("mux.sock");
    let _w = Waiting::pane("claude", spelled.to_str().unwrap(), "4646");
    assert_present(spelled.to_str().unwrap(), "4646");
    assert_eq!(
        probe.presence(resolved.to_str().unwrap(), "4646"),
        Presence::Present
    );
}

#[test]
fn claim_tty_and_multiplexer_guards() {
    #[track_caller]
    fn check(name: &str, panes: StubPanes, extra: Option<(&str, &str)>, ok: bool) -> usize {
        let mut f = Fixture::new();
        if let Some((k, v)) = extra {
            f.env.insert(k.into(), v.into());
        }
        let tty = StubTty::new();
        let res = f.claim_with(&tty, &panes);
        if ok {
            res.expect(name);
            assert!(f.claim_file().exists(), "{name}");
        } else {
            assert_err_for(name, res, DiagnosticCode::UnsafeTty);
            assert!(!f.claim_file().exists() && tty.write_count() == 0, "{name}");
        }
        panes.calls()
    }
    assert_eq!(check("own pane tty", StubPanes::this_pane(), None, true), 1);
    check(
        "other tty",
        StubPanes::rows(vec![pane_row("42", Some("/dev/ttys001"))]),
        None,
        false,
    );
    check(
        "other pane",
        StubPanes::rows(vec![pane_row("7", Some(FAKE_TTY_PATH))]),
        None,
        false,
    );
    for (name, key, val, ok) in [
        ("inside tmux", "TMUX", "/tmp/tmux-501/default,1,0", false),
        ("inside screen", "STY", "1234.pts-0.host", false),
        ("empty tmux", "TMUX", "", true),
        ("unrelated env", "UNRELATED", "value", true),
    ] {
        check(name, StubPanes::default(), Some((key, val)), ok);
    }
}

#[test]
fn a_complete_realm_wide_answer_exits_zero_beside_its_diagnostics() {
    let f = Fixture::claimed();
    let bid = "c".repeat(64);
    f.write_binding(&bid);
    // A binding filed under another id is refused with a diagnostic.
    f.write_binding_at(&"d".repeat(64), &bid);
    let bin = f.scratch.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let script = "printf '%s' '[{\"pane_id\":42,\"tty_name\":\"/dev/ttys999\"}]'";
    trusted_scratch::write_script(&bin.join("wezterm"), script);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_attention"));
    cmd.args(["bindings", "--all"])
        .env_clear()
        .env("PATH", &bin);
    cmd.env("HOME", &f.env["HOME"]);
    cmd.env("WEZTERM_ATTENTION_DIR", &f.env["WEZTERM_ATTENTION_DIR"]);
    let out = cmd.output().unwrap();
    let env: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{env}");
    assert_json_subset(&env, &json!({"complete": true, "status": "findings"}));
    assert_eq!(env["result"]["rows"].as_array().map(Vec::len), Some(1));
}

/// macOS only: after the queue is filled, freeing part of it lets a pty
/// there take part of a publication. A Linux pty frees room in whole buffer
/// blocks, so the same steps take all of it and no cut can be staged; the
/// cut itself is covered on every platform by the writer's unit tests.
#[cfg(target_os = "macos")]
#[test]
fn a_publication_cut_short_by_a_stalled_tty_is_closed_once_the_tty_drains() {
    use std::os::fd::AsRawFd;
    let f = Fixture::new();
    let mut pty = Pty::open();
    let filled = fill_tty_output_queue(pty.slave());
    let tty_path = pty.path();
    let fp = wezterm_attention::identity::tty_fingerprint(&tty_path).unwrap();
    let data = publication_bytes(&f.address(), Some(INITIAL_LAUNCH)).unwrap();
    let master = pty.take_master();
    // Free less room than the publication needs, so it starts and stalls.
    let mut room = vec![0_u8; data.len() / 2];
    let freed = unsafe { libc::read(master.as_raw_fd(), room.as_mut_ptr().cast(), room.len()) };
    assert!(freed > 0);
    let drained = thread::spawn(move || {
        // Stay stalled past the write deadline, then drain everything.
        thread::sleep(Duration::from_millis(400));
        let fd = master.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        let mut got = Vec::new();
        let until = Instant::now() + Duration::from_millis(600);
        let mut block = [0_u8; 4096];
        while Instant::now() < until {
            let n = unsafe { libc::read(fd, block.as_mut_ptr().cast(), block.len()) };
            if n > 0 {
                got.extend_from_slice(&block[..n as usize]);
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
        got
    });
    let result = SystemTtyWriter.write(&tty_path, &data, &fp);
    let received = drained.join().unwrap();
    assert!(result.is_err(), "incomplete publication must fail");
    let pos = received.iter().position(|&b| b == 0x1b).expect("started");
    let pub_bytes = &received[pos..];
    assert!(pub_bytes.len() < data.len(), "filled {filled}");
    assert!(data.starts_with(&pub_bytes[..pub_bytes.len() - 2]));
    assert!(
        pub_bytes.ends_with(b"!\x07"),
        "cut sequence must end unparseable"
    );
}

#[test]
fn a_claim_names_its_owner_with_all_owner_fields_or_none() {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/v2/protocol-cases.json")).unwrap();
    let protocol = manifest().unwrap();
    let verdict = |v: &Value| parse_record_value(v, protocol).as_str();
    let shell = fixture["record_samples"]["claim"].clone();
    let mut self_owned = shell.clone();
    for (k, v) in [
        ("owner_pid", "4242"),
        ("owner_started_sec", "1700000000"),
        ("owner_started_usec", "123456"),
        (
            "owner_boot_session_id",
            "0f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b",
        ),
    ] {
        self_owned[k] = json!(v);
    }
    assert_eq!(verdict(&shell), "valid");
    assert_eq!(verdict(&self_owned), "valid");
    for field in wezterm_attention::protocol::CLAIM_OWNER_FIELDS {
        let mut partial = self_owned.clone();
        partial.as_object_mut().unwrap().remove(field);
        assert_eq!(verdict(&partial), "record_invalid", "missing {field}");
    }
    for (field, value) in [
        ("owner_pid", "0"),
        ("owner_pid", "2147483648"),
        ("owner_started_sec", "18446744073709551616"),
        ("owner_started_usec", "1000000"),
    ] {
        let mut wrong = self_owned.clone();
        wrong[field] = json!(value);
        assert_eq!(verdict(&wrong), "record_invalid", "{field} {value}");
    }

    // On disk a partial claim reads as invalid, never as a shell claim.
    let scratch = Scratch::new();
    let addr: PaneAddress = serde_json::from_value(shell["address"].clone()).unwrap();
    let path = pane_dir(&scratch.0, &addr).join("claim.json");
    self_owned
        .as_object_mut()
        .unwrap()
        .remove("owner_boot_session_id");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, serde_json::to_vec(&self_owned).unwrap()).unwrap();
    let read = read_record_typed(&path, Some("claim"), &RecordIdentity::pane(&addr));
    assert!(matches!(read, RecordRead::Invalid(_)));
}

/// Hold `publish`'s terminal write while a shell claims `NEWER_LAUNCH`; returns
/// whether that claim waited for the held write and all writes in landing order.
fn claim_during_publication(
    env: &Env,
    publish: impl FnOnce(&RuntimePorts<'_>) + Send,
) -> (bool, Vec<Vec<u8>>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let tty = StubTty::held(entered_tx, release_rx);
    let panes = StubPanes::this_pane();
    let newer = TestClock::fixed("00000000000000000200");
    let mut newer_env = env.clone();
    newer_env.insert("WEZTERM_ATTENTION_LAUNCH_ID".into(), NEWER_LAUNCH.into());
    let claimed = AtomicBool::new(false);
    let waited = thread::scope(|s| {
        let publisher = s.spawn(|| publish(&ports(&INITIAL_CLOCK, &tty, &panes)));
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reached tty");
        let competitor = s.spawn(|| {
            let res = claim_launch(&newer_env, &ports(&newer, &tty, &panes));
            claimed.store(true, Ordering::SeqCst);
            res
        });
        thread::sleep(Duration::from_millis(300));
        let waited = !claimed.load(Ordering::SeqCst);
        release_tx.send(()).unwrap();
        publisher.join().unwrap();
        competitor.join().unwrap().expect("newer claim");
        waited
    });
    (waited, tty.into_writes())
}

/// The last launch carried by `writes` (a pane-only write leaves the prior launch intact).
fn terminal_launch(addr: &PaneAddress, writes: &[Vec<u8>]) -> Option<&'static str> {
    writes.iter().rev().find_map(|w| {
        [INITIAL_LAUNCH, NEWER_LAUNCH]
            .into_iter()
            .find(|&launch| *w == publication_bytes(addr, Some(launch)).unwrap())
    })
}

#[test]
fn every_publisher_holds_the_claim_until_its_terminal_write_lands() {
    enum PubKind {
        Claim,
        Prompt,
        Mux,
    }
    let check = |label: &str, claim_first: bool, kind: PubKind| {
        let f = Fixture::new();
        if claim_first {
            let early = TestClock::fixed("00000000000000000050");
            f.claim(&early, &StubTty::new()).unwrap();
        }
        let (waited, writes) = claim_during_publication(&f.env, |p| match kind {
            PubKind::Claim => {
                claim_launch(&f.env, p).unwrap();
            }
            PubKind::Prompt => {
                wezterm_attention::publish_current(&f.env, p).unwrap();
            }
            PubKind::Mux => assert_eq!(publish_socket(&f.env, None, p).unwrap().published, 1),
        });
        assert!(waited, "{label}: claim changed during terminal write");
        assert_eq!(
            terminal_launch(&f.address(), &writes),
            Some(NEWER_LAUNCH),
            "{label}"
        );
    };
    check("a claim's own publication", false, PubKind::Claim);
    check("the prompt's publication", true, PubKind::Prompt);
    check("a reattached mux's publication", true, PubKind::Mux);
}

#[test]
fn a_publication_that_found_no_claim_never_outlasts_a_new_one() {
    // Pane dir exists with no claim: publication holds the claim lock, so the claim waits and lands after.
    let f = Fixture::new();
    let addr = f.address();
    fs::create_dir_all(f.pane_dir()).unwrap();
    let (waited, writes) = claim_during_publication(&f.env, |p| {
        let r = wezterm_attention::publish_current(&f.env, p).unwrap();
        assert_eq!(r.launches_published, 0);
    });
    assert!(waited, "claim changed during terminal write");
    let want_newer = publication_bytes(&addr, Some(NEWER_LAUNCH)).unwrap();
    assert_eq!(writes.last(), Some(&want_newer));

    // No pane dir exists: no lock is taken or made, and a pane-only write leaves the newer launch intact.
    let f = Fixture::new();
    let addr = f.address();
    let (_, writes) = claim_during_publication(&f.env, |p| {
        wezterm_attention::publish_current(&f.env, p).unwrap();
    });
    let want_none = publication_bytes(&addr, None).unwrap();
    assert_eq!(writes.last(), Some(&want_none));
    assert_eq!(terminal_launch(&addr, &writes), Some(NEWER_LAUNCH));

    let f = Fixture::new();
    let tty = StubTty::new();
    let panes = StubPanes::this_pane();
    let rt = ports(&INITIAL_CLOCK, &tty, &panes);
    wezterm_attention::publish_current(&f.env, &rt).unwrap();
    assert!(!f.pane_dir().exists());
}
