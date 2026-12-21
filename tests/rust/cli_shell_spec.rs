use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use pty::open_pty;
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "support/executables.rs"]
mod executables;
#[path = "support/pty.rs"]
mod pty;
#[path = "support/trusted_scratch.rs"]
mod trusted_scratch;

/// The build script itself, included so the identity it computes can be
/// checked against scratch repositories without a nested cargo build.
#[allow(dead_code)]
mod build_script {
    include!("../../build.rs");

    use super::{Scratch, write_file};
    use std::fs;

    #[test]
    fn the_build_identity_names_only_this_checkout_and_watches_only_files_that_exist() {
        let scratch = Scratch::new();
        let git = |dir: &Path, args: &str| {
            let mut cmd = Command::new("git");
            cmd.arg("-C").arg(dir).args(args.split_whitespace());
            cmd.envs([
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_AUTHOR_NAME", "test"),
                ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
                ("GIT_COMMITTER_NAME", "test"),
                ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
            ]);
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "git {args}: {out:?}");
        };
        let seed = |dir: &Path| {
            for (p, t) in [
                ("src/main.rs", "fn main() {}\n"),
                ("protocol/v2.json", "{}\n"),
                ("build.rs", "fn main() {}\n"),
                ("Cargo.toml", "[package]\n"),
                ("Cargo.lock", "\n"),
                ("docs/notes.md", "notes\n"),
            ] {
                write_file(&dir.join(p), t);
            }
        };
        let repo = scratch.0.join("repository");
        seed(&repo);
        for cmd in ["init -q -b main", "add .", "commit -q -m initial"] {
            git(&repo, cmd);
        }
        let clean = build_identity(&repo);
        assert_eq!(clean.build.len(), 12);
        assert!(clean.build.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(clean.watched.iter().all(|p| p.exists()));
        assert!(clean.watched.contains(&repo.join("src")));

        fs::write(repo.join("docs/notes.md"), "edited\n").unwrap();
        assert_eq!(build_identity(&repo).build, clean.build);
        fs::write(repo.join("src/main.rs"), "fn main() { }\n").unwrap();
        assert_eq!(
            build_identity(&repo).build,
            format!("{}-dirty", clean.build)
        );
        git(&repo, "checkout -q -- src/main.rs docs/notes.md");

        let vendored = repo.join("vendor/attention");
        seed(&vendored);
        let copy = build_identity(&vendored);
        assert_eq!(copy.build, "unknown", "a vendored copy names no commit");
        assert_eq!(copy.watched.len(), BINARY_INPUTS.len());

        let linked = scratch.0.join("linked");
        let add = format!("worktree add -q -b linked {}", linked.display());
        git(&repo, &add);
        git(&repo, "pack-refs --all");
        for checkout in [&repo, &linked] {
            let id = build_identity(checkout);
            assert_eq!(id.build, clean.build, "{checkout:?}");
            assert!(id.watched.iter().all(|p| p.exists()));
            assert!(id.watched.iter().any(|p| p.ends_with("logs/HEAD")));
        }
    }
}

const DRAWN_V2_MARKER: &str = concat!(
    "v2:",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ":",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ":16"
);

type JsonOut = (Option<i32>, Value, String);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = PathBuf::from("/tmp").join(format!("wa-shell-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&path).expect("create scratch");
        Self(path)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn bind_socket(&self, name: &str) -> (PathBuf, UnixListener) {
        let path = self.0.join(name);
        let listener = UnixListener::bind(&path).expect("bind socket");
        (path, listener)
    }

    fn cli(&self, state: &Path) -> Command {
        let mut cmd = cli_at(state);
        cmd.env("HOME", &self.0);
        cmd
    }

    fn copy_shim(&self) -> PathBuf {
        let shim = self.0.join("bin/attention");
        fs::create_dir_all(shim.parent().unwrap()).unwrap();
        fs::copy(repo_file("bin/attention"), &shim).unwrap();
        shim
    }

    fn script(&self, rel: &str, body: &str) -> PathBuf {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        trusted_scratch::write_script(&path, body)
    }

    fn pane_listing(&self, rows: &[Value]) {
        self.script("wezterm", &format!("printf '%s\\n' '{}'", json!(rows)));
    }

    fn selecting_writer(&self, log: &Path, after: &str) {
        let log = log.display();
        let body = format!(
            "if [ -f '{log}' ]; then selected=00000000-0000-4000-8000-000000000202; else selected=00000000-0000-4000-8000-000000000201; fi\n\
             printf '%s|%s|%s\\n' \"${{WEZTERM_ATTENTION_LAUNCH_ID:-}}\" \"$selected\" \"$*\" >> '{log}'\n\
             printf '%s\\n' \"$selected\"\n{after}"
        );
        self.script("bin/attention", &body);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn isolated_cli() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_attention"));
    cmd.env_clear();
    cmd
}

fn cli_at(state: &Path) -> Command {
    let mut cmd = isolated_cli();
    cmd.env("WEZTERM_ATTENTION_DIR", state);
    cmd
}

fn run_cmd(cmd: &mut Command, stdin: Option<&[u8]>) -> Output {
    let Some(bytes) = stdin else {
        return cmd.output().expect("run");
    };
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = cmd.stderr(Stdio::piped()).spawn().expect("spawn");
    let _ = child.stdin.take().unwrap().write_all(bytes);
    child.wait_with_output().expect("wait")
}

#[track_caller]
fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|e| panic!("JSON ({e}): {}", String::from_utf8_lossy(bytes)))
}

#[track_caller]
fn json_cmd(cmd: &mut Command, stdin: Option<&[u8]>) -> JsonOut {
    let out = run_cmd(cmd, stdin);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code(), parse_json(&out.stdout), err)
}

#[track_caller]
fn json_args(mut cmd: Command, args: &str, stdin: Option<&[u8]>) -> JsonOut {
    cmd.args(args.split_whitespace());
    json_cmd(&mut cmd, stdin)
}

#[track_caller]
fn run_json(scratch: &Scratch, args: &str, stdin: Option<&[u8]>) -> JsonOut {
    json_args(scratch.cli(&scratch.state()), args, stdin)
}

#[track_caller]
fn cli_json(state: &Path, args: &str) -> JsonOut {
    json_args(cli_at(state), args, None)
}

#[track_caller]
fn isolated_json(args: &str) -> JsonOut {
    json_args(isolated_cli(), args, None)
}

#[track_caller]
fn isolated_json_with_stdin(args: &str, stdin: &[u8]) -> JsonOut {
    json_args(isolated_cli(), args, Some(stdin))
}

fn isolated_output(args: &str) -> Output {
    let mut cmd = isolated_cli();
    cmd.args(args.split_whitespace());
    cmd.output().unwrap()
}

fn isolated_stdout(args: &str) -> String {
    String::from_utf8(isolated_output(args).stdout).unwrap()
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
fn assert_envelope(out: &JsonOut, exit: i32, status: &str, complete: bool) {
    assert_eq!(out.0, Some(exit), "stderr={} env={}", out.2, out.1);
    assert_eq!(out.1["status"], status, "{}", out.1);
    assert_eq!(out.1["complete"], complete, "{}", out.1);
}

#[track_caller]
fn assert_envelope_ok(out: &JsonOut) {
    assert_envelope(out, 0, "ok", true);
    assert!(out.2.is_empty(), "unexpected stderr: {}", out.2);
}

#[track_caller]
fn assert_usage_err(out: &JsonOut, exit: i32, help: Option<&str>) {
    assert_envelope(out, exit, "usage_error", false);
    assert!(out.2.is_empty(), "unexpected stderr: {}", out.2);
    assert_eq!(diag_code(&out.1), "bad_usage", "{}", out.1);
    if let Some(h) = help {
        assert_eq!(out.1["diagnostics"][0]["help"], h, "{}", out.1);
    }
}

fn diag_code(env: &Value) -> &str {
    env["diagnostics"][0]["code"].as_str().unwrap()
}

fn diag_msg(env: &Value) -> &str {
    env["diagnostics"][0]["message"].as_str().unwrap()
}

fn diag_count(env: &Value, code: Option<&str>) -> usize {
    let list = env["diagnostics"].as_array().unwrap();
    match code {
        Some(c) => list.iter().filter(|d| d["code"] == c).count(),
        None => list.len(),
    }
}

#[track_caller]
fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[track_caller]
fn assert_two_uninherited_calls(log: &Path) {
    let calls = fs::read_to_string(log).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert!(calls.lines().all(|line| line.starts_with('|')));
}

fn repo_file(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    full.to_string_lossy().into_owned()
}

fn write_file(path: &Path, bytes: impl AsRef<[u8]>) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn file_mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn copy_ext(src: &Path, dst: &Path, ext: &str) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap().map(Result::unwrap) {
        if e.path().extension().is_some_and(|x| x == ext) {
            fs::copy(e.path(), dst.join(e.file_name())).unwrap();
        }
    }
}

