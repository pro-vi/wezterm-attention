use super::child_presence::{SESSION, child, lead, mono};
use super::*;
use wezterm_attention::lifecycle::LifecycleResult;
use wezterm_attention::observations::{LifecycleAvailability, LifecycleObservation, LifecycleView};
use wezterm_attention::protocol::Disposition;

fn claude() -> Fixture {
    Fixture::started("claude", SESSION)
}

#[track_caller]
fn child_ev(fx: &Fixture, name: &str, agent: &str, at: u64) -> LifecycleResult {
    fx.apply_at(&child(&fx.provider, name, agent, Some("Explore")), at)
}

#[track_caller]
fn lead_ev(fx: &Fixture, name: &str, at: u64) -> LifecycleResult {
    fx.apply_at(&lead(&fx.provider, name), at)
}

fn general_obs(snapshot: &Value) -> &[Value] {
    snapshot["pools"]["general"]["observations"]
        .as_array()
        .expect("general pool")
}

#[track_caller]
fn available_lifecycle(fx: &Fixture) -> LifecycleView {
    let lc = fx.facts().lifecycle;
    assert_eq!(
        lc.availability,
        LifecycleAvailability::Available,
        "{}",
        fx.provider
    );
    lc
}

#[test]
fn a_leads_observation_goes_to_lifecycle_json_and_a_childs_to_its_own_file() {
    for provider in ["claude", "codex"] {
        let fx = Fixture::started(provider, SESSION);
        lead_ev(&fx, "PreToolUse", 300);
        let lead_bytes = fx.bytes("lifecycle.json");
        assert!(!fx.has("children-lifecycle.json"), "{provider}");
        child_ev(&fx, "PreToolUse", "child-a", 400);
        assert_eq!(
            fx.bytes("lifecycle.json"),
            lead_bytes,
            "{provider}: lead changed"
        );
        let children = fx.json("children-lifecycle.json");
        assert_eq!(children["kind"], "child_lifecycle_snapshot");
        let obs = general_obs(&children);
        assert_eq!(obs.len(), 1, "{provider}");
        assert_eq!(obs[0]["actor"]["agent_id"], "child-a");
    }
}

// However much its children record, the lead's newest observation stays, its
// pool never gets a floor from their eviction, and `attention inspect` agrees.
#[test]
fn more_child_observations_than_a_pool_holds_leave_the_leads_newest_in_place() {
    let fx = claude();
    assert_eq!(lead_ev(&fx, "Stop", 300).disposition, Disposition::Applied);
    for i in 0..200 {
        child_ev(&fx, "PreToolUse", "child-a", 1_000 + 2 * i);
        child_ev(&fx, "PostToolUse", "child-a", 1_001 + 2 * i);
    }
    let lead_snap = fx.json("lifecycle.json");
    let general = &lead_snap["pools"]["general"];
    assert!(
        general.get("retention_floor_mono_ns").is_none(),
        "{general}"
    );
    let has_stop = general_obs(&lead_snap)
        .iter()
        .any(|i| i["kind"] == "response_finished" && i["observed_mono_ns"] == mono(300));
    assert!(has_stop, "{general}");
    let children = fx.json("children-lifecycle.json");
    assert_eq!(general_obs(&children).len(), 64);
    assert!(children["pools"]["general"]["retention_floor_mono_ns"].is_string());

    // `attention inspect` surfaces the same lead Stop, capped child pool, and child-only floor.
    let lc = available_lifecycle(&fx);
    let in_inspect = lc
        .observations
        .iter()
        .any(|p| p.pool == "general" && p.observation.observed_mono_ns == mono(300));
    assert!(in_inspect);
    let child_count = lc
        .observations
        .iter()
        .filter(|p| p.pool == "child_general")
        .count();
    assert_eq!(child_count, 64);
    let floor_keys: Vec<_> = lc.retention_floors.keys().collect();
    assert_eq!(floor_keys, ["child_general"]);
}

