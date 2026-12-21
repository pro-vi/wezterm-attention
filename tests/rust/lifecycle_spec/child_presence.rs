use super::self_claim::{start, start_from};
use super::*;
use wezterm_attention::lifecycle::outcome::Persistence;
use wezterm_attention::lifecycle::{
    HookOutcome, LifecycleResult, apply_provider_event_with_outcome,
};
use wezterm_attention::protocol::Diagnostic;
use wezterm_attention::query::ChildCoverage;

pub(super) const SESSION: &str = "parent";
const CHILD_TYPES: [(&str, &str); 2] = [("claude", "Explore"), ("codex", "worker")];

pub(super) fn mono(value: u64) -> String {
    mono_ns(u128::from(value))
}

pub(super) fn claim_and_start(setup: &Setup, provider: &str, session: &str) -> LifecycleResult {
    setup.claim();
    setup.apply_at(&start(provider, session), 200)
}

pub(super) fn child(
    provider: &str,
    name: &str,
    agent: &str,
    agent_type: Option<&str>,
) -> ProviderEvent {
    let mut patch = json!({"agent_id": agent});
    if let Some(ty) = agent_type {
        patch["agent_type"] = json!(ty);
    }
    match name {
        "SubagentStop" => patch["stop_hook_active"] = json!(false),
        "SubagentStart" => {}
        _ => patch["tool_name"] = json!("Bash"),
    }
    event(provider, name, SESSION, patch)
}

pub(super) fn lead(provider: &str, name: &str) -> ProviderEvent {
    let patch = match name {
        "PreToolUse" => json!({"tool_name": "Bash"}),
        "Stop" => json!({"stop_hook_active": false}),
        _ => json!({}),
    };
    event(provider, name, SESSION, patch)
}

pub(super) fn diagnostic_code(result: &LifecycleResult) -> Option<&'static str> {
    result.diagnostic.as_ref().map(|d| d.code.as_str())
}

/// The invalid records moved aside from `path`.
pub(super) fn moved_aside(path: &Path) -> Vec<PathBuf> {
    let prefix = format!(".{}.invalid.", path.file_name().unwrap().to_string_lossy());
    fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path())
        .collect()
}

/// Fill a seeded set until one more child would exceed the record limit.
pub(super) fn fill_child_set(path: &Path) -> Vec<u8> {
    let mut set: Value = read_json_file(path);
    let entry = set["live"][0].clone();
    let limit = wezterm_attention::protocol::manifest()
        .unwrap()
        .limits
        .max_json_bytes;
    let encoded = |s: &Value| serde_json::to_vec(s).unwrap().len() + 1;
    // Entries of one width, so the count that fits is a division.
    let named = |i: usize| {
        let mut next = entry.clone();
        next["agent_id"] = json!(format!("c{i:06}"));
        next
    };
    set["live"] = json!([named(0)]);
    let width = serde_json::to_vec(&named(0)).unwrap().len() + 1;
    let fitting = (limit - encoded(&set)) / width + 1;
    set["live"] = Value::Array((0..fitting).map(named).collect());
    assert!(encoded(&set) <= limit && encoded(&set) + width > limit);
    let mut bytes = serde_json::to_vec(&set).unwrap();
    bytes.push(b'\n');
    fs::write(path, &bytes).unwrap();
    bytes
}

struct Case {
    fx: Fixture,
    agent_type: &'static str,
}

impl std::ops::Deref for Case {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.fx
    }
}

