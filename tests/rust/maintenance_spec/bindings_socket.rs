use super::*;
use wezterm_attention::query::read_bindings_for_socket_timed;
use wezterm_attention::records::{RecordIdentity, RecordRead, read_record, read_record_typed};

fn run_bindings_mode(
    setup: &Setup,
    bin: &Path,
    socket_mode: bool,
    args: &[&str],
) -> (Option<i32>, Value, String) {
    let mut command = setup.command();
    command.env("PATH", bin).arg("bindings").args(args);
    if socket_mode {
        command.args(["--socket", setup.socket()]);
    }
    run_json(&mut command)
}

#[test]
fn binding_projection_preserves_query_metadata() {
    let setup = Setup::bound();
    setup.start_session("session-b", "clear", 300);
    setup.write_invalid_binding(&"f".repeat(64));
    let bin = setup.fake_wezterm_rows(r#"[{"pane_id":"42"}]"#);
    for socket_mode in [false, true] {
        for selection in [&["--all"][..], &["--limit", "1"], &["--provider", "codex"]] {
            let run = |fields: Option<&str>| {
                let mut command = setup.command();
                command.env("PATH", &bin).arg("bindings").args(selection);
                if socket_mode {
                    command.args(["--socket", setup.socket()]);
                }
                if let Some(fields) = fields {
                    command.args(["--fields", fields]);
                }
                command.output().unwrap()
            };
            let full = run(None);
            let full_json: Value = serde_json::from_slice(&full.stdout).unwrap();
            assert!(!full_json["diagnostics"].as_array().unwrap().is_empty());
            for (fields, keys) in [
                (
                    " address, provider,address,current ",
                    &["address", "provider", "current"][..],
                ),
                ("transcript_path", &["transcript_path"]),
            ] {
                let selected = run(Some(fields));
                assert_eq!(selected.status, full.status);
                assert_eq!(selected.stderr, full.stderr);
                let mut expected = full_json.clone();
                for row in expected["result"]["rows"].as_array_mut().unwrap() {
                    row.as_object_mut()
                        .unwrap()
                        .retain(|k, _| keys.contains(&k.as_str()));
                }
                let mut actual: Value = serde_json::from_slice(&selected.stdout).unwrap();
                // Two runs take two different amounts of time; the timing is
                // not part of what field selection must preserve.
                for env in [&mut expected, &mut actual] {
                    env["result"]
                        .as_object_mut()
                        .unwrap()
                        .remove("timing_ms")
                        .unwrap();
                }
                assert_eq!(actual, expected);
            }
        }
    }
}

#[test]
fn binding_fields_validate_before_discovery() {
    let setup = Setup::new();
    let missing = setup._scratch.0.join("no-socket");
    for fields in [
        "",
        "address,",
        ",provider",
        "address,,provider",
        "*",
        "address.pane_id",
        "missing",
        "expected_session_id",
        "expected_session_match",
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_attention"));
        command.env_clear().args([
            "bindings",
            "--socket",
            missing.to_str().unwrap(),
            "--fields",
            fields,
        ]);
        let (code, response, _) = run_json(&mut command);
        assert_eq!(code, Some(2), "{fields}");
        assert_eq!(response["status"], "usage_error");
        assert!(
            response["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("--fields")
        );
    }
    let (code, response, _) = setup.cli_json(&["bindings", "--fields", "transcript_path"]);
    assert_eq!(code, Some(0));
    assert_eq!(response["result"]["rows"], json!([]));
}

#[test]
fn bindings_socket_empty_keeps_scope_and_creates_no_state() {
    let setup = Setup::new();
    let (scope, rows, diagnostics) = setup.read_socket_bindings();
    assert!(rows.is_empty() && diagnostics.is_empty());
    assert_eq!(scope.realm_id, setup.address().realm_id);
    assert!(!setup.root().exists());
    let (code, response, _) = setup.cli_json(&["bindings", "--socket", setup.socket(), "--json"]);
    assert_eq!(code, Some(0));
    assert_json_subset(
        &response,
        &json!({"complete": true, "result": {"scope": scope}}),
    );
    assert!(!setup.root().exists());
}

#[test]
fn bindings_socket_selects_one_incarnation_and_accepts_symlink() {
    let setup = Setup::bound();
    write_bytes(
        &setup
            .root()
            .join("v2/realms")
            .join("a".repeat(64))
            .join("binding.json"),
        b"invalid unrelated record",
    );
    let (scope, rows, diagnostics) = setup.read_socket_bindings();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].current && diagnostics.is_empty());
    let alias = setup._scratch.0.join("alias.sock");
    symlink(setup.socket(), &alias).unwrap();
    let (aliased, aliased_rows, problems) = setup
        .socket_bindings_with(
            alias.to_str().unwrap(),
            &setup.panes,
            Some(&setup.processes),
        )
        .unwrap();
    assert_eq!(aliased, scope);
    assert_eq!(aliased_rows.len(), 1);
    assert!(problems.is_empty());
}