/// Records the lead's tool call at 300, then adds a child's observation at 350
/// and a general floor at 100 to its `lifecycle.json`, as a writer from before
/// children had their own file left one. Returns the file's path.
fn older_lifecycle_json(fx: &Fixture) -> PathBuf {
    lead_ev(fx, "PreToolUse", 300);
    let path = fx.file("lifecycle.json");
    patch_json_file(&path, |snap| {
        let mut member = snap["pools"]["general"]["observations"][0].clone();
        member["observation_id"] = json!(Uuid::new_v4().to_string());
        member["observed_mono_ns"] = json!(mono(350));
        member["actor"] =
            json!({"kind": "child", "agent_id": "child-a", "agent_key": key_hex("child-a")});
        snap["pools"]["general"]["observations"]
            .as_array_mut()
            .unwrap()
            .push(member);
        snap["pools"]["general"]["retention_floor_mono_ns"] = json!(mono(100));
    });
    path
}

// A `lifecycle.json` written before children had their own file holds both
// actors' observations. A child's next observation goes to the children's file
// without moving or editing the old one, and inspect reads the lead's
// observation from it and the children's from their own file without a diagnostic.
#[test]
fn older_lifecycle_json_stays_untouched_and_inspect_filters_its_child_entry() {
    let fx = claude();
    let path = older_lifecycle_json(&fx);
    let before = fs::read(&path).unwrap();
    child_ev(&fx, "PreToolUse", "child-a", 400);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(fx.has("children-lifecycle.json"));
    let lc = available_lifecycle(&fx);
    assert!(lc.diagnostics.is_empty(), "{:?}", lc.diagnostics);
    let entries: Vec<_> = lc
        .observations
        .iter()
        .map(|p| (p.pool.as_str(), p.observation.observed_mono_ns.as_str()))
        .collect();
    assert_eq!(
        entries,
        [
            ("general", mono(300).as_str()),
            ("child_general", mono(400).as_str())
        ]
    );
}

// The children's file is the only one a child's observation reads, and the
// lead's observations never read it; oversized files past the lifecycle bound
// are also quarantined and started again.
#[test]
fn a_corrupt_or_oversized_childrens_file_is_started_again_and_leaves_the_leads_alone() {
    let fx = claude();
    child_ev(&fx, "PreToolUse", "child-a", 300);
    let children = fx.write("children-lifecycle.json", b"{not json");
    let led = lead_ev(&fx, "PreToolUse", 400);
    assert_eq!(
        led.disposition,
        Disposition::Applied,
        "{:?}",
        led.diagnostic
    );
    assert_eq!(fs::read(&children).unwrap(), b"{not json");
    let lead_bytes = fx.bytes("lifecycle.json");
    let restarted = child_ev(&fx, "PreToolUse", "child-b", 500);
    assert_eq!(restarted.disposition, Disposition::Applied);
    let d = restarted.diagnostic.expect("a diagnostic");
    assert_eq!(d.code.as_str(), "record_invalid");
    assert_eq!(
        d.message,
        "an invalid child lifecycle snapshot was moved aside and started again"
    );
    assert_quarantined(&children, Some(b"{not json"));
    let snap = fx.json("children-lifecycle.json");
    let obs = general_obs(&snap);
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0]["actor"]["agent_id"], "child-b");
    assert_eq!(fx.bytes("lifecycle.json"), lead_bytes);
    // Presence is its own record.
    assert!(
        live_child_ids(&fx, "claude", SESSION)
            .iter()
            .any(|id| id == "child-b")
    );

    // A children's file is bounded by lifecycle_max_json_bytes, not max_json_bytes.
    let fx = claude();
    child_ev(&fx, "PreToolUse", "child-a", 300);
    let path = fx.file("children-lifecycle.json");
    let limits = &wezterm_attention::protocol::manifest().unwrap().limits;
    assert!(limits.lifecycle_max_json_bytes < limits.max_json_bytes);
    let mut padded = fs::read(&path).unwrap();
    padded.resize(limits.lifecycle_max_json_bytes + 1, b' ');
    fs::write(&path, &padded).unwrap();
    let res = child_ev(&fx, "PreToolUse", "child-a", 400);
    assert_eq!(res.disposition, Disposition::Applied);
    assert_quarantined(&path, Some(&padded));
    let snap = fx.json("children-lifecycle.json");
    let obs = general_obs(&snap);
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0]["observed_mono_ns"], mono(400));
}

