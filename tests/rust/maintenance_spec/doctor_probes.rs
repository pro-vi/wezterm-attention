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
    write_status(
        &claude,
        &merge_json(unbound.clone(), json!({"kind": "print"})),
    );
    unobserved(host_facts());

    write_status(&claude, &unbound);
    fs::write(&settings, "{}").expect("settings");
    unobserved(host_facts());
    fs::remove_file(&settings).expect("settings removed");
    unobserved(host_facts());
}

/// A child process that holds files open for append until dropped.
#[cfg(target_os = "macos")]
struct Holder(std::process::Child);
#[cfg(target_os = "macos")]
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
#[cfg(target_os = "macos")]
#[test]
fn doctor_reports_a_codex_session_writing_a_rollout_replaced_at_its_path() {
    use std::io::BufRead;
    let setup = Setup::new();
    setup.claim();
    let session = "019a2b3c-4d5e-7f60-8a1b-2c3d4e5f6a7b";
    // Under /tmp, which the kernel names by its target, /private/tmp.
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
        ".gemini/antigravity-cli",
        ".gemini/config/skills",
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

/// The hooks probe of `result`.
fn hooks_probe(result: &Value) -> &Value {
    let probes = result["probes"].as_array().unwrap();
    probes.iter().find(|p| p["name"] == "hooks").unwrap()
}

/// A tab stays dark when nothing registered the agent's hooks, so doctor says
/// so for an agent that has run here, and links lines that satisfy it. A
/// folder another tool made for an agent that never ran is not such an agent.
/// The shell has claimed the pane: on Linux doctor reports one nobody claimed.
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
                found.message.contains("doctor cannot see"),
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
        let note = hooks_probe(&result).get("note").and_then(Value::as_str);
        assert_eq!(
            note.is_some_and(|note| note.contains("/hooks") && note.contains("cannot see")),
            provider == "codex",
            "healthy says nothing of approval: {result}"
        );
    }
}

/// A merge that lost some lines is named by the events it lost: those with no
/// hook, another program's hook, or a line that names another event. The shell
/// has claimed the pane: on Linux doctor reports one nobody claimed.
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
    };
    fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    let mut settings = claude_guide_hooks();
    let hooks = settings["hooks"].as_object_mut().unwrap();
    hooks.remove("SessionEnd");
    hooks["Stop"] = hook_line("say done");
    hooks["SubagentStart"] = hook_line("exec attention hooks event claude SubagentStop");
    // Another form of a registered line: options first, and no shell.
    hooks["PreToolUse"] = json!([{"matcher": "*", "hooks": [{"type": "command",
        "command": "/opt/attention", "args": ["hooks", "event", "--debug", "claude", "PreToolUse"]}]}]);
    write_json(&home.join(".claude/settings.json"), &settings);
    missing(&["SessionEnd", "Stop", "SubagentStart"]);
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
}

/// A binding shows that its profile's hooks reach Attention, so a line doctor
/// does not recognise there is no finding, nor is a file with none, which means
/// the hooks come from somewhere that can serve the other profiles too.
#[test]
fn doctor_reports_no_hook_gap_that_a_binding_contradicts() {
    let mut setup = Setup::bound();
    let settings = setup._scratch.0.join(".claude/settings.json");
    let other = setup._scratch.0.join("other-profile");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::create_dir_all(other.join("projects")).unwrap();
    setup
        .env
        .insert("CLAUDE_CONFIG_DIR".into(), other.display().to_string());
    let silent = |expected: &str| {
        let (result, diagnostics) = setup.doctor();
        assert_probe(&result, "hooks", expected);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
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
}
