use super::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use wezterm_attention::observations::{
    Actor, LeadPrompts, LifecycleAvailability, LifecycleView, NativeCorrelation, PromptAnswer,
    PromptReference,
};
use wezterm_attention::query::{
    PaneFacts, PanePresence, ReaderConfidence, RecordAvailability as A, ScopeRelation,
    read_pane_facts_with_ports,
};
use wezterm_attention::records::{FileRecords, RecordIdentity, RecordRead, RecordReader};

const SESSION: &str = "facts";

fn setup() -> Setup {
    Setup::started("claude", SESSION)
}

fn scope(setup: &Setup) -> PaneScope {
    setup.binding_scope("claude", SESSION)
}

#[track_caller]
fn read(setup: &Setup) -> PaneFacts {
    read_with(setup, &scope(setup), &FileRecords)
}

#[track_caller]
fn read_with(setup: &Setup, scope: &PaneScope, reader: &dyn RecordReader) -> PaneFacts {
    read_pane_facts_with_ports(
        &setup.state_root(),
        scope,
        reader,
        &setup.clock,
        Some(&setup.panes),
        None,
    )
    .unwrap()
}

fn bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(bytes(&path));
        } else {
            result.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    result
}

/// Makes each pane listing first replace the server at the pane's socket, as a
/// mux server restarting at the same path does. The returned slot holds the
/// replacement's listener; keep it alive for the read.
fn replace_server_on_list(setup: &Setup) -> std::sync::Arc<Mutex<Option<UnixListener>>> {
    let socket = PathBuf::from(&setup.env["WEZTERM_UNIX_SOCKET"]);
    let replacement = std::sync::Arc::new(Mutex::new(None));
    let slot = replacement.clone();
    *setup.panes.on_list.lock().unwrap() = Some(std::sync::Arc::new(move || {
        fs::remove_file(&socket).unwrap();
        *slot.lock().unwrap() = Some(UnixListener::bind(&socket).unwrap());
    }));
    replacement
}

#[test]
fn inspect_is_scoped_read_only_and_keeps_raw_activity_after_acknowledgement() {
    let setup = setup();
    setup.apply_hook("claude", "PreToolUse", SESSION, json!({"tool_name":"Read","agent_id":"child-a","agent_type":"Explore","tool_use_id":"child-tool"}), 300);
    setup.apply_hook("claude", "Stop", SESSION, json!({}), 400);
    apply_mark_review(&setup.env, "fixture-owner").unwrap();
    setup.apply_hook(
        "claude",
        "SessionEnd",
        SESSION,
        json!({"reason":"other"}),
        500,
    );
    let dir = setup.binding_dir("claude", SESSION);
    let activity: Value = read_json_file(dir.join("activity.json"));
    let mut ack = json!({"kind":"acknowledgement","schema":3,"address":activity["address"],"launch_id":activity["launch_id"],"target":activity["target"],"activity_event_id":activity["event_id"],"event_id":Uuid::new_v4().to_string()});
    atomic_replace(&dir.join("ack.json"), &ack).unwrap();
    let before = bytes(&setup.state_root());
    let facts = read(&setup);
    assert!(facts.complete(), "{:?}", facts.diagnostics);
    assert_eq!(facts.activity.availability, A::Present);
    assert_eq!(facts.activity.record.as_ref().unwrap(), &activity);
    // The session ended, so none of its children is running any more.
    assert_eq!(facts.children.count, 0);
    assert_eq!(
        facts.children.coverage,
        wezterm_attention::query::ChildCoverage::Ended
    );
    assert_eq!(facts.review.count, 1);
    assert_eq!(facts.binding_end.availability, A::Present);
    assert_eq!(facts.pane_presence, PanePresence::Present);
    assert_eq!(facts.binding.as_ref().unwrap().binding_phase, "ended");
    // An acknowledgement written before the field existed reads without it.
    let badge = facts.lifecycle.badge_acknowledgement.as_ref().unwrap();
    assert!(badge.get("written_at_unix_ns").is_none(), "{badge}");
    assert_eq!(
        facts.lifecycle.availability,
        LifecycleAvailability::Available
    );
    assert_eq!(before, bytes(&setup.state_root()));
    ack["written_at_unix_ns"] = json!("00000000020000000000");
    atomic_replace(&dir.join("ack.json"), &ack).unwrap();
    assert_eq!(
        read(&setup).lifecycle.badge_acknowledgement.unwrap()["written_at_unix_ns"],
        "00000000020000000000",
        "inspect gives the acknowledgement's write time"
    );
    let value = serde_json::to_value(facts).unwrap();
    let keys = |facet: &str| {
        value[facet]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        keys("lifecycle"),
        [
            "availability",
            "badge_acknowledgement",
            "diagnostics",
            "observations",
            "requests",
            "retention_floors",
            "snapshot_id"
        ]
    );
    assert_eq!(
        keys("review"),
        ["availability", "count", "diagnostics", "evidence"]
    );
    assert!(
        value["activity"]["record"]
            .get("observed_mono_ns")
            .is_some()
    );
    assert!(
        value["binding_end"]["record"]
            .get("written_at_unix_ns")
            .is_some()
    );
    assert!(value["binding_end"]["record"].get("operation_id").is_none());
    let mut end: Value = read_json_file(dir.join("end.json"));
    let operation = Uuid::new_v4().to_string();
    end["operation_id"] = json!(operation);
    end["reason"] = json!("sweep_absent");
    atomic_replace(&dir.join("end.json"), &end).unwrap();
    assert_eq!(
        read(&setup).binding_end.record.unwrap()["operation_id"],
        operation
    );
    // The end of an earlier binding of the same id: older, and naming that
    // binding's event rather than this one's.
    end["observed_mono_ns"] = json!("00000000000000000001");
    end["binding_event_id"] = json!(Uuid::new_v4().to_string());
    atomic_replace(&dir.join("end.json"), &end).unwrap();
    assert_eq!(
        read(&setup).binding_end.availability,
        A::Absent,
        "old end evidence cannot override a newer binding"
    );
}