fn poll_until<T>(secs: u64, mut f: impl FnMut() -> Option<T>, msg: impl FnOnce() -> String) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "{}", msg());
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn count_named_files(root: &Path, name: &str) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0;
    for p in entries.filter_map(Result::ok).map(|e| e.path()) {
        if p.is_dir() {
            total += count_named_files(&p, name);
        } else if p.file_name().and_then(|s| s.to_str()) == Some(name) {
            total += 1;
        }
    }
    total
}

fn test_pane() -> wezterm_attention::identity::PaneAddress {
    wezterm_attention::identity::PaneAddress {
        realm_id: "a".repeat(64),
        incarnation_id: "b".repeat(64),
        pane_id: "42".into(),
    }
}

fn write_unreadable_binding(state: &Path, launch: &str, bid: &str) {
    let p = wezterm_attention::records::binding_path(state, &test_pane(), launch, bid);
    write_file(&p, "invalid");
}

fn write_bindings(state: &Path, count: usize) {
    let addr = test_pane();
    let launch = "00000000-0000-4000-8000-000000000701";
    for i in 1..=count {
        let bid = format!("{i:064x}");
        let file = wezterm_attention::records::binding_path(state, &addr, launch, &bid);
        let body = json!({
            "kind": "binding",
            "schema": 3,
            "address": addr,
            "launch_id": launch,
            "binding_id": bid,
            "event_id": format!("00000000-0000-4000-8000-{i:012}"),
            "provider": "claude",
            "provider_session_id": format!("session-{i}"),
            "start_source": "startup",
            "observed_mono_ns": format!("{:020}", 700 + i),
            "written_at_unix_ns": "00000000001000000000",
            "writer_version": "1.0.0",
        });
        write_file(&file, serde_json::to_vec(&body).unwrap());
    }
}

fn publish_socket_with(extra: &[(&str, &Path)]) -> (JsonOut, Duration) {
    let scratch = Scratch::new();
    let (socket, _listener) = scratch.bind_socket("mux.sock");
    let mut cmd = scratch.cli(&scratch.state());
    cmd.args(["hooks", "publish", "--json", "--socket"]);
    cmd.arg(socket).env("PATH", "/usr/bin:/bin");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let started = Instant::now();
    (json_cmd(&mut cmd, None), started.elapsed())
}

fn run_tab_encoder(prog: &str, args: &[&str], state: &Path, extra: Option<(&str, &str)>) -> Output {
    let mut cmd = Command::new(prog);
    cmd.args(args).env_clear();
    cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default());
    cmd.env("WEZTERM_ATTENTION_DIR", state);
    cmd.env("ATTENTION_REPO", env!("CARGO_MANIFEST_DIR"));
    if let Some((k, v)) = extra {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert_success(&out);
    out
}

