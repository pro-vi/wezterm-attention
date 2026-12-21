use super::*;
use wezterm_attention::lifecycle::apply_mark_clear;
use wezterm_attention::query::{PaneScope, RecordAvailability, read_pane_facts_with_ports};
use wezterm_attention::records::FileRecords;

fn mark(setup: &Setup, state: &str, source: &str, at: u128) {
    let unix = "00000000012345678900";
    apply_mark_activity(
        &setup.env,
        state,
        source,
        None,
        None,
        None,
        &mono_ns(at),
        unix,
    )
    .expect("mark applies");
}

fn clear(setup: &Setup, source: &str, at: u128) -> wezterm_attention::lifecycle::LifecycleResult {
    apply_mark_clear(&setup.env, source, &mono_ns(at)).unwrap()
}

fn bound() -> Setup {
    Setup::started("claude", "marks")
}

// `mark clear --source X` withdraws everything X published: its review, and
// its activity through the same activity-clear watermark Pi's bus clear uses.
#[test]
fn mark_clear_withdraws_the_sources_review_and_activity() {
    let setup = bound();
    mark(&setup, "thinking", "build", 300);
    apply_mark_review(&setup.env, "build").unwrap();
    let review = setup.review_path("build");
    assert!(review.exists());
    assert_eq!(clear(&setup, "build", 400).disposition, "applied");
    assert!(!review.exists());
    let rec: Value = read_json_file(
        setup
            .binding_dir("claude", "marks")
            .join("activity-clear.json"),
    );
    assert_eq!(rec["observed_mono_ns"], mono_ns(400));
    let again = clear(&setup, "build", 500);
    assert_eq!(again.disposition, "skipped", "nothing of build's is left");
}

// One activity slot serves the whole binding. A source may withdraw only what
// it published, so clearing another writer's badge is refused by leaving it.
#[test]
fn mark_clear_leaves_another_writers_activity() {
    let setup = bound();
    setup.apply_hook("claude", "UserPromptSubmit", "marks", json!({}), 300);
    assert_eq!(clear(&setup, "build", 400).disposition, "skipped");
    let clear_path = setup
        .binding_dir("claude", "marks")
        .join("activity-clear.json");
    assert!(!clear_path.exists());
}

// Alt+B in the plugin writes the review owned by "user". The CLI cannot write
// or remove that review, or publish as that owner.
#[test]
fn the_user_source_is_reserved_for_the_plugin() {
    let setup = bound();
    let obs = mono_ns(300);
    let unix = "00000000012345678900";
    for error in [
        apply_mark_activity(&setup.env, "notify", "user", None, None, None, &obs, unix)
            .unwrap_err(),
        apply_mark_review(&setup.env, "user").unwrap_err(),
        apply_mark_clear(&setup.env, "user", &obs).unwrap_err(),
    ] {
        assert_eq!(error.diagnostic.code, DiagnosticCode::BadUsage);
    }
    apply_mark_review(&setup.env, "pi-bus").expect("pi-bus stays usable");
}

#[test]
fn cli_mark_clear_writes_the_activity_clear() {
    let setup = bound();
    mark(&setup, "notify", "build", 300);
    let output = rust_command(&setup)
        .args(["mark", "clear", "--source", "build", "--json"])
        .output()
        .unwrap();
    assert_output_ok(&output);
    assert_eq!(stdout_json(&output)["result"]["disposition"], "applied");
    let clear_path = setup
        .binding_dir("claude", "marks")
        .join("activity-clear.json");
    assert!(clear_path.exists());
}

/// What the Rust reader reports for the launch's selected activity: its
/// availability and, when one is present, its source.
pub(super) fn rust_activity(setup: &Setup) -> (RecordAvailability, Option<String>) {
    let launch_id = &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"];
    let root = state_root(&setup.env).unwrap();
    let (address, _) = pane_address(&setup.env).unwrap();
    let pointer: Option<Value> =
        fs::read(launch_dir(&root, &address, launch_id).join("current-binding.json"))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap());
    let scope = PaneScope::new(
        address,
        launch_id.clone(),
        pointer.map(|pointer| pointer["binding_id"].as_str().unwrap().to_owned()),
    )
    .unwrap();
    let facts =
        read_pane_facts_with_ports(&root, &scope, &FileRecords, &setup.clock, None, None).unwrap();
    let source = facts
        .activity
        .record
        .as_ref()
        .filter(|_| facts.activity.availability == RecordAvailability::Present)
        .and_then(|record| record["source"].as_str().map(str::to_owned));
    (facts.activity.availability, source)
}