#[test]
fn inspector_rechecks_socket_and_preserves_unbound_optionality() {
    let setup = Setup::claimed();
    let scope = setup.scope(None);
    let mut wire = serde_json::to_value(&scope).unwrap();
    assert!(wire.get("binding_id").is_none());
    wire["binding_id"] = Value::Null;
    assert_eq!(serde_json::from_value::<PaneScope>(wire).unwrap(), scope);
    let facts = read_with(&setup, &scope, &FileRecords);
    assert!(facts.complete());
    assert!(facts.binding.is_none());
    assert_eq!(facts.activity.availability, A::Absent);
    let _replacement = replace_server_on_list(&setup);
    let facts = read_with(&setup, &scope, &FileRecords);
    assert_eq!(facts.scope_relation, ScopeRelation::Unavailable);
    assert_eq!(
        facts.diagnostics[0].code,
        DiagnosticCode::IncarnationChanged
    );
    assert_eq!(
        facts.activity.availability,
        A::Unavailable,
        "mixed snapshot must be discarded"
    );
}

#[test]
fn a_server_shown_exited_during_the_read_leaves_the_pane_absent() {
    use wezterm_attention::wezterm::{Presence, ProcessProbe};
    // No process carries the pane, so once the socket is replaced the scope's
    // server is shown to have exited while the read ran, whether or not the
    // replacement answered the listing.
    struct NoProcess;
    impl ProcessProbe for NoProcess {
        fn available(&self) -> bool {
            true
        }
        fn presence(&self, _: &str, _: &str) -> Presence {
            Presence::Absent
        }
    }
    for lists in [true, false] {
        let setup = setup();
        let _replacement = replace_server_on_list(&setup);
        if !lists {
            setup.panes.set(None);
        }
        let facts = read_pane_facts_with_ports(
            &setup.state_root(),
            &scope(&setup),
            &FileRecords,
            &setup.clock,
            Some(&setup.panes),
            Some(&NoProcess),
        )
        .unwrap();
        assert!(facts.complete(), "lists={lists}: {:?}", facts.diagnostics);
        assert_eq!(facts.pane_presence, PanePresence::VerifiedAbsent);
        assert_eq!(facts.reader_confidence, ReaderConfidence::Unconfirmed);
        let row = facts.binding.expect("the binding row");
        assert_eq!(row.pane_presence, PanePresence::VerifiedAbsent);
    }
}