/// A Codex observation of `kind` observed at `at`, by the lead, or by the
/// child `agent`, correlated by the tool call id `call`: a generic tool call,
/// or a permission request.
fn observed(kind: &str, id: u64, at: u64, agent: Option<&str>, call: &str) -> Value {
    let actor = match agent {
        Some(a) => json!({"kind": "child", "agent_id": a, "agent_key": key_hex(a)}),
        None => json!({"kind": "lead"}),
    };
    let mut item = json!({
        "kind": kind, "tool_name": "shell",
        "observation_id": format!("00000000-0000-4000-8000-{id:012}"),
        "observed_mono_ns": mono(at), "written_at_unix_ns": "00000000000000001000",
        "actor": actor, "correlation": {"tool_call_id": call}
    });
    if kind == "approval_requested" {
        item["source_event"] = json!("PermissionRequest");
    } else {
        item["tool_class"] = json!("generic");
        item["source_event"] = json!("PreToolUse");
    }
    item
}

fn tool_call(id: u64, at: u64, agent: Option<&str>, call: &str) -> Value {
    observed("tool_preflight", id, at, agent, call)
}

/// A valid snapshot of `kind` holding `observations`, each in the pool of its
/// kind, with the given pool floors.
fn snapshot_of(
    kind: &str,
    observations: Vec<Value>,
    general_floor: Option<u64>,
    requests_floor: Option<u64>,
) -> LifecycleSnapshot {
    let mut value = crate::snapshot_fixtures::sample("tool_preflight").clone();
    value["kind"] = json!(kind);
    value["pools"] = json!({"general": {"observations": []}, "requests": {"observations": []}});
    for item in observations {
        let typed: LifecycleObservation = serde_json::from_value(item.clone()).unwrap();
        value["pools"][typed.body.pool()]["observations"]
            .as_array_mut()
            .unwrap()
            .push(item);
    }
    for (pool, floor) in [("general", general_floor), ("requests", requests_floor)] {
        if let Some(f) = floor {
            value["pools"][pool]["retention_floor_mono_ns"] = json!(mono(f));
        }
    }
    let protocol = wezterm_attention::protocol::manifest().unwrap();
    assert_eq!(
        wezterm_attention::protocol::parse_record_value(&value, protocol).as_str(),
        "valid",
        "{value}"
    );
    serde_json::from_value(value).unwrap()
}

/// How both readers must assemble one binding's two lifecycle files, by what
/// the case holds: the lead's snapshot, the children's, or both. The parity
/// test runs every one through the installed Lua reader too.
pub(super) fn two_file_cases() -> Vec<(
    &'static str,
    Option<LifecycleSnapshot>,
    Option<LifecycleSnapshot>,
)> {
    let l = || tool_call(1, 50, None, "m");
    let c = || tool_call(3, 200, Some("child-a"), "k");
    let ls = |obs, gf, rf| Some(snapshot_of("lifecycle_snapshot", obs, gf, rf));
    let cs = |obs, rf| Some(snapshot_of("child_lifecycle_snapshot", obs, None, rf));
    let mut diff = tool_call(5, 100, Some("child-a"), "j");
    diff["source_version"] = json!("another");
    let approval = observed("approval_requested", 7, 120, Some("child-a"), "r");
    let c_old = tool_call(2, 100, Some("child-a"), "k");
    let c_mid = tool_call(4, 100, Some("child-a"), "j");
    let c_new = tool_call(2, 300, Some("child-a"), "k");
    vec![
        (
            "a lifecycle file holding children's observations and a floor",
            ls(vec![l(), c_old, approval], Some(20), None),
            None,
        ),
        (
            "children's observations in both files",
            ls(vec![l(), c_mid, c_new], None, None),
            cs(vec![diff, c()], None),
        ),
        ("only the children's file", None, cs(vec![c()], None)),
        (
            "request floors in both files",
            ls(vec![l()], None, Some(5)),
            cs(vec![c()], Some(9)),
        ),
        (
            "a request floor in the children's file only",
            ls(vec![l()], None, None),
            cs(vec![c()], Some(9)),
        ),
    ]
}

