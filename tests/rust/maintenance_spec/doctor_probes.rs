//! What doctor asks of the machine, and what it says when it could not ask.

use super::*;
use wezterm_attention::wezterm::{ControllingTerminal, ProcessStart};

/// Copies pane 42's claim to other pane ids, as other claimed panes.
fn claim_more_panes(setup: &Setup, panes: &[&str]) {
    let root = setup.root();
    let claim = read_json(&setup.pane_dir().join("claim.json"));
    for pane in panes {
        let other = setup.address_for(pane);
        let copy = merge_json(claim.clone(), json!({"address": other}));
        atomic_replace(&pane_dir(&root, &other).join("claim.json"), &copy).expect("claim copy");
    }
}

/// One process listing answers for every claim. Each listing reads every
/// process's environment and takes tens of milliseconds, so one per claim
/// would make doctor take seconds on a machine with a few hundred claims.
#[test]
fn doctor_takes_one_process_listing_however_many_claims() {
    let setup = Setup::bound();
    claim_more_panes(&setup, &["43", "44", "45"]);
    setup.panes.set(Vec::new());
    let probe = StubProcessProbe::listed("");
    setup.doctor_with_probe(&probe);
    assert_eq!(probe.single_looks(), 0);
    assert_eq!(probe.listings(), 1);
}

/// With no state, no claims and no pane around it, doctor checked nothing,
/// and "healthy" would say it had. Each probe that found nothing to check
/// says unobserved, and `unobserved` lists exactly those probes.
#[test]
fn doctor_on_an_empty_setup_says_what_it_could_not_observe() {
    let setup = Setup::new();
    let (result, diagnostics) =
        setup.doctor_with(&BTreeMap::new(), &setup.processes, &SystemProcessInspector);
    let unobserved = result["unobserved"].as_array().expect("unobserved");
    for name in [
        "permissions",
        "state_files",
        "socket",
        "processes",
        "environment",
        "checks",
    ] {
        assert_probe(&result, name, "unobserved");
        assert!(unobserved.contains(&json!(name)), "{name}: {result}");
    }
    assert_probe(&result, "versions", "healthy");
    let nothing: Vec<Value> = result["probes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["status"] == "unobserved")
        .map(|p| p["name"].clone())
        .collect();
    assert_eq!(result["unobserved"], json!(nothing), "{result}");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// Run inside a pane whose server identity nothing has published, doctor
/// says so where only a claiming shell could publish it: that is the setup
/// where hooks run and nothing ever shows. Where an agent can claim its own
/// pane, nothing publishes the identity before the first agent starts, and
/// the agent's hook publishes it, so there is nothing yet to check.
#[test]
fn doctor_in_a_pane_nothing_has_published_reports_it_where_no_agent_can_claim() {
    let setup = Setup::new();
    let doctor = |env: &BTreeMap<String, String>, supported: bool| {
        setup.doctor_with(env, &setup.processes, &StubProcesses::self_claim(supported))
    };
    let mut switched_off = setup.env.clone();
    switched_off.insert("WEZTERM_ATTENTION_ENABLE_SELF_CLAIM".into(), "0".into());
    for (env, supported) in [(&switched_off, true), (&setup.env, false)] {
        let (result, diagnostics) = doctor(env, supported);
        assert_probe(&result, "environment", "finding");
        assert_diagnostic(&diagnostics, DiagnosticCode::IdentityUnpublished);
    }

    let (result, diagnostics) = doctor(&setup.env, true);
    assert_probe(&result, "environment", "unobserved");
    assert_no_diagnostic(&diagnostics, DiagnosticCode::IdentityUnpublished);

    setup.claim_and_bind();
    for (env, supported) in [
        (&setup.env, true),
        (&switched_off, true),
        (&setup.env, false),
    ] {
        let (result, diagnostics) = doctor(env, supported);
        assert_probe(&result, "environment", "healthy");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }
}

fn codex_daemon(home: &Path) -> String {
    format!(
        "codex app-server --listen unix:// --managed-daemon CODEX_HOME={}",
        home.display()
    )
}

/// A Codex session that joins a shared server runs its hooks there, in no
/// pane, so Attention refuses every event and Codex shows none of the
/// refusals. Doctor names such a server when the `CODEX_HOME` it serves has
/// hooks that call Attention, and leaves alone one whose hooks do not, and
/// the desktop app's private server, which no terminal session can join.
#[test]
fn doctor_names_a_codex_shared_server_whose_hooks_call_attention() {
    let setup = Setup::new();
    let homes = setup._scratch.0.join("codex");
    let calling = homes.join("calling");
    let other = homes.join("other");
    write_bytes(
        &calling.join("hooks.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event codex Stop"}]}]}}"#,
    );
    write_bytes(&other.join("hooks.json"), r#"{"hooks":{}}"#);
    let doctor = |listing: String| setup.doctor_with_probe(&StubProcessProbe::listed(listing));

    let (result, diagnostics) = doctor(format!(
        "{}\n{}",
        codex_daemon(&calling),
        codex_daemon(&other)
    ));
    assert_probe(&result, "codex_server", "finding");
    let named = assert_single_diagnostic(&diagnostics, DiagnosticCode::SessionDetached);
    assert_eq!(
        named.context.get("codex_home"),
        Some(&json!(calling.display().to_string()))
    );

    let desktop = format!(
        "codex app-server --analytics-default-enabled CODEX_HOME={}",
        calling.display()
    );
    let (result, diagnostics) = doctor(format!("{}\n{desktop}", codex_daemon(&other)));
    assert_probe(&result, "codex_server", "healthy");
    assert_no_diagnostic(&diagnostics, DiagnosticCode::SessionDetached);

    assert_probe(&doctor(desktop).0, "codex_server", "unobserved");

    write_bytes(
        &other.join("config.toml"),
        "[[hooks.Stop.hooks]]\ncommand = \"attention hooks event codex Stop\"\n",
    );
    let (result, _) = doctor(codex_daemon(&other));
    assert_probe(&result, "codex_server", "finding");

    // Codex runs no hook of a file that is not JSON.
    write_bytes(&other.join("hooks.json"), "{");
    let (result, _) = doctor(codex_daemon(&other));
    assert_probe(&result, "codex_server", "healthy");
}

/// Hooks that exist and cannot be read may call Attention, so their server is
/// reported; a listing that failed leaves the probe unavailable, not
/// unobserved, so doctor says its report is incomplete.
#[test]
fn doctor_reports_a_codex_server_it_cannot_rule_out() {
    let setup = Setup::new();
    let unreadable = setup._scratch.0.join("codex-unreadable");
    fs::create_dir_all(unreadable.join("hooks.json")).expect("hooks.json as a directory");
    let (result, diagnostics) =
        setup.doctor_with_probe(&StubProcessProbe::listed(codex_daemon(&unreadable)));
    assert_probe(&result, "codex_server", "finding");
    assert_diagnostic(&diagnostics, DiagnosticCode::SessionDetached);
    assert_probe(
        &setup.doctor_with_probe(&StubProcessProbe::failed()).0,
        "codex_server",
        "unavailable",
    );
}

/// The pid, start and boot of the Claude Code process [`one_host`] runs.
const HOST_PID: i32 = 4321;
const HOST_STARTED_USEC: u32 = 7;
const BOOT: &str = "0f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b";
/// The terminal device numbers of panes 42 (`/dev/ttys888`) and 43
/// (`/dev/ttys889`) in [`one_host`].
const PANE_DEVICE: u64 = 0x1000_0378;
const OTHER_PANE_DEVICE: u64 = 0x1000_0379;