#[test]
fn typed_reads_distinguish_missing_io_invalid_and_future_without_changing_wrapper() {
    let scratch = Scratch::new();
    let file = scratch.0.join("record");
    let identity = RecordIdentity::unscoped();
    let read = || read_record_typed(&file, Some("claim"), &identity);
    assert!(matches!(read(), RecordRead::Missing));
    fs::create_dir(&file).unwrap();
    assert!(matches!(read(), RecordRead::Unavailable(_)));
    // A directory in a record's place is never opened as bytes, so the failure is
    // that the record could not be inspected, not that its contents were bad.
    assert_eq!(
        read_record(&file, Some("claim"), &identity)
            .unwrap_err()
            .diagnostic
            .code,
        DiagnosticCode::ProbeUnavailable
    );
    fs::remove_dir(&file).unwrap();
    fs::write(&file, "invalid").unwrap();
    assert!(matches!(read(), RecordRead::Invalid(_)));
    fs::write(&file, r#"{"schema":99}"#).unwrap();
    assert!(matches!(read(), RecordRead::Unsupported(_)));
}

#[test]
fn bindings_socket_rebirth_discards_rows() {
    let setup = Setup::bound();
    let alias = setup._scratch.0.join("alias.sock");
    let replacement_path = setup._scratch.0.join("replacement.sock");
    let _replacement = UnixListener::bind(&replacement_path).unwrap();
    symlink(setup.socket(), &alias).unwrap();
    let probe = StubPanes::new(|_, _| {
        fs::remove_file(&alias).unwrap();
        symlink(&replacement_path, &alias).unwrap();
        Ok(vec![pane_row_no_tty("42")])
    });
    let error = setup
        .socket_bindings_with(alias.to_str().unwrap(), &probe, None)
        .unwrap_err();
    assert_eq!(error.diagnostic.code, DiagnosticCode::IncarnationChanged);
    assert_eq!(error.exit_code, 1);
}

#[test]
fn socket_queries_never_autostart_and_preserve_legacy_transport() {
    let setup = Setup::bound();
    let log = setup._scratch.0.join("argv");
    let bin = setup.fake_wezterm(
        "argv-bin",
        &format!("printf '%s\\n' \"$@\" > '{}'\nexit 1", log.display()),
    );
    let (code, response, _) =
        setup.cli_with_path(&bin, &["bindings", "--socket", setup.socket(), "--json"]);
    assert_eq!(code, Some(1));
    assert_eq!(response["complete"], false);
    assert!(
        fs::read_to_string(&log)
            .unwrap()
            .lines()
            .any(|arg| arg == "--no-auto-start")
    );
}

#[test]
fn socket_selector_conflicts_are_usage_errors_and_resolution_is_incomplete() {
    let setup = Setup::new();
    for args in [
        &["bindings", "--socket", "/missing", "--realm", "bad"][..],
        &["bindings", "--socket", "relative"],
        &["bindings", "--pane", "3"],
        &["bindings", "--socket", "/missing", "--pane", "03"],
        &["bindings", "--socket", "/missing", "--pane", "3,"],
        &["bindings", "--socket", "/missing", "--pane", "3,x"],
    ] {
        assert_eq!(
            setup.command().args(args).output().unwrap().status.code(),
            Some(2)
        );
    }
    let (code, response, _) = setup.cli_json(&["bindings", "--socket", "/missing", "--json"]);
    assert_eq!(code, Some(1));
    assert_eq!(response["complete"], false);
    assert!(response["result"].get("scope").is_none());
    assert!(!setup.root().exists());
}

#[test]
fn publish_socket_writes_identity_to_selected_tty() {
    // This is the only test that drives the real CLI all the way to a real pty
    // and checks that bytes arrived.
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    let setup = Setup::new();
    let (master, slave) = crate::pty::open_pty();
    let mut master = unsafe { fs::File::from_raw_fd(master) };
    let slave = unsafe { fs::File::from_raw_fd(slave) };
    let tty = wezterm_attention::wezterm::tty_path_from_fd(slave.as_raw_fd()).unwrap();
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    let bin = setup.fake_wezterm_rows(&json!([{"pane_id": "42", "tty_name": tty}]).to_string());
    let (code, response, _) = setup.cli_with_path(
        &bin,
        &["hooks", "publish", "--socket", setup.socket(), "--json"],
    );
    assert_eq!(code, Some(0));
    let mut bytes = Vec::new();
    assert_eq!(
        master.read_to_end(&mut bytes).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(
        !bytes.is_empty(),
        "publication wrote nothing to the selected tty"
    );
    assert_eq!(response["status"], "ok");
}

#[test]
fn publish_rejects_the_removed_realm_selector() {
    // `--realm` selects a realm id on `bindings` and `sweep`. It was also a
    // path-valued alias for `--socket` on `publish`, which gave one flag two
    // opposite meanings. The separation is asserted, not merely absent.
    let setup = Setup::new();
    let status = setup
        .command()
        .args(["hooks", "publish", "--realm", setup.socket()])
        .output()
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(1));
}

/// Truncation is explicit (exit 1, `complete: false`, stderr line naming
/// returned/scanned) in both socket and legacy modes; stderr stays empty when
/// no rows were dropped (`--all`, fitting limit, or selective filter).
#[test]
fn truncation_and_stderr_reporting_matrix() {
    let setup = Setup::bound();
    setup.start_session("session-b", "clear", 300);
    let bin = setup.fake_wezterm_rows(r#"[{"pane_id":"42"}]"#);
    let lim1: &[&str] = &["--limit", "1", "--json"];
    let codex: &[&str] = &["--json", "--limit", "1", "--provider", "codex"];
    // (name, socket_mode, args, complete)
    let cases: [(&str, bool, &[&str], bool); 5] = [
        ("socket limit 1", true, lim1, false),
        ("legacy limit 1", false, lim1, false),
        ("all rows", false, &["--json", "--all"], true),
        ("limit fits", false, &["--json", "--limit", "2"], true),
        ("provider filter", false, codex, true),
    ];
    for (name, sock, args, complete) in cases {
        let (code, resp, stderr) = run_bindings_mode(&setup, &bin, sock, args);
        assert_eq!(resp["complete"], complete, "{name}: {resp}");
        assert_eq!(resp["result"]["truncated"], !complete, "{name}");
        assert_eq!(resp["result"].get("scope").is_some(), sock, "{name}");
        if !complete {
            let msg = "attention bindings: returned 1 of 2; raise or drop --limit";
            assert_eq!(code, Some(1), "{name}: {resp}");
            assert_eq!(resp["result"]["scanned"], 2, "{name}");
            assert_eq!(resp["result"]["returned"], 1, "{name}");
            assert_eq!(stderr.trim(), msg, "{name}");
        } else {
            assert!(stderr.is_empty(), "{name}: {stderr}");
        }
    }
}

#[test]
fn a_truncated_answer_is_still_printed_when_stderr_cannot_be_written() {
    let setup = Setup::bound();
    setup.start_session("session-b", "clear", 300);
    // A pipe nobody reads: every write to it fails with a broken pipe.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let (code, response, _) = run_json(
        setup
            .command()
            .env("PATH", setup.fake_wezterm_rows(r#"[{"pane_id":"42"}]"#))
            .args(["bindings", "--limit", "1", "--json"])
            .stderr(writer),
    );
    assert_eq!(code, Some(1));
    assert_eq!(response["result"]["returned"], 1);
}

/// A realm-wide answer lists every diagnostic, however many, and is still
/// complete: the rows are all there.
#[test]
fn realm_wide_diagnostics_are_all_listed_and_never_make_the_rows_incomplete() {
    let setup = Setup::bound();
    for index in 0..60 {
        setup.write_invalid_binding(&format!("{index:064x}"));
    }
    let (_, response, stderr) = setup.cli_json(&["bindings", "--json", "--all"]);
    assert_json_subset(
        &response,
        &json!({"status": "findings", "complete": true, "result": {"truncated": false}}),
    );
    // The sixty unreadable records plus whatever the unscoped probe reports.
    assert!(response["diagnostics"].as_array().unwrap().len() >= 60);
    assert!(stderr.is_empty());

    // Scoped to the socket, one unanswered probe is still incomplete.
    fs::remove_file(setup.realm_record_path()).unwrap();
    let (_, rows, diagnostics) = setup.read_socket_bindings();
    assert_eq!(rows.len(), 1);
    assert_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
}

#[test]
fn socket_mode_degraded_and_unreadable_queries() {
    #[track_caller]
    fn degraded(setup: &Setup, name: &str, want_rows: usize) -> Vec<Diagnostic> {
        let (_, rows, diags) = setup.read_socket_bindings();
        assert_eq!(rows.len(), want_rows, "{name}: {rows:?}");
        assert!(!diags.is_empty(), "{name}");
        diags
    }
    #[track_caller]
    fn cli_incomplete(setup: &Setup, name: &str, dir_override: Option<&str>) {
        let mut cmd = setup.command();
        if let Some(dir) = dir_override {
            cmd.env("WEZTERM_ATTENTION_DIR", dir);
        }
        let args = ["bindings", "--socket", setup.socket(), "--json"];
        let (code, resp, _) = run_json(cmd.args(args));
        if dir_override.is_none() {
            assert_eq!(code, Some(1), "{name}: {resp}");
        } else {
            assert_ne!(code, Some(0), "{name}: {resp}");
        }
        assert_eq!(resp["complete"], false, "{name}: {resp}");
    }

    // Corrupted, future-schema, or directory-replaced binding.json degrades the query.
    let s = Setup::bound();
    let binding = s.binding_dir().join("binding.json");
    for (name, bytes) in [
        ("invalid", b"invalid".as_slice()),
        ("future", br#"{"schema":99}"#.as_slice()),
    ] {
        fs::write(&binding, bytes).unwrap();
        degraded(&s, name, 0);
    }
    // A directory named binding.json must fail as a selected record, not look empty.
    fs::remove_file(&binding).unwrap();
    fs::create_dir(&binding).unwrap();
    degraded(&s, "binding is dir", 0);

    // Unreadable binding.json reports I/O unavailability (restore mode for scratch cleanup).
    let s = Setup::bound();
    let binding = s.binding_dir().join("binding.json");
    fs::set_permissions(&binding, fs::Permissions::from_mode(0o000)).unwrap();
    let diags = degraded(&s, "unreadable io", 0);
    fs::set_permissions(&binding, fs::Permissions::from_mode(0o600)).unwrap();
    let want = "selected state record I/O is unavailable";
    assert!(
        diags.iter().any(|d| d.message.contains(want)),
        "unreadable io: {diags:?}"
    );

    // Incarnation directory replaced by a file is neither empty success nor complete.
    let s = Setup::new();
    let (scope, _, _) = s.read_socket_bindings();
    write_bytes(&s.incarnation_dir(&scope), "not a directory");
    degraded(&s, "incarnation file", 0);
    cli_incomplete(&s, "incarnation file", None);

    // Skipped dangling symlink inside the incarnation stays incomplete beside valid rows.
    let s = Setup::bound();
    let (scope, _, _) = s.read_socket_bindings();
    symlink(
        "/does-not-exist-synthetic",
        s.incarnation_dir(&scope).join("unknown-subtree"),
    )
    .unwrap();
    degraded(&s, "skipped symlink", 1);

    // Relative state root is incomplete in socket mode.
    cli_incomplete(&Setup::new(), "relative state root", Some("relative"));

    // A record failure cannot hide another row's unavailable probe.
    let s = Setup::bound();
    s.write_invalid_binding(&"0".repeat(64));
    fs::remove_file(s.realm_record_path()).unwrap();
    let diags = degraded(&s, "invalid + missing realm", 1);
    for code in [
        DiagnosticCode::RecordInvalid,
        DiagnosticCode::ProbeUnavailable,
    ] {
        assert_diag_for("invalid + missing realm", &diags, code);
    }
}

fn query_with(setup: &Setup, processes: &dyn ProcessProbe) -> Vec<BindingRow> {
    setup
        .socket_bindings_with(setup.socket(), &setup.panes, Some(processes))
        .unwrap()
        .1
}

#[test]
fn a_pane_the_mux_no_longer_lists_is_answered_from_the_process_listing() {
    let setup = Setup::bound();
    setup.panes.set(Vec::new());

    let nobody = StubProcessProbe::listed("zsh HOME=/nowhere");
    let rows = query_with(&setup, &nobody);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pane_presence, PanePresence::VerifiedAbsent);
    assert_eq!(nobody.listings(), 1);
    assert_eq!(nobody.single_looks(), 0);

    // Presence is asked at the socket path the realm record holds, which is the
    // canonical one.
    let realm = read_json(&setup.realm_record_path());
    let still_running = StubProcessProbe::listed(format!(
        "zsh WEZTERM_UNIX_SOCKET={} WEZTERM_PANE={}",
        realm["socket_path"].as_str().unwrap(),
        setup.address().pane_id
    ));
    assert_eq!(
        query_with(&setup, &still_running)[0].pane_presence,
        PanePresence::Present
    );
    assert_eq!(still_running.single_looks(), 0);
}

/// A slow query says which of its phases was slow. A caller's own clock sees
/// one opaque call; the envelope splits it into the pane listing, the process
/// probe and the record walk, on every answer, so a slow call names its phase.
#[test]
fn the_envelope_says_where_the_time_went() {
    let setup = Setup::bound();
    let bin = setup.fake_wezterm(
        "slow-bin",
        "sleep 0.3\nprintf '%s\\n' '[{\"pane_id\":\"42\"}]'",
    );
    for socket_mode in [true, false] {
        let (_, response, _) = run_bindings_mode(&setup, &bin, socket_mode, &["--all", "--json"]);
        let timing = &response["result"]["timing_ms"];
        for phase in ["pane_list", "process_list", "records"] {
            assert!(
                timing[phase].is_u64(),
                "{phase} is a whole number of milliseconds in socket_mode={socket_mode}: {timing}"
            );
        }
        // The fake listing sleeps 300 ms; that time is charged to the listing,
        // not to the records.
        assert!(timing["pane_list"].as_u64().unwrap() >= 300, "{timing}");
        assert!(timing["records"].as_u64().unwrap() < 300, "{timing}");
    }
}

/// The process probe's time is charged to `process_list`, and a probe that was
/// never needed costs nothing: with the bound pane in the mux listing, the
/// process listing is not taken.
#[test]
fn the_process_probe_is_timed_only_when_it_runs() {
    let setup = Setup::bound();
    let root = setup.root();
    let socket = setup.socket();
    let slow = StubProcessProbe::listed_after("", Duration::from_millis(50));
    let (_, _, _, timing) =
        read_bindings_for_socket_timed(&root, socket, None, Some(&setup.panes), Some(&slow), None)
            .unwrap();
    assert_eq!(timing.process_list, Duration::ZERO, "{timing:?}");

    setup.panes.set(Vec::new());
    let (_, rows, _, timing) =
        read_bindings_for_socket_timed(&root, socket, None, Some(&setup.panes), Some(&slow), None)
            .unwrap();
    assert_eq!(rows[0].pane_presence, PanePresence::VerifiedAbsent);
    assert!(
        timing.process_list >= Duration::from_millis(50),
        "{timing:?}"
    );
    assert!(timing.records < timing.process_list, "{timing:?}");
}