#[test]
fn activity_absent_cleared_expired_and_bad_fences_are_distinct() {
    let setup = setup();
    let dir = setup.binding_dir("claude", SESSION);
    assert_eq!(read(&setup).activity.availability, A::Absent);
    assert_eq!(
        read(&setup).lifecycle.availability,
        LifecycleAvailability::Absent
    );
    setup.apply_hook("claude", "Stop", SESSION, json!({}), 300);
    let mut activity: Value = read_json_file(dir.join("activity.json"));
    activity["ttl_ms"] = json!(1);
    activity["written_at_unix_ns"] = json!("00000000000000000001");
    atomic_replace(&dir.join("activity.json"), &activity).unwrap();
    assert_eq!(read(&setup).activity.availability, A::Expired);
    atomic_replace(&dir.join("activity-clear.json"),&json!({"kind":"activity_clear","schema":3,"address":activity["address"],"launch_id":activity["launch_id"],"binding_id":scope(&setup).binding_id(),"event_id":Uuid::new_v4().to_string(),"observed_mono_ns":"00000000000000000400"})).unwrap();
    assert_eq!(read(&setup).activity.availability, A::Cleared);
    fs::remove_file(dir.join("activity.json")).unwrap();
    assert_eq!(read(&setup).activity.availability, A::Cleared);
    fs::write(dir.join("activity-clear.json"), "invalid").unwrap();
    let facts = read(&setup);
    assert_eq!(facts.activity.availability, A::Invalid);
    assert!(!facts.complete());
}

#[test]
fn headless_reads_distinguish_invalid_unsupported_and_io_unavailable() {
    let setup = setup();
    let dir = setup.binding_dir("claude", SESSION);
    fs::write(dir.join("lifecycle.json"), "invalid").unwrap();
    let independent = read(&setup);
    assert_eq!(
        independent.binding_health,
        wezterm_attention::query::BindingHealth::Valid
    );
    assert_eq!(
        independent.reader_confidence,
        wezterm_attention::query::ReaderConfidence::Confirmed
    );
    assert_eq!(
        independent.lifecycle.availability,
        LifecycleAvailability::Invalid
    );
    assert!(
        !independent.complete(),
        "lifecycle validity is separate from base identity/read confidence"
    );
    for (content, expected, lifecycle) in [
        ("invalid", A::Invalid, LifecycleAvailability::Invalid),
        (
            r#"{"schema":99}"#,
            A::Unsupported,
            LifecycleAvailability::Unsupported,
        ),
    ] {
        fs::write(dir.join("activity.json"), content).unwrap();
        fs::write(dir.join("lifecycle.json"), content).unwrap();
        let facts = read(&setup);
        assert_eq!(facts.activity.availability, expected);
        assert_eq!(facts.lifecycle.availability, lifecycle);
        assert!(!facts.complete());
        assert!(facts.activity.record.is_none());
    }
    for name in ["activity.json", "lifecycle.json"] {
        fs::remove_file(dir.join(name)).unwrap();
        fs::create_dir(dir.join(name)).unwrap();
    }
    let facts = read(&setup);
    assert_eq!(facts.activity.availability, A::Unavailable);
    assert_eq!(
        facts.lifecycle.availability,
        LifecycleAvailability::Unavailable
    );
    assert!(!facts.complete());
}

#[test]
fn inspect_refuses_changed_scope_and_a_mid_read_revision() {
    let setup = setup();
    let current = scope(&setup);
    let wrong =
        PaneScope::new(current.address().clone(), Uuid::new_v4().to_string(), None).unwrap();
    let facts = read_with(&setup, &wrong, &FileRecords);
    assert_eq!(facts.scope_relation, ScopeRelation::LaunchChanged);
    assert!(facts.binding.is_none());
    struct Rotate {
        pointer: PathBuf,
        done: AtomicBool,
    }
    impl RecordReader for Rotate {
        fn read(&self, path: &Path, kind: Option<&str>, identity: &RecordIdentity) -> RecordRead {
            let result = FileRecords.read(path, kind, identity);
            if kind == Some("lifecycle_snapshot") && !self.done.swap(true, Ordering::SeqCst) {
                let mut value: Value = read_json_file(&self.pointer);
                value["binding_id"] = json!("d".repeat(64));
                atomic_replace(&self.pointer, &value).unwrap();
            }
            result
        }
        fn entries(&self, path: &Path) -> wezterm_attention::protocol::Result<Vec<PathBuf>> {
            FileRecords.entries(path)
        }
    }
    let reader = Rotate {
        pointer: setup.launch_dir().join("current-binding.json"),
        done: AtomicBool::new(false),
    };
    let facts = read_with(&setup, &current, &reader);
    assert_eq!(facts.scope_relation, ScopeRelation::Unavailable);
    assert!(facts.binding.is_none());
    assert_eq!(facts.activity.availability, A::Unavailable);
    assert!(facts.lifecycle.observations.is_empty());
}