/// The host at `HOST_PID`, on pane 42's terminal.
fn host_facts() -> ProcessFacts {
    ProcessFacts {
        parent_pid: 1,
        process_group: HOST_PID,
        terminal: ControllingTerminal::Device(PANE_DEVICE),
        terminal_foreground_group: HOST_PID,
        uid: 501,
        start: ProcessStart {
            seconds: 1_700_000_000,
            microseconds: HOST_STARTED_USEC,
        },
        traced: false,
        zombie: false,
    }
}

/// A process table where only the host at `HOST_PID` can run, with `facts`
/// while it does.
fn one_host(facts: Option<ProcessFacts>) -> StubProcesses {
    StubProcesses::host(
        HOST_PID,
        facts,
        BOOT,
        vec![
            ("/dev/ttys888", PANE_DEVICE),
            ("/dev/ttys889", OTHER_PANE_DEVICE),
        ],
    )
}

/// Records `pid` as the host of `provider`'s binding of `session`, as a prompt
/// hook that proved it would.
fn record_host(setup: &Setup, provider: &str, session: &str, pid: i32) {
    let launch = setup.launch_id();
    let record = binding_record(
        "host",
        &setup.address(),
        launch,
        &binding_id(provider, session, launch),
        json!({
            "owner_pid": pid.to_string(), "owner_started_sec": "1700000000",
            "owner_started_usec": HOST_STARTED_USEC.to_string(),
            "owner_boot_session_id": BOOT, "tty_path": "/dev/ttys888",
            "tty_fingerprint": "f".repeat(64), "source_event": "UserPromptSubmit",
            "written_at_unix_ns": mono_ns(1_000_000_000)
        }),
    );
    atomic_replace(
        &setup.binding_dir_for(provider, session).join("host.json"),
        &record,
    )
    .expect("host record");
}

/// The status file fixture `name`, as the host's file for session-a.
fn status_file(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude_status")
        .join(format!("{name}.json"));
    merge_json(
        read_json(&path),
        json!({"sessionId": "session-a", "pid": HOST_PID}),
    )
}

fn write_status(directory: &Path, file: &Value) {
    write_json(
        &directory.join("sessions").join(format!("{HOST_PID}.json")),
        file,
    );
}

#[track_caller]
fn assert_scope_includes(result: &Value, probe: &str) {
    assert!(
        result["scope"].as_array().unwrap().contains(&json!(probe)),
        "{probe} missing from scope: {result}"
    );
}

/// Esc reaches the tab only through the status file of a running Claude Code
/// session, so doctor reads each one and names the Claude Code version of a
/// file it does not understand.
#[test]
fn doctor_reports_whether_running_claude_sessions_status_files_are_understood() {
    let setup = Setup::bound();
    let check = |running: bool, expected: &str| {
        let (result, diagnostics) =
            setup.doctor_with_inspector(&one_host(running.then(host_facts)));
        assert_probe(&result, "claude_status", expected);
        (result, diagnostics)
    };
    assert_scope_includes(&check(true, "unobserved").0, "claude_status");

    record_host(&setup, "claude", "session-a", HOST_PID);
    check(false, "unobserved");

    let (_, diagnostics) = check(true, "finding");
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::IntegrationVersionMismatch);
    assert_eq!(found.context.get("reason"), Some(&json!("missing")));

    let claude = setup._scratch.0.join(".claude");
    for name in ["busy", "waiting-permission", "idle", "shell"] {
        write_status(&claude, &status_file(name));
        assert_no_diagnostic(
            &check(true, "healthy").1,
            DiagnosticCode::IntegrationVersionMismatch,
        );
    }

    write_status(
        &claude,
        &merge_json(status_file("busy"), json!({"status": "paused"})),
    );
    let (_, diagnostics) = check(true, "finding");
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::IntegrationVersionMismatch);
    assert_json_subset(
        &json!(found.context),
        &json!({
            "reason": "unknown_status",
            "claude_code_version": "2.1.300",
            "provider_session_id": "session-a",
        }),
    );
    assert!(
        !serde_json::to_string(&diagnostics)
            .unwrap()
            .contains("paused"),
        "the file's own words stay out of the report: {diagnostics:?}"
    );

    write_status(
        &claude,
        &merge_json(status_file("busy"), json!({"sessionId": "session-b"})),
    );
    let (_, diagnostics) = check(true, "finding");
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::IntegrationVersionMismatch);
    assert_eq!(found.context.get("reason"), Some(&json!("other_session")));
}

/// Binds session-a as a Claude Code session started with `CLAUDE_CONFIG_DIR`
/// naming `profile`.
fn bind_in_profile(setup: &Setup, profile: &Path) {
    setup
        .apply_event_in(
            &setup.env,
            "claude",
            "SessionStart",
            &json!({"session_id": "session-a", "cwd": "/tmp/project",
                    "hook_event_name": "SessionStart", "source": "startup"}),
            &BTreeMap::from([("CLAUDE_CONFIG_DIR".into(), profile.display().to_string())]),
            200,
        )
        .expect("bind");
}

/// As of Claude Code 2.1.300 a session started with `CLAUDE_CONFIG_DIR` keeps
/// its status file there, and its binding records that directory.
#[test]
fn doctor_reads_a_claude_session_s_file_in_its_configuration_directory() {
    let setup = Setup::new();
    setup.claim();
    let config = setup._scratch.0.join("claude-config");
    bind_in_profile(&setup, &config);
    record_host(&setup, "claude", "session-a", HOST_PID);
    write_status(&config, &status_file("idle"));
    assert_probe(
        &setup.doctor_with_inspector(&one_host(Some(host_facts()))).0,
        "claude_status",
        "healthy",
    );
}

/// A Claude Code session whose start never claimed its pane has each later
/// event refused, and nothing on screen says so; doctor names it. Only an
/// interactive session, in the process that wrote its status file, on a listed
/// pane's terminal, under settings that call Attention, is one whose events
/// reach Attention there, and only a binding in that pane binds it.
#[test]
fn doctor_names_a_running_claude_session_in_a_pane_with_no_current_binding() {
    let setup = Setup::bound();
    let claude = setup._scratch.0.join(".claude");
    let settings = claude.join("settings.json");
    write_bytes(
        &settings,
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event claude SessionStart"}]}]}}"#,
    );
    let check = |facts: ProcessFacts, expected: &str| {
        let (result, diagnostics) = setup.doctor_with_inspector(&one_host(Some(facts)));
        assert_probe(&result, "claude_sessions", expected);
        (result, diagnostics)
    };
    let unobserved = |facts: ProcessFacts| {
        assert_no_diagnostic(&check(facts, "unobserved").1, DiagnosticCode::ClaimStale);
    };

    let (result, diagnostics) = check(host_facts(), "unobserved");
    assert_no_diagnostic(&diagnostics, DiagnosticCode::ClaimStale);
    assert_scope_includes(&result, "claude_sessions");

    write_status(&claude, &status_file("idle"));
    assert_no_diagnostic(
        &check(host_facts(), "healthy").1,
        DiagnosticCode::ClaimStale,
    );

    // Resumed in another pane, whose start was refused.
    setup.panes.set(vec![
        pane_row("42", "/dev/ttys888"),
        pane_row("43", "/dev/ttys889"),
    ]);
    let facts_with = |edit: fn(&mut ProcessFacts)| {
        let mut f = host_facts();
        edit(&mut f);
        f
    };
    let (_, diagnostics) = check(
        facts_with(|f| f.terminal = ControllingTerminal::Device(OTHER_PANE_DEVICE)),
        "finding",
    );
    let refused = assert_single_diagnostic(&diagnostics, DiagnosticCode::ClaimStale);
    assert_eq!(refused.context.get("pane_id"), Some(&json!("43")));

    let unbound = merge_json(status_file("idle"), json!({"sessionId": "session-b"}));
    write_status(&claude, &unbound);
    let (_, diagnostics) = check(host_facts(), "finding");
    let refused = assert_single_diagnostic(&diagnostics, DiagnosticCode::ClaimStale);
    assert_json_subset(
        &json!(refused.context),
        &json!({"provider_session_id": "session-b", "pane_id": "42"}),
    );

    for edit in [
        (|f: &mut ProcessFacts| f.start.seconds = 1_800_000_000) as fn(&mut ProcessFacts),
        |f| f.zombie = true,
        |f| f.terminal = ControllingTerminal::Device(OTHER_PANE_DEVICE + 1),
        |f| f.terminal = ControllingTerminal::Absent,
    ] {
        unobserved(facts_with(edit));
    }
    // A start that counts from boot is compared as a time on the clock.
    for (booted_at, expected) in [(1_600_000_000, "finding"), (1_800_000_000, "unobserved")] {
        let mut processes = one_host(Some(facts_with(|f| f.start.seconds = 60)));
        processes.booted_at = booted_at;
        let (result, _) = setup.doctor_with_inspector(&processes);
        assert_probe(&result, "claude_sessions", expected);
    }
    write_status(
        &claude,
        &merge_json(unbound.clone(), json!({"kind": "print"})),
    );
    unobserved(host_facts());

    write_status(&claude, &unbound);
    let mut exec_form = json!({"hooks": {"SessionStart": [{"hooks": [{"type": "command",
        "command": "attention", "args": ["hooks", "event", "claude", "SessionStart"]}]}]}});
    write_json(&settings, &exec_form);
    check(host_facts(), "finding");
    exec_form["disableAllHooks"] = json!(true);
    write_json(&settings, &exec_form);
    unobserved(host_facts());
    fs::write(&settings, "{}").expect("settings");
    unobserved(host_facts());
    fs::remove_file(&settings).expect("settings removed");
    unobserved(host_facts());
}