#[track_caller]
fn assert_shown(case_name: &str, view: &LifecycleView, expected: &[(u64, &str)]) {
    let got: Vec<_> = view
        .observations
        .iter()
        .map(|p| {
            (
                p.observation.observation_id[24..].to_owned(),
                p.pool.as_str(),
            )
        })
        .collect();
    let want: Vec<_> = expected
        .iter()
        .map(|(id, pool)| (format!("{id:012}"), *pool))
        .collect();
    assert_eq!(got, want, "{case_name}");
}

fn floors_map(pairs: &[(&str, u64)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), mono(*v)))
        .collect()
}

#[test]
fn two_file_assembly_separates_lead_and_child_observations_and_floors() {
    type AssemblyExpect<'a> = (&'a [(u64, &'a str)], &'a [(&'a str, u64)], bool);
    let both: &[(u64, &str)] = &[(1, "general"), (3, "child_general")];
    for (name, lead, children) in two_file_cases() {
        let (shown, floors, has_id): AssemblyExpect<'_> = match name {
            // A child's observation in `lifecycle.json` opens no request and adds no
            // diagnostic, and the file still reads as the lead's evidence.
            "a lifecycle file holding children's observations and a floor" => {
                (&[(1, "general")], &[("lead_general", 20)], true)
            }
            // Children's observations are shown only from the children's file, whatever a
            // copy in `lifecycle.json` holds: one observed later than the children's copy,
            // and one observed at the same instant with different content, are both left out.
            "children's observations in both files" => (
                &[(1, "general"), (5, "child_general"), (3, "child_general")],
                &[],
                true,
            ),
            "only the children's file" => (&[(3, "child_general")], &[], false),
            // Each file's floor appears under its own key, and no key stands for both.
            "request floors in both files" => {
                (both, &[("child_requests", 9), ("lead_requests", 5)], true)
            }
            "a request floor in the children's file only" => (both, &[("child_requests", 9)], true),
            _ => unreachable!("unexpected two_file_cases entry: {name}"),
        };
        let now = Some("99999999999999999999");
        let view = LifecycleView::assemble(lead.as_ref(), children.as_ref(), now, vec![]);
        assert!(
            view.diagnostics.is_empty() && view.requests.is_empty(),
            "{name}: {:?}",
            view.diagnostics
        );
        assert_shown(name, &view, shown);
        assert_eq!(view.retention_floors, floors_map(floors), "{name}");
        assert_eq!(
            view.snapshot_id.is_some(),
            has_id,
            "{name}: lead snapshot id"
        );
    }
}

#[test]
fn inspect_two_file_resilience_across_providers_and_corrupt_or_missing_files() {
    use DiagnosticCode::RecordInvalid;
    use LifecycleAvailability::{Available, Invalid};
    let assert_lc = |name: &str, fx: &Fixture, pools: &[&str]| {
        let lc = fx.facts().lifecycle;
        let got: Vec<_> = lc.observations.iter().map(|p| p.pool.as_str()).collect();
        assert_eq!(got, pools, "{name}");
        lc
    };
    // A provider that runs no sub-agents has no children's file to read, and a
    // stray one changes nothing, as in the plugin.
    let fx = Fixture::started("pi", SESSION);
    fs::create_dir_all(fx.dir()).unwrap();
    fx.write("children-lifecycle.json", b"{not json");
    let lc = assert_lc("pi stray children", &fx, &[]);
    assert!(lc.availability != Invalid && lc.diagnostics.is_empty());

    let fx = claude();
    child_ev(&fx, "PreToolUse", "child-a", 300);
    let _ = fs::remove_file(fx.file("lifecycle.json"));
    assert_eq!(
        assert_lc("only children", &fx, &["child_general"]).availability,
        Available
    );

    let fx = claude();
    child_ev(&fx, "PreToolUse", "child-a", 300);
    fx.write("children-lifecycle.json", b"{not json");
    lead_ev(&fx, "PreToolUse", 400);
    let lc = assert_lc("corrupt children", &fx, &["general"]);
    assert_eq!(lc.availability, Available);
    let codes: Vec<_> = lc.diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [RecordInvalid]);

    let fx = claude();
    lead_ev(&fx, "PreToolUse", 300);
    child_ev(&fx, "PreToolUse", "child-a", 400);
    fx.write("lifecycle.json", b"{not json");
    assert_eq!(assert_lc("corrupt lead", &fx, &[]).availability, Invalid);
}