impl Case {
    fn new(provider: &str, agent_type: &'static str) -> Self {
        Self {
            fx: Fixture::started(provider, SESSION),
            agent_type,
        }
    }
    fn claude() -> Self {
        Self::new("claude", "Explore")
    }
    fn claude_gp() -> Self {
        Self::new("claude", "general-purpose")
    }
    fn codex() -> Self {
        Self::new("codex", "worker")
    }
    fn child_ev(&self, name: &str, agent: &str, ty: Option<&str>) -> ProviderEvent {
        child(&self.provider, name, agent, ty)
    }
    #[track_caller]
    fn child(&self, name: &str, agent: &str, at: u64) -> LifecycleResult {
        self.apply_at(&self.child_ev(name, agent, Some(self.agent_type)), at)
    }
    #[track_caller]
    fn child_as(&self, name: &str, agent: &str, ty: Option<&str>, at: u64) -> LifecycleResult {
        self.apply_at(&self.child_ev(name, agent, ty), at)
    }
    #[track_caller]
    fn start(&self, agent: &str, at: u64) -> LifecycleResult {
        self.child("SubagentStart", agent, at)
    }
    #[track_caller]
    fn pre(&self, agent: &str, at: u64) -> LifecycleResult {
        self.child("PreToolUse", agent, at)
    }
    #[track_caller]
    fn ask(&self, agent: &str, at: u64) -> LifecycleResult {
        self.child("PermissionRequest", agent, at)
    }
    #[track_caller]
    fn stop_child(&self, agent: &str, at: u64) -> LifecycleResult {
        self.child("SubagentStop", agent, at)
    }
    #[track_caller]
    fn child_err(&self, name: &str, agent: &str, at: u64) -> DiagnosticCode {
        let ev = self.child_ev(name, agent, Some(self.agent_type));
        self.apply_raw(&ev, at).unwrap_err().diagnostic.code
    }
    #[track_caller]
    fn lead(&self, name: &str, at: u64) -> LifecycleResult {
        self.apply_at(&lead(&self.provider, name), at)
    }
    #[track_caller]
    fn stop_listing(&self, tasks: Value, at: u64) -> LifecycleResult {
        self.apply_at(&lead_stop_listing(tasks), at)
    }
    /// The binding's live children as `(agent_id, status)`, in the set's order.
    fn live(&self) -> Vec<(String, String)> {
        let Ok(bytes) = fs::read(self.file("children.json")) else {
            return vec![];
        };
        let set: Value = serde_json::from_slice(&bytes).expect("child set JSON");
        set["live"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["agent_id"].as_str().unwrap().into(),
                    c["status"].as_str().unwrap().into(),
                )
            })
            .collect()
    }
    #[track_caller]
    fn assert_children(&self, count: usize, coverage: ChildCoverage) {
        let ch = self.facts().children;
        assert_eq!(
            (ch.count, ch.coverage),
            (count, coverage),
            "{}",
            self.provider
        );
    }
    fn invalid_set(&self) -> PathBuf {
        self.write("children.json", b"{not json")
    }
    fn set_field(&self, field: &str, value: Value) -> PathBuf {
        let path = self.file("children.json");
        let mut set = json_record(&path);
        set[field] = value;
        write_json_bytes(&path, &set);
        path
    }
    #[track_caller]
    fn rejected_tool_name(&self, name: &str, at: u64) -> Diagnostic {
        let patch = json!({"agent_id": "child-a", "agent_type": self.agent_type, "tool_name": 5});
        let r = self.hook(name, patch, at);
        assert_eq!(r.disposition, "partial", "{} {name}", self.provider);
        let d = r.diagnostic.expect("a diagnostic");
        assert_eq!(
            d.code.as_str(),
            "record_invalid",
            "{} {name}",
            self.provider
        );
        assert_eq!(
            d.message, "tool_name is missing or too long",
            "{} {name}",
            self.provider
        );
        d
    }
    /// Check the lead activity and the child set when a stop cannot update the set.
    #[track_caller]
    fn stop_beside_future_set(&self, stop: ProviderEvent) -> HookOutcome {
        let path = self.set_field("schema", json!(999));
        let before = fs::read(&path).unwrap();
        let outcome =
            apply_provider_event_with_outcome(&stop, &self.env, &mono_ns(400), &self.ports());
        let p = &self.provider;
        assert_eq!(
            outcome.persistence.native_state,
            Persistence::Rejected,
            "{p}"
        );
        assert_eq!(outcome.persistence.activity, Persistence::Confirmed, "{p}");
        assert_diag(
            outcome.result.as_ref().expect("the stop applies"),
            "partial",
            "future_schema",
        );
        assert_eq!(self.shown(), "stop", "{p}");
        assert_eq!(fs::read(&path).unwrap(), before, "{p}");
        outcome
    }
}