/// A child process that holds files open for append until dropped.
struct Holder(std::process::Child);
impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// As of Codex 0.163.0 a running session keeps writing the rollout it opened,
/// so a rollout renamed over at its path leaves its turn follower reading a
/// copy that no turn end reaches. Doctor compares the file the session holds
/// under that path with the file the path names.
#[test]
fn doctor_reports_a_codex_session_writing_a_rollout_replaced_at_its_path() {
    use std::io::BufRead;
    let setup = Setup::new();
    setup.claim();
    let session = "019a2b3c-4d5e-7f60-8a1b-2c3d4e5f6a7b";
    // The kernel names it by its resolved path; on macOS /tmp is /private/tmp.
    let rollout = setup
        ._scratch
        .0
        .join(format!("rollout-2026-10-28T00-00-00-{session}.jsonl"));
    fs::write(&rollout, "{\"type\":\"session_meta\"}\n").expect("rollout");
    setup
        .apply_event_in(
            &setup.env,
            "codex",
            "SessionStart",
            &json!({"session_id": session, "transcript_path": rollout.display().to_string(),
                    "cwd": "/tmp/project", "hook_event_name": "SessionStart", "source": "startup",
                    "model": "model-a"}),
            &BTreeMap::new(),
            200,
        )
        .expect("bind");
    // A second file it holds is not the rollout, whatever its inode.
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            "exec 3>>\"$0\" 4>>\"$1\" && echo held && exec sleep 60",
        ])
        .arg(&rollout)
        .arg(setup._scratch.0.join("other.jsonl"))
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("holder");
    let mut held = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut held)
        .unwrap();
    let holder = Holder(child);
    let pid = i32::try_from(holder.0.id()).expect("pid");
    // Only `pid` exists in the simulated table; `files_of` picks whose kernel
    // open-file list it exposes (`None` simulates an unreadable fd table).
    let check = |running: bool, files_of: Option<i32>, expected: &str| {
        let host = StubProcesses::host(
            pid,
            running.then(host_facts),
            BOOT,
            vec![("/dev/ttys888", PANE_DEVICE)],
        )
        .with_open_files(files_of);
        let (result, diagnostics) = setup.doctor_with_inspector(&host);
        assert_probe(&result, "codex_rollout", expected);
        (result, diagnostics)
    };

    assert_scope_includes(&check(true, Some(pid), "unobserved").0, "codex_rollout");
    record_host(&setup, "codex", session, pid);
    assert_no_diagnostic(
        &check(true, Some(pid), "healthy").1,
        DiagnosticCode::TranscriptReplaced,
    );
    check(
        true,
        Some(i32::try_from(std::process::id()).unwrap()),
        "unobserved",
    );
    check(true, None, "unavailable");

    let copy = rollout.with_extension("copy");
    fs::copy(&rollout, &copy).expect("copy");
    fs::rename(&copy, &rollout).expect("rename over the rollout");
    let (_, diagnostics) = check(true, Some(pid), "finding");
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::TranscriptReplaced);
    assert_json_subset(
        &json!(found.context),
        &json!({"provider_session_id": session, "pane_id": setup.address().pane_id}),
    );
    check(false, Some(pid), "unobserved");
}

/// Doctor names the checks `checks.json` registers, since no hook line shows
/// them, and reports a file `hooks event` does not use.
#[test]
fn doctor_lists_the_checks_registered_in_checks_json() {
    let setup = Setup::new();
    let (result, _) = setup.doctor();
    assert_probe(&result, "checks", "unobserved");
    assert_eq!(result["checks"], json!([]));

    let root = setup.root();
    let path = root.join("checks.json");
    let entry = json!({
        "provider": "codex", "event": "PreToolUse", "kind": "quiet",
        "name": "wezpup", "time_ms": 300, "executable": "/opt/wezpup/consume"
    });
    write_json(&path, &json!({"schema": 1, "checks": [entry]}));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("mode");
    let (result, diagnostics) = setup.doctor();
    assert_probe(&result, "checks", "healthy");
    assert_eq!(result["checks"], json!([entry]));
    assert_no_path_diagnostic(&diagnostics, &root, &path);

    fs::write(&path, "{").expect("write");
    let (result, diagnostics) = setup.doctor();
    assert_probe(&result, "checks", "finding");
    assert_eq!(result["checks"], json!([]));
    assert_diagnostic_at(&diagnostics, DiagnosticCode::RecordInvalid, &root, &path);
}

/// Each agent that reads a hook file: an entry its own run leaves in the home
/// directory, one a dotfiles or skills manager can make without it, and the
/// file.
const HOOK_FILES: [(&str, &str, &str, &str); 3] = [
    (
        "claude",
        ".claude/sessions",
        ".claude/skills",
        ".claude/settings.json",
    ),
    (
        "codex",
        ".codex/installation_id",
        ".codex/AGENTS.md",
        ".codex/hooks.json",
    ),
    (
        "agy",
        ".gemini/antigravity-cli/installation_id",
        ".gemini/antigravity-cli/skills",
        ".gemini/config/hooks.json",
    ),
];

/// The hook lines docs/setup.md gives under the heading `link` points at.
#[track_caller]
fn setup_guide_hooks(link: &Value) -> Value {
    let (page, anchor) = link.as_str().unwrap().split_once('#').expect("an anchor");
    assert!(page.ends_with("/docs/setup.md"), "{page}");
    let section = include_str!("../../../docs/setup.md")
        .split("\n## ")
        .find(|section| {
            let heading = section.lines().next().unwrap().to_lowercase();
            let slug: String = heading
                .replace(' ', "-")
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            slug == anchor
        })
        .unwrap_or_else(|| panic!("docs/setup.md has no section #{anchor}"));
    let block = section.split("```json\n").nth(1).expect("a JSON block");
    serde_json::from_str(block.split("\n```").next().unwrap()).expect("JSON")
}

fn claude_guide_hooks() -> Value {
    setup_guide_hooks(&json!("/docs/setup.md#claude-code-hooks"))
}

fn hook_line(command: &str) -> Value {
    json!([{"hooks": [{"type": "command", "command": command}]}])
}