// Children are counted from their set, which is read whole, so a record
// listed and gone before its read cannot touch the count. A review gone that
// way is a read that failed.
#[test]
fn inspect_reports_a_review_gone_mid_read_and_counts_children_from_their_set() {
    let setup = setup();
    setup.apply_hook(
        "claude",
        "PreToolUse",
        SESSION,
        json!({"tool_name":"Read","agent_id":"child-a","agent_type":"Explore"}),
        300,
    );
    apply_mark_review(&setup.env, "fixture-owner").unwrap();
    struct ListsOneMore;
    impl RecordReader for ListsOneMore {
        fn read(&self, path: &Path, kind: Option<&str>, identity: &RecordIdentity) -> RecordRead {
            FileRecords.read(path, kind, identity)
        }
        fn entries(&self, path: &Path) -> wezterm_attention::protocol::Result<Vec<PathBuf>> {
            let mut entries = FileRecords.entries(path)?;
            entries.push(path.join(format!("{}.json", "e".repeat(64))));
            Ok(entries)
        }
    }
    let facts = read_with(&setup, &scope(&setup), &ListsOneMore);
    assert_eq!(facts.children.availability, A::Present);
    assert_eq!(facts.children.count, 1);
    assert!(facts.children.diagnostics.is_empty());
    assert_eq!(facts.review.availability, A::Unavailable);
}

#[test]
fn inspect_unavailable_probe_and_collection_do_not_report_absence() {
    let setup = setup();
    let facts = read_pane_facts_with_ports(
        &setup.state_root(),
        &scope(&setup),
        &FileRecords,
        &setup.clock,
        None,
        None,
    )
    .unwrap();
    assert_eq!(facts.pane_presence, PanePresence::Unavailable);
    assert!(!facts.complete());
    fs::create_dir_all(setup.binding_dir("claude", SESSION).join("children.json")).unwrap();
    let facts = read(&setup);
    assert_eq!(facts.children.availability, A::Unavailable);
    assert_eq!(
        facts.children.coverage,
        wezterm_attention::query::ChildCoverage::Unavailable
    );
    assert!(!facts.complete());
}

#[test]
fn inspector_cli_validates_scope_before_io_and_uses_public_shapes() {
    let setup = setup();
    let scope = serde_json::to_value(scope(&setup)).unwrap();
    let fake = setup._scratch.0.join("wezterm");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' '[{\"pane_id\":\"42\"}]'\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let run = |scope: &Value| {
        run_with_json(
            rust_command(&setup)
                .env("PATH", fake.parent().unwrap())
                .args(["inspect", "--scope", "-", "--json"]),
            scope,
        )
    };
    let output = run(&scope);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["schema"], 1);
    assert_eq!(response["result"]["scope"], scope);
    assert_eq!(
        response["result"]["activity"],
        json!({"availability":"absent","diagnostics":[]})
    );
    let mut bad = scope.clone();
    bad["address"]["pane_id"] = json!("../42");
    assert_eq!(run(&bad).status.code(), Some(2));
    bad = scope.clone();
    bad["address"]["extra"] = json!(true);
    assert_eq!(run(&bad).status.code(), Some(2));
    bad = scope;
    bad["binding_id"] = json!("d".repeat(64));
    let output = run(&bad);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"]["scope_relation"],
        "binding_changed"
    );
}