/// The line the plugin reader, run inside a real WezTerm, prints for this pane.
fn lua_activity(setup: &Setup) -> String {
    plugin_reader_answer(setup, "activity")
}

/// What the plugin, run inside a real WezTerm, answers about this pane:
/// `question` is `activity` for what its tab shows, or `user_review` for
/// whether the review key finds the user's flag there.
pub(super) fn plugin_reader_answer(setup: &Setup, question: &str) -> String {
    let (address, _) = pane_address(&setup.env).unwrap();
    let wire =
        json!({"wire":2,"address":address,"launch_id":setup.env["WEZTERM_ATTENTION_LAUNCH_ID"]});
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let result = setup._scratch.0.join(format!("view-{}", Uuid::new_v4()));
    let wezterm = crate::executables::resolve("wezterm");
    let output = Command::new(&wezterm)
        .env_clear()
        .env("PATH", crate::executables::child_path(&[], &[&wezterm]))
        .env("WEZTERM_ATTENTION_DIR", &setup.env["WEZTERM_ATTENTION_DIR"])
        .env("WEZTERM_ATTENTION_TEST_ROOT", &root)
        .env("WEZTERM_ATTENTION_VIEW_RESULT", &result)
        .env("WEZTERM_ATTENTION_VIEW_NOW", setup.clock.unix)
        .env("WEZTERM_ATTENTION_VIEW_WIRE", wire.to_string())
        .env("WEZTERM_ATTENTION_VIEW_QUESTION", question)
        .arg("--config-file")
        .arg(root.join("tests/lua/support/read_attention_view.lua"))
        .args(["show-keys", "--lua"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let line = fs::read_to_string(result).unwrap();
    line.strip_prefix("ok ")
        .unwrap_or_else(|| panic!("{line}"))
        .trim_end()
        .to_owned()
}

pub(super) fn launch_activity_path(setup: &Setup) -> PathBuf {
    let root = state_root(&setup.env).unwrap();
    let (address, _) = pane_address(&setup.env).unwrap();
    launch_dir(&root, &address, &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"]).join("activity.json")
}

// Before any provider session binds, `mark` writes the launch's own activity,
// and `mark clear` withdraws only what its source wrote; once bound, the
// activity lives with the binding and clears via its watermark. Both readers agree.
#[test]
fn both_readers_agree_on_launch_and_bound_mark_clear() {
    use RecordAvailability::{Absent, Cleared, Present};
    let readers = |setup: &Setup, name, avail, state, src: Option<&str>| {
        assert_eq!(
            rust_activity(setup),
            (avail, src.map(str::to_owned)),
            "{name}"
        );
        let lua = format!("activity={state} source={}", src.unwrap_or("none"));
        assert_eq!(lua_activity(setup), lua, "{name}");
    };
    let setup = Setup::claimed();
    mark(&setup, "thinking", "build", 300);
    readers(&setup, "launch set", Present, "thinking", Some("build"));
    assert_eq!(clear(&setup, "build", 400).disposition, "applied");
    assert!(!launch_activity_path(&setup).exists());
    readers(&setup, "launch cleared", Absent, "none", None);
    assert_eq!(clear(&setup, "build", 500).disposition, "skipped");

    let setup = Setup::claimed();
    mark(&setup, "thinking", "build", 300);
    mark(&setup, "notify", "deploy", 350);
    assert_eq!(clear(&setup, "build", 400).disposition, "skipped");
    assert!(launch_activity_path(&setup).exists());
    readers(&setup, "launch other", Present, "notify", Some("deploy"));

    let setup = bound();
    mark(&setup, "notify", "build", 300);
    assert_eq!(lua_activity(&setup), "activity=notify source=build");
    clear(&setup, "build", 400);
    readers(&setup, "bound cleared", Cleared, "none", None);
    mark(&setup, "thinking", "deploy", 500);
    clear(&setup, "build", 600);
    readers(&setup, "bound other", Present, "thinking", Some("deploy"));
}
