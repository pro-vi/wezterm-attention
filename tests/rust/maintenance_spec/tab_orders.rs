use super::*;
use wezterm_attention::query::read_tab_publications;

fn write_tab_text(root: &Path, window_id: u64, text: &str) -> PathBuf {
    write_tab_order_tabs(
        root,
        window_id,
        vec![json!({"marker_ids": ["17"], "number": 1, "text": text})],
    )
}

/// Invalid tab-order records are refused with `record_invalid` without hiding
/// valid windows: every character Rust calls a control (including C1 U+009B
/// CSI and U+0085, not just C0) is unsafe to draw into a terminal, and
/// `"source": null` is refused in schema 1 as in schema 2.
#[test]
fn invalid_tab_orders_are_refused_without_hiding_valid_windows() {
    // (name, null_source, valid_window, invalid_count)
    let cases = [("control chars", false, 1, 4), ("null source", true, 9, 2)];
    for (name, null_source, valid_window, invalid_count) in cases {
        let scratch = Scratch::new();
        let root = scratch.0.join("state");
        if null_source {
            let tabs = root.join("tabs");
            let v2 = format!("{}-8", "b".repeat(64));
            for (file, schema, win) in [("7", 1, 7), (v2.as_str(), 2, 8)] {
                let body = json!({
                    "schema": schema, "window_id": win,
                    "published_at_ms": 1, "tabs": [], "source": null
                });
                write_json(&tabs.join(format!("{file}.json")), &body);
            }
            write_tab_text(&root, 9, "plain");
        } else {
            let rows = [
                (1, "plain"),
                (2, "csi \u{9b}31m"),
                (3, "next line \u{85}"),
                (4, "escape \u{1b}[31m"),
                (5, "delete \u{7f}"),
            ];
            for (win, text) in rows {
                write_tab_text(&root, win, text);
            }
        }
        let (windows, diags) = read_tab_publications(&root).expect("tab publications");
        let ids: Vec<u64> = windows.iter().map(|w| w.window_id).collect();
        let invalid = diagnostics_of(&diags, DiagnosticCode::RecordInvalid).len();
        assert_eq!(ids, vec![valid_window], "{name}");
        assert_eq!(
            (invalid, diags.len()),
            (invalid_count, invalid_count),
            "{name}: {diags:?}"
        );
    }
}

/// A `tabs/` that is a symlink points the tab-order collection at a directory
/// outside the state root. Nothing there is read, and nothing is deleted.
#[test]
fn a_symlinked_tabs_directory_is_refused_and_nothing_behind_it_is_deleted() {
    let setup = Setup::new();
    let root = setup.root();
    fs::create_dir_all(&root).expect("create state root");
    let outside = setup._scratch.0.join("outside-tabs");
    // An empty order is one sweep would collect, were it inside the root.
    let planted = write_tab_order(&outside, 7, &[]);
    let planted = outside.join(planted.file_name().expect("tab order name"));
    fs::rename(outside.join("tabs/7.json"), &planted).expect("flatten");
    symlink(&outside, root.join("tabs")).expect("link tabs outside the state root");

    let (result, diagnostics) = setup.run_sweep_apply();
    assert!(planted.exists(), "a file outside the state root survives");
    assert_sweep_actions(&result.details, "tab_order_collection", &[]);
    assert_diagnostic(&diagnostics, DiagnosticCode::RecordInvalid);
    assert_eq!(
        read_tab_publications(&root)
            .expect_err("symlinked tabs")
            .diagnostic
            .code,
        DiagnosticCode::RecordInvalid
    );
}

/// The decision to collect a tab order is made from the file as it was read.
/// A file that changed while the panes were probed is a newer draw, and it is
/// kept rather than deleted on the old file's evidence.
#[test]
fn a_tab_order_rewritten_during_the_decision_is_kept() {
    let setup = Setup::bound();
    setup.processes.set(Presence::Absent);
    let path = write_tab_order(&setup.root(), 7, &[&setup.v2_marker("43")]);
    // On the first listing, simulate a live GUI republishing the tab order mid-decision.
    let panes = StubPanes::new(|call, _| {
        if call == 0 {
            patch_json(&path, |order| order["published_at_ms"] = json!(123_456_789));
        }
        Ok(vec![pane_row("42", "/dev/ttys888")])
    });
    let (result, _) = setup.sweep_with(true, &panes, Some(&setup.processes));
    assert!(path.exists(), "the republished order survives");
    assert_eq!(read_json(&path)["published_at_ms"], 123_456_789);
    assert_tab_detail(
        &result.details,
        7,
        &json!({"action": "keep", "reason": "changed"}),
    );
}

/// A tab order naming a pane whose socket is gone is kept, as one naming an
/// unanswered pane is, and the gone socket is reported with the rest of the
/// kept history, by the incarnation that holds the pane.
#[test]
fn a_tab_order_naming_a_pane_of_a_gone_socket_is_kept_and_named() {
    let setup = Setup::bound();
    let expected_incarnation = setup.incarnation_summary(1);
    let path = write_tab_order(&setup.root(), 5, &[&setup.v2_marker("42")]);
    setup.remove_socket();
    for apply in [false, true] {
        let (result, diagnostics) = setup.run_sweep(apply);
        assert!(path.exists());
        assert_tab_detail(&result.details, 5, &json!({"action": "keep"}));
        assert_no_diagnostic(&diagnostics, DiagnosticCode::ProbeUnavailable);
        let gone = assert_single_diagnostic(&diagnostics, DiagnosticCode::SocketGone);
        assert_eq!(
            gone.context.get("incarnations"),
            Some(&expected_incarnation)
        );
    }
}