#[test]
fn rust_and_installed_lua_share_relation_cases_and_retention_floors() {
    let setup = Setup::new();
    let fixtures: Value =
        serde_json::from_str(include_str!("../../fixtures/lifecycle/observations.json")).unwrap();
    let relations: Value =
        serde_json::from_str(include_str!("../../fixtures/lifecycle/relations.json")).unwrap();
    let snapshots = fixtures["cases"].as_array().unwrap();
    let snapshot_for = |id: &Value| -> LifecycleSnapshot {
        let case = snapshots
            .iter()
            .find(|case| case["id"] == *id)
            .unwrap_or_else(|| panic!("missing lifecycle fixture {id}"));
        serde_json::from_value(case["value"].clone()).unwrap()
    };
    let mut cases = Vec::new();
    for case in snapshots.iter().filter(|case| case["expected"] == "valid") {
        let snapshot: LifecycleSnapshot = serde_json::from_value(case["value"].clone()).unwrap();
        // A children's snapshot is read from its own file, never as the lead's.
        let (file, lead, children) = if snapshot.kind == "child_lifecycle_snapshot" {
            ("children", None, Some(&snapshot))
        } else {
            ("snapshot", Some(&snapshot), None)
        };
        let expected =
            LifecycleView::assemble(lead, children, Some("99999999999999999999"), vec![]);
        cases.push(
            json!({"id":case["id"],file:snapshot,"now":"99999999999999999999","expected":expected}),
        );
    }
    for (id, lead, children) in super::child_lifecycle::two_file_cases() {
        let expected = LifecycleView::assemble(
            lead.as_ref(),
            children.as_ref(),
            Some("99999999999999999999"),
            vec![],
        );
        let mut case = json!({"id":id,"now":"99999999999999999999","expected":expected});
        if let Some(lead) = lead {
            case["snapshot"] = json!(lead);
        }
        if let Some(children) = children {
            case["children"] = json!(children);
        }
        cases.push(case);
    }
    // prompts.json against the newest prompt the pools hold: the later wins,
    // and a record alone still names the latest prompt.
    let pooled = snapshot_for(&json!("prompt_submitted"));
    let mut unprompted = pooled.clone();
    unprompted.pools = Default::default();
    for (id, snapshot, latest) in [
        ("prompts-record-newer", &pooled, "99999999999999999998"),
        ("prompts-record-older", &pooled, "00000000000000000000"),
        ("prompts-record-alone", &unprompted, "00000000000000000700"),
    ] {
        let prompts = lead_prompts(snapshot, latest, vec![]);
        let expected =
            LifecycleView::assemble(Some(snapshot), None, Some("99999999999999999999"), vec![])
                .with_prompts(Some(&prompts));
        cases.push(json!({"id":id,"snapshot":snapshot,"prompts":prompts,"now":"99999999999999999999","expected":expected}));
    }
    // A question's answers come from prompts.json by call id: two answer this
    // call's questions 0 and 1, one answers another call.
    let mut asked = snapshot_for(&json!("nonblocking-tool_result"));
    for item in &mut asked.pools.requests.observations {
        item.correlation = Some(NativeCorrelation {
            tool_call_id: Some("call_asked".into()),
            turn_id: Some("turn-a".into()),
            ..Default::default()
        });
    }
    let answer = |call: &str, index: u64, mono: &str| PromptAnswer {
        tool_call_id: call.into(),
        question_index: index,
        observation_id: Uuid::new_v4().to_string(),
        observed_mono_ns: mono.into(),
    };
    let prompts = lead_prompts(
        &asked,
        "00000000000000000900",
        vec![
            answer("call_asked", 0, "00000000000000000800"),
            answer("call_other", 0, "00000000000000000850"),
            answer("call_asked", 1, "00000000000000000900"),
        ],
    );
    let expected =
        LifecycleView::assemble(Some(&asked), None, Some("99999999999999999999"), vec![])
            .with_prompts(Some(&prompts));
    assert_eq!(
        expected.requests[0]
            .answer_observation_ids
            .as_ref()
            .map(Vec::len),
        Some(2)
    );
    cases.push(json!({"id":"prompts-answers","snapshot":asked,"prompts":prompts,"now":"99999999999999999999","expected":expected}));
    // A prompt record that cannot be used is reported after the lifecycle
    // files' own problems, and only in a facet that shows evidence.
    let problem = wezterm_attention::protocol::Diagnostic::new(
        wezterm_attention::protocol::DiagnosticCode::RecordInvalid,
        "prompt record is invalid",
    );
    let expected = LifecycleView::assemble(
        Some(&pooled),
        None,
        Some("99999999999999999999"),
        vec![problem.clone()],
    );
    cases.push(json!({"id":"prompts-problem-with-evidence","snapshot":pooled,"prompts_problem":problem,"now":"99999999999999999999","expected":expected}));
    cases.push(json!({"id":"prompts-problem-without-evidence","prompts_problem":problem,"now":"99999999999999999999",
        "expected":LifecycleView::empty(LifecycleAvailability::Absent)}));
    for case in relations["cases"].as_array().unwrap() {
        let mut snapshot = snapshot_for(&case["request"]);
        let result_snapshot = snapshot_for(&case["result"]);
        let mut pre = snapshot.pools.requests.observations.remove(0);
        let mut post = result_snapshot.pools.requests.observations[0].clone();
        pre.observation_id = Uuid::new_v4().to_string();
        post.observation_id = Uuid::new_v4().to_string();
        pre.observed_mono_ns = "00000000000000000500".into();
        post.observed_mono_ns = "00000000000000000600".into();
        let elicitation = case["request"] == "elicitation_requested";
        let correlation = if elicitation {
            NativeCorrelation {
                elicitation_id: Some("native-q".into()),
                mcp_server_name: Some("server-a".into()),
                ..Default::default()
            }
        } else {
            NativeCorrelation {
                tool_call_id: Some("native-q".into()),
                ..Default::default()
            }
        };
        pre.correlation = Some(correlation.clone());
        post.correlation = Some(correlation);
        match case["variant"].as_str().unwrap() {
            "reversed" => post.observed_mono_ns = "00000000000000000400".into(),
            "idless" => {
                pre.correlation = None;
                post.correlation = None;
            }
            "turn" => post.correlation.as_mut().unwrap().turn_id = Some("another-turn".into()),
            "actor" => {
                post.actor = Actor::Child {
                    agent_id: "child".into(),
                    agent_key: wezterm_attention::protocol::sha256_hex(b"child"),
                }
            }
            "mcp" => post.correlation.as_mut().unwrap().mcp_server_name = Some("server-b".into()),
            _ => {}
        }
        snapshot.pools = Default::default();
        let mut siblings = snapshot.clone();
        siblings.kind = "child_lifecycle_snapshot".into();
        snapshot.reduce(pre, None).unwrap();
        // A child's observation is read from the children's file.
        let children = if post.actor == Actor::Lead {
            snapshot.reduce(post, None).unwrap();
            None
        } else {
            siblings.reduce(post, None).unwrap();
            Some(siblings)
        };
        snapshot.pools.requests.retention_floor_mono_ns = Some("00000000000000000001".into());
        snapshot.pools.general.retention_floor_mono_ns = Some("00000000000000000002".into());
        let view = LifecycleView::assemble(
            Some(&snapshot),
            children.as_ref(),
            Some("99999999999999999999"),
            vec![],
        );
        assert_eq!(
            view.retention_floors.keys().collect::<Vec<_>>(),
            ["lead_general", "lead_requests"]
        );
        assert_eq!(view.requests.len() as u64, case["groups"].as_u64().unwrap());
        assert_eq!(
            view.requests
                .iter()
                .map(|r| r.relations.len())
                .sum::<usize>() as u64,
            case["relations"].as_u64().unwrap()
        );
        let mut parity = json!({"id":case["id"],"snapshot":snapshot,"now":"99999999999999999999","expected":view});
        if let Some(children) = children {
            parity["children"] = json!(children);
        }
        cases.push(parity);
    }
    let input = setup._scratch.0.join("parity.json");
    fs::write(&input, serde_json::to_vec(&cases).unwrap()).unwrap();
    let result = setup._scratch.0.join("parity-result");
    let wezterm = executables::resolve("wezterm");
    check_wezterm_smoke(
        wezterm_smoke(&wezterm, &result)
            .env("PATH", "/usr/bin:/bin")
            .env("WEZTERM_ATTENTION_FACTS_PARITY", &input),
        &result,
    );
}