fn running(agent: &str) -> (String, String) {
    (agent.to_owned(), "running".to_owned())
}

fn waiting(agent: &str) -> (String, String) {
    (agent.to_owned(), "waiting".to_owned())
}

// A lead `Stop` as Claude Code 2.1.284 sends it: `background_tasks` names every
// task still in flight, sub-agents by the same id their hooks carry.
fn lead_stop_listing(tasks: Value) -> ProviderEvent {
    event(
        "claude",
        "Stop",
        SESSION,
        json!({"stop_hook_active": false, "background_tasks": tasks}),
    )
}

fn task(id: &str, kind: &str) -> Value {
    json!({"id": id, "type": kind, "status": "running"})
}

// A child running one long command sends nothing until it finishes. Nothing
// removes it for being quiet, however late the reader looks.
#[test]
fn a_quiet_running_child_stays_counted() {
    for (provider, agent_type) in CHILD_TYPES {
        let mut c = Case::new(provider, agent_type);
        c.start("child-a", 300);
        c.pre("child-a", 400);
        c.fx.clock = FixedClock {
            monotonic: "00000000000000000500",
            unix: "00000099999999999999",
        };
        assert_eq!(c.live(), [running("child-a")], "{provider}");
        c.assert_children(1, ChildCoverage::Known);
    }
}

#[test]
fn a_child_shows_from_its_start_and_leaves_at_its_stop() {
    let c = Case::claude();
    assert_eq!(c.start("child-a", 300).disposition, "applied");
    assert_eq!(c.live(), [running("child-a")]);
    c.stop_child("child-a", 400);
    assert!(c.live().is_empty());
    assert_eq!(c.facts().children.count, 0);
}

// Claude Code 2.1.283 starts a resumed sub-agent as a new run under the same
// id.
#[test]
fn a_resumed_child_is_counted_again() {
    let c = Case::claude();
    c.start("child-a", 300);
    c.stop_child("child-a", 400);
    c.start("child-a", 500);
    assert_eq!(c.live(), [running("child-a")]);
}

#[test]
fn an_older_child_event_does_not_overwrite_a_newer_one() {
    let c = Case::claude();
    c.ask("child-a", 500);
    assert_eq!(c.pre("child-a", 400).disposition, "ignored");
    assert_eq!(c.live(), [waiting("child-a")]);
}

// The provider runs agents of its own. In Claude Code 2.1.283 the stop of one
// carried an empty agent type and no start came before it, and one sent a tool
// event with an agent id and no type at all. Neither is a sub-agent anyone
// asked for.
#[test]
fn an_agent_the_provider_runs_for_itself_is_not_counted() {
    let c = Case::claude();
    let stop = c.child_as("SubagentStop", "internal", Some(""), 300);
    assert_eq!(stop.disposition, "skipped");
    assert!(stop.diagnostic.is_none(), "{:?}", stop.diagnostic);
    assert!(!c.has("children.json"));
    assert_diag(
        &c.child_as("PreToolUse", "internal", None, 400),
        "skipped",
        "record_invalid",
    );
    assert!(c.live().is_empty());
}

// Whether a child waits for the user comes only from its permission request,
// never from the name of its agent type.
#[test]
fn a_child_whose_type_is_named_permission_is_not_waiting() {
    let c = Case::claude();
    c.ask("child-b", 300);
    assert_eq!(c.shown(), "notify");
    c.pre("child-b", 400);
    c.child_as("PreToolUse", "child-a", Some("permission"), 500);
    assert_eq!(c.live(), [running("child-b"), running("child-a")]);
    c.lead("PreToolUse", 600);
    assert_eq!(c.shown(), "thinking");
}

#[test]
fn a_finished_tool_does_not_end_a_childs_wait() {
    let c = Case::claude();
    c.ask("child-a", 400);
    c.child("PostToolUse", "child-a", 450);
    c.start("child-a", 460);
    assert_eq!(c.live(), [waiting("child-a")]);
    assert_eq!(c.facts().children.waiting, 1);
}