/// `hooks` with `entries` as what it registers for `event`.
fn with_hook(mut hooks: Value, event: &str, entries: Value) -> Value {
    hooks["hooks"][event] = entries;
    hooks
}

/// `hooks` with each command as `change` makes it of the event and the command.
fn with_commands(mut hooks: Value, change: impl Fn(&str, &str) -> String) -> Value {
    for (event, entries) in hooks["hooks"].as_object_mut().unwrap() {
        let command = &mut entries[0]["hooks"][0]["command"];
        *command = json!(change(event, command.as_str().unwrap()));
    }
    hooks
}

/// Doctor's answer where the home directory holds `files`, each a path there
/// and its text, and each agent that has one there has run. No agent can claim
/// its own pane unless `self_claim`, and a shell has claimed it.
fn doctor_on(
    files: &[(&str, impl AsRef<[u8]>)],
    self_claim: bool,
) -> (Setup, Value, Vec<Diagnostic>) {
    let setup = Setup::new();
    setup.claim();
    for (file, text) in files {
        write_bytes(&setup._scratch.0.join(file), text);
        for (_, made_by_a_run, _, _) in HOOK_FILES {
            if file.split('/').next() == made_by_a_run.split('/').next() {
                fs::create_dir_all(setup._scratch.0.join(made_by_a_run)).unwrap();
            }
        }
    }
    let (result, diagnostics) = setup.doctor_with(
        &setup.env,
        &setup.processes,
        &StubProcesses::self_claim(self_claim),
    );
    (setup, result, diagnostics)
}

