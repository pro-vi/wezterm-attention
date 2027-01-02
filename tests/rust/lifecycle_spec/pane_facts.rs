use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use wezterm_attention::observations::{
    Actor, LeadPrompts, LifecycleAvailability, LifecycleView, NativeCorrelation, PromptAnswer,
    PromptReference,
};
use wezterm_attention::query::{PaneFacts, RecordAvailability as A, read_pane_facts_with_ports};
use wezterm_attention::records::{FileRecords, RecordIdentity, RecordRead, RecordReader};

const SESSION: &str = "facts";
const PARITY_NOW: &str = "99999999999999999999";

fn claude() -> Fixture {
    Fixture::started("claude", SESSION)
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
    let mut out = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            out.extend(bytes(&p));
        } else {
            out.insert(p.clone(), fs::read(p).unwrap());
        }
    }
    out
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

#[track_caller]
fn run_parity_smoke(setup: &Setup, name: &str, env_key: &str, payload: &Value) -> String {
    let input = setup._scratch.0.join(format!("{name}.json"));
    write_json_bytes(&input, payload);
    let result = setup._scratch.0.join(format!("{name}-result"));
    let wezterm = executables::resolve("wezterm");
    check_wezterm_smoke(
        wezterm_smoke(&wezterm, &result)
            .env("PATH", "/usr/bin:/bin")
            .env(env_key, &input),
        &result,
    )
}