// Codex's parent stop ends the children it covers. That rests on a Codex
// parent stopping only once its children have, which Codex at source
// `985cf47a4` does not enforce (see docs/accepted-limitations.md); a covered
// child that works again afterwards is counted and reported.
#[test]
fn a_codex_parent_stop_ends_the_children_it_covers() {
    let c = Case::codex();
    c.pre("child-a", 300);
    assert_eq!(c.lead("Stop", 400).disposition, "applied");
    c.pre("child-b", 500);
    assert_eq!(c.live(), [running("child-b")]);
    assert_eq!(c.pre("child-c", 350).disposition, "ignored");
    assert_diag(
        &c.pre("child-a", 600),
        "applied",
        "child_active_after_parent_clear",
    );
    assert_eq!(c.live(), [running("child-b"), running("child-a")]);
}

// The API can end a sub-agent without a `SubagentStop`. Claude Code then
// stops listing it, and the lead's next `Stop` is where that shows, including
// when that `Stop` repeats the lead's earlier one and publishes nothing new.
#[test]
fn a_claude_stop_ends_a_child_the_provider_no_longer_lists() {
    let c = Case::claude_gp();
    c.start("child-a", 300);
    c.pre("child-a", 350);
    c.stop_listing(json!([task("child-a", "subagent")]), 400);
    assert_eq!(c.live(), [running("child-a")]);
    c.stop_listing(json!([]), 500);
    assert!(c.live().is_empty());
    c.assert_children(0, ChildCoverage::Known);
}

// Whatever the list names is running, whether Claude Code calls it a
// sub-agent or anything else; the tasks that are no child do no harm.
#[test]
fn a_claude_stop_keeps_every_child_the_provider_lists() {
    let c = Case::claude_gp();
    c.start("child-a", 300);
    c.start("child-b", 310);
    c.stop_listing(
        json!([task("child-a", "teammate"), task("bcsf3njem", "shell")]),
        400,
    );
    assert_eq!(c.live(), [running("child-a")]);
}

// A list that cannot be read proves nothing about which children ran, so the
// set keeps them: a count too high is the chosen error.
#[test]
fn a_claude_stop_without_a_usable_list_ends_nothing() {
    let c = Case::claude_gp();
    c.start("child-a", 300);
    c.lead("Stop", 400);
    for (at, tasks) in [
        (500, json!("none")),
        (600, json!([{"type": "subagent"}])),
        (700, json!([{"id": 7, "type": "subagent"}])),
    ] {
        c.stop_listing(tasks, at);
        assert_eq!(c.live(), [running("child-a")], "{at}");
    }
}

// The list is taken as the lead stops, so a child whose event is stamped after
// the `Stop` began is not shown by it to have ended.
#[test]
fn a_claude_stop_keeps_a_child_that_worked_after_it() {
    let c = Case::claude_gp();
    c.start("child-a", 300);
    c.pre("child-a", 500);
    c.stop_listing(json!([]), 400);
    assert_eq!(c.live(), [running("child-a")]);
    c.stop_listing(json!([]), 600);
    assert!(c.live().is_empty());
}

// The binding's end record marks where a lifetime ends. A resumed session
// refreshes the binding; children of the ended lifetime are not counted, even
// before any child write has applied that end to the set.
#[test]
fn children_of_an_ended_lifetime_are_never_counted() {
    let c = Case::claude();
    c.start("child-a", 300);
    c.end(400);
    c.assert_children(0, ChildCoverage::Ended);
    c.apply_at(&start_from("claude", SESSION, "resume"), 500);
    c.assert_children(0, ChildCoverage::Known);
    c.start("child-c", 600);
    assert_eq!(c.live(), [running("child-c")]);
    assert_eq!(c.facts().children.count, 1);
}

#[test]
fn a_child_event_after_the_binding_ended_is_ignored() {
    let c = Case::claude();
    c.start("child-a", 300);
    c.end(400);
    assert_eq!(c.pre("child-b", 450).disposition, "ignored");
    assert!(c.live().is_empty());
}