/// Every child coverage row of the shared fixture, read through `inspect`
/// from a binding whose records carry the row's fields, then counted again
/// by the installed WezTerm's Lua, which must agree on each row. A row with
/// an earlier read belongs to the plugin alone: inspect reads once.
#[test]
fn inspect_and_installed_lua_count_every_shared_child_row_alike() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../fixtures/v2/protocol-cases.json")).unwrap();
    let samples = &fixture["record_samples"];
    let patched = |sample: &str, patch: &Value| {
        let mut value = samples[sample].clone();
        for (field, replacement) in patch.as_object().unwrap() {
            value[field] = replacement.clone();
        }
        value
    };
    let mut answers = serde_json::Map::new();
    for case in fixture["children_coverage_cases"].as_array().unwrap() {
        if case.get("previous_children").is_some() {
            continue;
        }
        let id = case["id"].as_str().unwrap();
        let row_binding = patched("binding", &case["binding"]);
        let provider = row_binding["provider"].as_str().unwrap();
        let setup = Setup::started(provider, "children");
        let directory = setup.binding_dir(provider, "children");
        let written: Value = read_json_file(directory.join("binding.json"));
        let mut binding = written.clone();
        for field in ["event_id", "observed_mono_ns"] {
            binding[field] = row_binding[field].clone();
        }
        atomic_replace(&directory.join("binding.json"), &binding).unwrap();
        // The row's records, moved to the binding this setup wrote.
        let placed = |mut record: Value| {
            for field in ["address", "launch_id", "binding_id"] {
                record[field] = written[field].clone();
            }
            record
        };
        for (field, sample, filename) in [
            ("end", "binding_end", "end.json"),
            ("children", "child_presence_set", "children.json"),
        ] {
            let path = directory.join(filename);
            match case[field].as_str() {
                Some("absent") => {}
                // A directory in place of the record makes the read fail.
                Some("unavailable") => fs::create_dir_all(path).unwrap(),
                // Some rows contain records a valid writer would refuse.
                _ => {
                    let record = placed(patched(sample, &case[field]));
                    fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
                }
            }
        }
        let scope = setup.binding_scope(provider, "children");
        let facts = read_with(&setup, &scope, &FileRecords);
        let children = serde_json::to_value(&facts.children).unwrap();
        let count = facts.children.count;
        let renders = if count > 0 {
            format!("+{count}")
        } else if matches!(
            children["coverage"].as_str(),
            Some("invalid" | "unsupported" | "unavailable")
        ) {
            "+?".to_owned()
        } else {
            String::new()
        };
        let answer = json!({
            "count": count,
            "waiting": facts.children.waiting,
            "coverage": children["coverage"],
        });
        let mut shown = answer.clone();
        shown["renders"] = json!(renders);
        assert_eq!(shown, case["expected"], "{id}");
        answers.insert(id.to_owned(), answer);
    }
    assert!(!answers.is_empty());
    let setup = Setup::new();
    let input = setup._scratch.0.join("children-parity.json");
    fs::write(&input, serde_json::to_vec(&answers).unwrap()).unwrap();
    let result = setup._scratch.0.join("children-parity-result");
    let wezterm = executables::resolve("wezterm");
    let result = check_wezterm_smoke(
        wezterm_smoke(&wezterm, &result)
            .env("PATH", "/usr/bin:/bin")
            .env("WEZTERM_ATTENTION_CHILDREN_PARITY", &input),
        &result,
    );
    assert!(
        result.contains(&format!("({} compared with Rust)", answers.len())),
        "{result}"
    );
}

/// A valid `prompts.json` for `snapshot`'s binding whose latest prompt was
/// observed at `latest`.
fn lead_prompts(
    snapshot: &LifecycleSnapshot,
    latest: &str,
    answers: Vec<PromptAnswer>,
) -> LeadPrompts {
    let prompts = LeadPrompts {
        kind: "lead_prompts".into(),
        schema: 3,
        address: snapshot.address.clone(),
        launch_id: snapshot.launch_id.clone(),
        binding_id: snapshot.binding_id.clone(),
        latest: Some(PromptReference {
            observation_id: Uuid::new_v4().to_string(),
            observed_mono_ns: latest.into(),
            written_at_unix_ns: "00000000000000000001".into(),
            turn_id: None,
        }),
        last_execution_num: None,
        execution_history_lost: false,
        answers,
    };
    let protocol = wezterm_attention::protocol::manifest().unwrap();
    assert_eq!(
        wezterm_attention::protocol::parse_record_value(&json!(prompts), protocol),
        wezterm_attention::protocol::Verdict::Valid
    );
    prompts
}