#[test]
fn inspect_is_scoped_read_only_and_keeps_raw_activity_after_acknowledgement() {
    let fx = claude();
    fx.hook(
        "PreToolUse",
        json!({"tool_name": "Read", "agent_id": "child-a", "agent_type": "Explore", "tool_use_id": "child-tool"}),
        300,
    );
    fx.plain("Stop", 400);
    apply_mark_review(&fx.env, "fixture-owner").unwrap();
    fx.end(500);
    let activity = fx.json("activity.json");
    let ack_path = fx.file("ack.json");
    let mut ack = json!({
        "kind": "acknowledgement", "schema": 3, "address": activity["address"],
        "launch_id": activity["launch_id"], "target": activity["target"],
        "activity_event_id": activity["event_id"], "event_id": Uuid::new_v4().to_string(),
    });
    atomic_replace(&ack_path, &ack).unwrap();
    let before = bytes(&fx.state_root());
    let facts = fx.facts();
    assert!(facts.complete(), "{:?}", facts.diagnostics);
    // The session ended, so none of its children is running any more.
    assert_fields(
        &facts,
        json!({
            "activity": {"availability": "present"},
            "children": {"count": 0, "coverage": "ended"},
            "review": {"count": 1},
            "binding_end": {"availability": "present"},
            "pane_presence": "present",
            "binding": {"binding_phase": "ended"},
            "lifecycle": {"availability": "available"},
        }),
    );
    assert_eq!(facts.activity.record.as_ref().unwrap(), &activity);
    // An acknowledgement written before the field existed reads without it.
    let badge = facts.lifecycle.badge_acknowledgement.as_ref().unwrap();
    assert!(badge.get("written_at_unix_ns").is_none(), "{badge}");
    assert_eq!(before, bytes(&fx.state_root()));
    ack["written_at_unix_ns"] = json!("00000000020000000000");
    atomic_replace(&ack_path, &ack).unwrap();
    assert_eq!(
        fx.facts().lifecycle.badge_acknowledgement.unwrap()["written_at_unix_ns"],
        "00000000020000000000",
        "inspect gives the acknowledgement's write time"
    );
    let value = serde_json::to_value(facts).unwrap();
    let lc_keys = [
        "availability",
        "badge_acknowledgement",
        "diagnostics",
        "observations",
        "requests",
        "retention_floors",
        "snapshot_id",
    ];
    assert_eq!(obj_keys(&value["lifecycle"]), lc_keys);
    assert_eq!(
        obj_keys(&value["review"]),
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
    let end_path = fx.file("end.json");
    let op = Uuid::new_v4().to_string();
    patch_json_file(&end_path, |end| {
        end["operation_id"] = json!(op);
        end["reason"] = json!("sweep_absent");
    });
    assert_eq!(fx.facts().binding_end.record.unwrap()["operation_id"], op);
    // The end of an earlier binding of the same id: older, and naming that
    // binding's event rather than this one's.
    patch_json_file(&end_path, |end| {
        end["observed_mono_ns"] = json!(ns20(1));
        end["binding_event_id"] = json!(Uuid::new_v4().to_string());
    });
    assert_eq!(
        fx.facts().binding_end.availability,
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
    let facts = setup.pane_facts(&scope);
    assert!(facts.complete());
    assert_fields(
        &facts,
        json!({"binding": null, "activity": {"availability": "absent"}}),
    );
    let _replacement = replace_server_on_list(&setup);
    let facts = setup.pane_facts(&scope);
    assert_fields(
        &facts,
        json!({"scope_relation": "unavailable", "activity": {"availability": "unavailable"}}),
    );
    assert_eq!(
        facts.diagnostics[0].code,
        DiagnosticCode::IncarnationChanged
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
        let fx = claude();
        let _replacement = replace_server_on_list(&fx);
        if !lists {
            fx.panes.set(None);
        }
        let facts = read_pane_facts_with_ports(
            &fx.state_root(),
            &fx.scope(),
            &FileRecords,
            &fx.clock,
            Some(&fx.panes),
            Some(&NoProcess),
        )
        .unwrap();
        assert!(facts.complete(), "lists={lists}: {:?}", facts.diagnostics);
        assert_fields(
            &facts,
            json!({
                "pane_presence": "verified_absent",
                "reader_confidence": "unconfirmed",
                "binding": {"pane_presence": "verified_absent"},
            }),
        );
    }
}

#[test]
fn activity_absent_cleared_expired_and_bad_fences_are_distinct() {
    let fx = claude();
    assert_fields(
        &fx.facts(),
        json!({"activity": {"availability": "absent"}, "lifecycle": {"availability": "absent"}}),
    );
    fx.plain("Stop", 300);
    patch_json_file(&fx.file("activity.json"), |a| {
        a["ttl_ms"] = json!(1);
        a["written_at_unix_ns"] = json!(ns20(1));
    });
    assert_eq!(fx.facts().activity.availability, A::Expired);
    let activity = fx.json("activity.json");
    atomic_replace(
        &fx.file("activity-clear.json"),
        &json!({
            "kind": "activity_clear", "schema": 3, "address": activity["address"],
            "launch_id": activity["launch_id"], "binding_id": fx.scope().binding_id(),
            "event_id": Uuid::new_v4().to_string(), "observed_mono_ns": ns20(400),
        }),
    )
    .unwrap();
    assert_eq!(fx.facts().activity.availability, A::Cleared);
    fs::remove_file(fx.file("activity.json")).unwrap();
    assert_eq!(fx.facts().activity.availability, A::Cleared);
    fx.write("activity-clear.json", "invalid");
    let facts = fx.facts();
    assert_eq!(facts.activity.availability, A::Invalid);
    assert!(!facts.complete());
}

#[test]
fn headless_reads_distinguish_invalid_unsupported_and_io_unavailable() {
    let fx = claude();
    fx.write("lifecycle.json", "invalid");
    let ind = fx.facts();
    assert_fields(
        &ind,
        json!({
            "binding_health": "valid",
            "reader_confidence": "confirmed",
            "lifecycle": {"availability": "invalid"},
        }),
    );
    assert!(
        !ind.complete(),
        "lifecycle validity is separate from base identity/read confidence"
    );
    for (content, avail) in [("invalid", "invalid"), (r#"{"schema":99}"#, "unsupported")] {
        fx.write("activity.json", content);
        fx.write("lifecycle.json", content);
        let f = fx.facts();
        assert_fields(
            &f,
            json!({"activity": {"availability": avail, "record": null}, "lifecycle": {"availability": avail}}),
        );
        assert!(!f.complete());
    }
    for name in ["activity.json", "lifecycle.json"] {
        make_dir_blocking_file(&fx.file(name));
    }
    let f = fx.facts();
    assert_fields(
        &f,
        json!({"activity": {"availability": "unavailable"}, "lifecycle": {"availability": "unavailable"}}),
    );
    assert!(!f.complete());
}

#[test]
fn inspect_refuses_changed_scope_and_a_mid_read_revision() {
    let fx = claude();
    let current = fx.scope();
    let wrong =
        PaneScope::new(current.address().clone(), Uuid::new_v4().to_string(), None).unwrap();
    assert_fields(
        &fx.pane_facts(&wrong),
        json!({"scope_relation": "launch_changed", "binding": null}),
    );
    struct Rotate {
        pointer: PathBuf,
        done: AtomicBool,
    }
    impl RecordReader for Rotate {
        fn read(&self, path: &Path, kind: Option<&str>, id: &RecordIdentity) -> RecordRead {
            let result = FileRecords.read(path, kind, id);
            if kind == Some("lifecycle_snapshot") && !self.done.swap(true, Ordering::SeqCst) {
                patch_json_file(&self.pointer, |v| v["binding_id"] = json!("d".repeat(64)));
            }
            result
        }
        fn entries(&self, path: &Path) -> wezterm_attention::protocol::Result<Vec<PathBuf>> {
            FileRecords.entries(path)
        }
    }
    let reader = Rotate {
        pointer: fx.launch_dir().join("current-binding.json"),
        done: AtomicBool::new(false),
    };
    assert_fields(
        &read_with(&fx, &current, &reader),
        json!({
            "scope_relation": "unavailable", "binding": null,
            "activity": {"availability": "unavailable"}, "lifecycle": {"observations": []},
        }),
    );
}

// Children are counted from their set, which is read whole, so a record
// listed and gone before its read cannot touch the count. A review gone that
// way is a read that failed.
#[test]
fn inspect_reports_a_review_gone_mid_read_and_counts_children_from_their_set() {
    let fx = claude();
    fx.hook(
        "PreToolUse",
        json!({"tool_name": "Read", "agent_id": "child-a", "agent_type": "Explore"}),
        300,
    );
    apply_mark_review(&fx.env, "fixture-owner").unwrap();
    struct ListsOneMore;
    impl RecordReader for ListsOneMore {
        fn read(&self, path: &Path, kind: Option<&str>, id: &RecordIdentity) -> RecordRead {
            FileRecords.read(path, kind, id)
        }
        fn entries(&self, path: &Path) -> wezterm_attention::protocol::Result<Vec<PathBuf>> {
            let mut entries = FileRecords.entries(path)?;
            entries.push(path.join(format!("{}.json", "e".repeat(64))));
            Ok(entries)
        }
    }
    assert_fields(
        &read_with(&fx, &fx.scope(), &ListsOneMore),
        json!({
            "children": {"availability": "present", "count": 1, "diagnostics": []},
            "review": {"availability": "unavailable"},
        }),
    );
}

#[test]
fn inspect_unavailable_probe_and_collection_do_not_report_absence() {
    let fx = claude();
    let f = read_pane_facts_with_ports(
        &fx.state_root(),
        &fx.scope(),
        &FileRecords,
        &fx.clock,
        None,
        None,
    )
    .unwrap();
    assert_fields(&f, json!({"pane_presence": "unavailable"}));
    assert!(!f.complete());
    make_dir_blocking_file(&fx.file("children.json"));
    let f = fx.facts();
    assert_fields(
        &f,
        json!({"children": {"availability": "unavailable", "coverage": "unavailable"}}),
    );
    assert!(!f.complete());
}

#[test]
fn inspector_cli_validates_scope_before_io_and_uses_public_shapes() {
    let fx = claude();
    let scope = serde_json::to_value(fx.scope()).unwrap();
    let fake = fx.write_executable("wezterm", "printf '%s\\n' '[{\"pane_id\":\"42\"}]'");
    let run = |scope: &Value| {
        run_with_json(
            rust_command(&fx)
                .env("PATH", fake.parent().unwrap())
                .args(["inspect", "--scope", "-", "--json"]),
            scope,
        )
    };
    let output = run(&scope);
    assert_output_ok(&output);
    let res = stdout_json(&output);
    assert_eq!(res["schema"], 1);
    assert_eq!(res["result"]["scope"], scope);
    assert_eq!(
        res["result"]["activity"],
        json!({"availability": "absent", "diagnostics": []})
    );
    for (key, val) in [("pane_id", json!("../42")), ("extra", json!(true))] {
        let mut bad = scope.clone();
        bad["address"][key] = val;
        assert_eq!(run(&bad).status.code(), Some(2));
    }
    let mut bad = scope;
    bad["binding_id"] = json!("d".repeat(64));
    let output = run(&bad);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout_json(&output)["result"]["scope_relation"],
        "binding_changed"
    );
}

#[test]
fn rust_and_installed_lua_share_relation_cases_and_retention_floors() {
    let setup = Setup::new();
    let fixtures = crate::snapshot_fixtures::all();
    let relations: Value =
        serde_json::from_str(include_str!("../../fixtures/lifecycle/relations.json")).unwrap();
    let assemble = |lead: Option<&LifecycleSnapshot>, ch: Option<&LifecycleSnapshot>, diags| {
        LifecycleView::assemble(lead, ch, Some(PARITY_NOW), diags)
    };
    let mut cases = Vec::new();
    let mut add = |mut entry: Value, expected: LifecycleView| {
        entry["now"] = json!(PARITY_NOW);
        entry["expected"] = json!(expected);
        cases.push(entry);
    };
    for case in fixtures["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["expected"] == "valid")
    {
        let s: LifecycleSnapshot = serde_json::from_value(case["value"].clone()).unwrap();
        // A children's snapshot is read from its own file, never as the lead's.
        let (file, lead, ch) = if s.kind == "child_lifecycle_snapshot" {
            ("children", None, Some(&s))
        } else {
            ("snapshot", Some(&s), None)
        };
        add(
            json!({"id": case["id"], file: s}),
            assemble(lead, ch, vec![]),
        );
    }
    for (id, lead, children) in super::child_lifecycle::two_file_cases() {
        let expected = assemble(lead.as_ref(), children.as_ref(), vec![]);
        let mut entry = json!({"id": id});
        if let Some(s) = lead {
            entry["snapshot"] = json!(s);
        }
        if let Some(s) = children {
            entry["children"] = json!(s);
        }
        add(entry, expected);
    }
    // prompts.json against the newest prompt the pools hold: the later wins,
    // and a record alone still names the latest prompt.
    let pooled = sample_snapshot("prompt_submitted");
    let mut unprompted = pooled.clone();
    unprompted.pools = Default::default();
    for (id, s, latest) in [
        ("prompts-record-newer", &pooled, "99999999999999999998"),
        ("prompts-record-older", &pooled, "00000000000000000000"),
        ("prompts-record-alone", &unprompted, "00000000000000000700"),
    ] {
        let p = lead_prompts(s, latest, vec![]);
        let exp = assemble(Some(s), None, vec![]).with_prompts(Some(&p));
        add(json!({"id": id, "snapshot": s, "prompts": p}), exp);
    }
    // A question's answers come from prompts.json by call id: two answer this
    // call's questions 0 and 1, one answers another call.
    let mut asked = sample_snapshot("nonblocking-tool_result");
    let asked_corr = NativeCorrelation {
        tool_call_id: Some("call_asked".into()),
        turn_id: Some("turn-a".into()),
        ..Default::default()
    };
    for item in &mut asked.pools.requests.observations {
        item.correlation = Some(asked_corr.clone());
    }
    let ans = |call: &str, question_index, at| PromptAnswer {
        tool_call_id: call.into(),
        question_index,
        observation_id: Uuid::new_v4().to_string(),
        observed_mono_ns: ns20(at),
    };
    let answers = vec![
        ans("call_asked", 0, 800),
        ans("call_other", 0, 850),
        ans("call_asked", 1, 900),
    ];
    let prompts = lead_prompts(&asked, &ns20(900), answers);
    let exp = assemble(Some(&asked), None, vec![]).with_prompts(Some(&prompts));
    assert_eq!(
        exp.requests[0]
            .answer_observation_ids
            .as_ref()
            .map(Vec::len),
        Some(2)
    );
    add(
        json!({"id": "prompts-answers", "snapshot": asked, "prompts": prompts}),
        exp,
    );
    // A prompt record that cannot be used is reported after the lifecycle
    // files' own problems, and only in a facet that shows evidence.
    let problem = wezterm_attention::protocol::Diagnostic::new(
        DiagnosticCode::RecordInvalid,
        "prompt record is invalid",
    );
    let with_ev = assemble(Some(&pooled), None, vec![problem.clone()]);
    add(
        json!({"id": "prompts-problem-with-evidence", "snapshot": pooled, "prompts_problem": problem}),
        with_ev,
    );
    let absent = LifecycleView::empty(LifecycleAvailability::Absent);
    add(
        json!({"id": "prompts-problem-without-evidence", "prompts_problem": problem}),
        absent,
    );
    for case in relations["cases"].as_array().unwrap() {
        let mut s = sample_snapshot(case["request"].as_str().unwrap());
        let mut pre = s.pools.requests.observations.remove(0);
        let res_snap = sample_snapshot(case["result"].as_str().unwrap());
        let mut post = res_snap.pools.requests.observations[0].clone();
        pre.observation_id = Uuid::new_v4().to_string();
        post.observation_id = Uuid::new_v4().to_string();
        pre.observed_mono_ns = ns20(500);
        post.observed_mono_ns = ns20(600);
        let mut corr = NativeCorrelation::default();
        if case["request"] == "elicitation_requested" {
            corr.elicitation_id = Some("native-q".into());
            corr.mcp_server_name = Some("server-a".into());
        } else {
            corr.tool_call_id = Some("native-q".into());
        }
        pre.correlation = Some(corr.clone());
        post.correlation = Some(corr);
        match case["variant"].as_str().unwrap() {
            "reversed" => post.observed_mono_ns = ns20(400),
            "idless" => (pre.correlation, post.correlation) = (None, None),
            "turn" => post.correlation.as_mut().unwrap().turn_id = Some("another-turn".into()),
            "actor" => {
                post.actor = Actor::Child {
                    agent_id: "child".into(),
                    agent_key: key_hex("child"),
                }
            }
            "mcp" => post.correlation.as_mut().unwrap().mcp_server_name = Some("server-b".into()),
            _ => {}
        }
        s.pools = Default::default();
        let mut siblings = s.clone();
        siblings.kind = "child_lifecycle_snapshot".into();
        s.reduce(pre, None).unwrap();
        // A child's observation is read from the children's file.
        let ch = if post.actor == Actor::Lead {
            s.reduce(post, None).unwrap();
            None
        } else {
            siblings.reduce(post, None).unwrap();
            Some(siblings)
        };
        s.pools.requests.retention_floor_mono_ns = Some(ns20(1));
        s.pools.general.retention_floor_mono_ns = Some(ns20(2));
        let view = assemble(Some(&s), ch.as_ref(), vec![]);
        let floors: Vec<_> = view.retention_floors.keys().collect();
        assert_eq!(floors, ["lead_general", "lead_requests"]);
        assert_eq!(view.requests.len() as u64, case["groups"].as_u64().unwrap());
        let rels: usize = view.requests.iter().map(|r| r.relations.len()).sum();
        assert_eq!(rels as u64, case["relations"].as_u64().unwrap());
        let mut entry = json!({"id": case["id"], "snapshot": s});
        if let Some(c) = ch {
            entry["children"] = json!(c);
        }
        add(entry, view);
    }
    run_parity_smoke(
        &setup,
        "parity",
        "WEZTERM_ATTENTION_FACTS_PARITY",
        &Value::Array(cases),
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
        let mut v = samples[sample].clone();
        v.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        v
    };
    let mut answers = serde_json::Map::new();
    for case in fixture["children_coverage_cases"].as_array().unwrap() {
        if case.get("previous_children").is_some() {
            continue;
        }
        let id = case["id"].as_str().unwrap();
        let row_binding = patched("binding", &case["binding"]);
        let fx = Fixture::started(row_binding["provider"].as_str().unwrap(), "children");
        let written = fx.json("binding.json");
        patch_json_file(&fx.file("binding.json"), |b| {
            for k in ["event_id", "observed_mono_ns"] {
                b[k] = row_binding[k].clone();
            }
        });
        for (field, sample, filename) in [
            ("end", "binding_end", "end.json"),
            ("children", "child_presence_set", "children.json"),
        ] {
            let path = fx.file(filename);
            match case[field].as_str() {
                Some("absent") => {}
                // A directory in place of the record makes the read fail.
                Some("unavailable") => fs::create_dir_all(path).unwrap(),
                // Some rows contain records a valid writer would refuse.
                Some(_) | None => {
                    let mut rec = patched(sample, &case[field]);
                    for k in ["address", "launch_id", "binding_id"] {
                        rec[k] = written[k].clone();
                    }
                    write_json_bytes(&path, &rec);
                }
            }
        }
        let facts = fx.facts();
        let cov = serde_json::to_value(&facts.children).unwrap()["coverage"].clone();
        let count = facts.children.count;
        let renders = if count > 0 {
            format!("+{count}")
        } else if matches!(
            cov.as_str(),
            Some("invalid" | "unsupported" | "unavailable")
        ) {
            "+?".to_owned()
        } else {
            String::new()
        };
        let answer = json!({"count": count, "waiting": facts.children.waiting, "coverage": cov});
        let mut shown = answer.clone();
        shown["renders"] = json!(renders);
        assert_eq!(shown, case["expected"], "{id}");
        answers.insert(id.to_owned(), answer);
    }
    assert!(!answers.is_empty());
    let len = answers.len();
    let result = run_parity_smoke(
        &Setup::new(),
        "children-parity",
        "WEZTERM_ATTENTION_CHILDREN_PARITY",
        &Value::Object(answers),
    );
    assert!(
        result.contains(&format!("({len} compared with Rust)")),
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
            written_at_unix_ns: ns20(1),
            turn_id: None,
        }),
        last_execution_num: None,
        execution_history_lost: false,
        paused_mono_ns: None,
        answers,
    };
    let protocol = wezterm_attention::protocol::manifest().unwrap();
    assert_eq!(
        wezterm_attention::protocol::parse_record_value(&json!(prompts), protocol),
        wezterm_attention::protocol::Verdict::Valid
    );
    prompts
}