#[test]
fn an_invalid_child_set_is_moved_aside_and_started_again() {
    let c = Case::claude();
    let path = c.invalid_set();
    assert_eq!(c.facts().children.coverage, ChildCoverage::Invalid);
    assert_eq!(c.start("child-a", 300).disposition, "applied");
    assert_eq!(c.live(), [running("child-a")]);
    assert_quarantined(&path, Some(b"{not json"));
}

// A stop for a child the set does not hold changes nothing, yet it still
// replaces an invalid set, so the set is moved aside once and the next event
// reads the new one.
#[test]
fn an_event_that_changes_nothing_still_replaces_an_invalid_child_set() {
    let c = Case::claude();
    let path = c.invalid_set();
    for (at, reported) in [(300, Some("record_invalid")), (400, None)] {
        let stop = c.stop_child("child-a", at);
        assert_eq!(stop.disposition, "skipped", "at {at}");
        assert_eq!(diagnostic_code(&stop), reported, "at {at}");
    }
    assert!(c.live().is_empty());
    assert_quarantined(&path, None);
    assert_eq!(c.facts().children.coverage, ChildCoverage::Known);
}

// Whatever the child set's transition says, a hook that started the set again
// reports the restart instead, and keeps what it replaced.
#[test]
fn a_restarted_child_set_is_reported_instead_of_the_events_own_diagnostic() {
    let c = Case::claude();
    c.end(300);
    let path = c.invalid_set();
    let late = c.pre("child-a", 400);
    assert_diag(&late, "ignored", "record_invalid");
    assert_eq!(
        late.diagnostic.unwrap().context["replaced"]["code"],
        "binding_conflict"
    );
    assert_quarantined(&path, None);
}

// Moving an invalid set aside moves the file as it stands: a link is moved as
// a link, and what it points to is neither copied nor changed.
#[test]
fn an_invalid_child_set_that_is_a_link_is_moved_aside_as_a_link() {
    let c = Case::claude();
    let path = c.file("children.json");
    let target = path
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("elsewhere.json");
    fs::write(&target, b"{not json").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    c.start("child-a", 300);
    assert_eq!(c.live(), [running("child-a")]);
    let is_link = |p: &Path| fs::symlink_metadata(p).unwrap().file_type().is_symlink();
    assert!(!is_link(&path));
    assert!(is_link(&assert_quarantined(&path, None)));
    assert_eq!(fs::read(&target).unwrap(), b"{not json");
}

