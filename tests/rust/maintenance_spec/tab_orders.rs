use super::*;
use wezterm_attention::query::read_tab_publications;

fn write_tab_text(root: &Path, window_id: u64, text: &str) -> PathBuf {
    write_tab_order_tabs(
        root,
        window_id,
        vec![json!({"marker_ids": ["17"], "number": 1, "text": text})],
    )
}

/// Tab text is drawn into a terminal by whoever reads it back, so a C1 control
/// such as U+009B (a one-character CSI) is as unsafe as ESC. Every character
/// Rust calls a control is refused, not only the C0 range.
#[test]
fn tab_text_with_any_control_character_is_refused() {
    let scratch = Scratch::new();
    let root = scratch.0.join("state");
    for (window_id, text) in [
        (1, "plain"),
        (2, "csi \u{9b}31m"),
        (3, "next line \u{85}"),
        (4, "escape \u{1b}[31m"),
        (5, "delete \u{7f}"),
    ] {
        write_tab_text(&root, window_id, text);
    }
    let (windows, diagnostics) = read_tab_publications(&root).expect("tab publications");
    assert_eq!(
        windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        diagnostics_of(&diagnostics, DiagnosticCode::RecordInvalid).len(),
        4
    );
    assert_eq!(diagnostics.len(), 4, "{diagnostics:?}");
}

/// A tab order names its GUI source only from schema 2 on, and names it in
/// full. A `"source": null` is a source that is not one: refused in a schema
/// 1 file as in a schema 2 one, rather than read as no source.
#[test]
fn a_null_tab_source_is_refused_in_either_schema() {
    let scratch = Scratch::new();
    let root = scratch.0.join("state");
    let tabs = root.join("tabs");
    let incarnation = "b".repeat(64);
    for (name, schema) in [("7".to_owned(), 1), (format!("{incarnation}-8"), 2)] {
        let window_id: u64 = name.rsplit('-').next().unwrap().parse().unwrap();
        write_json(
            &tabs.join(format!("{name}.json")),
            &json!({
                "schema": schema, "window_id": window_id, "published_at_ms": 1,
                "tabs": [], "source": null
            }),
        );
    }
    write_tab_text(&root, 9, "plain");
    let (windows, diagnostics) = read_tab_publications(&root).expect("tab publications");
    assert_eq!(
        windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
        vec![9]
    );
    assert_eq!(
        diagnostics_of(&diagnostics, DiagnosticCode::RecordInvalid).len(),
        2
    );
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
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