fn drain_pty_panes(master: &mut fs::File, slave: &fs::File) -> usize {
    let mut pfd = libc::pollfd {
        fd: master.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut bytes = Vec::new();
    while unsafe { libc::poll(&mut pfd, 1, 20) } > 0 {
        let mut buf = [0; 4096];
        let n = master.read(&mut buf).unwrap();
        bytes.extend_from_slice(&buf[..n]);
    }
    pfd.fd = slave.as_raw_fd();
    assert_eq!(
        unsafe { libc::poll(&mut pfd, 1, 0) },
        0,
        "no terminal input"
    );
    let needle = b"SetUserVar=WEZTERM_PANE=";
    bytes.windows(needle.len()).filter(|p| *p == needle).count()
}

fn checks_command(state: &Path, verb: &str, entry: &Value) -> JsonOut {
    let mut cmd = cli_at(state);
    cmd.env("HOME", state).args(["checks", verb]);
    for k in ["provider", "event", "kind", "name", "executable"] {
        cmd.args([&format!("--{k}"), entry[k].as_str().unwrap()]);
    }
    if let Some(time) = entry.get("time_ms") {
        cmd.args(["--time-ms", &time.to_string()]);
    }
    json_cmd(&mut cmd, None)
}

fn check_entry(event: &str, name: &str, time_ms: Option<u64>) -> Value {
    let mut entry = json!({
        "provider": "codex",
        "event": event,
        "kind": "quiet",
        "name": name,
        "executable": "/usr/bin/true",
    });
    if let Some(t) = time_ms {
        entry["time_ms"] = json!(t);
    }
    entry
}

#[test]
fn tab_source_matches_socket_identity_without_reading_or_writing_state() {
    let scratch = Scratch::new();
    let (socket, _listener) = scratch.bind_socket("gui.sock");
    let alias = scratch.0.join("alias.sock");
    symlink(&socket, &alias).unwrap();
    let state = scratch.0.join("absent-state");
    let sock_str = socket.to_str().unwrap();
    let (realm, inc, meta) = wezterm_attention::identity::socket_identity(sock_str).unwrap();
    let run = |p: &Path| cli_json(&state, &format!("tab-source --socket {}", p.display()));
    let want = json!({
        "command": "tab-source",
        "result": {
            "socket_path": meta.socket_path,
            "realm_id": realm,
            "incarnation_id": inc,
        },
    });
    for path in [&socket, &alias] {
        let out = run(path);
        assert_envelope_ok(&out);
        assert_json_subset(&out.1, &want);
    }
    fs::remove_file(&socket).unwrap();
    let _replacement = UnixListener::bind(&socket).unwrap();
    let (_, rep, _) = run(&socket);
    assert_eq!(rep["result"]["realm_id"], realm);
    assert_ne!(rep["result"]["incarnation_id"], inc);
    for path in [Path::new("relative.sock"), &scratch.0, &state] {
        let (code, val, _) = run(path);
        assert_ne!(code, Some(0));
        assert_ne!(val["status"], "ok");
        assert_eq!(val["result"], json!({}));
    }
    assert!(!state.exists());
}

#[test]
fn zsh_explicit_claim_uses_selected_ids_and_clears_inherited_id_on_failure() {
    let scratch = Scratch::new();
    let log = scratch.0.join("calls");
    scratch.selecting_writer(&log, "");
    let root = scratch.0.display();
    let zsh = repo_file("shell/wezterm-attention.zsh");
    let ok_script = format!(
        "export WEZTERM_ATTENTION_ROOT='{root}'; source '{zsh}'; wezterm_attention_claim; first=$WEZTERM_ATTENTION_LAUNCH_ID; wezterm_attention_claim; printf '%s|%s\\n' \"$first\" \"$WEZTERM_ATTENTION_LAUNCH_ID\""
    );
    let out = Command::new("zsh")
        .args(["-f", "-c", &ok_script])
        .output()
        .unwrap();
    assert_success(&out);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout
            .contains("00000000-0000-4000-8000-000000000201|00000000-0000-4000-8000-000000000202")
    );
    assert_two_uninherited_calls(&log);

    scratch.script("bin/attention", "exit 3");
    let fail = format!(
        "export WEZTERM_ATTENTION_ROOT='{root}'; export WEZTERM_ATTENTION_LAUNCH_ID=00000000-0000-4000-8000-000000000999; source '{zsh}'; wezterm_attention_claim || :; [[ -z ${{WEZTERM_ATTENTION_LAUNCH_ID:-}} ]]"
    );
    let status = Command::new("zsh")
        .args(["-f", "-c", &fail])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn bash_automatic_claim_preserves_debug_trap_and_keeps_pending_publication_id() {
    let scratch = Scratch::new();
    let log = scratch.0.join("calls");
    let warn = "printf '%s\\n' 'attention: publication pending: unsafe_tty: test failure' >&2";
    scratch.selecting_writer(&log, warn);
    scratch.script("claude", "exit 0");
    let root = scratch.0.display();
    let bash = repo_file("shell/wezterm-attention.bash");
    let script = format!(
        "export PATH='{root}':\"$PATH\"; export WEZTERM_ATTENTION_ROOT='{root}' WEZTERM_PANE=7; trap \"printf '<OLD:quoted phrase>\\n' >/dev/null\" DEBUG; source '{bash}'; eval \"$_WEZTERM_ATTENTION_PROMPT_INSTALL\"; M=stub claude; MODEL=\"one two\" claude; printf 'SELECTED=%s\\n' \"$WEZTERM_ATTENTION_LAUNCH_ID\""
    );
    let mut cmd = Command::new("bash");
    cmd.args(["--noprofile", "--norc", "-c", &script]);
    let out = cmd.output().unwrap();
    assert_success(&out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("SELECTED=00000000-0000-4000-8000-000000000202"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("publication pending"));
    assert_two_uninherited_calls(&log);
}

#[test]
fn every_copy_of_the_product_version_agrees() {
    // The crate, Pi package, and manifest each carry the version; the manifest's copy lands in every record.
    let version = env!("CARGO_PKG_VERSION");
    let pkg = parse_json(&fs::read(repo_file("package.json")).unwrap());
    let manifest = parse_json(&fs::read(repo_file("protocol/v2.json")).unwrap());
    assert_eq!(pkg["version"], version);
    assert_eq!(manifest["writer_version"], version);
}

#[test]
fn the_binary_names_the_commit_it_was_built_from() {
    let out = isolated_output("--version");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let (name, rest) = text.trim().split_once(' ').unwrap();
    let (ver, build) = rest.split_once(" (").unwrap();
    assert_eq!(name, "attention");
    assert_eq!(ver, env!("CARGO_PKG_VERSION"));
    let build = build.strip_suffix(')').unwrap();
    let commit = build.strip_suffix("-dirty").unwrap_or(build);
    let hex12 = commit.len() == 12 && commit.bytes().all(|b| b.is_ascii_hexdigit());
    assert!(commit == "unknown" || hex12, "{build:?}");
}

#[test]
fn usage_text_names_the_attention_command() {
    let mut cmd = isolated_cli();
    // As the installed wrapper runs it, from `libexec/attention-rs`.
    cmd.arg0("attention-rs").args(["bindings", "--bogus"]);
    let (_, env, _) = json_cmd(&mut cmd, None);
    assert!(
        diag_msg(&env).contains("Usage: attention bindings"),
        "{env}"
    );
    assert!(isolated_stdout("hooks").contains("Usage: attention hooks"));
}

#[test]
fn rust_cli_help_errors_and_empty_hook_input_keep_the_documented_shape() {
    let home = Command::new(env!("CARGO_BIN_EXE_attention"))
        .output()
        .unwrap();
    assert!(home.status.success());
    let text = String::from_utf8_lossy(&home.stdout);
    assert!(text.contains("Example:"));
    // Only the plugin runs the hidden tab-source command.
    assert!(!text.contains("tab-source"));

    assert_envelope(
        &isolated_json("mark notify --json"),
        1,
        "unavailable",
        false,
    );

    let hooks_help = Command::new(env!("CARGO_BIN_EXE_attention"))
        .args(["hooks", "event", "--help"])
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&hooks_help.stdout);
    assert!(help.contains("SubagentStop"));
    assert!(help.contains("SubagentStart"));

    let started = Instant::now();
    let mut cmd = isolated_cli();
    cmd.args(["hooks", "event", "claude", "Stop", "--strict"]);
    assert_eq!(
        cmd.stdin(Stdio::null()).output().unwrap().status.code(),
        Some(1)
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    let bad = isolated_json("bindings --json --limit nope");
    assert_usage_err(&bad, 2, None);
    assert_eq!(bad.1["command"], "bindings");
}

/// --frame, --label and --ttl-ms describe the activity `mark` writes. A review
/// or a clear writes none, so with them each option is a usage error rather
/// than dropped; the activity states still take them.
#[test]
fn mark_refuses_activity_options_with_review_and_clear() {
    for state in ["review", "clear"] {
        for opt in ["--frame 3", "--label x", "--ttl-ms 5"] {
            let out = isolated_json(&format!("mark {state} {opt} --json"));
            assert_usage_err(&out, 2, Some("attention mark --help"));
            let text_out = isolated_output(&format!("mark {state} {opt}"));
            assert_eq!(text_out.status.code(), Some(2), "{state} {opt}");
            let stderr = String::from_utf8_lossy(&text_out.stderr);
            assert!(stderr.starts_with("attention: bad_usage: "), "{stderr}");
        }
    }
    // Past the command line, an activity state fails on the missing pane.
    let activity = isolated_json("mark thinking --frame 3 --label x --ttl-ms 5 --json");
    assert_eq!(activity.0, Some(1));
    let help = isolated_stdout("mark --help");
    let has_opt = |opt: &str, want: &str| {
        let line = help
            .lines()
            .find(|l| l.trim_start().starts_with(opt))
            .unwrap();
        assert!(line.contains(want), "{line}");
    };
    for opt in ["--frame", "--label", "--ttl-ms"] {
        has_opt(opt, "thinking, stop and notify only");
    }
    for opt in ["--source", "--json"] {
        has_opt(opt, "Every state");
    }
}

#[test]
fn query_defaults_errors_and_help_support_agent_composition() {
    let default = isolated_output("hooks describe --provider claude");
    let explicit = isolated_output("hooks describe --provider claude --json");
    assert!(default.status.success());
    assert!(explicit.status.success());
    assert!(default.stderr.is_empty());
    assert_eq!(default.stdout, explicit.stdout);
    assert_eq!(parse_json(&default.stdout)["command"], "hooks describe");

    let agy = isolated_json("hooks describe --provider agy --json");
    assert_envelope_ok(&agy);
    assert_eq!(agy.1["result"]["provider"], "agy");
    assert!(agy.1["result"].get("extension_entrypoint").is_none());
    let hooks = agy.1["result"]["native_hooks"].as_array().unwrap();
    let events: Vec<_> = hooks
        .iter()
        .map(|r| r["native_event"].as_str().unwrap())
        .collect();
    assert_eq!(
        events,
        [
            "PostToolUse",
            "PreInvocation",
            "PreToolUse",
            "SessionStart",
            "Stop"
        ]
    );

    let providers = &wezterm_attention::protocol::manifest()
        .unwrap()
        .enums
        .providers;
    for (cmd, exit) in [
        ("hooks describe --provider unsupported", 1),
        ("bindings --provider unsupported", 2),
    ] {
        let out = isolated_json(cmd);
        assert_eq!(out.0, Some(exit));
        assert!(providers.iter().all(|p| diag_msg(&out.1).contains(p)));
    }

    let check_scope = |input: &str, expected: &str| {
        let out = isolated_json_with_stdin("inspect --scope -", input.as_bytes());
        assert_usage_err(&out, 2, Some("attention inspect --help"));
        assert!(diag_msg(&out.1).contains(expected));
        assert!(!out.1.to_string().contains("synthetic-private-content"));
    };
    check_scope("", "stdin is empty");
    check_scope("{", "syntax is invalid");
    check_scope("{}", "scope requires address");
    check_scope(
        "{\"unexpected\":\"synthetic-private-content\"}",
        "scope requires address",
    );

    let missing = isolated_json("hooks describe");
    assert_usage_err(&missing, 1, Some("attention hooks describe --help"));
    assert_eq!(missing.1["command"], "hooks describe");

    let help = isolated_stdout("inspect --help");
    assert!(help.contains("scope.json") && !help.contains("complete=true before selecting"));
    assert!(help.contains("pane_presence") && help.contains("binding_health"));
    assert!(help.contains("reader_confidence") && help.contains("current"));

    let help = isolated_stdout("sweep --help");
    assert!(help.contains("result.operation_id") && !help.contains("--operation-id"));
    assert!(help.contains("Preview is the default") && help.contains("complete"));
    assert!(help.contains("Every detail and diagnostic is listed"));
    assert!(!help.contains("00000000-0000-4000-8000-000000000001"));
    // Each apply makes up its own operation id; none can be passed in.
    let replay = isolated_json("sweep --apply --operation-id 00000000-0000-4000-8000-000000000001");
    assert_usage_err(&replay, 2, None);

    let help = isolated_stdout("hooks event --help");
    assert!(help.contains("required with --consumer") && help.contains("Retrying"));
    assert!(help.contains("stdout stays empty") && help.contains("default hooks exit zero"));
    assert!(help.contains("--include-prompt") && help.contains("transient consumer stdin"));

    let help = isolated_stdout("bindings --help");
    let cur = help.lines().find(|l| l.starts_with("current ")).unwrap();
    assert!(cur.contains("ended") && cur.contains("pane is gone"));
    assert!(cur.contains("binding_phase=active") && cur.contains("pane_presence=present"));
}

#[test]
fn installed_shim_names_the_install_command_when_the_rust_binary_is_missing() {
    let scratch = Scratch::new();
    let out = Command::new(scratch.copy_shim())
        .arg("doctor")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let root = scratch.0.canonicalize().unwrap();
    let want = format!(
        "attention: Rust binary is missing; run {}/scripts/install-cli.sh and retry.\n",
        root.display()
    );
    assert_eq!(String::from_utf8(out.stderr).unwrap(), want);
}

#[test]
fn installed_default_shim_claims_without_python_on_path() {
    let scratch = Scratch::new();
    let shim = scratch.copy_shim();
    let bin = scratch.0.join("libexec/attention-rs");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_attention"), &bin).unwrap();
    set_mode(&bin, 0o755);
    let (socket, _listener) = scratch.bind_socket("mux.sock");
    let state = scratch.state();
    let (master, slave) = open_pty();
    let claim_stdin = unsafe { fs::File::from_raw_fd(libc::dup(slave)) };
    let mut cmd = Command::new(shim);
    cmd.args(["hooks", "claim", "--json"]).env_clear();
    cmd.env("PATH", "/nonexistent").env("WEZTERM_PANE", "42");
    cmd.env(
        "WEZTERM_ATTENTION_LAUNCH_ID",
        "00000000-0000-4000-8000-000000000777",
    );
    cmd.env("HOME", &scratch.0)
        .env("WEZTERM_ATTENTION_DIR", &state);
    let out = cmd
        .env("WEZTERM_UNIX_SOCKET", socket)
        .stdin(Stdio::from(claim_stdin))
        .output()
        .unwrap();
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
    assert_success(&out);
    assert_eq!(
        parse_json(&out.stdout)["result"]["publication"],
        "published"
    );
    assert_eq!(count_named_files(&state, "claim.json"), 1);
}

#[test]
fn installer_creates_libexec_in_a_fresh_checkout() {
    let scratch = Scratch::new();
    let scripts = scratch.0.join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    for name in ["install-cli.sh", "build-attention.sh"] {
        fs::copy(repo_file(&format!("scripts/{name}")), scripts.join(name)).unwrap();
    }
    // The installer copies the binary cargo reports building.
    scratch.script(
        "tools/cargo",
        "set -eu\nmkdir -p target/release\nprintf '#!/bin/sh\\nexit 0\\n' > target/release/attention\nchmod 755 target/release/attention\nprintf '{\"reason\":\"compiler-artifact\",\"target\":{\"kind\":[\"bin\"],\"name\":\"attention\"},\"executable\":\"%s/target/release/attention\"}\\n' \"$PWD\"",
    );
    assert!(!scratch.0.join("libexec").exists());
    let path = format!("{}:/usr/bin:/bin", scratch.0.join("tools").display());
    let mut cmd = Command::new("sh");
    cmd.arg(scripts.join("install-cli.sh")).env("PATH", path);
    assert_success(&cmd.output().unwrap());
    assert!(scratch.0.join("libexec/attention-rs").is_file());
}

#[test]
fn publication_exclusions_require_both_socket_and_incarnation() {
    for extra in [
        "--except-pane 42",
        "--socket /unused.sock --except-pane 42",
        "--incarnation-id aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        let mut cmd = isolated_cli();
        let full = format!("hooks publish --json {extra}");
        cmd.args(full.split_whitespace()).stdin(Stdio::null());
        let out = json_cmd(&mut cmd, None);
        assert_usage_err(&out, 1, None);
        assert!(out.1["diagnostics"].to_string().contains("--help"));
    }
}

#[test]
fn selective_publication_writes_only_selected_terminals_and_discards_stale_exclusions() {
    let scratch = Scratch::new();
    let (socket, _listener) = scratch.bind_socket("mux.sock");
    let sock_str = socket.to_str().unwrap();
    let (_, inc, _) = wezterm_attention::identity::socket_identity(sock_str).unwrap();
    let mut ptys: Vec<_> = (0..3)
        .map(|_| {
            let (m, s) = open_pty();
            let tty = wezterm_attention::wezterm::tty_path_from_fd(s).unwrap();
            let mf = unsafe { fs::File::from_raw_fd(m) };
            let sf = unsafe { fs::File::from_raw_fd(s) };
            (mf, sf, tty)
        })
        .collect();
    let rows: Vec<_> = ptys
        .iter()
        .enumerate()
        .map(|(i, (_, _, t))| json!({"pane_id": i + 42, "tty_name": t}))
        .collect();
    scratch.pane_listing(&rows);
    let path_env = format!("{}:/usr/bin:/bin", scratch.0.display());
    let mut publish =
        |expected: &str, excluded: &[&str], want_counts: [usize; 3], attempted: u64| {
            let mut cmd = cli_at(&scratch.state());
            cmd.args(["hooks", "publish", "--json", "--socket"])
                .arg(&socket);
            cmd.args(["--incarnation-id", expected])
                .env("PATH", &path_env);
            for id in excluded {
                cmd.args(["--except-pane", id]);
            }
            let out = json_cmd(&mut cmd, None);
            assert_envelope_ok(&out);
            assert_eq!(out.1["result"]["skipped"], 0);
            assert_eq!(out.1["result"]["attempted"], attempted);
            let counts: Vec<_> = ptys
                .iter_mut()
                .map(|(m, s, _)| drain_pty_panes(m, s))
                .collect();
            assert_eq!(counts, want_counts);
        };
    publish(&inc, &["42", "43", "43", "999"], [0, 0, 1], 1);
    publish(&inc, &["42", "43", "44"], [0, 0, 0], 0);
    fs::remove_file(&socket).unwrap();
    let _replacement = UnixListener::bind(&socket).unwrap();
    publish(&inc, &["42", "43", "44"], [1, 1, 1], 3);
}

#[test]
fn json_publication_and_binding_output_report_what_they_left_out() {
    let scratch = Scratch::new();
    let (socket, _listener) = scratch.bind_socket("mux.sock");
    let panes: Vec<_> = (0..60)
        .map(|i| json!({"pane_id": i.to_string(), "tty_name": "/dev/does-not-exist"}))
        .collect();
    scratch.pane_listing(&panes);
    let state = scratch.state();
    let mut cmd = cli_at(&state);
    cmd.args(["hooks", "publish", "--socket"])
        .arg(socket)
        .arg("--json");
    cmd.env("PATH", format!("{}:/usr/bin:/bin", scratch.0.display()));
    let pub_out = json_cmd(&mut cmd, None);
    assert_eq!(pub_out.0, Some(1));
    assert_eq!(diag_count(&pub_out.1, None), 60);
    let want = json!({"complete": false, "result": {"skipped": 60}});
    assert_json_subset(&pub_out.1, &want);

    write_bindings(&state, 2);
    let (_, env, _) = cli_json(&state, "bindings --json --limit 1");
    let want =
        json!({"complete": false, "result": {"scanned": 2, "returned": 1, "truncated": true}});
    assert_json_subset(&env, &want);
}

/// Sweep and doctor list everything they found, however much: whether their
/// answer is complete never depends on how much of it there is.
#[test]
fn sweep_and_doctor_list_every_detail_and_diagnostic_and_stay_complete() {
    let scratch = Scratch::new();
    let state = scratch.state();
    // 60 unclaimed bindings (sweep details) plus 60 unreadable bindings (diagnostics for both commands).
    write_bindings(&state, 60);
    for i in 1..=60 {
        let bid = format!("{i:064x}");
        write_unreadable_binding(&state, "00000000-0000-4000-8000-000000000702", &bid);
    }
    let check = |cmd: &str| {
        let out = run_json(&scratch, &format!("{cmd} --json"), None);
        assert_eq!(out.0, Some(0), "{cmd}: {}", out.1);
        assert_eq!(out.1["complete"], true, "{cmd}");
        assert_eq!(diag_count(&out.1, Some("record_invalid")), 60, "{cmd}");
        out.1
    };
    let sweep = check("sweep");
    assert_eq!(sweep["result"]["details"].as_array().unwrap().len(), 60);
    assert!(sweep["result"].get("detail_count").is_none());
    check("doctor");
}

/// Every tab-order file that could not be read is named, however many.
#[test]
fn tabs_lists_every_window_file_it_refused() {
    let scratch = Scratch::new();
    let state = scratch.state();
    for window in 1..=60 {
        write_file(&state.join(format!("tabs/{window}.json")), "invalid");
    }
    let out = cli_json(&state, "tabs");
    assert_eq!(out.0, Some(1), "{}", out.1);
    assert_eq!(diag_count(&out.1, None), 60);
    let want = json!({"complete": false, "result": {"windows": []}});
    assert_json_subset(&out.1, &want);
}

/// A provider event that recorded nothing is work left undone: its debug
/// envelope says `complete=false`, as `--strict` says with exit 1.
#[test]
fn a_hook_event_that_failed_is_not_complete() {
    let scratch = Scratch::new();
    let payload = br#"{"hook_event_name":"Stop","session_id":"s"}"#;
    for extra in [
        "--debug",
        "--consumer /usr/bin/true --consumer-timeout-ms 1000",
    ] {
        let mut cmd = scratch.cli(&scratch.state());
        let args = format!("hooks event claude Stop --strict {extra}");
        cmd.args(args.split_whitespace());
        let out = run_cmd(&mut cmd, Some(payload));
        assert_eq!(out.status.code(), Some(1), "{extra}");
        let env = parse_json(&out.stderr);
        assert_eq!(env["status"], "findings");
        assert_eq!(env["complete"], false);
    }
}

/// Without --limit every matching row is returned, however many match, and
/// the answer is complete. --all asks for the same thing, so it cannot be
/// combined with a limit.
#[test]
fn bindings_returns_every_matching_row_unless_a_limit_is_given() {
    let scratch = Scratch::new();
    let state = scratch.state();
    write_bindings(&state, 101);
    let want =
        json!({"complete": true, "result": {"scanned": 101, "returned": 101, "truncated": false}});
    for cmd in ["bindings", "bindings --all"] {
        let out = cli_json(&state, cmd);
        assert!(out.0 == Some(0) && out.2.is_empty(), "{cmd}");
        assert_json_subset(&out.1, &want);
    }
    let out = cli_json(&state, "bindings --all --limit 5");
    assert_usage_err(&out, 2, None);
}

#[test]
fn published_tab_orders_are_read_and_one_refused_file_does_not_withhold_the_others() {
    let scratch = Scratch::new();
    let state = scratch.state();
    let tabs = state.join("tabs");
    // Drawn order, not sorted order (11 before 4). The first tab carries a v2 cache key;
    // the second carries bare decimal ids, which schema 1 still permits.
    let v2 = DRAWN_V2_MARKER;
    let put = |name: &str, body: &str| write_file(&tabs.join(name), body);
    let tab = |name: &str, ts: u64, schema: u8, win: u8, rest: &str| {
        put(
            name,
            &format!(r#"{{"published_at_ms":{ts},"schema":{schema},"window_id":{win},{rest}}}"#),
        );
    };
    tab(
        "0.json",
        1789884000123,
        1,
        0,
        &format!(
            r#""tabs":[{{"marker_ids":["{v2}"],"number":11,"text":" 11: braid "}},{{"marker_ids":["4","9"],"number":4,"text":" 4: construal "}}]"#
        ),
    );
    tab("12.json", 1789884000456, 1, 12, r#""tabs":[]"#);
    tab("3.json", 1789884000789, 3, 3, r#""tabs":[]"#);
    tab("7.json", 1789884000789, 1, 8, r#""tabs":[]"#);
    tab("9.json", 1789884000789, 1, 9, r#""tabs":[],"focused":true"#);
    tab("08.json", 1789884000789, 1, 8, r#""tabs":[]"#);
    tab(
        "5.json",
        1789884000789,
        1,
        5,
        r#""tabs":[{"marker_ids":["not-an-id"],"number":1,"text":" 1: x "}]"#,
    );
    put("notes.txt", "not a publication");

    let out = cli_json(&state, "tabs");
    assert_envelope(&out, 1, "findings", false);
    assert!(out.2.is_empty());
    let want = json!({
        "schema": 1, "command": "tabs",
        "result": {"windows": [
            {"window_id": 0, "published_at_ms": 1789884000123u64, "tabs": [
                {"number": 11, "text": " 11: braid ", "marker_ids": [v2]},
                {"number": 4, "marker_ids": ["4", "9"]}
            ]},
            {"window_id": 12}
        ]}
    });
    assert_json_subset(&out.1, &want);
    assert_eq!(diag_count(&out.1, Some("future_schema")), 1);
    assert_eq!(diag_count(&out.1, Some("record_invalid")), 4);
    assert_eq!(diag_count(&out.1, None), 5);
}

#[test]
fn attention_tabs_reads_a_file_the_plugin_encoder_wrote() {
    let scratch = Scratch::new();
    let state = scratch.state();
    fs::create_dir_all(&state).unwrap();
    let script = repo_file("tests/lua/support/write_tab_publication.lua");
    run_tab_encoder("luajit", &[&script], &state, None);

    let out = cli_json(&state, "tabs");
    assert_envelope_ok(&out);
    let want = json!({"windows": [{"window_id": 0, "tabs": [{"marker_ids": [DRAWN_V2_MARKER]}, {"marker_ids": ["4", "9"]}]}]});
    assert_json_subset(&out.1["result"], &want);
}

#[test]
fn lua_tab_publication_round_trips_identity() {
    let scratch = Scratch::new();
    let (socket, _listener) = scratch.bind_socket("gui.sock");
    let state = scratch.state();
    fs::create_dir_all(&state).unwrap();
    let desc = isolated_output(&format!("tab-source --socket {}", socket.display()));
    assert!(desc.status.success());
    let resp = parse_json(&desc.stdout);
    let script = repo_file("tests/lua/support/write_tab_publication.lua");
    let resp_str = String::from_utf8(desc.stdout).unwrap();
    let args = ["--config-file", &script, "show-keys", "--lua"];
    let env = Some(("ATTENTION_TAB_SOURCE_RESPONSE", resp_str.as_str()));
    let enc = run_tab_encoder("wezterm", &args, &state, env);

    let (windows, diags) = wezterm_attention::query::read_tab_publications(&state).unwrap();
    assert!(diags.is_empty(), "{diags:?}");
    assert_eq!(windows.len(), 1, "{}", String::from_utf8_lossy(&enc.stderr));
    let win = serde_json::to_value(&windows[0]).unwrap();
    let want = json!({"source": resp["result"], "tabs": [{"number": 11}, {"number": 4}]});
    assert_json_subset(&win, &want);
    assert!(win.get("relative_path").is_none());
    let inc = resp["result"]["incarnation_id"].as_str().unwrap();
    let file = state.join(format!("tabs/{inc}-0.json"));
    assert!(file.exists());
    // Same-number legacy data remains distinct, even when the new writer exists.
    let legacy = r#"{"schema":1,"window_id":0,"published_at_ms":1,"tabs":[]}"#;
    fs::write(state.join("tabs/0.json"), legacy).unwrap();
    let (wins, _) = wezterm_attention::query::read_tab_publications(&state).unwrap();
    assert_eq!(wins.len(), 2);
    let mut bad = parse_json(&fs::read(&file).unwrap());
    bad["source"]["realm_id"] = json!("0".repeat(64));
    fs::write(&file, serde_json::to_vec(&bad).unwrap()).unwrap();
    let (valid, refused) = wezterm_attention::query::read_tab_publications(&state).unwrap();
    assert_eq!(valid.len(), 1);
    assert_eq!(refused.len(), 1);
}

#[test]
fn tabs_cli_checks_exact_source_without_autostart_or_global_failure() {
    let scratch = Scratch::new();
    let (socket, _listener) = scratch.bind_socket("gui.sock");
    let raw = wezterm_attention::query::read_tab_source(socket.to_str().unwrap()).unwrap();
    let source = serde_json::to_value(raw).unwrap();
    let state = scratch.state();
    let inc = source["incarnation_id"].as_str().unwrap();
    for id in [0, 1] {
        let body = json!({
            "schema": 2,
            "source": source,
            "window_id": id,
            "published_at_ms": 7,
            "tabs": [],
        });
        let p = state.join(format!("tabs/{inc}-{id}.json"));
        write_file(&p, serde_json::to_vec(&body).unwrap());
    }
    let calls = scratch.0.join("calls");
    let sock = source["socket_path"].as_str().unwrap();
    let hdr = format!(
        "[ \"$*\" = '--skip-config cli --prefer-mux --no-auto-start list --format json' ] || exit 8\n\
         [ \"$WEZTERM_UNIX_SOCKET\" = '{sock}' ] || exit 9\n\
         [ -z \"$UNRELATED_TEST_VALUE\" ] || exit 10\nprintf x >> '{}'\n",
        calls.display()
    );
    let check = |body: &str, status: &str, reason: Option<&str>| {
        scratch.script("wezterm", &format!("{hdr}{body}"));
        fs::write(&calls, "").unwrap();
        let started = Instant::now();
        let mut cmd = cli_at(&state);
        cmd.env("PATH", &scratch.0).arg("tabs");
        cmd.env("WEZTERM_UNIX_SOCKET", "/wrong/caller.sock");
        cmd.env("UNRELATED_TEST_VALUE", "must-not-cross");
        let out = json_cmd(&mut cmd, None);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_envelope_ok(&out);
        assert_eq!(fs::read_to_string(&calls).unwrap(), "x");
        assert_eq!(out.1["diagnostics"], json!([]));
        let windows = out.1["result"]["windows"].as_array().unwrap();
        let window1_status = if reason.is_some() {
            "unavailable"
        } else {
            "not_listed"
        };
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0]["published_at_ms"].as_u64(), Some(7));
        assert_eq!(windows[0]["window_check"]["status"], status);
        assert_eq!(windows[1]["window_check"]["status"], window1_status);
        assert_eq!(
            windows[0]["window_check"]["checked_at_ms"],
            windows[1]["window_check"]["checked_at_ms"]
        );
        assert_eq!(
            windows[0]["window_check"]
                .get("reason")
                .and_then(Value::as_str),
            reason
        );
    };
    let bad = |body: &str, reason: &str| check(body, "unavailable", Some(reason));
    check(
        "printf '%s' '[{\"pane_id\":1,\"window_id\":0}]'",
        "present",
        None,
    );
    bad("printf '%s' '[{\"pane_id\":1}]'", "inventory_invalid");
    bad("printf '%s' 'bad json'", "inventory_invalid");
    bad("exit 7", "probe_unavailable");
    bad("exec /bin/sleep 30", "probe_unavailable");
}

#[test]
#[ignore = "opens a disposable GUI with isolated configuration and state"]
fn disposable_gui_publishes_its_own_source() {
    let wezterm = executables::resolve("wezterm");
    let child_path = executables::child_path(&[], &[&wezterm]);
    struct Gui(std::process::Child);
    impl Drop for Gui {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let scratch = Scratch::new();
    let pkg = scratch.0.join("package");
    copy_ext(Path::new(&repo_file("plugin")), &pkg.join("plugin"), "lua");
    let copies = [
        (repo_file("protocol/v2.json"), "protocol/v2.json"),
        (repo_file("bin/attention"), "bin/attention"),
        (
            env!("CARGO_BIN_EXE_attention").into(),
            "libexec/attention-rs",
        ),
    ];
    for (src, dst) in copies {
        let dest = pkg.join(dst);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(src, dest).unwrap();
    }
    let cfg = scratch.0.join("config.lua");
    let report = scratch.0.join("report.json");
    let log = scratch.0.join("gui.log");
    let state = scratch.state();
    fs::write(
        &cfg,
        r#"
local wezterm = require('wezterm')
local probe = { spawned=0 }
local spawn = wezterm.run_child_process
wezterm.run_child_process = function(args)
  probe.spawned = probe.spawned + 1
  local ok, out, err = spawn(args)
  probe.success = ok
  return ok, out, err
end
wezterm.log_error = function(message) probe.log = message end
package.path = os.getenv('ATTENTION_GUI_PACKAGE') .. '/?/init.lua;' .. package.path
local attention = require('plugin')
local config = {
  check_for_updates=false, automatically_reload_config=false,
  status_update_interval=100, initial_cols=60, initial_rows=12,
  window_close_confirmation='NeverPrompt', default_prog={'/bin/sleep','120'},
}
attention.apply_to_config(config, {
  dir=os.getenv('ATTENTION_GUI_STATE'), review_key=false, mute_key=false, auto_clear={}, request_redraw=false,
})
wezterm.on('update-status', function(window)
  local source = attention._internal.tab_source()
  if source then window:set_right_status('source acquired') end
    local file = assert(io.open(os.getenv('ATTENTION_GUI_REPORT'), 'w'))
    file:write(wezterm.json_encode({source=source, probe=probe, socket=os.getenv('WEZTERM_UNIX_SOCKET'), window_id=window:window_id()}))
    file:close()
end)
return config
"#,
    )
    .unwrap();
    let mut gui_cmd = Command::new(&wezterm);
    gui_cmd
        .env_clear()
        .env("PATH", child_path)
        .env("ATTENTION_GUI_PACKAGE", pkg);
    gui_cmd
        .env("ATTENTION_GUI_STATE", &state)
        .env("ATTENTION_GUI_REPORT", &report);
    let args = format!(
        "--config-file {} start --always-new-process --no-auto-connect --class attention-test-{}",
        cfg.display(),
        Uuid::new_v4()
    );
    gui_cmd.args(args.split_whitespace());
    gui_cmd.stdin(Stdio::null()).stdout(Stdio::null());
    let mut gui = Gui(gui_cmd
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap());
    let ready = || {
        if let Ok(b) = fs::read(&report)
            && let Ok(v) = serde_json::from_slice::<Value>(&b)
            && let Ok((ws, d)) = wezterm_attention::query::read_tab_publications(&state)
            && d.is_empty()
            && ws.iter().any(|w| w.source.is_some())
        {
            return Some((v, ws));
        }
        assert!(
            gui.0.try_wait().unwrap().is_none(),
            "GUI exited before publication"
        );
        None
    };
    let on_timeout = || {
        let r = fs::read_to_string(&report).unwrap_or_default();
        let l = fs::read_to_string(&log).unwrap_or_default();
        format!("GUI did not publish: report={r}, log={l}")
    };
    let (obs, windows) = poll_until(30, ready, on_timeout);
    let source = &obs["source"];
    let sock = source["socket_path"].as_str().unwrap();
    let cli = |args: &str| {
        let mut c = Command::new(&wezterm);
        c.env_clear().env("WEZTERM_UNIX_SOCKET", sock);
        let full = format!("--skip-config cli --no-auto-start {args}");
        c.args(full.split_whitespace()).output().unwrap()
    };
    let list = || -> Vec<Value> {
        let out = cli("list --format json");
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert!(list().iter().any(|r| r["window_id"] == obs["window_id"]));
    assert!(
        windows
            .iter()
            .any(|w| serde_json::to_value(&w.source).unwrap() == *source)
    );
    println!("GUI source acquisition, real formatter publication and exact-socket window ID agree");
    let want = json!({"spawned": 1, "success": true});
    assert_json_subset(&obs["probe"], &want);

    let spawned = cli("spawn --new-window -- /bin/sleep 120");
    assert!(spawned.status.success());
    let pane = String::from_utf8(spawned.stdout).unwrap().trim().to_owned();
    let rows = list();
    let row = rows
        .iter()
        .find(|r| r["pane_id"].as_u64().map(|id| id.to_string()).as_deref() == Some(&pane))
        .unwrap();
    let second = row["window_id"].as_u64().unwrap();
    let inc = source["incarnation_id"].as_str().unwrap();
    let second_file = state.join(format!("tabs/{inc}-{second}.json"));
    poll_until(
        15,
        || second_file.exists().then_some(()),
        || "second window did not publish".into(),
    );
    let snaps = scratch.0.join("snapshots");
    copy_ext(&state.join("tabs"), &snaps.join("tabs"), "json");
    assert!(cli(&format!("kill-pane --pane-id {pane}")).status.success());
    let gone = || {
        list()
            .iter()
            .all(|r| r["window_id"].as_u64() != Some(second))
            .then_some(())
    };
    poll_until(10, gone, || "closed test window remains listed".into());
    let mut tabs_cmd = cli_at(&snaps);
    tabs_cmd.env("PATH", wezterm.parent().unwrap()).arg("tabs");
    let out = json_cmd(&mut tabs_cmd, None);
    assert_envelope_ok(&out);
    let windows = out.1["result"]["windows"].as_array().unwrap();
    let has_win = |id: &Value, st: &str| {
        windows.iter().any(|w| {
            w["window_id"] == *id && w["source"] == *source && w["window_check"]["status"] == st
        })
    };
    assert!(has_win(&json!(second), "not_listed"));
    assert!(has_win(&obs["window_id"], "present"));
    println!(
        "Saved publications distinguish the closed window from the surviving window in the same GUI"
    );
}

#[test]
fn a_state_root_that_has_published_no_tab_order_answers_completely() {
    let scratch = Scratch::new();
    let state = scratch.state();
    fs::create_dir_all(&state).unwrap();
    let default = cli_at(&state).arg("tabs").output().unwrap();
    let explicit = cli_at(&state).args(["tabs", "--json"]).output().unwrap();
    assert_eq!(default.status.code(), Some(0));
    assert_eq!(default.stdout, explicit.stdout, "tabs is a read command");
    let want = json!({"status": "ok", "complete": true, "result": {"windows": []}});
    assert_json_subset(&parse_json(&default.stdout), &want);
    assert!(!state.join("tabs").exists());
}

#[test]
fn a_variable_that_is_not_utf8_is_skipped_instead_of_stopping_every_command() {
    let scratch = Scratch::new();
    let state = scratch.state();
    fs::create_dir_all(&state).unwrap();
    let bad = std::ffi::OsStr::from_bytes(b"latin-1 \xe9t\xe9");
    let mut tabs_cmd = cli_at(&state);
    let tabs = json_cmd(tabs_cmd.arg("tabs").env("SOME_LOCALE_VALUE", bad), None);
    assert_eq!(tabs.0, Some(0));
    assert_eq!(tabs.1["complete"].as_bool(), Some(true));

    let mut hook_cmd = cli_at(&state);
    hook_cmd
        .args(["hooks", "event", "claude", "Stop"])
        .env("SOME_LOCALE_VALUE", bad);
    let hook = hook_cmd.stdin(Stdio::null()).output().unwrap();
    assert_eq!(hook.status.code(), Some(0), "{hook:?}");
    assert!(!String::from_utf8_lossy(&hook.stderr).contains("panicked"));
}

#[test]
fn a_pane_listing_runs_the_cli_beside_the_mux_server_and_never_starts_a_server() {
    let installed = trusted_scratch::TrustedScratch::new();
    let server_ran = installed.0.join("server-ran");
    let args_file = installed.0.join("arguments");
    let server_body = format!("printf ran > '{}'", server_ran.display());
    let server = installed.executable("wezterm-mux-server", &server_body);
    let cli_body = format!(
        "printf '%s' \"$*\" > '{}'\nprintf '[]'",
        args_file.display()
    );
    installed.executable("wezterm", &cli_body);
    let (out, _) = publish_socket_with(&[("WEZTERM_EXECUTABLE", &server)]);
    assert_eq!(out.0, Some(0), "{}", out.1);
    let want = json!({"complete": true, "result": {"attempted": 0, "published": 0, "launches_published": 0, "skipped": 0}});
    assert_json_subset(&out.1, &want);
    assert!(!server_ran.exists(), "the mux server must never be run");
    let recorded = fs::read_to_string(args_file).unwrap();
    assert_eq!(
        recorded,
        "--skip-config cli --prefer-mux --no-auto-start list --format json"
    );
}

#[test]
fn a_failed_pane_listing_names_the_executable_and_how_it_failed() {
    let installed = trusted_scratch::TrustedScratch::new();
    let cli = installed.executable("wezterm", "exit 7");
    let (out, _) = publish_socket_with(&[("WEZTERM_EXECUTABLE_DIR", &installed.0)]);
    assert_eq!(diag_code(&out.1), "realm_unavailable");
    let want = format!(
        "wezterm cli list via {} exited with status 7",
        cli.display()
    );
    assert_eq!(diag_msg(&out.1), want);
}

#[test]
fn a_descendant_holding_the_listing_output_open_is_killed_at_the_deadline() {
    let installed = trusted_scratch::TrustedScratch::new();
    let holder = installed.0.join("holder");
    let body = format!(
        "/bin/sleep 30 &\nprintf '%s' $! > '{}'\nexit 0",
        holder.display()
    );
    let cli = installed.executable("wezterm", &body);
    let (out, elapsed) = publish_socket_with(&[("WEZTERM_EXECUTABLE_DIR", &installed.0)]);
    assert!(
        elapsed < Duration::from_secs(10),
        "held pipe timed out: {elapsed:?}"
    );
    let want = format!(
        "wezterm cli list via {} timed out after 5000 ms",
        cli.display()
    );
    assert_eq!(diag_msg(&out.1), want);
    let pid = fs::read_to_string(holder).unwrap();
    let mut kill = Command::new("/bin/kill");
    let alive = kill
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!alive.success(), "the descendant outlived the deadline");
}

#[test]
fn a_reader_that_closes_stdout_early_does_not_make_the_cli_panic() {
    let mut ends = [0; 2];
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
    unsafe { libc::close(ends[0]) };
    let mut cmd = isolated_cli();
    cmd.args(["hooks", "describe", "--provider", "claude"]);
    cmd.stdout(unsafe { Stdio::from_raw_fd(ends[1]) })
        .stderr(Stdio::piped());
    let out = cmd.output().unwrap();
    assert!(
        out.status.code() == Some(0) && out.stderr.is_empty(),
        "{out:?}"
    );
}

#[test]
fn printed_json_escapes_c1_control_characters_and_keeps_their_value() {
    let arg = "--unknown\u{9b}31m";
    let out = isolated_cli().args(["bindings", arg]).output().unwrap();
    assert!(!out.stdout.windows(2).any(|p| p == [0xc2, 0x9b]));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("\\u009b"), "{text}");
    let env: Value = serde_json::from_str(&text).unwrap();
    assert!(diag_msg(&env).contains(arg));
}

#[test]
fn a_query_that_could_not_run_is_incomplete_and_exits_one() {
    let scratch = Scratch::new();
    for (args, root) in [
        ("tabs", "relative/state"),
        ("bindings --all", "relative/state"),
        ("bindings --socket /missing.sock", "/unused/state"),
    ] {
        let mut cmd = scratch.cli(Path::new(root));
        let out = json_cmd(cmd.args(args.split_whitespace()), None);
        assert_eq!(out.0, Some(1), "{args}");
        assert_eq!(out.1["complete"].as_bool(), Some(false), "{args}");
    }
}

/// An apply that set out to remove a file and could not has not done what it
/// reports: its answer is incomplete, it exits 1, and the file is still
/// there. The preview of the same state decides the same thing and removes
/// nothing, so it stays complete.
#[test]
fn a_sweep_apply_whose_removal_failed_is_incomplete_and_exits_one() {
    let scratch = Scratch::new();
    let state = scratch.state();
    let tabs = state.join("tabs");
    // An order naming no tab is one sweep collects.
    let order = tabs.join("10.json");
    write_file(
        &order,
        r#"{"published_at_ms":1,"schema":1,"tabs":[],"window_id":10}"#,
    );
    set_mode(&state, 0o700);
    set_mode(&tabs, 0o500);
    let preview = run_json(&scratch, "sweep --json", None);
    let applied = run_json(&scratch, "sweep --apply --json", None);
    set_mode(&tabs, 0o700);
    assert_eq!(preview.0, Some(0));
    assert_eq!(preview.1["complete"].as_bool(), Some(true));
    assert_eq!(applied.0, Some(1));
    assert_eq!(applied.1["complete"].as_bool(), Some(false));
    assert!(diag_count(&applied.1, None) > 0);
    assert!(order.exists());
}

#[test]
fn doctor_findings_beside_a_complete_report_exit_zero() {
    let scratch = Scratch::new();
    let state = scratch.state();
    fs::create_dir_all(&state).unwrap();
    set_mode(&state, 0o755);
    let out = run_json(&scratch, "doctor --json", None);
    assert_envelope(&out, 0, "findings", true);
}

#[test]
fn a_hook_command_never_exits_two_and_says_why_on_stderr() {
    let scratch = Scratch::new();
    let run = |args: &str, stdin: &[u8]| {
        let mut c = scratch.cli(&scratch.state());
        run_cmd(c.args(args.split_whitespace()), Some(stdin))
    };
    let payload = br#"{"hook_event_name":"Stop","session_id":"s"}"#.as_slice();
    let check_event = |extra: &str, stdin: &[u8]| {
        for strict in [false, true] {
            let flag = if strict { "--strict" } else { "" };
            let out = run(&format!("hooks event claude Stop {extra} {flag}"), stdin);
            assert_eq!(out.status.code(), Some(i32::from(strict)), "{extra}");
            assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{extra}");
        }
    };
    check_event("--no-such-flag", payload);
    check_event("--consumer relative", payload);
    check_event("--consumer /bin/true --consumer-timeout-ms 0", payload);
    check_event("", b"");
    check_event("", b"{");
    for (cmd, expected) in [
        ("hooks event claude", 0),
        ("hooks event claude --strict", 1),
        ("hooks evnet claude Stop", 1),
        ("hooks claim --no-such-flag", 1),
        ("hooks publish --json --quiet", 1),
        ("hooks describe --provider unsupported", 1),
    ] {
        assert_eq!(run(cmd, b"").status.code(), Some(expected), "{cmd}");
    }
}

/// Doctor reads this machine's processes, which no environment here can hide:
/// a running Codex shared server whose hooks call Attention makes this report
/// `findings` (`session_detached`), and the test fails for that reason alone.
#[test]
fn doctor_that_had_nothing_to_look_at_says_unobserved_not_healthy() {
    let scratch = Scratch::new();
    let mut cmd = scratch.cli(&scratch.0.join("never-created"));
    let out = json_cmd(cmd.args(["doctor", "--json"]), None);
    assert_envelope(&out, 0, "unobserved", true);
}

/// Doctor and sweep print the JSON envelope on their own, as the read
/// commands do: what they found is in it, and stderr stays empty. A usage
/// error is an envelope too.
#[test]
fn doctor_and_sweep_print_the_json_envelope_by_default() {
    let scratch = Scratch::new();
    let bad_id = "c".repeat(64);
    write_unreadable_binding(
        &scratch.state(),
        "00000000-0000-4000-8000-000000000701",
        &bad_id,
    );
    for cmd in ["doctor", "sweep"] {
        let out = run_json(&scratch, cmd, None);
        let req = run_json(&scratch, &format!("{cmd} --json"), None);
        assert_envelope(&out, 0, "findings", true);
        assert!(out.2.is_empty() && out.1["command"] == cmd, "{cmd}");
        assert_eq!(out.1["diagnostics"], req.1["diagnostics"], "{cmd}");
        assert!(diag_count(&out.1, Some("record_invalid")) > 0, "{cmd}");
        let bad = run_json(&scratch, &format!("{cmd} --no-such-flag"), None);
        assert_usage_err(&bad, 2, None);
    }
}

/// A diagnostic names a command for help only when that command helps with
/// it in particular: a usage error names its command's `--help`. Every other
/// diagnostic, the ones doctor prints included, has no `help`, and printed as
/// text it has no `help:` line.
#[test]
fn only_a_usage_error_names_a_command_for_help() {
    let scratch = Scratch::new();
    let state = scratch.state();
    let bid = "c".repeat(64);
    write_unreadable_binding(&state, "00000000-0000-4000-8000-000000000701", &bid);
    let (_, doctor, _) = run_json(&scratch, "doctor", None);
    let diags = doctor["diagnostics"].as_array().unwrap();
    assert!(!diags.is_empty() && diags.iter().all(|d| d.get("help").is_none()));
    let bad = run_json(&scratch, "doctor --no-such-flag", None);
    assert_usage_err(&bad, 2, Some("attention doctor --help"));

    let run = |args: &str| {
        let mut c = scratch.cli(&state);
        run_cmd(c.args(args.split_whitespace()), None)
    };
    // A hook's usage error names its own help too: an empty stdin is one.
    let hook = run("hooks event claude Stop --debug");
    assert_eq!(hook.status.code(), Some(0));
    let hook_env = parse_json(&hook.stderr);
    assert_eq!(hook_env["status"], "usage_error");
    assert_eq!(
        hook_env["diagnostics"][0]["help"],
        "attention hooks event --help"
    );

    // Without a launch, mark fails past its command line.
    let failed = run("mark thinking");
    let failed_stderr = String::from_utf8(failed.stderr).unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert!(failed_stderr.starts_with("attention: "));
    assert!(!failed_stderr.lines().any(|l| l.starts_with("help:")));

    let misused = run("mark review --frame 3");
    let misused_stderr = String::from_utf8(misused.stderr).unwrap();
    assert_eq!(misused.status.code(), Some(2));
    assert!(
        misused_stderr
            .lines()
            .any(|l| l == "help: attention mark --help")
    );
}

/// `checks add` and `checks remove` change one entry of `checks.json` by the
/// rules `hooks event` reads it with, so an installer need not copy them. The
/// file carries no owner: a different check under the same name is refused
/// by both. An entry no file could hold is a usage error, and a change after
/// which hooks would run none of the file's checks, or any command on a file
/// they would not use, leaves the file as it was.
#[test]
fn checks_add_and_remove_change_one_entry_and_refuse_the_rest() {
    let scratch = Scratch::new();
    let state = scratch.state();
    let file = state.join("checks.json");
    let refused = |verb: &str, entry: &Value, code: &str| {
        let before = fs::read(&file).ok();
        let out = checks_command(&state, verb, entry);
        let (exit, status) = if code == "bad_usage" {
            (2, "usage_error")
        } else {
            (1, "unavailable")
        };
        assert_envelope(&out, exit, status, false);
        assert_eq!(diag_code(&out.1), code, "{}", out.1);
        assert_eq!(fs::read(&file).ok(), before, "{}", out.1);
        out.1
    };
    let changed = |verb: &str, entry: &Value, expected: bool, checks: &[&Value]| {
        let out = checks_command(&state, verb, entry);
        assert_eq!(out.0, Some(0), "{}", out.1);
        assert_eq!(out.1["command"], format!("checks {verb}"));
        assert_eq!(out.1["result"], json!({"changed": expected}));
        // Read with the hooks' own reader so we assert what hooks would actually run.
        let kept = match wezterm_attention::check_file::read(&state) {
            wezterm_attention::check_file::Read::Absent => json!([]),
            wezterm_attention::check_file::Read::Valid(entries) => json!(entries),
            wezterm_attention::check_file::Read::Invalid(d) => panic!("{d:?}"),
        };
        assert_eq!(kept, json!(checks), "{}", out.1);
    };
    let prompt = check_entry("UserPromptSubmit", "wezpup", Some(300));
    let tool = check_entry("PreToolUse", "wezpup", Some(300));
    let other = check_entry("PreToolUse", "other", None);

    changed("remove", &tool, false, &[]);
    assert!(!state.exists());

    changed("add", &prompt, true, &[&prompt]);
    assert_eq!(file_mode(&state), 0o700);
    assert_eq!(file_mode(&file), 0o600);
    let written = fs::read(&file).unwrap();
    changed("add", &prompt, false, &[&prompt]);
    assert_eq!(fs::read(&file).unwrap(), written);
    changed("add", &tool, true, &[&prompt, &tool]);
    changed("add", &other, true, &[&prompt, &tool, &other]);

    let conflict = check_entry("PreToolUse", "wezpup", Some(100));
    let msg = refused("add", &conflict, "record_invalid");
    assert!(
        diag_msg(&msg).contains("wezpup:300ms=/usr/bin/true"),
        "{msg}"
    );
    let refuse_case = |verb, ev, name, ms, code| {
        refused(verb, &check_entry(ev, name, ms), code);
    };
    refuse_case("remove", "PreToolUse", "wezpup", None, "record_invalid");
    // A mistyped event is a usage error, not "already removed".
    refuse_case("remove", "PretoolUse", "wezpup", Some(300), "bad_usage");
    refuse_case("add", "PreToolUse", "Upper", None, "bad_usage");
    let mut rel = check_entry("PreToolUse", "late", None);
    rel["executable"] = json!("true");
    refused("add", &rel, "bad_usage");

    // Exhausting the event budget leaves no room for a second check, which would disable all checks.
    let max_ms = wezterm_attention::hold_check::MAX_BUDGET_MS;
    let whole = check_entry("UserPromptSubmit", "whole", Some(max_ms));
    changed("remove", &prompt, true, &[&tool, &other]);
    changed("add", &whole, true, &[&tool, &other, &whole]);
    refuse_case("add", "UserPromptSubmit", "late", None, "record_invalid");
    changed("remove", &whole, true, &[&tool, &other]);
    changed("remove", &tool, true, &[&other]);
    changed("remove", &tool, false, &[&other]);

    set_mode(&file, 0o620);
    refused("add", &tool, "state_permissions");
    refused("remove", &other, "state_permissions");
    assert_eq!(file_mode(&file), 0o620);
    set_mode(&file, 0o600);

    // Hooks follow symlinks and atomic rename would replace the link, so refuse instead.
    let elsewhere = scratch.0.join("kept-elsewhere.json");
    fs::rename(&file, &elsewhere).unwrap();
    symlink(&elsewhere, &file).unwrap();
    let before = fs::read(&elsewhere).unwrap();
    let out = checks_command(&state, "add", &tool);
    assert_eq!(out.0, Some(1), "{}", out.1);
    assert!(
        fs::symlink_metadata(&file)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&elsewhere).unwrap(), before);
}

/// Installers that add at once each keep their entry: the read and the
/// replace happen under one lock.
#[test]
fn checks_added_at_once_are_all_kept() {
    let scratch = Scratch::new();
    let state = scratch.state();
    let mut names: Vec<String> = (0..12).map(|i| format!("check{i}")).collect();
    let adds: Vec<_> = names
        .iter()
        .map(|name| {
            let entry = check_entry("PreToolUse", name, None);
            let state = state.clone();
            std::thread::spawn(move || checks_command(&state, "add", &entry))
        })
        .collect();
    for add in adds {
        assert_eq!(add.join().unwrap().0, Some(0));
    }
    let file = parse_json(&fs::read(state.join("checks.json")).unwrap());
    let rows = file["checks"].as_array().unwrap();
    let mut kept: Vec<_> = rows
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_owned())
        .collect();
    kept.sort();
    names.sort();
    assert_eq!(kept, names);
}

/// A command line `checks add` cannot use is answered with its own JSON
/// envelope, as the other commands that print one by default are.
#[test]
fn a_checks_command_line_that_cannot_be_used_is_a_json_usage_error() {
    let out = isolated_json("checks add --provider codex --kind loud");
    assert_usage_err(&out, 2, Some("attention checks add --help"));
    assert_eq!(out.1["command"], "checks add");
}

/// A state root that names a file is refused, and the file keeps its mode.
#[test]
fn checks_commands_leave_a_file_named_as_the_state_root_alone() {
    let scratch = Scratch::new();
    let state = scratch.state();
    fs::write(&state, "not a directory\n").unwrap();
    set_mode(&state, 0o644);
    let entry = check_entry("PreToolUse", "wezpup", None);
    for verb in ["add", "remove"] {
        let out = checks_command(&state, verb, &entry);
        assert_eq!(out.0, Some(1), "{}", out.1);
        assert_eq!(diag_code(&out.1), "state_permissions", "{}", out.1);
        assert_eq!(file_mode(&state), 0o644, "{verb}");
    }
}

/// A command that cannot take the lock within its time says so and writes
/// nothing.
#[test]
fn a_checks_command_that_cannot_take_the_lock_writes_nothing() {
    let scratch = Scratch::new();
    let state = scratch.state();
    let entry = check_entry("PreToolUse", "wezpup", None);
    let lock = state.join(".checks.lock");
    let out = wezterm_attention::records::with_lock(&lock, Duration::from_secs(1), || {
        Ok(checks_command(&state, "add", &entry))
    })
    .unwrap();
    assert_eq!(out.0, Some(1), "{}", out.1);
    assert_eq!(diag_code(&out.1), "probe_unavailable", "{}", out.1);
    assert!(!state.join("checks.json").exists());
}