// Readers refuse a record larger than `max_json_bytes`, so the writer never
// writes one: an event that would grow the set past it is refused, and the
// set stays as it was. A permission request still shows its notify.
#[test]
fn a_child_that_would_grow_the_set_past_what_readers_accept_is_refused() {
    let c = Case::claude();
    c.start("child-0", 300);
    let path = c.file("children.json");
    let bytes = fill_child_set(&path);
    assert_eq!(c.facts().children.coverage, ChildCoverage::Known);
    let big = "n".repeat(200);
    assert_eq!(
        c.child_err("SubagentStart", &big, 400),
        DiagnosticCode::RecordInvalid
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(c.ask(&big, 500).disposition, "partial");
    assert_eq!(c.shown(), "notify");
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

// A Codex child that works again after its parent's stop removed it is
// reported whichever event brings it back.
#[test]
fn a_child_back_after_a_codex_parent_stop_is_reported_whichever_event_brings_it() {
    for name in ["PreToolUse", "PermissionRequest"] {
        let c = Case::codex();
        c.pre("child-a", 300);
        c.lead("Stop", 400);
        assert_diag(
            &c.child(name, "child-a", 500),
            "applied",
            "child_active_after_parent_clear",
        );
        assert_eq!(
            c.json("children.json")["parent_clear"]["removed"],
            json!([]),
            "{name}"
        );
    }
}

// A child hook stamped after the lead's end can take the lock before it. The
// set it wrote has not applied that end, and neither readers nor the next
// write count what it holds.
#[test]
fn a_set_written_before_the_end_counts_nothing_after_a_resume() {
    let c = Case::claude();
    c.start("child-a", 300);
    c.pre("child-b", 450);
    c.end(400);
    c.apply_at(&start_from("claude", SESSION, "resume"), 500);
    assert_eq!(c.facts().children.count, 0);
    // A write that changes nothing else applies the end, and the count the
    // readers showed stays what it was.
    c.stop_child("child-z", 550);
    assert!(c.live().is_empty());
    assert_eq!(c.facts().children.count, 0);
    c.start("child-c", 600);
    assert_eq!(c.live(), [running("child-c")]);
    assert_eq!(c.facts().children.count, 1);
}

// Both readers hold a set naming another provider than its binding invalid,
// so the writer does too: it moves the set aside and starts again rather than
// relabelling the set and keeping what it held.
#[test]
fn a_child_set_naming_another_provider_is_moved_aside_and_started_again() {
    let c = Case::claude();
    c.start("foreign-a", 300);
    let path = c.set_field("provider", json!("codex"));
    assert_eq!(
        diagnostic_code(&c.start("child-b", 400)),
        Some("record_invalid")
    );
    assert_eq!(c.live(), [running("child-b")]);
    assert_quarantined(&path, None);
}

// A waiting child in a set naming another provider holds no notify, since no
// reader counts that set.
#[test]
fn a_set_naming_another_provider_holds_no_notify() {
    let c = Case::claude();
    c.ask("child-a", 400);
    assert_eq!(c.shown(), "notify");
    c.set_field("provider", json!("codex"));
    c.lead("PreToolUse", 500);
    assert_eq!(c.shown(), "thinking");
}

// A child the latest Codex parent stop removed, stopping after that stop,
// shows the parent stopped first. A stop stamped before the parent's stop
// only arrived late, and says nothing.
#[test]
fn a_removed_child_that_stops_after_its_parent_is_reported() {
    let c = Case::codex();
    c.pre("child-a", 300);
    c.pre("child-b", 320);
    c.lead("Stop", 400);
    for (agent, at, reported) in [
        ("child-b", 350, None),
        ("child-a", 500, Some("child_active_after_parent_clear")),
    ] {
        let stop = c.stop_child(agent, at);
        assert_eq!(stop.disposition, "skipped", "{agent}");
        assert_eq!(diagnostic_code(&stop), reported, "{agent}");
    }
}

// A permission request whose notify an activity clear covers still reports
// that it moved an invalid set aside and started again.
#[test]
fn a_restart_is_reported_when_the_requests_notify_is_ignored() {
    let c = Case::claude();
    c.lead("PreToolUse", 300);
    prompt_return(&c.env, &mono_ns(400)).expect("prompt return");
    let path = c.invalid_set();
    assert_diag(&c.ask("child-a", 350), "ignored", "record_invalid");
    assert_quarantined(&path, None);
}

// A set that cannot be moved aside is left as it was: a child's own event is
// refused, and a permission request still shows its notify, with native state
// rejected so no consumer is given it.
#[cfg(target_os = "macos")]
#[test]
fn an_invalid_child_set_that_cannot_be_moved_aside_is_left_as_it_was() {
    let c = Case::claude();
    let path = c.invalid_set();
    let (started, asking) = with_immutable_file(&path, || {
        let started = c.apply_raw(
            &c.child_ev("SubagentStart", "child-a", Some("Explore")),
            300,
        );
        let asking = apply_provider_event_with_outcome(
            &c.child_ev("PermissionRequest", "child-a", Some("Explore")),
            &c.env,
            &mono_ns(400),
            &c.ports(),
        );
        (started, asking)
    });
    assert_eq!(
        started.unwrap_err().diagnostic.code,
        DiagnosticCode::ProbeUnavailable
    );
    assert_eq!(asking.persistence.native_state, Persistence::Rejected);
    assert_eq!(
        asking.result.expect("request applies").disposition,
        "partial"
    );
    assert_eq!(c.shown(), "notify");
    assert_eq!(fs::read(&path).unwrap(), b"{not json");
    assert!(moved_aside(&path).is_empty());
}

// A hook reports one diagnostic. When the event's lifecycle observation also
// fails, that failure is what makes the hook partial, so it is what the hook
// reports, over what the child set says, on this path as on a child's own.
#[test]
fn a_failed_lifecycle_observation_is_reported_over_the_child_sets_diagnostic() {
    let c = Case::codex();
    c.pre("child-a", 300);
    c.lead("Stop", 400);
    let d = c.rejected_tool_name("PermissionRequest", 500);
    assert_eq!(
        d.context["replaced"]["code"],
        "child_active_after_parent_clear"
    );
    assert_eq!(c.live(), [waiting("child-a")]);
}

// The same order holds for a child's own event: a failed lifecycle
// observation is reported, and the restart it replaced is kept.
#[test]
fn a_childs_own_event_reports_a_failed_lifecycle_observation_over_a_restart() {
    let c = Case::claude();
    let path = c.invalid_set();
    let d = c.rejected_tool_name("PreToolUse", 300);
    assert_eq!(
        d.context["replaced"]["message"],
        "an invalid child presence set was moved aside and started again"
    );
    assert_quarantined(&path, None);
}

// Three reasons in one hook: the activity's own, the child transition's, and
// the restart of an invalid set. The restart is reported, and the other two
// stay in order in the chain under it.
#[test]
fn a_restart_keeps_the_transitions_and_the_activitys_diagnostics_in_order() {
    let c = Case::claude();
    c.lead("PreToolUse", 300);
    c.invalid_set();
    let asking = c.child_as("PermissionRequest", "child-a", None, 300);
    let d = serde_json::to_value(asking.diagnostic.expect("a diagnostic")).unwrap();
    let msgs: Vec<_> = [
        "/message",
        "/context/replaced/message",
        "/context/replaced/context/replaced/message",
    ]
    .iter()
    .map(|p| d.pointer(p).and_then(Value::as_str))
    .collect();
    assert_eq!(
        msgs,
        [
            Some("an invalid child presence set was moved aside and started again"),
            Some("child event has no agent type and follows no start"),
            Some("equal activity order has different content"),
        ]
    );
}

#[test]
fn a_child_set_from_a_newer_writer_is_never_overwritten() {
    let c = Case::claude();
    c.start("child-a", 300);
    let path = c.set_field("schema", json!(999));
    let before = fs::read(&path).unwrap();
    assert_eq!(
        c.child_err("PreToolUse", "child-a", 400),
        DiagnosticCode::FutureSchema
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(c.facts().children.coverage, ChildCoverage::Unsupported);
}

// The parent's stop is the lead's own activity. A child set it cannot change
// is reported beside it, and the stop still shows. Not every native effect the
// stop selected was written, so its consumer is not told they were.
#[test]
fn a_codex_parent_stop_applies_beside_a_child_set_it_cannot_change() {
    let c = Case::codex();
    c.pre("child-a", 300);
    let outcome = c.stop_beside_future_set(lead("codex", "Stop"));
    use wezterm_attention::hook_content::HookContent::NotRequested;
    assert!(matches!(
        wezterm_attention::consumer::delivery_bytes(&outcome, NotRequested, NotRequested),
        Err(wezterm_attention::consumer::NotDispatchedReason::NativeStateRejected)
    ));
}

// A Claude lead's stop is the lead's own activity, as a Codex parent's is. A
// child set it cannot change is reported beside it and the stop still shows;
// its consumer is not told the stop's native effects were written.
#[test]
fn a_claude_stop_applies_beside_a_child_set_it_cannot_change() {
    let c = Case::claude_gp();
    c.start("child-a", 300);
    c.stop_beside_future_set(lead_stop_listing(json!([])));
}

// The real binary, registered as docs/setup.md shows, from a child's start to
// its stop.
#[test]
fn the_hook_binary_records_a_child_from_start_to_stop() {
    for (provider, agent_type) in CHILD_TYPES {
        let c = Case::new(provider, agent_type);
        let patch =
            json!({"agent_id": "child-a", "agent_type": agent_type, "stop_hook_active": false});
        for name in ["SubagentStart", "SubagentStop"] {
            let out = c.run_strict(name, patch.clone());
            assert!(
                out.status.success(),
                "{provider} {name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let expected = usize::from(name == "SubagentStart");
            assert_eq!(c.live().len(), expected, "{provider} {name}");
            assert_eq!(c.facts().children.count, expected);
        }
    }
}