/// What the hooks probe says beside its status.
fn hook_notes(result: &Value) -> Vec<&str> {
    let probes = result["probes"].as_array().unwrap();
    let probe = probes.iter().find(|p| p["name"] == "hooks").unwrap();
    let notes = probe.get("notes").and_then(Value::as_array);
    notes
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// A tab stays dark when nothing registered the agent's hooks, so doctor says
/// so for an agent that has run here, and links lines that satisfy it. A
/// folder another tool made for an agent that never ran is not such an agent.
/// The shell has claimed the pane, so its identity is published.
#[test]
fn doctor_names_an_agent_that_has_run_and_registers_no_attention_hook() {
    for (provider, made_by_a_run, made_by_another, file) in HOOK_FILES {
        let setup = Setup::new();
        setup.claim();
        let home = &setup._scratch.0;
        let settings = home.join(file);
        let check = |expected: &str| {
            let (result, diagnostics) = setup.doctor();
            assert_probe(&result, "hooks", expected);
            (result, diagnostics)
        };
        fs::create_dir_all(home.join(made_by_another)).unwrap();
        let (result, diagnostics) = check("unobserved");
        assert!(diagnostics.is_empty(), "{provider}: {diagnostics:?}");
        assert_scope_includes(&result, "hooks");

        fs::create_dir_all(home.join(made_by_a_run)).unwrap();
        let mut link = Value::Null;
        for contents in [
            None,
            Some(json!({})),
            Some(json!({"hooks": {"Stop": hook_line("say done")}})),
        ] {
            if let Some(contents) = contents {
                write_json(&settings, &contents);
            }
            let (_, diagnostics) = check("finding");
            let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
            link = found.context["setup"].clone();
            assert_eq!(
                json!(found.context),
                json!({"provider": provider, "settings_files": [settings], "setup": link}),
            );
            assert_eq!(
                found.message.contains("doctor does not check"),
                provider == "codex",
                "approval is Codex's alone: {}",
                found.message
            );
        }
        let (code, response) = setup.cli_outside_with_script("printf '[]\\n'", &["doctor"]);
        assert_eq!(
            (code, &response["status"]),
            (Some(0), &json!("findings")),
            "{response}"
        );

        write_json(&settings, &setup_guide_hooks(&link));
        let (result, diagnostics) = check("healthy");
        assert!(diagnostics.is_empty(), "{provider}: {diagnostics:?}");
        let notes = hook_notes(&result);
        assert_eq!(notes.len(), usize::from(provider == "codex"), "{notes:?}");
        assert!(
            notes.iter().all(|note| note.contains("/hooks")),
            "healthy says nothing of approval: {notes:?}"
        );
    }
}

/// A merge that lost some lines is named by the events it lost: those with no
/// hook, another program's hook, or a line that names another event or another
/// agent. The shell has claimed the pane, so its identity is published.
#[test]
fn doctor_names_the_events_a_hook_file_does_not_register() {
    let setup = Setup::new();
    setup.claim();
    let home = &setup._scratch.0;
    let missing = |expected: &[&str]| {
        let (result, diagnostics) = setup.doctor();
        if expected.is_empty() {
            assert_probe(&result, "hooks", "healthy");
            assert!(diagnostics.is_empty(), "{diagnostics:?}");
            return;
        }
        assert_probe(&result, "hooks", "finding");
        let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
        assert_eq!(found.context["missing_events"], json!(expected));
        setup_guide_hooks(&found.context["setup"]);
    };
    fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    let mut settings = claude_guide_hooks();
    let hooks = settings["hooks"].as_object_mut().unwrap();
    hooks.remove("SessionEnd");
    hooks["Stop"] = hook_line("say done");
    hooks["SubagentStart"] = hook_line("exec attention hooks event claude SubagentStop");
    hooks["SubagentStop"] = hook_line("exec attention hooks event codex SubagentStop");
    // Another form of a registered line: options first, and no shell.
    hooks["PreToolUse"] = json!([{"matcher": "*", "hooks": [{"type": "command",
        "command": "/opt/attention", "args": ["hooks", "event", "--debug", "claude", "PreToolUse"]}]}]);
    write_json(&home.join(".claude/settings.json"), &settings);
    missing(&["SessionEnd", "Stop", "SubagentStart", "SubagentStop"]);
    fs::remove_dir_all(home.join(".claude")).unwrap();

    // Codex reads hooks from `config.toml` too.
    let codex = home.join(".codex");
    fs::create_dir_all(codex.join("sessions")).unwrap();
    let mut settings = setup_guide_hooks(&json!("/docs/setup.md#codex-hooks"));
    settings["hooks"].as_object_mut().unwrap().remove("Stop");
    write_json(&codex.join("hooks.json"), &settings);
    let inline = "[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = \"attention hooks event codex Stop\"\n";
    write_bytes(
        &codex.join("config.toml"),
        inline.replace("command = \"a", "# command = \"a"),
    );
    missing(&["Stop"]);
    write_bytes(&codex.join("config.toml"), inline);
    missing(&[]);

    // Codex 0.179.0 still reads it where it refuses `hooks.json`.
    settings["$schema"] = json!("a text");
    write_json(&codex.join("hooks.json"), &settings);
    let (_, diagnostics) = setup.doctor();
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
    assert_eq!(
        found.context.get("missing_events"),
        None,
        "none is to be added"
    );
    let events = settings["hooks"].as_object_mut().unwrap();
    events.remove("SessionEnd");
    write_json(&codex.join("hooks.json"), &settings);
    let (_, diagnostics) = setup.doctor();
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
    assert_eq!(found.context["missing_events"], json!(["SessionEnd"]));
    let events = setup_guide_hooks(&found.context["setup"]);
    let events = events["hooks"].as_object().unwrap().keys();
    let others = events.map(|event| inline.replace("Stop", event));
    let all: String = others.chain([inline.to_owned()]).collect();
    write_bytes(&codex.join("config.toml"), all);
    missing(&[]);
}

/// A binding shows that its profile's hooks reach Attention, so a line doctor
/// does not recognise there is no finding, only a note that names its event.
/// Nor is a file with none, which means the hooks come from somewhere that can
/// serve the other profiles too.
#[test]
fn doctor_reports_no_hook_gap_that_a_binding_contradicts() {
    let mut setup = Setup::bound();
    let settings = setup._scratch.0.join(".claude/settings.json");
    let other = setup._scratch.0.join("other-profile");
    fs::create_dir_all(setup._scratch.0.join(".claude/sessions")).unwrap();
    fs::create_dir_all(other.join("projects")).unwrap();
    setup
        .env
        .insert("CLAUDE_CONFIG_DIR".into(), other.display().to_string());
    let silent = |expected: &str| {
        let (result, diagnostics) = setup.doctor();
        assert_probe(&result, "hooks", expected);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        hook_notes(&result).join("\n")
    };
    silent("unobserved");
    write_json(
        &settings,
        &json!({"hooks": {"Stop": hook_line("~/bin/on-event.sh")}}),
    );
    silent("unobserved");

    write_json(&other.join("settings.json"), &claude_guide_hooks());
    let mut hooks = claude_guide_hooks();
    hooks["hooks"]["Stop"] = hook_line("~/bin/on-event.sh");
    write_json(&settings, &hooks);
    let note = silent("healthy");
    assert!(
        note.contains(&format!(
            "the other command that {} registers for Stop is assumed",
            settings.display()
        )),
        "{note}"
    );

    // A line that plainly names another event or agent is no wrapper.
    for (call, status) in [
        ("claude SubagentStop", "finding"),
        ("codex Stop", "finding"),
        ("claude stop --consumer $HOME/sink", "finding"),
        ("claude Stopp || echo $?", "finding"),
        ("codex Interrupt", "finding"),
        ("claude", "finding"),
        ("'claude' SubagentStop", "finding"),
        ("claude \"$EVENT\" && notify stop", "healthy"),
        ("claude \"$EVENT\"", "healthy"),
        ("claude `cat event`", "healthy"),
    ] {
        hooks["hooks"]["Stop"] = hook_line(&format!("$HOME/bin/attention hooks event {call}"));
        write_json(&settings, &hooks);
        let (result, diagnostics) = setup.doctor();
        assert_probe(&result, "hooks", status);
        let missing: Vec<_> = diagnostics
            .iter()
            .map(|item| &item.context["missing_events"])
            .collect();
        let expected = json!(["Stop"]);
        let expected = (status == "finding").then_some(&expected);
        assert_eq!(missing, Vec::from_iter(expected), "{call}");
    }

    hooks["hooks"]["Stop"] = hook_line("~/bin/attention-hooks event Stop");
    write_json(&settings, &hooks);
    silent("healthy");

    // An event with no hook at all is missing, bound or not, and a profile
    // whose own file registers its hooks says nothing for another profile.
    hooks["hooks"].as_object_mut().unwrap().remove("Stop");
    write_json(&settings, &hooks);
    fs::remove_file(other.join("settings.json")).unwrap();
    let (result, diagnostics) = setup.doctor();
    assert_probe(&result, "hooks", "finding");
    let found: Vec<_> = diagnostics_of(&diagnostics, DiagnosticCode::HooksUnregistered)
        .into_iter()
        .map(|item| {
            (
                item.context["settings_files"].clone(),
                item.context.get("missing_events").cloned(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (json!([other.join("settings.json")]), None),
            (json!([settings]), Some(json!(["Stop"]))),
        ]
    );
}

/// Every profile in use is read: the default, the one the environment names
/// and one a binding was recorded from. Those with the same gap share one
/// diagnostic, and a profile spelled two ways is named once.
#[test]
fn doctor_reports_a_hook_gap_profiles_share_once() {
    let setup = Setup::new();
    setup.claim();
    let home = &setup._scratch.0;
    let bound = home.join("a-bound");
    let named = home.join("b-named");
    let link = home.join("c-link");
    bind_in_profile(&setup, &bound);
    let mut hooks = claude_guide_hooks();
    hooks["hooks"].as_object_mut().unwrap().remove("Stop");
    let default = home.join(".claude");
    for profile in [&bound, &named, &default] {
        fs::create_dir_all(profile.join("sessions")).unwrap();
        write_json(&profile.join("settings.json"), &hooks);
    }
    std::os::unix::fs::symlink(&default, &link).unwrap();
    let files_with = |config_dir: &Path| {
        let mut env = setup.env.clone();
        env.insert("CLAUDE_CONFIG_DIR".into(), config_dir.display().to_string());
        let (_, diagnostics) = setup.doctor_with(&env, &setup.processes, &SystemProcessInspector);
        let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
        assert_eq!(found.context["missing_events"], json!(["Stop"]));
        found.context["settings_files"].as_array().unwrap().len()
    };
    assert_eq!(files_with(&named), 3);
    assert_eq!(files_with(&link), 2);

    let setup = Setup::new();
    let profile = setup._scratch.0.join("codex-profile");
    fs::create_dir_all(profile.join("sessions")).unwrap();
    let mut env = setup.env.clone();
    env.insert("CODEX_HOME".into(), profile.display().to_string());
    let (_, diagnostics) = setup.doctor_with(&env, &setup.processes, &SystemProcessInspector);
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
    assert_eq!(
        found.context["settings_files"],
        json!([profile.join("hooks.json")])
    );
}

/// Someone who names a folder takes the answer for one about it, so doctor says
/// when it did not check that folder, and takes a relative one as the agent does.
#[test]
fn doctor_says_when_it_did_not_check_the_folder_a_variable_names() {
    let setup = Setup::new();
    setup.claim();
    let home = &setup._scratch.0;
    let codex_hooks = setup_guide_hooks(&json!("/docs/setup.md#codex-hooks"));
    write_json(&home.join(".codex/hooks.json"), &codex_hooks);
    for folder in [".codex/sessions", "ran/sessions", "never-ran"] {
        fs::create_dir_all(home.join(folder)).unwrap();
    }
    write_bytes(&home.join("a-file"), "");
    symlink(home.join("loop"), home.join("loop")).unwrap();
    let here = std::env::current_dir().unwrap();
    let up: PathBuf = here.components().skip(1).map(|_| "..").collect();
    let relative = up.join(home.join("ran").strip_prefix("/").unwrap());
    for (folder, status, noted) in [
        (home.join("ran"), "finding", None),
        (relative, "finding", None),
        (home.join(".codex"), "healthy", None),
        (home.join("a-file"), "unavailable", None),
        (home.join("never-ran"), "healthy", Some("nothing in it")),
        (home.join("mistyped"), "healthy", Some("not found")),
        (home.join("loop"), "healthy", Some("cannot be looked into")),
    ] {
        let mut env = setup.env.clone();
        env.insert("CODEX_HOME".into(), folder.display().to_string());
        let (result, _) = setup.doctor_with(&env, &setup.processes, &SystemProcessInspector);
        assert_probe(&result, "hooks", status);
        let notes = hook_notes(&result);
        let about = format!("did not check {}, which CODEX_HOME", folder.display());
        let said = notes.iter().any(|note| note.contains(&about));
        assert_eq!(said, noted.is_some(), "{notes:?}");
        if let Some(reason) = noted {
            assert!(notes.iter().any(|note| note.contains(reason)), "{notes:?}");
        }
    }
}

/// A hook file doctor cannot read or parse is named as that, never as one with
/// no hooks, even where a binding shows an earlier version of it worked.
#[test]
fn doctor_says_when_it_cannot_tell_what_a_hook_file_registers() {
    let setup = Setup::bound();
    let settings = setup._scratch.0.join(".claude/settings.json");
    let check = |expected: &str, code: DiagnosticCode| {
        let (result, diagnostics) = setup.doctor();
        assert_probe(&result, "hooks", expected);
        let found = assert_single_diagnostic(&diagnostics, code);
        assert_eq!(found.context["settings_files"], json!([settings]));
        assert_no_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
    };
    write_bytes(&settings, r#"{"hooks": {"Stop": [}"#);
    check("finding", DiagnosticCode::RecordInvalid);
    fs::remove_file(&settings).unwrap();
    fs::create_dir(&settings).unwrap();
    check("unavailable", DiagnosticCode::ProbeUnavailable);
    fs::remove_dir(&settings).unwrap();
    std::os::unix::fs::symlink(&settings, &settings).unwrap();
    check("unavailable", DiagnosticCode::ProbeUnavailable);
}

/// Codex's `config.toml` can hold its hooks, so one that cannot be read leaves
/// the question open. It does not hide what is known of another agent.
#[test]
fn doctor_reports_a_codex_config_it_cannot_read_beside_a_finding() {
    let codex = setup_guide_hooks(&json!("/docs/setup.md#codex-hooks")).to_string();
    let files = [
        (".codex/hooks.json", codex.as_str()),
        (".codex/config.toml/not-a-file", ""),
        (".claude/history.jsonl", ""),
    ];
    for (files, status) in [(&files[..2], "unavailable"), (&files[..], "finding")] {
        let (setup, result, diagnostics) = doctor_on(files, false);
        assert_probe(&result, "hooks", status);
        let unread = assert_single_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
        assert_eq!(
            unread.context["settings_files"],
            json!([setup._scratch.0.join(".codex/config.toml")])
        );
        let unregistered = diagnostics_of(&diagnostics, DiagnosticCode::HooksUnregistered);
        assert_eq!(unregistered.len(), usize::from(status == "finding"));
    }
}

fn bind_codex(setup: &Setup, environment: &BTreeMap<String, String>) {
    setup
        .apply_event_in(
            &setup.env,
            "codex",
            "SessionStart",
            &json!({"session_id": "session-a", "cwd": "/tmp/project", "model": "model-a",
                    "hook_event_name": "SessionStart", "source": "startup"}),
            environment,
            200,
        )
        .expect("bind");
}

/// Hooks doctor assumes come from elsewhere are no finding, and it says that
/// it assumed so: the agent may be one that worked and then lost its hooks,
/// and another agent's hooks can make the probe healthy. What is assumed of
/// one agent, or from a profile that is gone, says nothing of another.
#[test]
fn doctor_notes_the_hooks_it_assumes_come_from_elsewhere() {
    let setup = Setup::new();
    setup.claim();
    let home = &setup._scratch.0;
    for made_by_a_run in [".codex/sessions", ".claude/sessions"] {
        fs::create_dir_all(home.join(made_by_a_run)).unwrap();
    }
    bind_codex(&setup, &BTreeMap::new());
    let settings = home.join(".claude/settings.json");
    write_json(&settings, &claude_guide_hooks());
    let (result, diagnostics) = setup.doctor();
    assert_probe(&result, "hooks", "healthy");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let file = home.join(".codex/hooks.json").display().to_string();
    let notes = hook_notes(&result);
    assert!(
        notes.iter().any(|note| note.starts_with("Codex")
            && note.contains(&file)
            && note.contains("assumed")),
        "{notes:?}"
    );

    fs::remove_file(&settings).unwrap();
    let (_, diagnostics) = setup.doctor();
    let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
    assert_eq!(found.context["provider"], "claude");

    let setup = Setup::new();
    setup.claim();
    bind_in_profile(&setup, &setup._scratch.0.join("gone"));
    fs::create_dir_all(setup._scratch.0.join(".claude/sessions")).unwrap();
    let (result, _) = setup.doctor();
    assert_probe(&result, "hooks", "finding");
    assert!(hook_notes(&result).is_empty(), "{result}");

    // Nor does a file that its agent refuses.
    let mut setup = Setup::new();
    setup.claim();
    let refused = setup._scratch.0.join("refused");
    let codex_home = ("CODEX_HOME".to_owned(), refused.display().to_string());
    setup.env.extend([codex_home.clone()]);
    bind_codex(&setup, &BTreeMap::from([codex_home]));
    fs::create_dir_all(setup._scratch.0.join(".codex/sessions")).unwrap();
    let wrapper = hook_line("~/bin/on-event.sh");
    let mut lacking = setup_guide_hooks(&json!("/docs/setup.md#codex-hooks"));
    lacking["hooks"]["Stop"] = wrapper.clone();
    lacking["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("SessionEnd");
    for (mut hooks, missing) in [
        (json!({}), None),
        (json!({"hooks": {"Stop": wrapper}}), None),
        (lacking, Some(json!(["SessionEnd"]))),
    ] {
        hooks["$schema"] = json!("a text");
        write_json(&refused.join("hooks.json"), &hooks);
        let (result, diagnostics) = setup.doctor();
        assert_probe(&result, "hooks", "finding");
        let invalid = assert_single_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
        assert_eq!(
            invalid.context["settings_files"],
            json!([refused.join("hooks.json")])
        );
        assert_eq!(invalid.context.get("missing_events"), missing.as_ref());
        let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
        let default = setup._scratch.0.join(".codex/hooks.json");
        assert_eq!(found.context["settings_files"], json!([default]));
    }
}

/// Claude Code 2.1.357 and Codex (its source at `26ad281f`) skip a hook that
/// is not in a matcher group, and run no command of one whose `type` is not
/// `command`. agy's own form has some outside a group, which the setup guide's
/// lines show, and needs no `type`.
#[test]
fn doctor_does_not_count_a_hook_its_agent_ignores() {
    for (file, section) in [
        (".claude/settings.json", "claude-code-hooks"),
        (".codex/hooks.json", "codex-hooks"),
    ] {
        let hooks = setup_guide_hooks(&json!(format!("/docs/setup.md#{section}")));
        let flat = hooks["hooks"]["Stop"][0]["hooks"].clone();
        let mut untyped = hooks["hooks"]["Stop"].clone();
        untyped[0]["hooks"][0]
            .as_object_mut()
            .unwrap()
            .remove("type");
        let mut prompt = hooks["hooks"]["Stop"].clone();
        prompt[0]["hooks"][0]["type"] = json!("prompt");
        for ignored in [flat, untyped, prompt] {
            let hooks = with_hook(hooks.clone(), "Stop", ignored).to_string();
            let (_, _, diagnostics) = doctor_on(&[(file, hooks)], false);
            let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksUnregistered);
            assert_eq!(found.context["missing_events"], json!(["Stop"]));
        }
    }
    let mut agy = setup_guide_hooks(&json!("/docs/setup.md#antigravity-cli-agy-hooks"));
    agy["wezterm-attention"]["Stop"][0]
        .as_object_mut()
        .unwrap()
        .remove("type");
    let files = [(".gemini/config/hooks.json", agy.to_string())];
    assert_probe(&doctor_on(&files, false).1, "hooks", "healthy");
}

/// A shell line can run Attention in many forms; each of these does.
#[test]
fn doctor_recognises_the_forms_a_hook_line_takes() {
    let mut unrecognised = Vec::new();
    for command in [
        "attention hooks event claude --debug Stop",
        "attention hooks event claude --consumer /abs/sink Stop",
        "attention hooks event claude Stop>/dev/null",
        "attention hooks event claude Stop</dev/null",
        "attention hooks event claude Stop;true",
        "attention hooks event claude Stop&",
        "attention hooks event claude Stop|cat",
        "(attention hooks event claude Stop)",
        "`attention hooks event claude Stop`",
        "attention hooks event claude Stop; echo Notification",
        "sh -c 'attention hooks event claude Stop'",
        r#"sh -c "sh -c \"attention hooks event claude Stop\"""#,
    ] {
        let hooks = with_hook(claude_guide_hooks(), "Stop", hook_line(command));
        let files = [(".claude/settings.json", hooks.to_string())];
        let (_, _, diagnostics) = doctor_on(&files, false);
        if !diagnostics_of(&diagnostics, DiagnosticCode::HooksUnregistered).is_empty() {
            unrecognised.push(command);
        }
    }
    assert_eq!(unrecognised, [""; 0]);
}

/// Claude Code 2.1.357 reads a settings file that starts with a byte-order
/// mark or holds bytes that are not UTF-8, and a blank one as having no
/// settings. Codex (its source at `26ad281f`) refuses all three, and a file with
/// a key it does not know, which Claude Code takes.
#[test]
fn doctor_reads_a_settings_file_as_claude_code_does() {
    let with_mark = |hooks: &Value| format!("\u{feff}{hooks}").into_bytes();
    let in_latin_1 = |hooks: &Value| {
        let mut hooks = hooks.clone();
        hooks["description"] = json!("caf@");
        let bytes = hooks.to_string().into_bytes().into_iter();
        bytes.map(|b| if b == b'@' { 0xe9 } else { b }).collect()
    };
    let with_key = |hooks: &Value, key: &str| {
        let mut hooks = hooks.clone();
        hooks[key] = json!("a text");
        hooks.to_string().into_bytes()
    };
    let codex_hooks = setup_guide_hooks(&json!("/docs/setup.md#codex-hooks"));
    for (file, text, code) in [
        (
            ".claude/settings.json",
            with_mark(&claude_guide_hooks()),
            None,
        ),
        (
            ".claude/settings.json",
            b" \n".to_vec(),
            Some(DiagnosticCode::HooksUnregistered),
        ),
        (
            ".claude/settings.json",
            in_latin_1(&claude_guide_hooks()),
            None,
        ),
        (
            ".codex/hooks.json",
            in_latin_1(&codex_hooks),
            Some(DiagnosticCode::ProbeUnavailable),
        ),
        (
            ".codex/hooks.json",
            with_mark(&codex_hooks),
            Some(DiagnosticCode::RecordInvalid),
        ),
        (
            ".codex/hooks.json",
            Vec::new(),
            Some(DiagnosticCode::RecordInvalid),
        ),
        (
            ".codex/hooks.json",
            with_key(&codex_hooks, "description"),
            None,
        ),
        (
            ".codex/hooks.json",
            with_key(&codex_hooks, "$schema"),
            Some(DiagnosticCode::RecordInvalid),
        ),
        (
            ".claude/settings.json",
            with_key(&claude_guide_hooks(), "$schema"),
            None,
        ),
    ] {
        let (_, _, diagnostics) = doctor_on(&[(file, &text)], false);
        let codes: Vec<_> = diagnostics.iter().map(|item| item.code).collect();
        let text = String::from_utf8_lossy(&text);
        assert_eq!(codes, Vec::from_iter(code), "{file}: {text:.20}");
    }
}

/// In a pane an agent claimed for itself, each event is refused whose hook line
/// does not name the agent's process, and the claim needs it of the session
/// start. So doctor names the events whose every line lacks it. Where no agent
/// claims its own pane, a shell does and the line is as good as any.
#[test]
fn doctor_names_the_events_recorded_only_where_a_shell_claimed_the_pane() {
    let mut setup = Setup::new();
    fs::create_dir_all(setup._scratch.0.join(".claude/sessions")).unwrap();
    let settings = setup._scratch.0.join(".claude/settings.json");
    let named = claude_guide_hooks();
    let unnamed = with_commands(named.clone(), |_, command| {
        command.replace("WEZTERM_ATTENTION_HOST_PID=$PPID exec ", "")
    });
    let line = |hooks: &Value, event: &str| hooks["hooks"][event].clone();
    let events = |but: &str| {
        let events = named["hooks"].as_object().unwrap().keys();
        let mut events: Vec<_> = events.map(String::as_str).filter(|e| *e != but).collect();
        events.sort_unstable();
        events.join(", ")
    };
    let both = json!([line(&unnamed, "Stop")[0], line(&named, "Stop")[0]]);
    let noted = |setup: &Setup, hooks: &Value, supported: bool| {
        write_json(&settings, hooks);
        let (result, _) = setup.doctor_with(
            &setup.env,
            &setup.processes,
            &StubProcesses::self_claim(supported),
        );
        assert_probe(&result, "hooks", "healthy");
        let notes = hook_notes(&result);
        let events = notes.iter().map(|note| {
            let (events, rest) = note
                .strip_prefix("Claude Code: the hooks for ")
                .and_then(|note| note.split_once(" in "))
                .unwrap_or_else(|| panic!("{note}"));
            let lacks = format!(
                "{} do not set WEZTERM_ATTENTION_HOST_PID=$PPID",
                settings.display()
            );
            assert!(rest.starts_with(&lacks), "{note}");
            assert!(rest.contains("claimed by a shell"), "{note}");
            events.to_owned()
        });
        events.collect::<Vec<_>>()
    };
    for (hooks, expected) in [
        (unnamed.clone(), vec![events("")]),
        (
            with_hook(
                unnamed.clone(),
                "SessionStart",
                line(&named, "SessionStart"),
            ),
            vec![events("SessionStart")],
        ),
        (
            with_hook(named.clone(), "Stop", line(&unnamed, "Stop")),
            vec!["Stop".to_owned()],
        ),
        (with_hook(named.clone(), "Stop", both), vec![]),
        (named.clone(), vec![]),
    ] {
        assert_eq!(noted(&setup, &hooks, true), expected);
    }
    assert_eq!(noted(&setup, &unnamed, false), [""; 0]);

    let switch = "WEZTERM_ATTENTION_ENABLE_SELF_CLAIM".to_owned();
    setup.env.insert(switch, "0".into());
    assert_eq!(noted(&setup, &unnamed, true), [""; 0]);
}

/// A matcher can leave out a session start or a tool, which doctor does not
/// work out; it names the events whose every hook has one. A matcher that lets
/// everything through is none. An `if` counts as one: Claude Code 2.1.358 runs
/// no hook that has one for an event without a tool.
#[test]
fn doctor_names_the_events_a_matcher_can_leave_out() {
    let mut hooks = claude_guide_hooks();
    for (event, matcher) in [
        ("SessionStart", "resume"),
        ("PreToolUse", "Bash"),
        ("PostToolUse", "*"),
        ("PreCompact", ".*"),
        ("PostCompact", ""),
        ("Notification", "idle_prompt"),
    ] {
        hooks["hooks"][event][0]["matcher"] = json!(matcher);
    }
    hooks["hooks"]["UserPromptSubmit"][0]["hooks"][0]["if"] = json!("Bash(git *)");
    hooks["hooks"]["Stop"][0]["hooks"][0]["if"] = json!("");
    let any = hook_line("exec attention hooks event claude Notification")[0].clone();
    let entries = hooks["hooks"]["Notification"].as_array_mut().unwrap();
    entries.push(any);
    let files = [(".claude/settings.json", hooks.to_string())];
    let (setup, result, diagnostics) = doctor_on(&files, false);
    assert_probe(&result, "hooks", "healthy");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let settings = setup._scratch.0.join(".claude/settings.json");
    assert_eq!(
        hook_notes(&result),
        [format!(
            "Claude Code: the hooks for PreToolUse, SessionStart, UserPromptSubmit in {} have a \
             matcher or an `if`; doctor does not check what it leaves out",
            settings.display()
        )]
    );
}

/// Codex takes hooks from `config.toml` in any form TOML has: a table for each,
/// all of them in one line, or a command over several lines. Quotes in a comment
/// or in another string change none of them. What doctor notes of them names that
/// file.
#[test]
fn doctor_reads_the_forms_codex_hooks_take_in_config_toml() {
    let guide = setup_guide_hooks(&json!("/docs/setup.md#codex-hooks"));
    let events: Vec<&String> = guide["hooks"].as_object().unwrap().keys().collect();
    let each = |form: &dyn Fn(&str) -> String, between: &str| {
        let hooks: Vec<_> = events.iter().map(|event| form(event)).collect();
        hooks.join(between)
    };
    let inline = |event: &str, command: &str| {
        format!("{event} = [{{ hooks = [{{ type = \"command\", command = \"{command}\" }}] }}]")
    };
    let named = |event: &str| {
        let command = "WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event codex";
        inline(event, &format!("{command} {event}"))
    };
    let half_named = |event: &str| match event {
        "Stop" => inline(event, "attention hooks event codex Stop"),
        _ => named(event),
    };
    let over_lines = |event: &str| {
        format!(
            "[[hooks.{event}]]\n[[hooks.{event}.hooks]]\ntype = \"command\"\ncommand = \"\"\"\n\
             WEZTERM_ATTENTION_HOST_PID=$PPID \\\n  exec attention hooks event \\\n  codex {event}\"\"\""
        )
    };
    for (toml, noted) in [
        (format!("hooks = {{ {} }}", each(&named, ", ")), None),
        (each(&over_lines, "\n"), None),
        (
            format!("# \"\"\" or ''' it's \n{}", each(&over_lines, "\n")),
            None,
        ),
        (
            format!(
                "a = \"'''\" # it's\nb = \"\"\"\n''' \\\"\"\"\n\"\"\"\nc = 'C:\\'\n{}",
                each(&over_lines, "\n")
            ),
            None,
        ),
        (
            format!("hooks = {{ {} }}", each(&half_named, ", ")),
            Some("Stop"),
        ),
    ] {
        let (setup, result, diagnostics) = doctor_on(&[(".codex/config.toml", &toml)], true);
        assert!(diagnostics.is_empty(), "{toml}: {diagnostics:?}");
        assert_probe(&result, "hooks", "healthy");
        let notes = hook_notes(&result);
        assert_eq!(notes.len(), 1 + usize::from(noted.is_some()), "{notes:?}");
        let config = setup._scratch.0.join(".codex/config.toml");
        for (note, event) in notes[1..].iter().zip(noted) {
            let hooks = format!("the hooks for {event} in {} do not", config.display());
            assert!(note.contains(&hooks), "{note}");
        }
    }
}

/// Each agent has a switch that keeps registered hooks from running, and doctor
/// names the file it is in. Codex 0.179.0 takes an old name for it, which gives
/// way to the new one.
#[test]
fn doctor_reports_hooks_an_agent_has_switched_off() {
    let claude = |off: bool| {
        let mut hooks = claude_guide_hooks();
        hooks["disableAllHooks"] = json!(off);
        hooks.to_string()
    };
    let agy = |off: bool| {
        let mut hooks = setup_guide_hooks(&json!("/docs/setup.md#antigravity-cli-agy-hooks"));
        hooks["wezterm-attention"]["enabled"] = json!(!off);
        hooks
    };
    let mut agy_twice = agy(false);
    agy_twice["an old copy"] = agy(true)["wezterm-attention"].clone();
    let codex = setup_guide_hooks(&json!("/docs/setup.md#codex-hooks")).to_string();
    let toml = |text: &str| {
        vec![
            (".codex/hooks.json", codex.clone()),
            (".codex/config.toml", text.to_owned()),
        ]
    };
    let settings = ".claude/settings.json";
    let agy_file = ".gemini/config/hooks.json";
    for (files, off_in) in [
        (vec![(settings, claude(true))], Some(settings)),
        (vec![(settings, claude(false))], None),
        (vec![(agy_file, agy(true).to_string())], Some(agy_file)),
        (vec![(agy_file, agy_twice.to_string())], None),
        (
            toml("model = \"a\"\n\n[features] # mine\n hooks=false # for now\n"),
            Some(".codex/config.toml"),
        ),
        (
            toml("features.codex_hooks = false\n"),
            Some(".codex/config.toml"),
        ),
        (
            toml("[features]\ncodex_hooks = false\nhooks = true\n"),
            None,
        ),
        (
            toml("[features]\nhooks = true\n[tools]\nhooks = false\n"),
            None,
        ),
        (toml("[profiles.work.features]\nhooks = false\n"), None),
        (
            toml("developer_instructions = '''\n[features]\nhooks = false\n'''\n"),
            None,
        ),
        (
            toml("notify = ['''x'''', '''\n[b]\n''']\n[features]\nhooks = false\n"),
            Some(".codex/config.toml"),
        ),
        (
            toml(
                "a = ['''''', \"\"\"\"a\"\"\"\"\", \"\"\"\n[b]\"\"\"]\n[features]\nhooks = false\n",
            ),
            Some(".codex/config.toml"),
        ),
        (
            toml("# ''' holds quotes\n[features]\nhooks = false\n"),
            Some(".codex/config.toml"),
        ),
    ] {
        let (setup, result, diagnostics) = doctor_on(&files, false);
        let status = if off_in.is_some() {
            "finding"
        } else {
            "healthy"
        };
        assert_probe(&result, "hooks", status);
        let found: Vec<_> = diagnostics
            .iter()
            .map(|item| (item.code, item.context["settings_files"].clone()))
            .collect();
        let expected = off_in.map(|file| {
            (
                DiagnosticCode::HooksDisabled,
                json!([setup._scratch.0.join(file)]),
            )
        });
        assert_eq!(found, Vec::from_iter(expected), "{files:?}");
    }
}

/// A switch in a profile whose hooks worked before is a finding, whatever the
/// file registers: Claude Code 2.1.357 then runs no hook but those of managed
/// settings. It hides no event the file lacks.
#[test]
fn doctor_reports_switched_off_hooks_before_it_assumes_any() {
    let setup = Setup::bound();
    let settings = setup._scratch.0.join(".claude/settings.json");
    let mut lacking = claude_guide_hooks();
    lacking["hooks"].as_object_mut().unwrap().remove("Stop");
    for (mut hooks, missing) in [
        (
            json!({"hooks": {"Stop": hook_line("~/bin/on-event.sh")}}),
            0,
        ),
        (json!({}), 0),
        (lacking, 1),
    ] {
        hooks["disableAllHooks"] = json!(true);
        write_json(&settings, &hooks);
        let (result, diagnostics) = setup.doctor();
        assert_probe(&result, "hooks", "finding");
        assert!(hook_notes(&result).is_empty(), "{result}");
        let found = assert_single_diagnostic(&diagnostics, DiagnosticCode::HooksDisabled);
        assert_eq!(
            json!(found.context),
            json!({"provider": "claude", "settings_files": [settings]})
        );
        assert!(found.message.contains("settings.local.json"), "{found:?}");
        assert!(!found.message.contains("registers"), "{found:?}");
        let unregistered = diagnostics_of(&diagnostics, DiagnosticCode::HooksUnregistered);
        assert_eq!(unregistered.len(), missing);
    }
}

/// Reading a named pipe waits for a writer that may never come, so doctor does
/// not open one, in either probe that reads hook files.
#[test]
fn doctor_does_not_wait_on_a_hook_file_that_is_a_pipe() {
    let setup = Setup::new();
    let home = setup._scratch.0.join(".codex");
    fs::create_dir_all(home.join("sessions")).unwrap();
    let pipe = home.join("hooks.json");
    let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
    assert!(made.success());
    // A reader that does open it gets an end of file, not a hang.
    let writers = pipe.clone();
    std::thread::spawn(move || while fs::OpenOptions::new().write(true).open(&writers).is_ok() {});
    let (result, diagnostics) =
        setup.doctor_with_probe(&StubProcessProbe::listed(codex_daemon(&home)));
    assert_probe(&result, "hooks", "unavailable");
    assert_probe(&result, "codex_server", "finding");
    let found = diagnostics_of(&diagnostics, DiagnosticCode::ProbeUnavailable);
    assert!(
        found
            .iter()
            .any(|item| item.context.get("settings_files") == Some(&json!([pipe]))),
        "{diagnostics:?}"
    );
}
