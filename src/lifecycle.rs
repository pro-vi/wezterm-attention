//! Pure lifecycle decisions and their record-application boundary.

pub mod outcome;

use std::cell::{OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::iter;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::check_chain::{self, Bypass, CheckInput, CheckOutcome, Phase, Purpose, Stage};
use crate::children::{ChildPresenceSet, ChildTransition, EndMark};
use crate::hook_content::HookContent;
use crate::identity::{PaneAddress, canonical_uuid, pane_address};
use crate::launch::{
    ClaimMode, ClaimOwner, HostProof, OwnerState, SelfClaimMode, claim_launch_id,
    confirm_inherited_host, owner_proven_gone, owner_state, self_owned_launch,
};
use crate::lifecycle::outcome::{
    AdmittedHook, BindingTarget, HookPersistence, HookScope, Persistence,
};
use crate::observations::{
    Actor, LeadPrompts, LifecycleObservation, LifecycleSnapshot, LifecycleView, NoticeSubtype,
    ObservationBody, ObservationPools, PromptReference, TurnEnd, TurnEndStatus,
};
use crate::presence::{RecordedServer, SocketChange, recorded_server, recorded_socket};
use crate::protocol::{
    AttentionError, Diagnostic, DiagnosticCode, Disposition, Provider, Result, elapsed_beyond,
    free_of_control, manifest, sha256_hex,
};
use crate::providers::{AGY_PAUSED_LABEL, AgyNonterminalStop, ProviderAction, ProviderEvent};
use crate::records::{
    BindingState, CommitPlan, FileRecords, LOCK_TIMEOUT, LifecycleRead, PLUGIN_LOCK_TIMEOUT,
    PreparedRecordWrite, RecordIdentity, RecordRead, Replacement, atomic_replace, claim_lock,
    collect_binding_files, commit, commit_waiting, ends_binding, launch_lock, pane_dir, read_claim,
    read_lifecycle_record_typed, read_record, read_record_at, read_record_typed,
    read_record_typed_at, removal_confined, remove_file_durable, review_lock, reviews_dir,
    session_binding_files, session_entry, session_entry_path, session_index_complete,
    session_index_marker, session_index_path, session_registration_lock, state_root,
    turn_follower_lock, with_lock, within_read_bound,
};
use crate::turn_follower::{
    AgyTurn, ClaudeTurn, CodexTurn, FOLLOWER_SOURCES, FollowRequest, FollowedTurn, followed_key,
    is_followed,
};
use crate::wezterm::RuntimePorts;

#[derive(Debug)]
pub struct HookOutcome {
    pub result: Result<LifecycleResult>,
    pub admission: Option<AdmittedHook>,
    pub persistence: HookPersistence,
    pub observation_id: Option<String>,
    pub observation_kind: Option<String>,
    pub turn_end: Option<TurnEnd>,
    pub hold_checks: Vec<CheckOutcome>,
    /// Whether the admitted pane carried the user's mute once the hook's
    /// writes were done; false when no pane was admitted.
    pub muted: bool,
    /// True only when this invocation freshly persisted a non-superseded turn
    /// end for the binding's current turn, so an `agy` `Stop` without
    /// `finalModelOutput` may safely fall back to the live transcript tail.
    pub reply_transcript_attributable: bool,
}

#[derive(Clone, Debug)]
struct HookEvidence {
    event: ProviderEvent,
    persistence: HookPersistence,
    admission: Option<AdmittedHook>,
    planned_native: Option<bool>,
    /// A child-set change the activity carried was refused, so not every
    /// native effect the action selected was written.
    native_refused: bool,
    /// The proposed activity write was rejected while a sibling child cleanup
    /// on the same hook applied, so neither `activity` nor `native_state`
    /// confirmed the full requested action.
    activity_refused: bool,
    pending_observation_id: Option<String>,
    observation_id: Option<String>,
    pending_observation_kind: Option<String>,
    observation_kind: Option<String>,
    pending_turn_end: Option<TurnEnd>,
    turn_end: Option<TurnEnd>,
    pending_reply_transcript_attributable: bool,
    reply_transcript_attributable: bool,
    hold_checks: Vec<CheckOutcome>,
    /// The lifecycle snapshot id a quiet check read, `Some(None)` when the
    /// binding had recorded none yet; checked again under the writer locks.
    quiet_snapshot: Option<Option<String>>,
}

impl HookEvidence {
    fn new(event: &ProviderEvent, request: Option<&check_chain::Request<'_>>) -> Self {
        let requested = |yes| {
            if yes {
                Persistence::Unconfirmed
            } else {
                Persistence::NotRequested
            }
        };
        Self {
            event: event.clone(),
            admission: None,
            planned_native: None,
            native_refused: false,
            activity_refused: false,
            pending_observation_id: None,
            observation_id: None,
            pending_observation_kind: None,
            observation_kind: None,
            pending_turn_end: None,
            turn_end: None,
            pending_reply_transcript_attributable: false,
            reply_transcript_attributable: false,
            quiet_snapshot: None,
            hold_checks: request.map_or_else(Vec::new, |r| {
                let reason = if check_phase(event, r).is_some() {
                    Bypass::NoCurrentScope
                } else {
                    Bypass::NotApplicable
                };
                check_chain::bypass(r.registrations, reason)
            }),
            persistence: HookPersistence {
                native_state: requested(!matches!(
                    event.action,
                    ProviderAction::Observation | ProviderAction::Ignored
                )),
                activity: requested(matches!(
                    event.action,
                    ProviderAction::Activity | ProviderAction::ParentStop | ProviderAction::Clear
                )),
                lifecycle: requested(
                    event.observation.is_some() || event.observation_diagnostic.is_some(),
                ),
            },
        }
    }

    fn confirm_stored(&mut self, obs: &LifecycleObservation) {
        self.persistence.lifecycle = Persistence::Confirmed;
        self.observation_id = Some(obs.observation_id.clone());
        self.observation_kind = Some(obs.body.kind().to_owned());
        self.turn_end = obs.turn_end.clone();
    }

    fn stage_pending(
        &mut self,
        obs: &LifecycleObservation,
        turn_end: Option<TurnEnd>,
        attributable: bool,
    ) {
        self.pending_observation_id = Some(obs.observation_id.clone());
        self.pending_observation_kind = Some(obs.body.kind().to_owned());
        self.pending_turn_end = turn_end;
        self.pending_reply_transcript_attributable = attributable;
    }

    fn confirm_pending(&mut self) {
        self.persistence.lifecycle = Persistence::Confirmed;
        self.observation_id = self.pending_observation_id.clone();
        self.observation_kind = self.pending_observation_kind.clone();
        self.turn_end = self.pending_turn_end.clone();
        self.reply_transcript_attributable = self.pending_reply_transcript_attributable;
    }
}

fn accepted(result: &LifecycleResult) -> bool {
    matches!(
        result.disposition,
        Disposition::Applied
            | Disposition::Confirmed
            | Disposition::Replaced
            | Disposition::Skipped
            | Disposition::Renewed
    )
}

fn binding_matches_event(binding: &Value, binding_id: &str, event: &ProviderEvent) -> bool {
    binding["binding_id"].as_str() == Some(binding_id)
        && binding["provider"].as_str() == event.provider.map(Provider::as_str)
        && binding["provider_session_id"].as_str() == event.provider_session_id.as_deref()
}

// Called only by the native mutation's locked after-apply path. This records
// evidence; it never invokes consumers or resolves a later occupant for them.
fn confirm_native(resolved: &ResolvedLaunch, binding_id: &str, mutation: &Mutation) {
    let Some(cell) = &resolved.evidence else {
        return;
    };
    let mut evidence = cell.borrow_mut();
    let admitted = evidence
        .planned_native
        .unwrap_or_else(|| accepted(&mutation.result));
    let persist = |ok| {
        if ok {
            Persistence::Confirmed
        } else {
            Persistence::Rejected
        }
    };
    if evidence.persistence.native_state != Persistence::NotRequested {
        evidence.persistence.native_state =
            persist(admitted && !evidence.native_refused && !evidence.activity_refused);
    }
    if evidence.persistence.activity != Persistence::NotRequested {
        evidence.persistence.activity = persist(admitted && !evidence.activity_refused);
    }
    evidence.admission = (|| -> Result<Option<AdmittedHook>> {
        // The same fence the native write passed: an agent's own claim is
        // admitted only while its process still proves itself.
        let event = &evidence.event;
        if resolved.lapsed_now()?.is_some()
            || resolved
                .selected_binding()?
                .is_none_or(|b| !binding_matches_event(&b, binding_id, event))
        {
            return Ok(None);
        }
        let actor = event
            .observation
            .as_ref()
            .map(|o| o.actor.clone())
            .unwrap_or_else(|| match &event.agent_id {
                Some(id) => Actor::Child {
                    agent_id: id.clone(),
                    agent_key: sha256_hex(id.as_bytes()),
                },
                None => Actor::Lead,
            });
        Ok(Some(AdmittedHook {
            action: event.action,
            scope: HookScope {
                address: resolved.address.clone(),
                launch_id: resolved.launch_id.clone(),
                target: BindingTarget::Binding {
                    binding_id: binding_id.into(),
                },
            },
            provider: provider_name(event)?.into(),
            provider_session_id: event.provider_session_id.clone().unwrap_or_default(),
            transcript_path: event.transcript_path.clone(),
            source_event: event.source_event.clone(),
            actor,
            correlation: event
                .observation
                .as_ref()
                .and_then(|o| o.correlation.clone()),
        }))
    })()
    .ok()
    .flatten();
}

#[derive(Clone, Debug, Serialize)]
pub struct LifecycleResult {
    pub disposition: Disposition,
    pub diagnostic: Option<Diagnostic>,
    pub event_id: Option<String>,
    /// Why a provider event was skipped on purpose; printed only then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl LifecycleResult {
    pub(crate) fn new(disposition: Disposition) -> Self {
        Self {
            disposition,
            diagnostic: None,
            event_id: None,
            message: None,
        }
    }

    fn with_event(disposition: Disposition, event_id: Option<String>) -> Self {
        Self {
            event_id,
            ..Self::new(disposition)
        }
    }

    fn from_record(disposition: Disposition, record: Option<&Value>) -> Self {
        Self::with_event(
            disposition,
            record
                .and_then(|r| r["event_id"].as_str())
                .map(str::to_owned),
        )
    }

    fn applied(event_id: String) -> Self {
        Self::with_event(Disposition::Applied, Some(event_id))
    }

    fn diagnosed(disposition: Disposition, code: DiagnosticCode, message: &str) -> Self {
        Self {
            diagnostic: Some(Diagnostic::new(code, message)),
            ..Self::new(disposition)
        }
    }

    fn binding_conflict(disposition: Disposition, message: &str) -> Self {
        Self::diagnosed(disposition, DiagnosticCode::BindingConflict, message)
    }

    fn stale_claim(message: &str) -> Self {
        Self::diagnosed(Disposition::Ignored, DiagnosticCode::ClaimStale, message)
    }

    fn ignored_error(error: AttentionError) -> Self {
        Self {
            diagnostic: Some(error.diagnostic),
            ..Self::new(Disposition::Ignored)
        }
    }
}

#[derive(Clone)]
struct ResolvedLaunch<'a> {
    evidence: Option<Rc<RefCell<HookEvidence>>>,
    root: PathBuf,
    address: PaneAddress,
    launch_id: String,
    /// The pane's claim as it stood when the event was resolved.
    claim: Value,
    /// For an event that carried no launch id, the proof of the agent process
    /// it came from, and what reads that process again.
    host: Option<HostCheck<'a>>,
    /// Why the claim this event made was not published to the terminal.
    publication_diagnostic: Option<Diagnostic>,
}

#[derive(Clone)]
struct HostCheck<'a> {
    proof: HostProof,
    env: &'a BTreeMap<String, String>,
    processes: &'a dyn crate::wezterm::ProcessInspector,
    tty: &'a dyn crate::wezterm::TtyWriter,
}

impl ResolvedLaunch<'_> {
    fn new(root: PathBuf, address: PaneAddress, launch_id: String, claim: Value) -> Self {
        Self {
            evidence: None,
            root,
            address,
            launch_id,
            claim,
            host: None,
            publication_diagnostic: None,
        }
    }

    fn claim_lock(&self) -> PathBuf {
        claim_lock(&self.root, &self.address)
    }

    fn launch_lock(&self) -> PathBuf {
        launch_lock(&self.root, &self.address, &self.launch_id)
    }

    fn follower_lock(&self, binding_id: &str) -> PathBuf {
        turn_follower_lock(&self.root, &self.address, &self.launch_id, binding_id)
    }

    /// The identity of this launch's own records.
    fn launch(&self) -> RecordIdentity {
        RecordIdentity::launch(&self.address, &self.launch_id)
    }

    /// The identity of the records of this launch's binding `binding_id`.
    fn binding(&self, binding_id: &str) -> RecordIdentity {
        RecordIdentity::binding(&self.address, &self.launch_id, binding_id)
    }

    fn read_current(&self, pointer: Option<Value>) -> Result<Option<Value>> {
        read_current(&self.root, pointer, &self.address, &self.launch_id)
    }

    fn selected_binding(&self) -> Result<Option<Value>> {
        let pointer = read_record_at(&self.root, "current_binding", &self.launch())?;
        self.read_current(pointer)
    }

    fn lapsed(&self, current: Option<&Value>) -> Option<LifecycleResult> {
        if current != Some(&self.claim) {
            return Some(LifecycleResult::stale_claim(
                "the pane's claim changed after this event was resolved",
            ));
        }
        let host = self.host.as_ref()?;
        host.proof
            .confirm(host.env, host.processes, host.tty, &self.address)
            .err()
            .map(LifecycleResult::ignored_error)
    }

    fn lapsed_now(&self) -> Result<Option<LifecycleResult>> {
        Ok(self.lapsed(read_claim(&self.root, &self.address)?.as_ref()))
    }

    fn commit_launch<T>(
        &self,
        extra_lock: Option<&Path>,
        kind: &str,
        identity: &RecordIdentity,
        decide: impl FnOnce(Option<Value>) -> Result<CommitPlan<T>>,
        after_apply: impl FnOnce(&T) -> Result<()>,
    ) -> Result<T> {
        let (launch, claim) = (self.launch_lock(), self.claim_lock());
        let locks: &[&Path] = match extra_lock {
            Some(extra) => &[&launch, &claim, extra],
            None => &[&launch, &claim],
        };
        let (result, ()) = commit(&self.root, locks, kind, identity, decide, after_apply)?;
        Ok(result)
    }

    fn clear_activity(
        &self,
        binding_id: &str,
        observation: &str,
    ) -> Result<(LifecycleResult, Option<Replacement>)> {
        activity_clear_plan(
            &self.root,
            &self.address,
            &self.launch_id,
            binding_id,
            observation,
        )
    }

    fn plan_slot_activity(
        &self,
        identity: &RecordIdentity,
        existing: Option<Value>,
        clear: Option<&Value>,
        base: &Value,
        observation: &str,
        written_at: &str,
    ) -> Result<CommitPlan<Mutation>> {
        let visible = activity_visible(&self.root, identity, existing.as_ref(), clear, written_at);
        let ActivityOutcome {
            result, written, ..
        } = plan_activity(
            existing,
            clear,
            visible,
            false,
            base,
            observation,
            written_at,
        );
        let replacement = match written {
            Some(record) => Some(Replacement::always(
                identity.path(&self.root, "activity")?,
                record,
            )),
            None => None,
        };
        Ok(Mutation::replacing(result, replacement))
    }

    fn commit_current<T>(
        &self,
        decide: impl FnOnce(Option<Value>) -> Result<CommitPlan<T>>,
    ) -> Result<T> {
        self.commit_launch(None, "current_binding", &self.launch(), decide, |_| Ok(()))
    }

    fn commit_live(
        &self,
        extra_lock: Option<&Path>,
        kind: &str,
        identity: &RecordIdentity,
        decide: impl FnOnce(Option<Value>) -> Result<CommitPlan<Mutation>>,
        after_apply: impl FnOnce(&Mutation) -> Result<()>,
    ) -> Result<LifecycleResult> {
        let mutation = self.commit_launch(
            extra_lock,
            kind,
            identity,
            |record| {
                let lapsed = if kind == "claim" {
                    self.lapsed(record.as_ref())
                } else {
                    self.lapsed_now()?
                };
                if let Some(lapsed) = lapsed {
                    return Ok(Mutation::plan(lapsed));
                }
                decide(record)
            },
            after_apply,
        )?;
        Ok(mutation.result)
    }
}

#[derive(Clone, Debug)]
struct Mutation {
    result: LifecycleResult,
    lifecycle_replacement: Option<PreparedRecordWrite>,
    /// The lead's prompt record, written after the lifecycle file it follows,
    /// or alone for a prompt the pools do not store.
    prompts_replacement: Option<PreparedRecordWrite>,
    /// Whether the prompt record alone stores the lead's prompt, so that its
    /// write is what confirms the prompt.
    prompt_record_alone: bool,
    /// Write the prompt record before the lifecycle file (and before confirming
    /// lifecycle evidence), used when `prompts.json` carries Agy's durable
    /// `last_execution_num` replay guard so a partial write or pool eviction
    /// cannot lose it.
    prompts_before_lifecycle: bool,
}

impl Mutation {
    fn plan(result: LifecycleResult) -> CommitPlan<Self> {
        CommitPlan::reporting(Self {
            result,
            lifecycle_replacement: None,
            prompts_replacement: None,
            prompt_record_alone: false,
            prompts_before_lifecycle: false,
        })
    }

    fn skipped() -> CommitPlan<Self> {
        Self::plan(LifecycleResult::new(Disposition::Skipped))
    }

    fn ignored() -> CommitPlan<Self> {
        Self::plan(LifecycleResult::new(Disposition::Ignored))
    }

    fn stale(message: &str) -> CommitPlan<Self> {
        Self::plan(LifecycleResult::stale_claim(message))
    }

    fn replacing(
        result: LifecycleResult,
        replacements: impl IntoIterator<Item = Replacement>,
    ) -> CommitPlan<Self> {
        CommitPlan {
            replacements: replacements.into_iter().collect(),
            ..Self::plan(result)
        }
    }
}

fn claim_stale(message: &str) -> AttentionError {
    AttentionError::new(DiagnosticCode::ClaimStale, message)
}

fn mono_order(record: &Value) -> &str {
    record["observed_mono_ns"].as_str().unwrap_or("")
}

fn binding_id_of(record: Option<&Value>) -> Option<&str> {
    record.and_then(|r| r["binding_id"].as_str())
}

pub fn binding_id(provider: &str, provider_session_id: &str, launch_id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(provider.as_bytes());
    digest.update([0]);
    digest.update(provider_session_id.as_bytes());
    digest.update([0]);
    digest.update(launch_id.as_bytes());
    format!("{:x}", digest.finalize())
}

fn record_matches_launch(record: &Value, address: &PaneAddress, launch_id: &str) -> bool {
    record.get("address") == serde_json::to_value(address).ok().as_ref()
        && record.get("launch_id").and_then(Value::as_str) == Some(launch_id)
}

/// Whether `claim` is the pane's shell claim for an inherited `launch_id`.
/// An agent's own claim never matches: its launch id belongs to that agent's
/// process, and whatever else carries it inherited it by mistake.
fn inherited_claim_matches(claim: &Value, address: &PaneAddress, launch_id: &str) -> bool {
    record_matches_launch(claim, address, launch_id)
        && ClaimMode::of(claim).is_ok_and(|mode| mode == ClaimMode::Shell)
}

/// The binding a launch's current-binding `pointer` selects, read by the
/// launch's own identity. A pointer whose binding is missing is an error.
fn read_current(
    root: &Path,
    pointer: Option<Value>,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<Option<Value>> {
    let Some(pointer) = pointer else {
        return Ok(None);
    };
    let binding_id = pointer
        .get("binding_id")
        .and_then(Value::as_str)
        .ok_or_else(|| AttentionError::invalid_record("current binding pointer is invalid"))?;
    read_record_at(
        root,
        "binding",
        &RecordIdentity::binding(address, launch_id, binding_id),
    )?
    .map(Some)
    .ok_or_else(|| AttentionError::invalid_record("current binding record is missing"))
}

fn event_provider(event: &ProviderEvent) -> Result<Provider> {
    event
        .provider
        .ok_or_else(|| AttentionError::invalid_record("provider is missing"))
}

fn provider_name(event: &ProviderEvent) -> Result<&'static str> {
    event_provider(event).map(Provider::as_str)
}

fn event_binding_id(event: &ProviderEvent, launch_id: &str) -> Result<String> {
    let session = event
        .provider_session_id
        .as_deref()
        .ok_or_else(|| AttentionError::invalid_record("provider session id is missing"))?;
    Ok(binding_id(provider_name(event)?, session, launch_id))
}

/// The pane's claim, when it is the shell claim an inherited `launch_id` came
/// from; see [`inherited_claim_matches`].
fn inherited_claim(root: &Path, address: &PaneAddress, launch_id: &str) -> Result<Option<Value>> {
    Ok(read_claim(root, address)?
        .filter(|claim| inherited_claim_matches(claim, address, launch_id)))
}

/// The state root, the pane and the launch id a process inherited from the
/// shell that claimed its pane, as its environment names them.
fn inherited(env: &BTreeMap<String, String>) -> Result<(PathBuf, PaneAddress, String)> {
    let root = state_root(env)?;
    let (address, _) = pane_address(env)?;
    let launch_id = canonical_uuid(
        env.get("WEZTERM_ATTENTION_LAUNCH_ID").map(String::as_str),
        "WEZTERM_ATTENTION_LAUNCH_ID",
    )?;
    Ok((root, address, launch_id))
}

/// The launch a process inherited, resolved against the pane's claim; `None`
/// when that claim is not the shell claim the launch id came from.
fn inherited_launch<'a>(env: &BTreeMap<String, String>) -> Result<Option<ResolvedLaunch<'a>>> {
    let (root, address, launch_id) = inherited(env)?;
    Ok(inherited_claim(&root, &address, &launch_id)?
        .map(|claim| ResolvedLaunch::new(root, address, launch_id, claim)))
}

/// Resolve the launch an agent event belongs to: an inherited
/// `WEZTERM_ATTENTION_LAUNCH_ID` must match the pane's shell claim and pass
/// [`crate::launch::confirm_inherited_host`]; otherwise resolve via
/// [`crate::launch::self_owned_launch`]. Never finds a launch by terminal alone.
fn resolve_launch<'a>(
    event: &ProviderEvent,
    env: &'a BTreeMap<String, String>,
    ports: &RuntimePorts<'a>,
) -> Result<ResolvedLaunch<'a>> {
    let root = state_root(env)?;
    let (address, _) = pane_address(env)?;
    let claim = read_claim(&root, &address)?;
    let host_check = |proof| HostCheck {
        proof,
        env,
        processes: ports.processes,
        tty: ports.tty,
    };
    if let Some(inherited) = env.get("WEZTERM_ATTENTION_LAUNCH_ID") {
        let inherited = canonical_uuid(Some(inherited), "WEZTERM_ATTENTION_LAUNCH_ID")?;
        return match claim {
            Some(claim) if inherited_claim_matches(&claim, &address, &inherited) => {
                let host = confirm_inherited_host(env, ports, &address, &claim)?.map(host_check);
                Ok(ResolvedLaunch {
                    host,
                    ..ResolvedLaunch::new(root, address, inherited, claim)
                })
            }
            _ => Err(claim_stale(
                "inherited launch does not match the pane claim",
            )),
        };
    }
    let self_claim_mode = if event.action == ProviderAction::Binding {
        SelfClaimMode::Claim
    } else if event.lazy_binding {
        SelfClaimMode::ReuseOrClaim
    } else {
        SelfClaimMode::RequireExisting
    };
    let resolved = self_owned_launch(env, ports, &address, claim, self_claim_mode)?;
    let launch_id = claim_launch_id(&resolved.claim)?;
    Ok(ResolvedLaunch {
        host: Some(host_check(resolved.proof)),
        publication_diagnostic: resolved.publication_diagnostic,
        ..ResolvedLaunch::new(root, address, launch_id, resolved.claim)
    })
}

fn binding_facts(event: &ProviderEvent) -> impl Iterator<Item = (&'static str, &str)> {
    [
        ("transcript_path", event.transcript_path.as_deref()),
        ("cwd", event.cwd.as_deref()),
        ("config_dir", event.config_dir.as_deref()),
        ("model", event.model.as_deref()),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|value| (name, value)))
}

fn binding_mutation(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
) -> Result<Mutation> {
    let provider = event_provider(event)?;
    let session = event
        .provider_session_id
        .as_deref()
        .ok_or_else(|| AttentionError::invalid_record("binding event has no provider session"))?;
    with_lock(
        &session_registration_lock(&resolved.root, provider.as_str(), session),
        LOCK_TIMEOUT,
        || {
            let reported_resume = event.start_source.as_deref() == Some("resume");
            let (prior, diagnostic) =
                match resume_review_source(resolved, provider.as_str(), session, reported_resume) {
                    Ok(prior) => (prior, None),
                    Err(error) => (None, Some(error.diagnostic.with("facet", "review_carry"))),
                };
            let mut result = binding_mutation_for_session(
                resolved,
                event,
                provider,
                session,
                observation,
                written_at,
                prior.as_ref(),
            )?;
            if result.result.diagnostic.is_none() {
                result.result.diagnostic = diagnostic;
            }
            Ok(result)
        },
    )
}

struct ResumeReview {
    address: PaneAddress,
    launch_id: String,
    binding_id: String,
    binding: Value,
    socket: String,
}

/// The binding whose `user` review this registration may carry: the session's
/// newest retained one, when it sits at another pane of a server that is gone.
/// That binding is what shows a resume, because a provider need not report one:
/// as of Pi 1.9.0 `pi --session <id>` starts with `startup`, and as of agy
/// 1.5.16 `agy --resume` runs no session start. Without a complete session
/// index, only a start that reports `resume` pays for the walk of every binding.
/// A pane that holds no flag is no source, so its locks are never waited on.
fn resume_review_source(
    resolved: &ResolvedLaunch,
    provider: &str,
    session: &str,
    reported_resume: bool,
) -> Result<Option<ResumeReview>> {
    let root = &resolved.root;
    let files = match session_binding_files(root, provider, session) {
        Some(files) => files,
        None if !reported_resume && !session_index_complete(root) => return Ok(None),
        None => {
            let (mut files, mut diagnostics) = (Vec::new(), Vec::new());
            collect_binding_files(root, &mut files, &mut diagnostics);
            if !diagnostics.is_empty() {
                return Err(AttentionError::state_permissions(
                    "prior session bindings could not all be read",
                ));
            }
            files
        }
    };
    let (mut latest, mut tied): (Option<Value>, bool) = (None, false);
    for file in files {
        let identity = RecordIdentity::from_state_path(root, &file, "binding")?;
        let Some(binding) = read_record(&file, Some("binding"), &identity)?
            .filter(|b| b["provider"] == provider && b["provider_session_id"] == session)
        else {
            continue;
        };
        let order = binding["written_at_unix_ns"].as_str().unwrap_or("");
        match latest
            .as_ref()
            .map(|old| order.cmp(old["written_at_unix_ns"].as_str().unwrap_or("")))
        {
            None | Some(Ordering::Greater) => {
                latest = Some(binding);
                tied = false;
            }
            Some(Ordering::Equal) => tied = true,
            Some(Ordering::Less) => {}
        }
    }
    if tied {
        return Err(AttentionError::new(
            DiagnosticCode::BindingConflict,
            "newest prior session binding is ambiguous; review was not carried",
        ));
    }
    let Some(binding) = latest else {
        return Ok(None);
    };
    let address: PaneAddress =
        serde_json::from_value(binding["address"].clone()).map_err(AttentionError::record_json)?;
    if address == resolved.address {
        return Ok(None);
    }
    if !user_review(root, &address)? {
        return Ok(None);
    }
    let Some(socket) = recorded_socket(root, &address.realm_id, &address.incarnation_id)? else {
        return Ok(None);
    };
    let source = ResumeReview {
        address,
        launch_id: binding["launch_id"].as_str().unwrap_or("").to_owned(),
        binding_id: binding["binding_id"].as_str().unwrap_or("").to_owned(),
        binding,
        socket,
    };
    Ok(source.server_retired(root)?.then_some(source))
}

impl ResumeReview {
    fn server_retired(&self, root: &Path) -> Result<bool> {
        if crate::wezterm::gui_process_exited(&self.socket) {
            return Ok(true);
        }
        match recorded_server(
            &self.socket,
            &self.address.realm_id,
            &self.address.incarnation_id,
        ) {
            RecordedServer::Current => Ok(false),
            RecordedServer::Replaced(SocketChange::Gone) => Ok(true),
            RecordedServer::Replaced(SocketChange::IdentityChanged) => {
                let old = read_record_at(
                    root,
                    "incarnation",
                    &RecordIdentity::incarnation(
                        &self.address.realm_id,
                        &self.address.incarnation_id,
                    ),
                )?;
                let current = crate::identity::socket_identity(&self.socket);
                // ctime alone changes under chmod/touch on a still-live socket.
                // A different socket object retires the old namespace; it may
                // reuse a pane number, so the new pane list cannot identify it.
                Ok(old
                    .zip(current.ok())
                    .is_some_and(|(old, (_, _, metadata))| {
                        old["socket_device"].as_str() != Some(metadata.socket_device.as_str())
                            || old["socket_inode"].as_str() != Some(metadata.socket_inode.as_str())
                    }))
            }
            RecordedServer::Unreadable(error) => Err(error),
        }
    }

    fn locks(&self, root: &Path) -> Result<Vec<PathBuf>> {
        Ok(review_slot(root, &self.address, USER_REVIEW_OWNER)?.locks(root, Some(&self.launch_id)))
    }

    fn prepare(&self, resolved: &ResolvedLaunch) -> Result<Option<(PathBuf, Replacement)>> {
        let root = &resolved.root;
        let identity = RecordIdentity::binding(&self.address, &self.launch_id, &self.binding_id);
        let launch = RecordIdentity::launch(&self.address, &self.launch_id);
        if !self.server_retired(root)?
            || read_record_at(root, "binding", &identity)?.as_ref() != Some(&self.binding)
            || read_claim(root, &self.address)?
                .as_ref()
                .is_none_or(|claim| !record_matches_launch(claim, &self.address, &self.launch_id))
            || binding_id_of(read_record_at(root, "current_binding", &launch)?.as_ref())
                != Some(self.binding_id.as_str())
        {
            return Ok(None);
        }
        let source = review_slot(root, &self.address, USER_REVIEW_OWNER)?;
        if read_record(&source.path, Some("review"), &source.identity)?.is_none() {
            return Ok(None);
        }
        let destination = review_slot(root, &resolved.address, USER_REVIEW_OWNER)?;
        // Preserve an existing destination flag, including its event identity.
        let record = match read_record(&destination.path, Some("review"), &destination.identity)? {
            Some(record) => record,
            None => destination.new_record()?.1,
        };
        Ok(Some((
            source.path,
            Replacement::always(destination.path, record),
        )))
    }
}

fn consume_review_before_replace(
    root: &Path,
    source: &Path,
    destination: &Replacement,
) -> Result<()> {
    if !removal_confined(root, source) || !removal_confined(root, &destination.path) {
        return Err(AttentionError::state_permissions(
            "review carry path is outside the private state tree",
        ));
    }
    // Consumption is durable before the destination is set. An interrupted
    // write may lose the flag, but no later registration can carry it again.
    if remove_file_durable(source)? {
        atomic_replace(&destination.path, &destination.value)?;
    }
    Ok(())
}

#[cfg(test)]
mod review_carry_failure_tests {
    use super::*;

    #[test]
    fn consumed_review_is_not_retried_after_destination_write_failure() {
        let root = std::env::temp_dir().join(format!("carry-{}", Uuid::new_v4()));
        let address = |pane: &str| PaneAddress {
            realm_id: "a".repeat(64),
            incarnation_id: "b".repeat(64),
            pane_id: pane.to_owned(),
        };
        let old_address = address("1");
        let new_address = address("2");
        let source = review_slot(&root, &old_address, USER_REVIEW_OWNER).unwrap();
        let destination = review_slot(&root, &new_address, USER_REVIEW_OWNER).unwrap();
        crate::records::mkdir_private(source.path.parent().unwrap()).unwrap();
        crate::records::mkdir_private(destination.path.parent().unwrap()).unwrap();
        let old = source.plan(FlagChange::Set).unwrap().replacements.remove(0);
        let new = destination
            .plan(FlagChange::Set)
            .unwrap()
            .replacements
            .remove(0);
        atomic_replace(&old.path, &old.value).unwrap();
        // The replacement fails after the valid source was consumed.
        std::fs::create_dir(&new.path).unwrap();
        assert!(consume_review_before_replace(&root, &old.path, &new).is_err());
        assert!(!old.path.exists());
        std::fs::remove_dir(&new.path).unwrap();
        consume_review_before_replace(&root, &old.path, &new).unwrap();
        assert!(!new.path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_symlinked_destination_is_refused_before_consuming_source() {
        let root = std::env::temp_dir().join(format!("carry-{}", Uuid::new_v4()));
        let directory = root.join("private");
        crate::records::mkdir_private(&directory).unwrap();
        let source = directory.join("source.json");
        atomic_replace(&source, &json!({"flag": true})).unwrap();
        let before = std::fs::read(&source).unwrap();
        let external = root.with_extension("external");
        crate::records::mkdir_private(&external).unwrap();
        let sentinel = external.join("review.json");
        std::fs::write(&sentinel, b"unchanged").unwrap();
        let link = directory.join("linked");
        std::os::unix::fs::symlink(&external, &link).unwrap();
        let replacement = Replacement::always(link.join("review.json"), json!({"flag": true}));
        assert!(consume_review_before_replace(&root, &source, &replacement).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), before);
        assert_eq!(std::fs::read(sentinel).unwrap(), b"unchanged");
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(external).unwrap();
    }
}

/// Whether this start came from the process the binding `current_id`
/// recorded as its host, on the same terminal, while no other process
/// contests that record.
///
/// As of Codex 0.162.0, `/new` starts its new session in the same process with
/// source `startup` and never ends the one before, so a start is told apart
/// from a second agent sharing the pane's launch only by its host. The proof
/// says which process started the session; it does not say that process runs
/// no other session, or which one the pane shows.
fn started_by_recorded_host(resolved: &ResolvedLaunch, current_id: &str) -> bool {
    let Some(host) = &resolved.host else {
        return false;
    };
    let RecordRead::Present(stored) =
        read_record_typed_at(&resolved.root, "host", &resolved.binding(current_id))
    else {
        return false;
    };
    crate::host::proves_recorded_host(&host.proof, &stored)
}

fn can_replace_binding(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    provider: Provider,
    source: &str,
    current: &Value,
) -> Result<bool> {
    let current_id = current["binding_id"].as_str().unwrap_or("");
    let current_end = read_record_at(&resolved.root, "binding_end", &resolved.binding(current_id))?;
    let current_ended = current_end
        .as_ref()
        .is_some_and(|end| ends_binding(end, current));
    let resumed = matches!(source, "resume" | "clear" | "fork");
    let replace = current_ended
        || match provider {
            Provider::Claude => resumed,
            // As of Codex 0.162.0 an ephemeral session, such as the memory
            // consolidation worker the same process runs, names no transcript
            // and is no conversation of the pane.
            Provider::Codex => {
                resumed
                    || (source == "startup"
                        && event.transcript_path.is_some()
                        && started_by_recorded_host(resolved, current_id))
            }
            Provider::Pi => matches!(source, "new" | "resume" | "fork"),
            // As of agy 1.5.16, `/new` and `/clear` start a new conversation in
            // the same host process with no SessionEnd hook, and `--resume`
            // binds on its first PreInvocation; replacing an active binding
            // requires a transcript path and the recorded host proof.
            Provider::Agy => {
                event.transcript_path.is_some() && started_by_recorded_host(resolved, current_id)
            }
        };
    Ok(!matches!(source, "compact" | "reload") && replace)
}

fn binding_mutation_for_session(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    provider: Provider,
    session: &str,
    observation: &str,
    written_at: &str,
    prior: Option<&ResumeReview>,
) -> Result<Mutation> {
    let source = event
        .start_source
        .as_deref()
        .ok_or_else(|| AttentionError::invalid_record("binding event has no start source"))?;
    let binding_id = binding_id(provider.as_str(), session, &resolved.launch_id);
    let binding_path = resolved
        .binding(&binding_id)
        .path(&resolved.root, "binding")?;
    let pointer_path = resolved.launch().path(&resolved.root, "current_binding")?;
    let mut locks = vec![resolved.launch_lock(), resolved.claim_lock()];
    if let Some(prior) = prior {
        locks.extend(review_slot(&resolved.root, &resolved.address, USER_REVIEW_OWNER)?.extra_lock);
        let mut source_locks = prior.locks(&resolved.root)?;
        if prior.address < resolved.address {
            source_locks.extend(locks);
            locks = source_locks;
        } else {
            locks.extend(source_locks);
        }
    }
    let lock_refs: Vec<&Path> = locks.iter().map(PathBuf::as_path).collect();
    let carry = RefCell::new(None);
    let (mutation, _) = commit(
        &resolved.root,
        &lock_refs,
        "current_binding",
        &resolved.launch(),
        |pointer| {
            if let Some(lapsed) = resolved.lapsed_now()? {
                return Ok(Mutation::plan(lapsed));
            }
            let current = resolved.read_current(pointer.clone())?;
            let existing =
                read_record_at(&resolved.root, "binding", &resolved.binding(&binding_id))?;
            if let Some(current) = &current
                && current["binding_id"].as_str() != Some(binding_id.as_str())
            {
                let refusal = match observation.cmp(mono_order(current)) {
                    Ordering::Less => {
                        Some((Disposition::Ignored, "older binding selection was ignored"))
                    }
                    Ordering::Equal => Some((
                        Disposition::Conflict,
                        "equal binding order names a different binding",
                    )),
                    Ordering::Greater
                        if !can_replace_binding(resolved, event, provider, source, current)? =>
                    {
                        Some((
                            Disposition::Conflict,
                            "provider start cannot replace the active binding",
                        ))
                    }
                    Ordering::Greater => None,
                };
                if let Some((disp, msg)) = refusal {
                    return Ok(Mutation::plan(LifecycleResult::binding_conflict(disp, msg)));
                }
            }
            let protocol = manifest()?;
            let pointer_record = json!({
                "kind": "current_binding", "schema": protocol.record_schema,
                "address": resolved.address, "launch_id": resolved.launch_id,
                "binding_id": binding_id,
            });
            let mut replacements = Vec::new();
            let mut result = if let Some(mut existing) = existing {
                match observation.cmp(mono_order(&existing)) {
                    Ordering::Less => LifecycleResult::binding_conflict(
                        Disposition::Ignored,
                        "older binding observation was ignored",
                    ),
                    Ordering::Equal
                        if binding_facts(event).any(|(f, v)| existing[f].as_str() != Some(v)) =>
                    {
                        LifecycleResult::binding_conflict(
                            Disposition::Conflict,
                            "equal binding order has different facts",
                        )
                    }
                    Ordering::Equal => {
                        if binding_id_of(pointer.as_ref()) != Some(binding_id.as_str()) {
                            replacements
                                .push(Replacement::always(pointer_path.clone(), pointer_record));
                        }
                        LifecycleResult::from_record(Disposition::Confirmed, Some(&existing))
                    }
                    Ordering::Greater => {
                        let event_id = Uuid::new_v4().to_string();
                        existing["event_id"] = json!(event_id);
                        existing["observed_mono_ns"] = json!(observation);
                        existing["written_at_unix_ns"] = json!(written_at);
                        for (field, value) in binding_facts(event) {
                            existing[field] = json!(value);
                        }
                        replacements.push(Replacement::always(binding_path.clone(), existing));
                        replacements.push(Replacement::if_different(
                            pointer_path.clone(),
                            pointer_record,
                        ));
                        LifecycleResult::with_event(Disposition::Confirmed, Some(event_id))
                    }
                }
            } else {
                let event_id = Uuid::new_v4().to_string();
                let mut record = json!({
                    "kind": "binding", "schema": protocol.record_schema,
                    "address": resolved.address, "launch_id": resolved.launch_id,
                    "binding_id": binding_id, "event_id": event_id,
                    "provider": provider.as_str(), "provider_session_id": session,
                    "start_source": source, "observed_mono_ns": observation,
                    "written_at_unix_ns": written_at, "writer_version": protocol.writer_version,
                });
                for (field, value) in binding_facts(event) {
                    record[field] = json!(value);
                }
                replacements.push(Replacement::always(binding_path.clone(), record));
                replacements.push(Replacement::always(pointer_path.clone(), pointer_record));
                LifecycleResult::with_event(
                    if current.is_some() {
                        Disposition::Replaced
                    } else {
                        Disposition::Applied
                    },
                    Some(event_id),
                )
            };
            // Write the session index entry first so a partial commit never
            // leaves a kept binding missing from the index.
            if matches!(
                result.disposition,
                Disposition::Applied | Disposition::Replaced | Disposition::Confirmed
            ) {
                let path = session_entry_path(
                    &resolved.root,
                    provider.as_str(),
                    session,
                    &resolved.address,
                    &resolved.launch_id,
                    &binding_id,
                );
                let entry = session_entry(&resolved.address, &resolved.launch_id, &binding_id)?;
                replacements.insert(0, Replacement::if_different(path, entry));
            }
            if matches!(
                result.disposition,
                Disposition::Applied | Disposition::Replaced
            ) && let Some(prior) = prior
            {
                match prior.prepare(resolved) {
                    Ok(prepared) => *carry.borrow_mut() = prepared,
                    Err(error) => {
                        result.diagnostic = Some(error.diagnostic.with("facet", "review_carry"))
                    }
                }
            }
            Ok(Mutation::replacing(result, replacements))
        },
        |mutation| {
            confirm_native(resolved, &binding_id, mutation);
            if let Some((source, destination)) = carry.borrow_mut().take() {
                consume_review_before_replace(&resolved.root, &source, &destination)?;
            }
            Ok(())
        },
    )?;
    Ok(mutation)
}

fn activity_base(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    binding_id: &str,
) -> Result<Value> {
    let protocol = manifest()?;
    let activity_type = event
        .activity_type
        .as_deref()
        .ok_or_else(|| AttentionError::invalid_record("provider activity type is missing"))?;
    if !protocol.enums.activity_types.contains(activity_type) {
        return Err(AttentionError::invalid_record(
            "provider activity type is invalid",
        ));
    }
    let mut value = json!({
        "kind": "activity", "schema": protocol.record_schema,
        "address": resolved.address, "launch_id": resolved.launch_id,
        "target": {"kind": "binding", "binding_id": binding_id},
        "type": activity_type, "source": provider_name(event)?,
    });
    if let Some(label) = &event.label {
        value["label"] = json!(label);
    }
    if let Some(evidence) = &resolved.evidence {
        let notes = check_chain::notes(&evidence.borrow().hold_checks);
        if !notes.is_empty() {
            value["hold_notes"] =
                serde_json::to_value(notes).map_err(AttentionError::record_json)?;
        }
    }
    Ok(value)
}

fn semantic_activity(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        for field in [
            "event_id",
            "observed_mono_ns",
            "written_at_unix_ns",
            "publication_id",
            "unseen_stop",
        ] {
            object.remove(field);
        }
    }
    value
}

// `ack.json` hides its `event_id` on screen, so repeating the same semantic
// activity must publish a fresh id; an unreadable ack counts as none.
fn acknowledged(root: &Path, identity: &RecordIdentity, existing: &Value) -> bool {
    let RecordRead::Present(ack) = read_record_typed_at(root, "acknowledgement", identity) else {
        return false;
    };
    existing["event_id"]
        .as_str()
        .is_some_and(|id| ack["target"] == existing["target"] && ack["activity_event_id"] == id)
}

pub(crate) fn has_note(activity: &Value, flag: &str) -> bool {
    activity["hold_notes"]
        .as_object()
        .is_some_and(|notes| notes.values().any(|n| n[flag] == true))
}

/// A stop that neither a hold check holds nor a quiet check proved an application's.
fn stop_to_see(activity: &Value) -> bool {
    activity["type"] == "stop" && !has_note(activity, "hold") && !has_note(activity, "quiet")
}

/// Whether a quiet check proved the turn of `activity` an application's.
fn quiet_activity(activity: &Value) -> bool {
    has_note(activity, "quiet")
}

/// Unseen stop carried forward from `existing` when replaced by `source`:
/// `existing` itself if it is an untimed visible same-source stop to see, or
/// its already-carried `unseen_stop` while neither is cleared or acknowledged.
fn unseen_stop_under(
    root: &Path,
    identity: &RecordIdentity,
    existing: &Value,
    source: &Value,
    visible: bool,
    clear: Option<&Value>,
) -> Option<Value> {
    if visible
        && stop_to_see(existing)
        && existing["source"] == *source
        && existing.get("ttl_ms").is_none()
    {
        let mut stop = json!({});
        for field in [
            "event_id",
            "source",
            "observed_mono_ns",
            "written_at_unix_ns",
            "frame",
            "label",
        ] {
            if let Some(value) = existing.get(field) {
                stop[field] = value.clone();
            }
        }
        return Some(stop);
    }
    let stop = existing.get("unseen_stop")?;
    let kept = json!({"target": existing["target"], "event_id": stop["event_id"]});
    (uncleared(existing, clear)
        && uncleared(stop, clear)
        && !acknowledged(root, identity, existing)
        && !acknowledged(root, identity, &kept))
    .then(|| stop.clone())
}

/// Whether the clear watermark `clear` covers what was observed at
/// `observation`: it was observed at or before the clear. No clear covers
/// nothing.
fn covered_by_clear(observation: &str, clear: Option<&Value>) -> bool {
    clear.is_some_and(|clear| observation <= mono_order(clear))
}

/// Whether `activity` is newer than the clear watermark `clear` of its slot.
pub(crate) fn uncleared(activity: &Value, clear: Option<&Value>) -> bool {
    !covered_by_clear(mono_order(activity), clear)
}

/// Where the activity of launch `launch_id` in the pane at `address` is
/// kept, as the launch's current binding record `current` decides: that
/// binding's slot, with the slot's clear watermark, or without a binding the
/// launch's own slot, which has none.
struct ActivitySlot {
    identity: RecordIdentity,
    target: Value,
    clear: Option<Value>,
}

fn activity_slot(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    current: Option<&Value>,
) -> Result<ActivitySlot> {
    Ok(match binding_id_of(current) {
        Some(binding_id) => {
            let identity = RecordIdentity::binding(address, launch_id, binding_id);
            ActivitySlot {
                clear: read_record_at(root, "activity_clear", &identity)?,
                identity,
                target: json!({"kind":"binding","binding_id":binding_id}),
            }
        }
        None => ActivitySlot {
            identity: RecordIdentity::launch(address, launch_id),
            target: json!({"kind":"launch"}),
            clear: None,
        },
    })
}

/// Whether the activity `existing` is still on screen at the wall time `now`:
/// newer than the clear watermark of its slot, not acknowledged by the user,
/// and inside its time limit. A wall age that cannot be read (a clock set
/// back, a stamp that does not parse) counts as inside it.
fn activity_visible(
    root: &Path,
    identity: &RecordIdentity,
    existing: Option<&Value>,
    clear: Option<&Value>,
    now: &str,
) -> bool {
    match existing {
        Some(activity) => {
            uncleared(activity, clear)
                && !acknowledged(root, identity, activity)
                && !activity["ttl_ms"].as_u64().is_some_and(|ttl_ms| {
                    elapsed_beyond(
                        now,
                        activity["written_at_unix_ns"].as_str().unwrap_or(""),
                        u128::from(ttl_ms) * 1_000_000,
                    ) == Some(true)
                })
        }
        None => clear.is_none(),
    }
}

/// What an activity does to the slot it is written in: its result, the
/// activity that stands in the slot afterwards, and the record written when
/// it takes the slot.
struct ActivityOutcome {
    result: LifecycleResult,
    standing: Option<Value>,
    written: Option<Value>,
}

/// How an accepted Agy lead event updates `prompts.json`'s `paused_mono_ns`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgyPauseChange {
    Set,
    Clear,
}

/// Evidence from a single commit, after any external checks. None of it
/// crosses a lock release or replaces the final check before delivery.
struct ActivitySelection<'binding, 'event> {
    binding: &'binding Value,
    end: Option<TurnEndHistory<'event>>,
    pause_change: Option<AgyPauseChange>,
}

struct TurnEndHistory<'a> {
    draft: &'a LifecycleObservation,
    provider: Provider,
    at: &'a str,
    root: &'a Path,
    identity: RecordIdentity,
    snapshot: Result<Option<LifecycleSnapshot>>,
    prompts: OnceCell<PromptRecordRead>,
}

impl<'a> TurnEndHistory<'a> {
    fn read(
        resolved: &'a ResolvedLaunch,
        binding_id: &str,
        event: &'a ProviderEvent,
        at: &'a str,
    ) -> Option<Self> {
        let provider = event.provider?;
        let draft = event
            .observation
            .as_ref()
            .filter(|draft| draft.ends_turn(provider))?;
        let identity = resolved.binding(binding_id);
        Some(Self {
            draft,
            provider,
            at,
            root: &resolved.root,
            snapshot: read_snapshot(&resolved.root, &identity),
            identity,
            prompts: OnceCell::new(),
        })
    }

    // With no snapshot, a clear cannot be a replay. It must check the
    // native records before waiting for the prompt record.
    fn prompts(&self) -> &PromptRecordRead {
        self.prompts
            .get_or_init(|| read_prompts(self.root, &self.identity))
    }

    /// An activity can show a continuation without a new observation.
    fn repeats(&self, activity: Option<&Value>, clear: Option<&Value>) -> bool {
        readable(&self.snapshot).is_some_and(|s| {
            s.repeats_turn_end(
                self.draft,
                self.at,
                latest_in(self.prompts()),
                agy_active_order(s.provider, activity, clear),
            )
        })
    }

    fn superseded_by(&self, activity: Option<&Value>) -> bool {
        // Thinking can keep its old stamp. A later prompt can also live solely
        // in the prompt record when it was typed during the same turn.
        let later = |order: &str| order > self.at;
        let snapshot = readable(&self.snapshot);
        activity
            .and_then(|a| a["observed_mono_ns"].as_str())
            .is_some_and(later)
            || latest_in(self.prompts()).is_some_and(|p| later(&p.observed_mono_ns))
            || snapshot.is_some_and(|s| s.lead_observations().any(|o| later(&o.observed_mono_ns)))
            || agy_stop_superseded_by_ownership(
                self.provider,
                self.draft,
                snapshot,
                self.snapshot.is_err(),
                self.prompts(),
            )
    }
}

fn replayed_end(record: Option<&Value>) -> CommitPlan<Mutation> {
    Mutation::plan(LifecycleResult::from_record(Disposition::Skipped, record))
}

fn child_cleanup_transition<'a>(
    event: &'a ProviderEvent,
    order: &'a str,
) -> Option<ChildTransition<'a>> {
    if let Some(in_flight) = event.in_flight_task_ids.as_deref() {
        Some(ChildTransition::Reconcile { order, in_flight })
    } else if !event.stopped_child_ids.is_empty() {
        Some(ChildTransition::StopIds {
            agent_ids: &event.stopped_child_ids,
            order,
        })
    } else {
        None
    }
}

fn turn_end_superseded() -> LifecycleResult {
    LifecycleResult::binding_conflict(
        Disposition::Ignored,
        "turn end was superseded by newer native state",
    )
}

/// The latest of `items` in observation order: the stamp, then the id.
fn latest<'a>(
    items: impl Iterator<Item = &'a LifecycleObservation>,
) -> Option<&'a LifecycleObservation> {
    items.max_by_key(|item| (&item.observed_mono_ns, &item.observation_id))
}

/// One past the latest of the monotonic `stamps`.
fn just_after<'a>(stamps: impl Iterator<Item = &'a str>) -> Option<String> {
    let stamp = stamps.max()?.parse::<u128>().ok()?.checked_add(1)?;
    Some(format!("{stamp:020}"))
}

/// Ordering every activity writer applies: visible equal semantic content
/// replays (renewing `ttl_ms` if timed); `held` or older observations lose;
/// equal stamps with different content conflict; observations covered by
/// `clear` are ignored.
fn plan_activity(
    existing: Option<Value>,
    clear: Option<&Value>,
    visible: bool,
    held: bool,
    base: &Value,
    observation: &str,
    written_at: &str,
) -> ActivityOutcome {
    let kept = |result, standing| ActivityOutcome {
        result,
        standing,
        written: None,
    };
    if let Some(record) = &existing {
        if visible && semantic_activity(record.clone()) == *base {
            let mut result = LifecycleResult::from_record(Disposition::Skipped, Some(record));
            if record.get("ttl_ms").is_none() {
                return kept(result, existing);
            }
            let mut renewed = record.clone();
            renewed["written_at_unix_ns"] = json!(written_at);
            result.disposition = Disposition::Renewed;
            return ActivityOutcome {
                result,
                standing: Some(renewed.clone()),
                written: Some(renewed),
            };
        }
        let cmp = observation.cmp(mono_order(record));
        if held || cmp == Ordering::Less {
            return kept(LifecycleResult::new(Disposition::Ignored), existing);
        }
        if cmp == Ordering::Equal {
            return kept(
                LifecycleResult::diagnosed(
                    Disposition::Conflict,
                    DiagnosticCode::RecordInvalid,
                    "equal activity order has different content",
                ),
                existing,
            );
        }
    }
    if covered_by_clear(observation, clear) {
        return kept(
            LifecycleResult::binding_conflict(
                Disposition::Ignored,
                "activity observation is covered by activity clear",
            ),
            existing,
        );
    }
    let event_id = Uuid::new_v4().to_string();
    let mut record = base.clone();
    record["event_id"] = json!(event_id);
    record["observed_mono_ns"] = json!(observation);
    record["written_at_unix_ns"] = json!(written_at);
    ActivityOutcome {
        result: LifecycleResult::applied(event_id),
        standing: Some(record.clone()),
        written: Some(record),
    }
}

/// Makes `diagnostic` the one a hook reports, with the one in `slot` kept beneath
/// it: a hook reports one diagnostic, and none it replaces is dropped.
fn report_instead(slot: &mut Option<Diagnostic>, diagnostic: Diagnostic) {
    *slot = Some(reported_instead(slot.take(), diagnostic));
}

/// `diagnostic`, carrying `replaced` at the end of its `replaced` chain.
fn reported_instead(replaced: Option<Diagnostic>, mut diagnostic: Diagnostic) -> Diagnostic {
    if let Some(replaced) = replaced
        && let Ok(value) = serde_json::to_value(&replaced)
    {
        match diagnostic.context.get_mut("replaced") {
            None => diagnostic.set("replaced", value),
            Some(mut last) => {
                while last.pointer("/context/replaced").is_some() {
                    #[expect(
                        clippy::expect_used,
                        reason = "the `while` condition resolved this same path on `last`"
                    )]
                    let next = last
                        .pointer_mut("/context/replaced")
                        .expect("the pointer was just found");
                    last = next;
                }
                if let Some(context) = last.get_mut("context").and_then(Value::as_object_mut) {
                    context.insert("replaced".to_owned(), value);
                }
            }
        }
    }
    diagnostic
}

// Called inside the selected launch's lock after `ResolvedLaunch::lapsed`
// passed. Rich rejection preserves valid native mutations; sidecars land last
// unless a recovery guard must precede a write that could evict its evidence.
fn append_observation(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
    selected: Option<ActivitySelection<'_, '_>>,
    mut plan: CommitPlan<Mutation>,
) -> CommitPlan<Mutation> {
    let native_accepted = accepted(&plan.result.result);
    if let Some(evidence) = &resolved.evidence {
        evidence.borrow_mut().planned_native = Some(native_accepted);
    }
    let (mut moved_aside, mut prompts_problem, mut prompts_replacement) = (None, None, None);
    let (mut prompt_record_alone, mut prompts_before_lifecycle) = (false, false);
    let pause_change = selected.as_ref().and_then(|s| s.pause_change).or_else(|| {
        (event.provider == Some(Provider::Agy)
            && native_accepted
            && event
                .observation
                .as_ref()
                .is_some_and(|d| d.ends_turn(Provider::Agy)))
        .then_some(AgyPauseChange::Clear)
    });
    let prepared = (|| -> Result<Option<PreparedRecordWrite>> {
        if let Some(diagnostic) = &event.observation_diagnostic {
            return Err(AttentionError {
                diagnostic: diagnostic.clone(),
                exit_code: 3,
            });
        }
        let Some(draft) = &event.observation else {
            if event.provider == Some(Provider::Agy)
                && (native_accepted || pause_change == Some(AgyPauseChange::Clear))
                && (event.continues_turn || pause_change.is_some())
                && let Ok(binding_id) = event_binding_id(event, &resolved.launch_id)
            {
                let identity = resolved.binding(&binding_id);
                let prompt_read = read_prompts(&resolved.root, &identity);
                let mut recovery = (event.continues_turn && native_accepted)
                    .then(|| lifecycle_snapshot(&resolved.root, &identity))
                    .flatten()
                    .and_then(|snapshot| AgyTurnState::pending_for(&snapshot, &prompt_read));
                let apply_pause = match pause_change {
                    Some(AgyPauseChange::Set) => readable(&prompt_read)
                        .and_then(|p| p.paused_mono_ns.as_deref())
                        .is_none_or(|prev| prev < observation),
                    Some(AgyPauseChange::Clear) => readable(&prompt_read)
                        .and_then(|p| p.paused_mono_ns.as_deref())
                        .is_some_and(|prev| observation > prev),
                    None => false,
                };
                if apply_pause && let Some(change) = pause_change {
                    recovery.get_or_insert_default().pause_change =
                        Some((change, observation.to_owned()));
                }
                if let Some(recovery) = recovery {
                    (prompts_replacement, prompts_problem) =
                        recovery.prepare(resolved, &binding_id, prompt_read, false)?;
                }
            }
            return Ok(None);
        };
        let binding_id = event_binding_id(event, &resolved.launch_id)?;
        let matches_binding = match &selected {
            Some(s) => binding_id_of(Some(s.binding)) == Some(binding_id.as_str()),
            None => {
                binding_id_of(resolved.selected_binding()?.as_ref()) == Some(binding_id.as_str())
            }
        };
        if !matches_binding {
            return Err(claim_stale("lifecycle binding changed"));
        }
        let identity = resolved.binding(&binding_id);
        // Lead and children keep separate snapshots so child traffic cannot evict lead evidence.
        let kind = match draft.actor {
            Actor::Lead => "lifecycle_snapshot",
            Actor::Child { .. } => "child_lifecycle_snapshot",
        };
        let path = identity.path(&resolved.root, kind)?;
        let provider = event_provider(event)?;
        let (prior, prompts) = match selected.and_then(|s| s.end) {
            Some(end) => (
                end.snapshot
                    .ok()
                    .flatten()
                    .filter(|s| s.provider == provider && s.kind == kind),
                end.prompts.into_inner(),
            ),
            None => (None, None),
        };
        let (snapshot, snapshot_was_lost) = match prior {
            Some(prior) => (prior, false),
            None => match read_or_move_aside_lifecycle(&path, kind, &identity, provider)? {
                Replacing::Present(snapshot) => (snapshot, false),
                found @ (Replacing::Missing | Replacing::MovedAside) => {
                    let mut pools = ObservationPools::default();
                    if matches!(found, Replacing::MovedAside) {
                        moved_aside = Some(kind);
                        // Floor both pools just below this observation so readers
                        // see prior evidence as evicted rather than absent.
                        let floor = observation
                            .parse::<u128>()
                            .ok()
                            .and_then(|o| o.checked_sub(1))
                            .map(|o| format!("{o:020}"));
                        pools.requests.retention_floor_mono_ns.clone_from(&floor);
                        pools.general.retention_floor_mono_ns = floor;
                    }
                    (
                        LifecycleSnapshot {
                            kind: kind.to_owned(),
                            schema: manifest()?.record_schema,
                            address: resolved.address.clone(),
                            launch_id: resolved.launch_id.clone(),
                            binding_id: binding_id.clone(),
                            provider,
                            snapshot_id: Uuid::new_v4().to_string(),
                            written_at_unix_ns: written_at.to_owned(),
                            pools,
                        },
                        true,
                    )
                }
            },
        };
        let mut candidate = draft.clone();
        candidate.observed_mono_ns = observation.to_owned();
        candidate.written_at_unix_ns = written_at.to_owned();
        let ends_turn = candidate.ends_turn(provider);
        let pending_end = ends_turn.then(|| {
            let checks = resolved
                .evidence
                .as_ref()
                .map_or_else(Vec::new, |c| c.borrow().hold_checks.clone());
            TurnEnd {
                status: if native_accepted {
                    TurnEndStatus::Recorded
                } else {
                    TurnEndStatus::Superseded
                },
                held: Some(
                    native_accepted
                        && checks
                            .iter()
                            .any(|c| c.note.as_ref().is_some_and(|n| n.holds())),
                ),
                hold_checks: checks,
            }
        });
        candidate.turn_end = pending_end.clone();
        let lead_prompt = candidate
            .is_lead_prompt()
            .then(|| PromptReference::of_for(provider, &candidate));
        if let Some(prompt) = &lead_prompt {
            (prompts_replacement, prompts_problem) =
                prepare_prompts(resolved, &binding_id, None, |prompts, limit| {
                    prompts.record_prompt(prompt)
                        | prompts.record_answers(prompt, &event.answered_questions, limit)
                })
                .unwrap_or_else(|error| (None, Some(error.diagnostic)));
        }
        let prompt_read =
            if ends_turn || (provider == Provider::Agy && prompts_replacement.is_none()) {
                prompts.unwrap_or_else(|| read_prompts(&resolved.root, &identity))
            } else {
                Ok(None)
            };
        let recorded_prompt = latest_in(&prompt_read);
        let agy_snapshot_lost = provider == Provider::Agy
            && draft.actor == Actor::Lead
            && lead_prompt.is_none()
            && snapshot_was_lost
            && recorded_prompt.is_some_and(|p| p.observed_mono_ns.as_str() < observation);
        let (pre_reduce_recovery, matches_current_turn) = if provider == Provider::Agy
            && let Some(state) =
                AgyTurnState::inspect(Some(&snapshot), snapshot_was_lost, &prompt_read)
        {
            (
                prompts_replacement
                    .is_none()
                    .then(|| state.pending_recovery())
                    .flatten(),
                ends_turn
                    && matches!(
                        state.stop_ownership(draft),
                        AgyStopOwnership::Current | AgyStopOwnership::Anonymous
                    ),
            )
        } else {
            (None, false)
        };
        let needs_pause_clear = pause_change == Some(AgyPauseChange::Clear)
            && prompts_replacement.is_none()
            && readable(&prompt_read)
                .and_then(|p| p.paused_mono_ns.as_deref())
                .is_some_and(|prev| observation > prev);
        let continued_at = ends_turn
            .then(|| agy_continued_at(&resolved.root, &identity, provider))
            .flatten();
        let Some(snapshot) =
            snapshot.with_observation(candidate, recorded_prompt, continued_at.as_deref())?
        else {
            if let Some(evidence) = &resolved.evidence {
                let key = draft.storage_key_parts();
                let stored = snapshot
                    .pools
                    .general
                    .observations
                    .iter()
                    .find(|item| item.storage_key_parts() == key);
                let mut evidence = evidence.borrow_mut();
                match stored {
                    Some(stored) if stored.ends_turn(provider) => evidence.confirm_stored(stored),
                    Some(stored) if stored.is_lead_prompt() && prompts_replacement.is_some() => {
                        evidence.stage_pending(draft, None, false);
                        prompt_record_alone = true;
                    }
                    _ => evidence.persistence.lifecycle = Persistence::Rejected,
                }
            }
            let mut recovery = pre_reduce_recovery;
            if needs_pause_clear && native_accepted {
                recovery.get_or_insert_default().pause_change =
                    Some((AgyPauseChange::Clear, observation.to_owned()));
            }
            if recovery.is_some() || agy_snapshot_lost {
                (prompts_replacement, prompts_problem) = recovery
                    .unwrap_or_default()
                    .prepare(resolved, &binding_id, prompt_read, agy_snapshot_lost)
                    .unwrap_or_else(|error| (None, Some(error.diagnostic)));
            }
            return Ok(None);
        };
        // Check semantics before guard recovery and wire/shape after it.
        snapshot.validate_semantics()?;
        let inserted = if draft.body.pool() == "requests" {
            &snapshot.pools.requests.observations
        } else {
            &snapshot.pools.general.observations
        }
        .iter()
        .find(|item| item.observation_id == draft.observation_id)
        .ok_or_else(|| AttentionError::invalid_record("inserted lifecycle observation missing"))?;
        let prepared = PreparedRecordWrite::new_lifecycle_validated(path, &snapshot, inserted);
        let fresh_current_turn_end = native_accepted && matches_current_turn;
        let has_guard_repair = pre_reduce_recovery.is_some();
        let mut recovery = pre_reduce_recovery;
        let fresh_ordinal = if fresh_current_turn_end
            && let (
                ObservationBody::ResponseFinished {
                    execution_num: Some(num),
                    ..
                },
                Some(tid),
            ) = (&draft.body, draft.turn_id())
        {
            recovery
                .get_or_insert_default()
                .merge_fresh_end(tid, *num, &snapshot);
            true
        } else {
            false
        };
        if needs_pause_clear {
            recovery.get_or_insert_default().pause_change =
                Some((AgyPauseChange::Clear, observation.to_owned()));
        }
        if recovery.is_some() || agy_snapshot_lost {
            // A fresh Stop must land before its ordinal; repairing an earlier
            // Stop saves the guard before this write can evict it.
            (prompts_replacement, prompts_problem) = recovery.unwrap_or_default().prepare(
                resolved,
                &binding_id,
                prompt_read,
                agy_snapshot_lost,
            )?;
            prompts_before_lifecycle = !fresh_ordinal
                && (has_guard_repair || agy_snapshot_lost)
                && prompts_replacement.is_some();
        }
        if let Some(evidence) = &resolved.evidence {
            evidence
                .borrow_mut()
                .stage_pending(draft, pending_end, fresh_current_turn_end);
        }
        prepared.map(Some)
    })();
    for diag in moved_aside
        .map(started_again_diagnostic)
        .into_iter()
        .chain(prompts_problem)
    {
        report_instead(&mut plan.result.result.diagnostic, diag);
    }
    match prepared {
        Ok(replacement) => {
            plan.result.lifecycle_replacement = replacement;
            plan.result.prompts_replacement = prompts_replacement;
            plan.result.prompt_record_alone = prompt_record_alone;
            plan.result.prompts_before_lifecycle = prompts_before_lifecycle;
        }
        Err(error) => {
            if let Some(evidence) = &resolved.evidence {
                evidence.borrow_mut().persistence.lifecycle = Persistence::Rejected;
            }
            plan.result.result.disposition = Disposition::Partial;
            report_instead(&mut plan.result.result.diagnostic, error.diagnostic);
        }
    }
    plan
}

fn apply_observation(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    resolved.commit_live(
        None,
        "current_binding",
        &resolved.launch(),
        |_| {
            Ok(append_observation(
                resolved,
                event,
                observation,
                written_at,
                None,
                Mutation::plan(LifecycleResult::new(Disposition::Applied)),
            ))
        },
        |mutation| {
            apply_observed_outputs(
                resolved,
                &event_binding_id(event, &resolved.launch_id)?,
                mutation,
            )
        },
    )
}

/// What `waits` says of the child set of `binding_id`, counted under the
/// binding's end. A set, binding or end that cannot be read answers no, which
/// leaves the activity to its usual order and the hold check to run.
fn child_waits(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    waits: impl FnOnce(&ChildPresenceSet, Option<EndMark<'_>>) -> bool,
) -> bool {
    known_child_wait(resolved, binding_id, waits) == Some(true)
}

fn known_child_wait(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    waits: impl FnOnce(&ChildPresenceSet, Option<EndMark<'_>>) -> bool,
) -> Option<bool> {
    read_child_set(&resolved.root, &resolved.binding(binding_id), waits)
}

/// What `read` says of the child set of the binding `identity` names, counted
/// under the binding's end; the default when the binding has no set, and
/// `None` when the set, the binding or its end cannot be read.
fn read_child_set<T: Default>(
    root: &Path,
    identity: &RecordIdentity,
    read: impl FnOnce(&ChildPresenceSet, Option<EndMark<'_>>) -> T,
) -> Option<T> {
    let value = match read_record_typed_at(root, "child_presence_set", identity) {
        RecordRead::Present(value) => value,
        RecordRead::Missing => return Some(T::default()),
        RecordRead::Unavailable(_) | RecordRead::Invalid(_) | RecordRead::Unsupported(_) => {
            return None;
        }
    };
    let Ok(set) = ChildPresenceSet::deserialize(&value) else {
        return None;
    };
    let (Ok(Some(binding)), Ok(end)) = (
        read_record_at(root, "binding", identity),
        read_record_at(root, "binding_end", identity),
    ) else {
        return None;
    };
    if binding["provider"].as_str() != Some(set.provider.as_str()) {
        return None;
    }
    Some(read(&set, EndMark::of(end.as_ref(), &binding)))
}

/// The agent ids of the sub-agents the child set of `binding_id` counts now,
/// read without locks, for a turn follower to look in on; `None` when the set
/// cannot be read.
pub(crate) fn counted_child_ids(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
) -> Option<Vec<String>> {
    let identity = RecordIdentity::binding(address, launch_id, binding_id);
    read_child_set(root, &identity, |set, end| {
        set.counted(end)
            .iter()
            .map(|child| child.agent_id.clone())
            .collect()
    })
}

/// A record of the binding's that a hook is about to replace, as it found it.
enum Replacing<T = Value> {
    Present(T),
    Missing,
    /// The record was invalid and is now under a write-leftover name, so the
    /// hook starts a new one.
    MovedAside,
}

fn move_aside_path(path: &Path, kind: &str) -> Result<()> {
    // A rename moves the file as it stands, a symlink included, without reading it.
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("record");
    let aside = path.with_file_name(format!(".{name}.invalid.{}", Uuid::new_v4()));
    std::fs::rename(path, aside).map_err(|_| {
        AttentionError::probe_unavailable(format!(
            "invalid {} could not be moved aside",
            kind.replace('_', " ")
        ))
    })
}

fn read_or_move_aside_lifecycle(
    path: &Path,
    kind: &str,
    identity: &RecordIdentity,
    provider: Provider,
) -> Result<Replacing<LifecycleSnapshot>> {
    match read_lifecycle_record_typed(path, kind, identity) {
        LifecycleRead::Present(snapshot) if snapshot.provider == provider => {
            Ok(Replacing::Present(*snapshot))
        }
        LifecycleRead::Missing => Ok(Replacing::Missing),
        LifecycleRead::Present(_) | LifecycleRead::Invalid(_) => {
            move_aside_path(path, kind)?;
            Ok(Replacing::MovedAside)
        }
        LifecycleRead::Unavailable(error) | LifecycleRead::Unsupported(error) => Err(error),
    }
}

/// Reads the record of `kind` at `path` that a hook is about to replace. A
/// record this user cannot read is refused rather than overwritten, and one a
/// newer writer wrote is never overwritten. An invalid record, or one naming
/// another provider than its binding's, which both readers hold invalid, is
/// renamed to `.<file name>.invalid.<uuid>`: what it held stays on disk until
/// its binding goes, and the hook starts the record again.
fn read_or_move_aside(
    path: &Path,
    kind: &str,
    identity: &RecordIdentity,
    provider: Option<Provider>,
) -> Result<Replacing> {
    match read_record_typed(path, Some(kind), identity) {
        RecordRead::Present(value)
            if provider
                .is_none_or(|provider| value["provider"].as_str() == Some(provider.as_str())) =>
        {
            Ok(Replacing::Present(value))
        }
        RecordRead::Missing => Ok(Replacing::Missing),
        RecordRead::Present(_) | RecordRead::Invalid(_) => {
            move_aside_path(path, kind)?;
            Ok(Replacing::MovedAside)
        }
        RecordRead::Unavailable(error) | RecordRead::Unsupported(error) => Err(error),
    }
}

/// Use only a prompt record read under these same locks. When an invalid
/// file is set aside, prepare a replacement even for an empty edit.
fn prepare_prompts(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    prior: Option<LeadPrompts>,
    update: impl FnOnce(&mut LeadPrompts, usize) -> bool,
) -> Result<(Option<PreparedRecordWrite>, Option<Diagnostic>)> {
    let identity = &resolved.binding(binding_id);
    let path = identity.path(&resolved.root, "lead_prompts")?;
    let mut restarted = false;
    let protocol = manifest()?;
    let mut prompts = if let Some(prompts) = prior {
        prompts
    } else {
        let found = read_or_move_aside(&path, "lead_prompts", identity, None)?;
        restarted = matches!(found, Replacing::MovedAside);
        match found {
            Replacing::Present(v) => {
                serde_json::from_value(v).map_err(AttentionError::record_json)?
            }
            Replacing::Missing | Replacing::MovedAside => LeadPrompts::empty(
                resolved.address.clone(),
                &resolved.launch_id,
                binding_id,
                protocol.record_schema,
            ),
        }
    };
    let write = if update(&mut prompts, protocol.limits.lifecycle_pool_max_count) || restarted {
        let value = serde_json::to_value(prompts).map_err(AttentionError::record_json)?;
        Some(PreparedRecordWrite::new(path, &value)?)
    } else {
        None
    };
    Ok((
        write,
        restarted.then(|| started_again_diagnostic("prompt_record")),
    ))
}

/// What a hook reports when it moved an invalid record of `kind` aside:
/// starting again loses what that record held.
fn started_again_diagnostic(kind: &str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticCode::RecordInvalid,
        format!(
            "an invalid {} was moved aside and started again",
            kind.replace('_', " ")
        ),
    )
}

#[derive(Clone, Copy)]
struct ChildTarget<'a> {
    binding_id: &'a str,
    binding: &'a Value,
    binding_end: Option<Option<&'a Value>>,
}

/// Plans one or more changes to the binding's child set, inside the launch and
/// claim locks: uses the current binding and its end (reading `binding_end`
/// when not already loaded), reads the set, applies `transitions` to the
/// in-memory copy, and adds the replacement only when no transition conflicts
/// and the set changed (or an invalid set was moved aside). A set its readers
/// would reject as too large is refused rather than written.
fn plan_children_transitions(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    target: ChildTarget<'_>,
    written_at: &str,
    transitions: &[ChildTransition<'_>],
    replacements: &mut Vec<Replacement>,
) -> Result<LifecycleResult> {
    let identity = resolved.binding(target.binding_id);
    let kind = "child_presence_set";
    let path = identity.path(&resolved.root, kind)?;
    let loaded_end;
    let end = match target.binding_end {
        Some(end) => end,
        None => {
            loaded_end = read_record_at(&resolved.root, "binding_end", &identity)?;
            loaded_end.as_ref()
        }
    };
    let provider = event_provider(event)?;
    let found = read_or_move_aside(&path, kind, &identity, Some(provider))?;
    let started_again = matches!(found, Replacing::MovedAside);
    let mut set = match found {
        Replacing::Present(value) => ChildPresenceSet::deserialize(&value).map_err(|_| {
            AttentionError::invalid_record("child presence set could not be decoded")
        })?,
        Replacing::Missing | Replacing::MovedAside => ChildPresenceSet::empty(
            resolved.address.clone(),
            &resolved.launch_id,
            target.binding_id,
            provider,
        ),
    };
    set.schema = manifest()?.record_schema;
    let end_mark = EndMark::of(end, target.binding);
    let (mut any_changed, mut disposition, mut diagnostic) = (false, Disposition::Skipped, None);
    for (index, &transition) in transitions.iter().enumerate() {
        let reduction = set.apply(end_mark, transition);
        if index == 0
            || reduction.disposition == Disposition::Conflict
            || (reduction.changed
                && matches!(disposition, Disposition::Skipped | Disposition::Ignored))
        {
            disposition = reduction.disposition;
        }
        any_changed |= reduction.changed;
        diagnostic = reduction.diagnostic.or(diagnostic);
        if reduction.disposition == Disposition::Conflict {
            break;
        }
    }
    let mut result = LifecycleResult {
        diagnostic,
        ..LifecycleResult::new(disposition)
    };
    if started_again {
        report_instead(&mut result.diagnostic, started_again_diagnostic(kind));
    }
    if disposition != Disposition::Conflict && (any_changed || started_again) {
        set.revision = Uuid::new_v4().to_string();
        set.written_at_unix_ns = written_at.to_owned();
        let value = serde_json::to_value(&set).map_err(|_| {
            AttentionError::invalid_record("child presence set could not be encoded")
        })?;
        within_read_bound(&value)?;
        replacements.push(Replacement::always(path, value));
        if result.event_id.is_none() && accepted(&result) {
            result.event_id = Some(set.revision.clone());
        }
    }
    Ok(result)
}

struct ActivityCtx<'a, 'b> {
    resolved: &'a ResolvedLaunch<'b>,
    event: &'a ProviderEvent,
    binding_id: &'a str,
    identity: RecordIdentity,
    observation: &'a str,
    written_at: &'a str,
}

impl<'a, 'b> ActivityCtx<'a, 'b> {
    fn new(
        resolved: &'a ResolvedLaunch<'b>,
        event: &'a ProviderEvent,
        binding_id: &'a str,
        observation: &'a str,
        written_at: &'a str,
    ) -> Self {
        Self {
            identity: resolved.binding(binding_id),
            resolved,
            event,
            binding_id,
            observation,
            written_at,
        }
    }

    /// An activity and its clear both change the current binding. A refused
    /// child update makes the hook partial without retracting the native change.
    fn commit(
        &self,
        review_lock: Option<&Path>,
        decide: impl FnOnce(&mut ActivitySelection<'_, 'a>) -> Result<(CommitPlan<Mutation>, bool)>,
    ) -> Result<LifecycleResult> {
        self.resolved.commit_live(
            review_lock,
            "current_binding",
            &self.resolved.launch(),
            |pointer| {
                let current = self.resolved.read_current(pointer)?;
                let Some(binding) = current
                    .as_ref()
                    .filter(|r| r["binding_id"].as_str() == Some(self.binding_id))
                else {
                    return Ok(Mutation::stale(
                        if self.event.action == ProviderAction::Clear {
                            "clear event is not for the current binding"
                        } else {
                            "activity event is not for the current binding"
                        },
                    ));
                };
                let mut selected = ActivitySelection {
                    binding,
                    end: None,
                    pause_change: None,
                };
                let (plan, refused) = decide(&mut selected)?;
                if refused && let Some(evidence) = &self.resolved.evidence {
                    evidence.borrow_mut().native_refused = true;
                }
                let mut plan = append_observation(
                    self.resolved,
                    self.event,
                    self.observation,
                    self.written_at,
                    Some(selected),
                    plan,
                );
                if refused && accepted(&plan.result.result) {
                    plan.result.result.disposition = Disposition::Partial;
                }
                Ok(plan)
            },
            |mutation| apply_observed_outputs(self.resolved, self.binding_id, mutation),
        )
    }

    fn with_snapshot<R>(
        &self,
        end: Option<&TurnEndHistory<'_>>,
        f: impl FnOnce(&Result<Option<LifecycleSnapshot>>) -> R,
    ) -> R {
        match end {
            Some(end) => f(&end.snapshot),
            None => f(&read_snapshot(&self.resolved.root, &self.identity)),
        }
    }

    /// Checks ran without native locks; discard notes whose evidence moved or
    /// when a Stop waits on a child.
    fn recheck_hold_notes(&self, end: Option<&TurnEndHistory<'_>>) {
        let Some(cell) = &self.resolved.evidence else {
            return;
        };
        let mut evidence = cell.borrow_mut();
        let quiet_note = evidence
            .hold_checks
            .iter()
            .any(|c| c.note.as_ref().is_some_and(|n| !n.holds()));
        let unchanged = quiet_note
            && evidence.quiet_snapshot.as_ref().is_some_and(|expected| {
                self.with_snapshot(end, |history| {
                    history
                        .as_ref()
                        .is_ok_and(|f| f.as_ref().map(|s| &s.snapshot_id) == expected.as_ref())
                })
            });
        let waiting = self.event.source_event == "Stop"
            && known_child_wait(self.resolved, self.binding_id, |set, end| {
                set.waits_through_stop(
                    end,
                    self.observation,
                    self.event.in_flight_task_ids.as_deref(),
                )
            }) != Some(false);
        for check in &mut evidence.hold_checks {
            if check
                .note
                .as_ref()
                .is_some_and(|n| waiting || (!n.holds() && !unchanged))
            {
                check.note = None;
                check.stage = Stage::EvidenceChanged;
            }
        }
    }

    /// Carry unanswered quiet notes across lead `PreToolUse` thinking or Agy
    /// intra-turn continuations/wakeups over uncleared same-source thinking or quiet stops.
    fn merge_quiet_notes(
        &self,
        existing: Option<&Value>,
        clear: Option<&Value>,
        visible: bool,
        base: &mut Value,
    ) {
        if self.event.agent_id.is_some() || base["type"] != "thinking" {
            return;
        }
        let Some(notes) = existing
            .filter(|a| {
                if self.event.source_event == "PreToolUse" {
                    visible && a["type"] == "thinking"
                } else {
                    self.event.continues_turn
                        && a["source"] == base["source"]
                        && uncleared(a, clear)
                        && ((visible && a["type"] == "thinking")
                            || (a["type"] == "stop" && quiet_activity(a)))
                }
            })
            .and_then(|a| a["hold_notes"].as_object())
        else {
            return;
        };
        let answered = |name: &str| {
            self.resolved.evidence.as_ref().is_some_and(|e| {
                e.borrow()
                    .hold_checks
                    .iter()
                    .any(|c| c.name == name && c.stage == Stage::Completed)
            })
        };
        for (name, note) in notes {
            if !answered(name) && note["quiet"] == true {
                base["hold_notes"][name] = note.clone();
            }
        }
    }

    fn replaces_claude_permission(
        &self,
        activity: &Value,
        end: Option<&TurnEndHistory<'_>>,
    ) -> bool {
        let incoming = self.event.observation.as_ref();
        if activity["type"] != "notify"
            || activity["source"] != "claude"
            || activity["observed_mono_ns"]
                .as_str()
                .is_none_or(|at| at >= self.observation)
            || matches!(
                incoming.map(|o| &o.body),
                Some(ObservationBody::Notice {
                    subtype: NoticeSubtype::PermissionPrompt
                })
            )
        {
            return false;
        }
        let supersedes = self.with_snapshot(end, |history| match history {
            Ok(Some(snapshot)) => claude_permission_id(snapshot, activity)
                .is_some_and(|id| incoming.is_none_or(|o| o.observation_id != id)),
            Ok(None) => false,
            Err(_) => true,
        });
        supersedes && !notify_held_by_child(self.resolved, self.binding_id, activity, None)
    }

    /// Keep `unseen_stop` under a quiet turn, or temporarily under an asked lead
    /// prompt until its first `PreToolUse` check answers unclaimed (Claude Code 2.1.331).
    fn update_unseen_stop(
        &self,
        disposition: Disposition,
        unseen: Option<Value>,
        activity: Option<Value>,
        written: Option<Value>,
    ) -> (Option<Value>, Option<Value>) {
        let (asked, unclaimed) = self
            .resolved
            .evidence
            .as_ref()
            .filter(|_| self.event.agent_id.is_none())
            .map_or((false, false), |ev| {
                let cs = &ev.borrow().hold_checks;
                (
                    !cs.is_empty(),
                    cs.iter().any(|c| c.stage == Stage::Completed)
                        && !cs.iter().any(|c| {
                            c.stage == Stage::EvidenceChanged
                                || c.note.as_ref().is_some_and(|n| !n.holds())
                        }),
                )
            });
        match (unseen, written) {
            (Some(stop), Some(mut rec))
                if disposition == Disposition::Applied
                    && (quiet_activity(&rec)
                        || (asked && self.event.is_lead_prompt && rec["type"] == "thinking")
                        || (self.event.agy_nonterminal_stop.is_some()
                            && rec["type"] == "thinking")) =>
            {
                rec["unseen_stop"] = stop;
                (Some(rec.clone()), Some(rec))
            }
            (_, None)
                if disposition == Disposition::Skipped
                    && unclaimed
                    && self.event.source_event == "PreToolUse"
                    && activity
                        .as_ref()
                        .is_some_and(|s| s.get("unseen_stop").is_some() && !quiet_activity(s)) =>
            {
                let mut rec = activity.unwrap_or_default();
                if let Some(obj) = rec.as_object_mut() {
                    obj.remove("unseen_stop");
                }
                (Some(rec.clone()), Some(rec))
            }
            (_, written) => (activity, written),
        }
    }

    fn check_agy_nonterminal_stop(
        &self,
        nonterminal: &AgyNonterminalStop,
        existing: Option<&Value>,
        clear: Option<&Value>,
        binding: &Value,
        loaded_end: &mut Option<Option<Value>>,
    ) -> Result<AgyNonterminalDecision> {
        let (root, id) = (&self.resolved.root, &self.identity);
        let later = |order: &str| order > self.observation;
        if existing
            .and_then(|a| a["observed_mono_ns"].as_str())
            .is_some_and(later)
            || covered_by_clear(self.observation, clear)
        {
            return Ok(AgyNonterminalDecision::Superseded);
        }
        let end = read_record_at(root, "binding_end", id)?;
        let ended = end.as_ref().is_some_and(|e| ends_binding(e, binding));
        *loaded_end = Some(end);
        if ended {
            return Ok(AgyNonterminalDecision::Superseded);
        }
        let snapshot = read_snapshot(root, id);
        let prompts = read_prompts(root, id);
        if latest_in(&prompts).is_some_and(|p| later(&p.observed_mono_ns))
            || readable(&snapshot)
                .is_some_and(|s| s.lead_observations().any(|o| later(&o.observed_mono_ns)))
        {
            return Ok(AgyNonterminalDecision::Superseded);
        }
        let Some(state) = AgyTurnState::inspect(readable(&snapshot), snapshot.is_err(), &prompts)
        else {
            return Ok(AgyNonterminalDecision::Superseded);
        };
        let Some(effective) = &state.effective else {
            return Ok(AgyNonterminalDecision::Superseded);
        };
        if effective.execution_history_lost
            || !matches!(
                state.response_ownership(
                    nonterminal.execution_id.as_deref(),
                    nonterminal.execution_num,
                    true,
                ),
                AgyStopOwnership::Current | AgyStopOwnership::Anonymous
            )
        {
            return Ok(AgyNonterminalDecision::Superseded);
        }
        let Some(usable_snapshot) = state.usable_snapshot else {
            return Ok(AgyNonterminalDecision::Superseded);
        };
        let Some(standing) = existing.filter(|a| {
            a["source"] == "agy"
                && uncleared(a, clear)
                && matches!(a["type"].as_str(), Some("thinking" | "notify"))
        }) else {
            return Ok(AgyNonterminalDecision::Superseded);
        };
        if let Some(last_end) = latest(
            usable_snapshot
                .lead_observations()
                .filter(|item| ends_agy_invocation(item)),
        ) {
            let standing_order = mono_order(standing);
            if standing_order <= last_end.observed_mono_ns.as_str()
                || self.observation <= last_end.observed_mono_ns.as_str()
                || (last_end.observed_mono_ns.as_str() > effective.prompt.observed_mono_ns.as_str()
                    && !matches!(last_end.body, ObservationBody::ResponseFinished { .. }))
            {
                return Ok(AgyNonterminalDecision::Superseded);
            }
        }
        if standing["type"] == "notify" {
            let already_paused = readable(&prompts)
                .and_then(|p| p.paused_mono_ns.as_deref())
                .is_some_and(|prev| prev >= self.observation);
            return Ok(AgyNonterminalDecision::KeepNotify { already_paused });
        }
        Ok(AgyNonterminalDecision::Apply)
    }

    fn decide(
        &self,
        selected: &mut ActivitySelection<'_, 'a>,
        activity_path: &Path,
        parent_stop: bool,
    ) -> Result<(CommitPlan<Mutation>, bool)> {
        let (root, id) = (&self.resolved.root, &self.identity);
        let existing = read_record(activity_path, Some("activity"), id)?;
        let clear = read_record_at(root, "activity_clear", id)?;
        let visible =
            activity_visible(root, id, existing.as_ref(), clear.as_ref(), self.written_at);
        // A native read error must return before waiting for history.
        selected.end =
            TurnEndHistory::read(self.resolved, self.binding_id, self.event, self.observation);
        if selected
            .end
            .as_ref()
            .is_some_and(|h| h.repeats(existing.as_ref(), clear.as_ref()))
        {
            return Ok((replayed_end(existing.as_ref()), false));
        }
        self.recheck_hold_notes(selected.end.as_ref());
        let mut base = activity_base(self.resolved, self.event, self.binding_id)?;
        if self.event.provider == Some(Provider::Agy)
            && self.event.agent_id.is_none()
            && self.event.source_event == "PostToolUse"
            && base["type"] == "thinking"
            && readable(&read_prompts(root, id)).is_some_and(|p| p.paused_mono_ns.is_some())
        {
            base["label"] = json!(AGY_PAUSED_LABEL);
        }
        self.merge_quiet_notes(existing.as_ref(), clear.as_ref(), visible, &mut base);
        let child_cleanup = child_cleanup_transition(self.event, self.observation);
        let held = self.event.agent_id.is_none()
            && base["type"] == "thinking"
            && !self.event.is_lead_prompt
            && visible
            && existing.as_ref().is_some_and(|a| {
                notify_held_by_child(self.resolved, self.binding_id, a, child_cleanup)
            });
        let existing_order = existing.as_ref().map(|a| mono_order(a).to_owned());
        let unseen = existing
            .as_ref()
            .and_then(|a| unseen_stop_under(root, id, a, &base["source"], visible, clear.as_ref()));
        let mut loaded_end: Option<Option<Value>> = None;
        let ActivityOutcome {
            mut result,
            standing: activity,
            written,
        } = if let Some(nonterminal) = &self.event.agy_nonterminal_stop {
            match self.check_agy_nonterminal_stop(
                nonterminal,
                existing.as_ref(),
                clear.as_ref(),
                selected.binding,
                &mut loaded_end,
            )? {
                AgyNonterminalDecision::Superseded => ActivityOutcome {
                    result: LifecycleResult::binding_conflict(
                        Disposition::Ignored,
                        "nonterminal stop was superseded by newer or ended turn state",
                    ),
                    standing: existing,
                    written: None,
                },
                AgyNonterminalDecision::KeepNotify { already_paused } => {
                    let result = if nonterminal.pause && !already_paused {
                        selected.pause_change = Some(AgyPauseChange::Set);
                        LifecycleResult::new(Disposition::Applied)
                    } else {
                        LifecycleResult::from_record(Disposition::Skipped, existing.as_ref())
                    };
                    ActivityOutcome {
                        result,
                        standing: existing,
                        written: None,
                    }
                }
                AgyNonterminalDecision::Apply => {
                    let outcome = plan_activity(
                        existing,
                        clear.as_ref(),
                        visible,
                        held,
                        &base,
                        self.observation,
                        self.written_at,
                    );
                    if accepted(&outcome.result) {
                        selected.pause_change = Some(if nonterminal.pause {
                            AgyPauseChange::Set
                        } else {
                            AgyPauseChange::Clear
                        });
                    }
                    outcome
                }
            }
        } else if let Some(history) = &selected.end
            && (history.superseded_by(existing.as_ref())
                || covered_by_clear(self.observation, clear.as_ref())
                || {
                    let end = read_record_at(root, "binding_end", id)?;
                    let ended = end
                        .as_ref()
                        .is_some_and(|e| ends_binding(e, selected.binding));
                    loaded_end = Some(end);
                    ended
                })
        {
            ActivityOutcome {
                result: turn_end_superseded(),
                standing: existing,
                written: None,
            }
        } else {
            let replaces_permission = visible
                && self.event.provider == Some(Provider::Claude)
                && base["type"] == "notify"
                && existing
                    .as_ref()
                    .is_some_and(|a| self.replaces_claude_permission(a, selected.end.as_ref()));
            let outcome = plan_activity(
                existing,
                clear.as_ref(),
                visible && !replaces_permission,
                held,
                &base,
                self.observation,
                self.written_at,
            );
            if self.event.provider == Some(Provider::Agy) && self.event.agent_id.is_none() {
                let held_by_child = held
                    && !covered_by_clear(self.observation, clear.as_ref())
                    && existing_order
                        .as_deref()
                        .is_none_or(|o| self.observation > o);
                if (matches!(
                    self.event.source_event.as_str(),
                    "PreInvocation" | "PreToolUse"
                ) && (accepted(&outcome.result) || held_by_child))
                    || (selected.end.is_some() && accepted(&outcome.result))
                {
                    selected.pause_change = Some(AgyPauseChange::Clear);
                }
            }
            outcome
        };
        let (activity, written) =
            self.update_unseen_stop(result.disposition, unseen, activity, written);
        let mut replacements: Vec<_> = written
            .map(|record| Replacement::always(activity_path.to_owned(), record))
            .into_iter()
            .collect();
        let target = ChildTarget {
            binding_id: self.binding_id,
            binding: selected.binding,
            binding_end: loaded_end.as_ref().map(Option::as_ref),
        };
        let mut children_report = Ok(None);
        let mut plan_child = |transition| {
            children_report = plan_children_beside_activity(
                self.resolved,
                self.event,
                target,
                self.written_at,
                transition,
                &mut replacements,
            )
            .map(Some);
        };
        if let Some(agent_id) = self.event.agent_id.as_deref() {
            plan_child(ChildTransition::Permission {
                agent_id,
                agent_type: self.event.agent_type.as_deref(),
                order: self.observation,
            });
        }
        let not_rejected = !matches!(
            result.disposition,
            Disposition::Ignored | Disposition::Conflict
        );
        if parent_stop && not_rejected {
            let surviving = activity.as_ref().ok_or_else(|| {
                AttentionError::invalid_record("parent stop has no surviving activity")
            })?;
            plan_child(ChildTransition::ParentClear {
                order: mono_order(surviving),
                event_id: surviving["event_id"].as_str().unwrap_or(""),
            });
        }
        let post_tool_ignored =
            self.event.source_event == "PostToolUse" && result.disposition == Disposition::Ignored;
        if (not_rejected || post_tool_ignored)
            && let Some(transition) = child_cleanup
        {
            plan_child(transition);
        }
        let (refused, diagnostic) = match children_report {
            Ok(Some(child)) => {
                if post_tool_ignored && child.disposition == Disposition::Applied {
                    result.disposition = Disposition::Applied;
                    result.diagnostic = None;
                    result.event_id = result.event_id.or(child.event_id);
                    if let Some(evidence) = &self.resolved.evidence {
                        evidence.borrow_mut().activity_refused = true;
                    }
                }
                (false, child.diagnostic)
            }
            Ok(None) => (false, None),
            Err(diagnostic) => (true, Some(diagnostic)),
        };
        if let Some(diagnostic) = diagnostic {
            report_instead(&mut result.diagnostic, diagnostic);
        }
        Ok((Mutation::replacing(result, replacements), refused))
    }
}

fn apply_activity(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
    parent_stop: bool,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let ctx = ActivityCtx::new(resolved, event, &binding_id, observation, written_at);
    let activity_path = ctx.identity.path(&resolved.root, "activity")?;
    ctx.commit(None, |s| ctx.decide(s, &activity_path, parent_stop))
}

/// Plans a child-set change that an activity carries, adding its
/// replacement only when it applies. The activity stands whatever happens to
/// the set. What the change reports comes back beside it: `Ok` with the
/// child-set `LifecycleResult`, or `Err` when the set could not be planned or
/// the transition conflicts with it, which makes an accepted activity's hook
/// partial.
fn plan_children_beside_activity(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    target: ChildTarget<'_>,
    written_at: &str,
    transition: ChildTransition<'_>,
    replacements: &mut Vec<Replacement>,
) -> std::result::Result<LifecycleResult, Diagnostic> {
    let mut planned = Vec::new();
    match plan_children_transitions(
        resolved,
        event,
        target,
        written_at,
        &[transition],
        &mut planned,
    ) {
        Ok(child) if child.disposition == Disposition::Conflict => {
            Err(child.diagnostic.unwrap_or_else(|| {
                Diagnostic::new(
                    DiagnosticCode::RecordInvalid,
                    "child presence change conflicts with the set",
                )
            }))
        }
        Ok(child) => {
            replacements.extend(planned);
            Ok(child)
        }
        Err(error) => Err(error.diagnostic),
    }
}

fn apply_observed_outputs(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    mutation: &Mutation,
) -> Result<()> {
    apply_observed_outputs_with(resolved, binding_id, mutation, PreparedRecordWrite::apply)
}

fn apply_observed_outputs_with(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    mutation: &Mutation,
    mut replace: impl FnMut(&PreparedRecordWrite) -> Result<()>,
) -> Result<()> {
    confirm_native(resolved, binding_id, mutation);
    let mut write =
        |rep: &Option<PreparedRecordWrite>, key: &'static str, confirm: bool| -> Result<()> {
            if let Some(rep) = rep {
                replace(rep).map_err(|mut error| {
                    error.diagnostic.set(key, "unconfirmed");
                    error.diagnostic =
                        reported_instead(mutation.result.diagnostic.clone(), error.diagnostic);
                    error
                })?;
                if confirm && let Some(cell) = &resolved.evidence {
                    cell.borrow_mut().confirm_pending();
                }
            }
            Ok(())
        };
    if mutation.prompts_before_lifecycle {
        write(&mutation.prompts_replacement, "prompts_write", false)?;
        write(&mutation.lifecycle_replacement, "lifecycle_write", true)?;
    } else {
        write(&mutation.lifecycle_replacement, "lifecycle_write", true)?;
        write(
            &mutation.prompts_replacement,
            "prompts_write",
            mutation.prompt_record_alone,
        )?;
    }
    Ok(())
}

fn safe_mark_text(value: &str, field: &str, maximum: usize) -> Result<()> {
    if value.is_empty() || value.len() > maximum || !free_of_control(value) {
        return Err(AttentionError::usage(format!("{field} is invalid")));
    }
    Ok(())
}

/// The review key owns the review named "user", the user's own flag, and
/// `attention plugin` writes it, and a checked resume can carry it after
/// server loss; a producer that used the name would
/// share that file and clear or forge the user's flag.
const USER_REVIEW_OWNER: &str = "user";

fn safe_mark_source(source: &str) -> Result<()> {
    safe_mark_text(source, "source", manifest()?.limits.safe_label_max_bytes)?;
    if source == USER_REVIEW_OWNER {
        return Err(AttentionError::usage(
            "source \"user\" is reserved for the plugin's review key",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn apply_mark_activity(
    env: &BTreeMap<String, String>,
    activity_type: &str,
    source: &str,
    frame: Option<u64>,
    label: Option<&str>,
    ttl_ms: Option<u64>,
    observation: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    let protocol = manifest()?;
    if !protocol.enums.activity_types.contains(activity_type) {
        return Err(AttentionError::usage("mark state is invalid"));
    }
    safe_mark_source(source)?;
    if let Some(label) = label {
        safe_mark_text(label, "label", protocol.limits.safe_label_max_bytes)?;
    }
    if frame.is_some_and(|frame| frame > protocol.limits.frame_max) {
        return Err(AttentionError::usage("frame is out of range"));
    }
    if ttl_ms.is_some_and(|ttl| ttl == 0 || ttl > protocol.limits.ttl_ms_max) {
        return Err(AttentionError::usage("ttl_ms must be positive"));
    }
    let resolved =
        inherited_launch(env)?.ok_or_else(|| claim_stale("current launch does not match claim"))?;
    let mutation = resolved.commit_current(|pointer| {
        if resolved.lapsed_now()?.is_some() {
            return Err(claim_stale("current launch does not match claim"));
        }
        let current = resolved.read_current(pointer)?;
        let ActivitySlot {
            identity,
            target,
            clear,
        } = activity_slot(
            &resolved.root,
            &resolved.address,
            &resolved.launch_id,
            current.as_ref(),
        )?;
        let mut base = json!({
            "kind": "activity", "schema": protocol.record_schema,
            "address": resolved.address, "launch_id": resolved.launch_id,
            "target": target, "type": activity_type, "source": source,
        });
        if let Some(frame) = frame {
            base["frame"] = json!(frame);
        }
        if let Some(label) = label {
            base["label"] = json!(label);
        }
        if let Some(ttl_ms) = ttl_ms {
            base["ttl_ms"] = json!(ttl_ms);
        }
        let existing = read_record_at(&resolved.root, "activity", &identity)?;
        resolved.plan_slot_activity(
            &identity,
            existing,
            clear.as_ref(),
            &base,
            observation,
            written_at,
        )
    })?;
    Ok(mutation.result)
}

#[derive(Clone, Copy)]
enum PaneFlag<'a> {
    Review(&'a str),
    Mute,
}

#[derive(Clone, Copy)]
enum FlagChange {
    Set,
    Withdraw,
}

#[derive(Clone, Copy)]
enum PluginClaim<'a> {
    Launch(&'a str),
    Any,
    CreateUnclaimed,
}

struct FlagSlot<'a, 'b> {
    flag: PaneFlag<'a>,
    address: &'b PaneAddress,
    owner_key: Option<String>,
    identity: RecordIdentity,
    path: PathBuf,
    extra_lock: Option<PathBuf>,
}

const USER_REVIEW: PaneFlag<'static> = PaneFlag::Review(USER_REVIEW_OWNER);

impl<'a> PaneFlag<'a> {
    fn slot<'b>(self, root: &Path, address: &'b PaneAddress) -> Result<FlagSlot<'a, 'b>> {
        let (kind, owner_key, identity, extra_lock) = match self {
            Self::Review(owner_id) => {
                let key = sha256_hex(owner_id.as_bytes());
                let lock = review_lock(root, address, &key);
                (
                    "review",
                    Some(key.clone()),
                    RecordIdentity::review(address, &key),
                    Some(lock),
                )
            }
            Self::Mute => ("mute", None, RecordIdentity::pane(address), None),
        };
        Ok(FlagSlot {
            path: identity.path(root, kind)?,
            flag: self,
            address,
            owner_key,
            identity,
            extra_lock,
        })
    }

    fn commit(
        self,
        root: &Path,
        address: &PaneAddress,
        change: FlagChange,
        claim_mode: PluginClaim<'_>,
    ) -> Result<LifecycleResult> {
        let slot = self.slot(root, address)?;
        let unclaimed = matches!(claim_mode, PluginClaim::CreateUnclaimed);
        let new_store = unclaimed && !root.join("v2").exists();
        // Avoid creating a pane directory under locks when no records exist yet.
        if !unclaimed && !pane_dir(root, address).is_dir() {
            if let PluginClaim::Launch(launch_id) = claim_mode {
                require_plugin_claim(None, address, launch_id)?;
            }
            return Ok(LifecycleResult::new(Disposition::Skipped));
        }
        slot.commit_claim(root, None, PLUGIN_LOCK_TIMEOUT, |claim| {
            if let PluginClaim::Launch(launch_id) = claim_mode {
                require_plugin_claim(claim.as_ref(), address, launch_id)?;
            }
            let mut plan = slot.plan(change)?;
            if unclaimed {
                plan.private_dirs.push(reviews_dir(root, address));
                if new_store {
                    plan.replacements.push(Replacement::if_different(
                        session_index_path(root),
                        session_index_marker()?,
                    ));
                }
            }
            Ok(plan)
        })
    }
}

fn review_slot<'a, 'b>(
    root: &Path,
    address: &'b PaneAddress,
    owner_id: &'a str,
) -> Result<FlagSlot<'a, 'b>> {
    PaneFlag::Review(owner_id).slot(root, address)
}

impl FlagSlot<'_, '_> {
    fn kind(&self) -> &'static str {
        match self.flag {
            PaneFlag::Review(_) => "review",
            PaneFlag::Mute => "mute",
        }
    }

    fn new_record(&self) -> Result<(String, Value)> {
        let event_id = Uuid::new_v4().to_string();
        let mut record = json!({
            "kind": self.kind(), "schema": manifest()?.record_schema,
            "address": self.address, "event_id": event_id,
        });
        if let (PaneFlag::Review(owner_id), Some(owner_key)) = (self.flag, &self.owner_key) {
            record["owner_id"] = json!(owner_id);
            record["owner_key"] = json!(owner_key);
        }
        Ok((event_id, record))
    }

    fn plan(&self, change: FlagChange) -> Result<CommitPlan<Mutation>> {
        let existing = read_record(&self.path, Some(self.kind()), &self.identity)?;
        match change {
            FlagChange::Set => {
                let (event_id, record) = self.new_record()?;
                Ok(Mutation::replacing(
                    LifecycleResult::applied(event_id),
                    [Replacement::always(self.path.clone(), record)],
                ))
            }
            FlagChange::Withdraw => Ok(CommitPlan {
                removals: vec![self.path.clone()],
                ..Mutation::plan(LifecycleResult::new(if existing.is_some() {
                    Disposition::Applied
                } else {
                    Disposition::Skipped
                }))
            }),
        }
    }

    fn locks(&self, root: &Path, launch_id: Option<&str>) -> Vec<PathBuf> {
        let mut locks: Vec<PathBuf> = launch_id
            .map(|id| launch_lock(root, self.address, id))
            .into_iter()
            .collect();
        locks.push(claim_lock(root, self.address));
        locks.extend(self.extra_lock.clone());
        locks
    }

    fn commit_claim(
        &self,
        root: &Path,
        launch_id: Option<&str>,
        timeout: Duration,
        decide: impl FnOnce(Option<Value>) -> Result<CommitPlan<Mutation>>,
    ) -> Result<LifecycleResult> {
        let locks = self.locks(root, launch_id);
        let lock_refs: Vec<&Path> = locks.iter().map(PathBuf::as_path).collect();
        let (mutation, ()) = commit_waiting(
            root,
            &lock_refs,
            timeout,
            "claim",
            &RecordIdentity::pane(self.address),
            decide,
            |_| Ok(()),
        )?;
        Ok(mutation.result)
    }
}

fn require_inherited_claim(
    claim: Option<&Value>,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<()> {
    claim
        .is_some_and(|c| inherited_claim_matches(c, address, launch_id))
        .then_some(())
        .ok_or_else(|| claim_stale("current launch does not match claim"))
}

pub fn apply_mark_review(env: &BTreeMap<String, String>, source: &str) -> Result<LifecycleResult> {
    safe_mark_source(source)?;
    let (root, address, launch_id) = inherited(env)?;
    let review = review_slot(&root, &address, source)?;
    review.commit_claim(&root, None, LOCK_TIMEOUT, |claim| {
        require_inherited_claim(claim.as_ref(), &address, &launch_id)?;
        review.plan(FlagChange::Set)
    })
}

/// Withdraws what `source` published in the current launch: its review and its
/// activity (via an activity-clear watermark when bound, or by removing its
/// launch activity when unbound).
pub fn apply_mark_clear(
    env: &BTreeMap<String, String>,
    source: &str,
    observation: &str,
) -> Result<LifecycleResult> {
    safe_mark_source(source)?;
    let (root, address, launch_id) = inherited(env)?;
    let review = review_slot(&root, &address, source)?;
    let launch = RecordIdentity::launch(&address, &launch_id);
    review.commit_claim(&root, Some(&launch_id), LOCK_TIMEOUT, |claim| {
        require_inherited_claim(claim.as_ref(), &address, &launch_id)?;
        let withdrawn = review.plan(FlagChange::Withdraw)?;
        let pointer = read_record_at(&root, "current_binding", &launch)?;
        let current = read_current(&root, pointer, &address, &launch_id)?;
        let (mut replacements, mut removals) = (Vec::new(), withdrawn.removals);
        let cleared = match binding_id_of(current.as_ref()) {
            None => {
                let activity_path = launch.path(&root, "activity")?;
                read_record(&activity_path, Some("activity"), &launch)?
                    .filter(|a| a["source"] == source && a["target"] == json!({"kind":"launch"}))
                    .map(|_| {
                        removals.push(activity_path);
                        LifecycleResult::new(Disposition::Applied)
                    })
            }
            Some(binding_id) => {
                let identity = RecordIdentity::binding(&address, &launch_id, binding_id);
                let activity = read_record_at(&root, "activity", &identity)?;
                let clear = read_record_at(&root, "activity_clear", &identity)?;
                if activity
                    .as_ref()
                    .is_some_and(|a| a["source"] == source && uncleared(a, clear.as_ref()))
                {
                    let (result, replacement) =
                        activity_clear_plan(&root, &address, &launch_id, binding_id, observation)?;
                    replacements.extend(replacement);
                    Some(result)
                } else {
                    None
                }
            }
        };
        let mut result = cleared.unwrap_or_else(|| LifecycleResult::new(Disposition::Skipped));
        if withdrawn.result.result.disposition == Disposition::Applied
            && result.disposition == Disposition::Skipped
        {
            result.disposition = Disposition::Applied;
        }
        Ok(CommitPlan {
            replacements,
            removals,
            ..Mutation::plan(result)
        })
    })
}

/// Plugin claim check: the claim must name `launch_id`, regardless of claim mode.
fn require_plugin_claim(
    claim: Option<&Value>,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<()> {
    claim
        .is_some_and(|c| record_matches_launch(c, address, launch_id))
        .then_some(())
        .ok_or_else(|| claim_stale("the pane's claim does not name the launch the pane published"))
}

/// Sets the user's review on the pane at `address` whose published launch is `launch_id`.
pub fn set_user_review(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<LifecycleResult> {
    USER_REVIEW.commit(
        root,
        address,
        FlagChange::Set,
        PluginClaim::Launch(launch_id),
    )
}

/// Sets the user's review on an unclaimed pane, creating `reviews/` and seeding
/// the session-index marker when starting a fresh `v2/` store.
pub fn set_unclaimed_user_review(root: &Path, address: &PaneAddress) -> Result<LifecycleResult> {
    USER_REVIEW.commit(root, address, FlagChange::Set, PluginClaim::CreateUnclaimed)
}

/// Withdraws the user's review from the pane at `address` regardless of claim.
pub fn clear_user_review(root: &Path, address: &PaneAddress) -> Result<LifecycleResult> {
    USER_REVIEW.commit(root, address, FlagChange::Withdraw, PluginClaim::Any)
}

/// Mutes the pane at `address` whose published launch is `launch_id`.
pub fn set_user_mute(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<LifecycleResult> {
    PaneFlag::Mute.commit(
        root,
        address,
        FlagChange::Set,
        PluginClaim::Launch(launch_id),
    )
}

/// Unmutes the pane at `address` regardless of claim.
pub fn clear_user_mute(root: &Path, address: &PaneAddress) -> Result<LifecycleResult> {
    PaneFlag::Mute.commit(root, address, FlagChange::Withdraw, PluginClaim::Any)
}

/// Whether the pane carries the user's own review flag.
pub(crate) fn user_review(root: &Path, address: &PaneAddress) -> Result<bool> {
    let slot = review_slot(root, address, USER_REVIEW_OWNER)?;
    Ok(read_record(&slot.path, Some("review"), &slot.identity)
        .map_err(|error| crate::records::naming_record(root, &slot.path, error))?
        .is_some())
}

/// Whether the pane carries the user's mute; unreadable counts as unmuted.
pub fn user_mute_present(root: &Path, address: &PaneAddress) -> bool {
    read_record_at(root, "mute", &RecordIdentity::pane(address)).is_ok_and(|r| r.is_some())
}

/// Records that the user acknowledged `activity_event_id` while it is still
/// shown on `launch_id`, returning `ignored` otherwise.
pub fn acknowledge_activity(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    activity_event_id: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    if !pane_dir(root, address).is_dir() {
        require_plugin_claim(None, address, launch_id)?;
    }
    let (mutation, ()) = commit_waiting(
        root,
        &[
            &launch_lock(root, address, launch_id),
            &claim_lock(root, address),
        ],
        PLUGIN_LOCK_TIMEOUT,
        "current_binding",
        &RecordIdentity::launch(address, launch_id),
        |pointer| {
            require_plugin_claim(read_claim(root, address)?.as_ref(), address, launch_id)?;
            let current = read_current(root, pointer, address, launch_id)?;
            let ActivitySlot {
                identity,
                target,
                clear,
            } = activity_slot(root, address, launch_id, current.as_ref())?;
            let activity = read_record_at(root, "activity", &identity)?;
            let shown = activity.as_ref().is_some_and(|activity| {
                activity["target"] == target
                    && uncleared(activity, clear.as_ref())
                    && if activity["event_id"].as_str() == Some(activity_event_id) {
                        !has_note(activity, "hold")
                    } else {
                        activity["unseen_stop"]["event_id"].as_str() == Some(activity_event_id)
                            && uncleared(&activity["unseen_stop"], clear.as_ref())
                            && !acknowledged(root, &identity, activity)
                    }
            });
            if !shown {
                return Ok(Mutation::ignored());
            }
            let ack_path = identity.path(root, "acknowledgement")?;
            if let Some(existing) = read_record(&ack_path, Some("acknowledgement"), &identity)?
                && existing["activity_event_id"].as_str() == Some(activity_event_id)
            {
                return Ok(Mutation::plan(LifecycleResult::from_record(
                    Disposition::Skipped,
                    Some(&existing),
                )));
            }
            let event_id = Uuid::new_v4().to_string();
            let record = json!({
                "kind": "acknowledgement", "schema": manifest()?.record_schema,
                "address": address, "launch_id": launch_id, "target": target,
                "activity_event_id": activity_event_id, "event_id": event_id,
                "written_at_unix_ns": written_at,
            });
            Ok(Mutation::replacing(
                LifecycleResult::applied(event_id),
                [Replacement::always(ack_path, record)],
            ))
        },
        |_| Ok(()),
    )?;
    Ok(mutation.result)
}

fn apply_child(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let agent_id = event
        .agent_id
        .as_deref()
        .ok_or_else(|| AttentionError::invalid_record("child event has no agent id"))?;
    let mut transitions = Vec::new();
    if !(event.source_event == "PostToolUse"
        && event.stopped_child_ids.iter().any(|id| id == agent_id))
    {
        let agent_type = event.agent_type.as_deref();
        transitions.push(match (event.action, event.source_event.as_str()) {
            (ProviderAction::ChildStopped, _) => ChildTransition::Stop {
                agent_id,
                order: observation,
            },
            (_, "SubagentStart" | "SessionStart") => ChildTransition::Start {
                agent_id,
                agent_type,
                order: observation,
            },
            _ => ChildTransition::Tool {
                agent_id,
                agent_type,
                order: observation,
            },
        });
    }
    if !event.stopped_child_ids.is_empty() {
        transitions.push(ChildTransition::StopIds {
            agent_ids: &event.stopped_child_ids,
            order: observation,
        });
    }
    resolved.commit_live(
        None,
        "binding",
        &resolved.binding(&binding_id),
        |binding| {
            let Some(binding) = binding.as_ref() else {
                return Ok(Mutation::stale("child event has no matching binding"));
            };
            let mut replacements = Vec::new();
            let target = ChildTarget {
                binding_id: &binding_id,
                binding,
                binding_end: None,
            };
            let result = plan_children_transitions(
                resolved,
                event,
                target,
                written_at,
                &transitions,
                &mut replacements,
            )?;
            Ok(append_observation(
                resolved,
                event,
                observation,
                written_at,
                None,
                Mutation::replacing(result, replacements),
            ))
        },
        |mutation| apply_observed_outputs(resolved, &binding_id, mutation),
    )
}

fn apply_end(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let identity = resolved.binding(&binding_id);
    let end_path = identity.path(&resolved.root, "binding_end")?;
    resolved.commit_live(
        None,
        "binding",
        &identity,
        |binding| {
            let Some(binding) = binding else {
                return Ok(Mutation::stale("end event has no matching binding"));
            };
            if observation < mono_order(&binding) {
                return Ok(Mutation::plan(LifecycleResult::binding_conflict(
                    Disposition::Ignored,
                    "end observation predates binding",
                )));
            }
            if let Some(existing) = read_record(&end_path, Some("binding_end"), &identity)? {
                let disposition = match observation.cmp(mono_order(&existing)) {
                    Ordering::Less => Disposition::Ignored,
                    Ordering::Equal | Ordering::Greater
                        if existing["reason"] == "session_end"
                            && ends_binding(&existing, &binding) =>
                    {
                        Disposition::Skipped
                    }
                    Ordering::Equal => Disposition::Conflict,
                    Ordering::Greater => Disposition::Applied,
                };
                if disposition != Disposition::Applied {
                    return Ok(Mutation::plan(LifecycleResult::from_record(
                        disposition,
                        Some(&existing),
                    )));
                }
            }
            let event_id = Uuid::new_v4().to_string();
            let record = json!({
                "kind": "binding_end", "schema": manifest()?.record_schema,
                "address": resolved.address, "launch_id": resolved.launch_id,
                "binding_id": binding_id, "reason": "session_end", "event_id": event_id,
                "binding_event_id": binding["event_id"], "observed_mono_ns": observation,
                "written_at_unix_ns": written_at,
            });
            Ok(Mutation::replacing(
                LifecycleResult::applied(event_id),
                [Replacement::always(end_path.clone(), record)],
            ))
        },
        |mutation| {
            confirm_native(resolved, &binding_id, mutation);
            Ok(())
        },
    )
}

fn apply_review_event(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    clear: bool,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let review = review_slot(&resolved.root, &resolved.address, "pi-bus")?;
    resolved.commit_live(
        review.extra_lock.as_deref(),
        "claim",
        &RecordIdentity::pane(&resolved.address),
        |_| {
            if binding_id_of(resolved.selected_binding()?.as_ref()) != Some(binding_id.as_str()) {
                return Ok(Mutation::stale("Pi review is not for the current binding"));
            }
            review.plan(if clear {
                FlagChange::Withdraw
            } else {
                FlagChange::Set
            })
        },
        |mutation| {
            confirm_native(resolved, &binding_id, mutation);
            Ok(())
        },
    )
}

/// Plans the activity-clear watermark for one binding at `observation`.
fn activity_clear_plan(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
    observation: &str,
) -> Result<(LifecycleResult, Option<Replacement>)> {
    let identity = RecordIdentity::binding(address, launch_id, binding_id);
    let clear_path = identity.path(root, "activity_clear")?;
    if let Some(existing) = read_record(&clear_path, Some("activity_clear"), &identity)? {
        let disposition = match observation.cmp(mono_order(&existing)) {
            Ordering::Less => Some(Disposition::Ignored),
            Ordering::Equal => Some(Disposition::Skipped),
            Ordering::Greater => None,
        };
        if let Some(disposition) = disposition {
            return Ok((
                LifecycleResult::from_record(disposition, Some(&existing)),
                None,
            ));
        }
    }
    let event_id = Uuid::new_v4().to_string();
    let record = json!({
        "kind": "activity_clear", "schema": manifest()?.record_schema,
        "address": address, "launch_id": launch_id, "binding_id": binding_id,
        "event_id": event_id, "observed_mono_ns": observation,
    });
    Ok((
        LifecycleResult::applied(event_id),
        Some(Replacement::always(clear_path, record)),
    ))
}

// Pi's bus `clear` withdraws both its activity and its review; Codex Interrupt
// and Agy `USER_CANCELED` Stop withdraw only activity.
fn apply_clear_event(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let review = (event.provider == Some(Provider::Pi))
        .then(|| review_slot(&resolved.root, &resolved.address, "pi-bus"))
        .transpose()?;
    let ctx = ActivityCtx::new(resolved, event, &binding_id, observation, written_at);
    ctx.commit(
        review.as_ref().and_then(|r| r.extra_lock.as_deref()),
        |selected| {
            selected.end = TurnEndHistory::read(resolved, &binding_id, event, observation);
            let mut loaded_end: Option<Option<Value>> = None;
            if let Some(history) = &selected.end {
                // A replayed interrupt must not clear the next turn's activity.
                if history.repeats(None, None) {
                    let clear = read_record_at(&resolved.root, "activity_clear", &ctx.identity)?;
                    return Ok((replayed_end(clear.as_ref()), false));
                }
                let activity = read_record_at(&resolved.root, "activity", &ctx.identity)?;
                let end = read_record_at(&resolved.root, "binding_end", &ctx.identity)?;
                let ended = end
                    .as_ref()
                    .is_some_and(|e| ends_binding(e, selected.binding));
                loaded_end = Some(end);
                if ended || history.superseded_by(activity.as_ref()) {
                    return Ok((Mutation::ignored(), false));
                }
            }
            let (mut result, replacement) = resolved.clear_activity(&binding_id, observation)?;
            if event.provider == Some(Provider::Agy) && accepted(&result) {
                selected.pause_change = Some(AgyPauseChange::Clear);
            }
            let mut replacements: Vec<_> = replacement.into_iter().collect();
            let mut refused = false;
            if let Some(in_flight) = event.in_flight_task_ids.as_deref()
                && !matches!(
                    result.disposition,
                    Disposition::Ignored | Disposition::Conflict
                )
            {
                let target = ChildTarget {
                    binding_id: &binding_id,
                    binding: selected.binding,
                    binding_end: loaded_end.as_ref().map(Option::as_ref),
                };
                let diag = match plan_children_beside_activity(
                    resolved,
                    event,
                    target,
                    written_at,
                    ChildTransition::Reconcile {
                        order: observation,
                        in_flight,
                    },
                    &mut replacements,
                ) {
                    Ok(child) => child.diagnostic,
                    Err(diagnostic) => {
                        refused = true;
                        Some(diagnostic)
                    }
                };
                if let Some(diagnostic) = diag {
                    report_instead(&mut result.diagnostic, diagnostic);
                }
            }
            let mut removals = Vec::new();
            if result.disposition != Disposition::Ignored
                && let Some(review) = &review
            {
                if review.path.exists() && result.disposition == Disposition::Skipped {
                    result.disposition = Disposition::Applied;
                }
                removals.push(review.path.clone());
            }
            Ok((
                CommitPlan {
                    replacements,
                    removals,
                    ..Mutation::plan(result)
                },
                refused,
            ))
        },
    )
}

pub fn prompt_return(env: &BTreeMap<String, String>, observation: &str) -> Result<LifecycleResult> {
    let Some(resolved) = inherited_launch(env)? else {
        return Ok(LifecycleResult::stale_claim(
            "prompt return has no matching claim",
        ));
    };
    clear_at_prompt(&resolved, observation)
}

/// Prompt return in a self-claimed pane whose shell carries no launch id:
/// clears activity only once the owning agent process is proven gone.
pub fn prompt_return_after_agent_exit(
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
) -> Result<Option<LifecycleResult>> {
    let root = state_root(env)?;
    let (address, _) = pane_address(env)?;
    let Some(claim) = read_claim(&root, &address)? else {
        return Ok(None);
    };
    if !owner_proven_gone(&claim, ports.processes) {
        return Ok(None);
    }
    let launch_id = claim_launch_id(&claim)?;
    clear_at_prompt(
        &ResolvedLaunch::new(root, address, launch_id, claim),
        observation,
    )
    .map(Some)
}

fn clear_at_prompt(resolved: &ResolvedLaunch, observation: &str) -> Result<LifecycleResult> {
    let mutation = resolved.commit_current(|pointer| {
        if read_claim(&resolved.root, &resolved.address)?.as_ref() != Some(&resolved.claim) {
            return Ok(Mutation::stale("prompt return has no matching claim"));
        }
        let Some(current) = resolved.read_current(pointer)? else {
            return Ok(Mutation::plan(LifecycleResult::new(Disposition::Applied)));
        };
        let binding_id = current["binding_id"].as_str().unwrap_or("");
        let (result, replacement) = resolved.clear_activity(binding_id, observation)?;
        Ok(Mutation::replacing(result, replacement))
    })?;
    Ok(mutation.result)
}

pub fn apply_provider_event(
    event: &ProviderEvent,
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
) -> Result<LifecycleResult> {
    apply_provider_event_inner(event, env, observation, ports, None, None)
}

pub fn apply_provider_event_with_outcome(
    event: &ProviderEvent,
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
) -> HookOutcome {
    apply_provider_event_with_request(event, env, observation, ports, None)
}

pub fn apply_provider_event_with_checks(
    event: &ProviderEvent,
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
    request: &check_chain::Request<'_>,
) -> HookOutcome {
    apply_provider_event_with_request(event, env, observation, ports, Some(request))
}

fn apply_provider_event_with_request(
    event: &ProviderEvent,
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
    request: Option<&check_chain::Request<'_>>,
) -> HookOutcome {
    let cell = Rc::new(RefCell::new(HookEvidence::new(event, request)));
    let result =
        apply_provider_event_inner(event, env, observation, ports, Some(cell.clone()), request);
    let mut evidence = cell.borrow_mut();
    if result
        .as_ref()
        .is_ok_and(|r| matches!(r.disposition, Disposition::Ignored | Disposition::Conflict))
    {
        let p = &mut evidence.persistence;
        for value in [&mut p.native_state, &mut p.activity, &mut p.lifecycle] {
            if *value == Persistence::Unconfirmed {
                *value = Persistence::Rejected;
            }
        }
    }
    let muted = evidence.admission.as_ref().is_some_and(|admitted| {
        state_root(env).is_ok_and(|root| user_mute_present(&root, &admitted.scope.address))
    });
    HookOutcome {
        result,
        admission: evidence.admission.clone(),
        persistence: evidence.persistence.clone(),
        observation_id: evidence.observation_id.clone(),
        observation_kind: evidence.observation_kind.clone(),
        turn_end: evidence.turn_end.clone(),
        hold_checks: evidence.hold_checks.clone(),
        muted,
        reply_transcript_attributable: evidence.reply_transcript_attributable,
    }
}

enum LazyBind {
    Unneeded,
    Bound(String, Option<Diagnostic>),
    Refused(LifecycleResult),
}

/// Lazily bind an `agy` lead session on `PreInvocation` when no active binding
/// exists yet (as of `agy` 1.5.16, `agy --resume` skips `SessionStart`).
fn ensure_lazy_binding(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    clock: &dyn crate::wezterm::Clock,
) -> Result<LazyBind> {
    if !event.lazy_binding {
        return Ok(LazyBind::Unneeded);
    }
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let pointer = read_record_at(&resolved.root, "current_binding", &resolved.launch())?;
    if binding_id_of(pointer.as_ref()) == Some(binding_id.as_str()) {
        return Ok(LazyBind::Unneeded);
    }
    let written_at = clock.unix_ns20()?;
    let binding_resolved = ResolvedLaunch {
        evidence: None,
        ..resolved.clone()
    };
    let binding_event = ProviderEvent {
        action: ProviderAction::Binding,
        start_source: Some("unspecified".to_owned()),
        observation: None,
        observation_diagnostic: None,
        ..event.clone()
    };
    let result =
        binding_mutation(&binding_resolved, &binding_event, observation, &written_at)?.result;
    Ok(if accepted(&result) {
        let host_diagnostic = record_host(&binding_resolved, &binding_event, &written_at);
        LazyBind::Bound(written_at, result.diagnostic.or(host_diagnostic))
    } else {
        LazyBind::Refused(result)
    })
}

fn apply_provider_event_inner(
    event: &ProviderEvent,
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
    evidence: Option<Rc<RefCell<HookEvidence>>>,
    request: Option<&check_chain::Request<'_>>,
) -> Result<LifecycleResult> {
    if event.action == ProviderAction::Ignored {
        return Ok(LifecycleResult {
            diagnostic: event.diagnostic.clone(),
            message: event.skip_reason.clone(),
            ..LifecycleResult::new(if event.skip_reason.is_some() {
                Disposition::Skipped
            } else {
                Disposition::Ignored
            })
        });
    }
    if !crate::protocol::ns20_text(observation) {
        return Err(AttentionError::invalid_record("observation is invalid"));
    }
    let mut resolved = match resolve_launch(event, env, ports) {
        Ok(resolved) => resolved,
        Err(error) => return Ok(LifecycleResult::ignored_error(error)),
    };
    resolved.evidence = evidence;
    let (bound_at, lazy_host_diagnostic) =
        match ensure_lazy_binding(&resolved, event, observation, ports.clock)? {
            LazyBind::Unneeded => (None, None),
            LazyBind::Bound(ts, diag) => (Some(ts), diag),
            LazyBind::Refused(refused) => return Ok(refused),
        };
    if let Some(request) = request {
        let now = ports.clock.unix_ns20().unwrap_or_default();
        let outcomes = obtain_hold_notes(&resolved, event, observation, &now, request);
        if let Some(evidence) = &resolved.evidence {
            evidence.borrow_mut().hold_checks = outcomes;
        }
    }
    let written_at = match bound_at {
        Some(ts) if request.is_none() => ts,
        _ => ports.clock.unix_ns20()?,
    };
    let result = match event.action {
        ProviderAction::Observation => {
            apply_observation(&resolved, event, observation, &written_at)
        }
        ProviderAction::Binding => {
            Ok(binding_mutation(&resolved, event, observation, &written_at)?.result)
        }
        ProviderAction::Activity | ProviderAction::ParentStop => apply_activity(
            &resolved,
            event,
            observation,
            &written_at,
            event.action == ProviderAction::ParentStop,
        ),
        ProviderAction::ChildActive | ProviderAction::ChildStopped => {
            apply_child(&resolved, event, observation, &written_at)
        }
        ProviderAction::End => apply_end(&resolved, event, observation, &written_at),
        ProviderAction::Review => apply_review_event(&resolved, event, false),
        ProviderAction::Clear => apply_clear_event(&resolved, event, observation, &written_at),
        ProviderAction::Ignored => unreachable!(),
    };
    result.map(|mut result| {
        if result.diagnostic.is_none() {
            result.diagnostic = event
                .diagnostic
                .clone()
                .or_else(|| resolved.publication_diagnostic.clone());
        }
        if accepted(&result) {
            for problem in
                lazy_host_diagnostic
                    .into_iter()
                    .chain(record_host(&resolved, event, &written_at))
            {
                report_instead(&mut result.diagnostic, problem);
            }
        }
        if let Some(problem) =
            start_turn_follower(&resolved, event, observation, accepted(&result), env, ports)
        {
            result.diagnostic.get_or_insert(problem);
        }
        result
    })
}

/// Start a lead turn follower for unhooked endings or user waits (see
/// [`crate::turn_follower`]): Codex model errors (as of Codex 0.162.0; goal
/// continuations via tool hooks as of Codex 0.163.0), Claude Code Esc (as of
/// Claude Code 2.1.300), and Agy Esc / command permission waits (as of `agy`
/// 1.5.16 / 1.5.25). Requires host proof; skips Claude if `CLAUDE_CONFIG_DIR`
/// was not kept on the event.
fn start_turn_follower(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    event_observation: &str,
    event_accepted: bool,
    env: &BTreeMap<String, String>,
    ports: &RuntimePorts<'_>,
) -> Option<Diagnostic> {
    let provider = event.provider?;
    let observation = event.observation.as_ref();
    let host = &resolved.host.as_ref()?.proof.owner;
    let binding_id = event_binding_id(event, &resolved.launch_id).ok()?;
    let identity = resolved.binding(&binding_id);
    let confirmed_latest_prompt = |obs: &LifecycleObservation| {
        obs.is_lead_prompt()
            .then(|| latest_prompt(&resolved.root, &identity))
            .flatten()
            .filter(|latest| latest.observation_id == obs.observation_id)
    };
    let turn = match provider {
        Provider::Codex => {
            let obs = observation.filter(|o| o.actor == Actor::Lead)?;
            let turn_id = obs.turn_id()?;
            let rollout = event.transcript_path.as_ref()?;
            // A prompt does not trust the lock (Attention 1.10.0 or failed writes can leave).
            if !obs.is_lead_prompt() && is_followed(&resolved.follower_lock(&binding_id)) {
                return None;
            }
            FollowedTurn::Codex(CodexTurn {
                turn_id: turn_id.to_owned(),
                offset: std::fs::metadata(rollout).ok()?.len(),
                rollout: rollout.clone(),
            })
        }
        Provider::Claude => {
            if event.config_dir.is_none()
                && env.get("CLAUDE_CONFIG_DIR").is_some_and(|d| !d.is_empty())
            {
                return None;
            }
            let latest = confirmed_latest_prompt(observation?)?;
            let status_file = crate::claude_status::status_path(
                event.config_dir.as_deref(),
                env.get("HOME").map(String::as_str),
                host.pid,
            )?;
            FollowedTurn::Claude(ClaudeTurn {
                prompt_observation_id: latest.observation_id,
                prompt_observed_mono_ns: latest.observed_mono_ns,
                status_file: status_file.display().to_string(),
            })
        }
        Provider::Agy => {
            let (latest, invocation_observed_mono_ns) = if let Some(obs) =
                observation.filter(|obs| obs.is_lead_prompt())
            {
                let latest = confirmed_latest_prompt(obs)?;
                let stamp = latest.observed_mono_ns.clone();
                (latest, stamp)
            } else if event_accepted
                && event.source_event == "PreInvocation"
                && event.agent_id.is_none()
                && event.activity_type.as_deref() == Some("thinking")
            {
                let latest = latest_prompt(&resolved.root, &identity)?;
                let last_end = lifecycle_snapshot(&resolved.root, &identity).and_then(|s| {
                    s.lead_observations()
                        .filter(|i| {
                            i.observed_mono_ns > latest.observed_mono_ns && ends_agy_invocation(i)
                        })
                        .map(|i| i.observed_mono_ns.clone())
                        .max()
                });
                if followed_key(&resolved.follower_lock(&binding_id)).is_some_and(|key| {
                    key.strip_prefix(&latest.observation_id)
                        .and_then(|rest| rest.strip_prefix(':'))
                        .is_some_and(|s| last_end.as_deref().is_none_or(|e| s > e))
                }) {
                    return None;
                }
                (latest, event_observation.to_owned())
            } else {
                return None;
            };
            let (summaries_db, conv_db) = crate::agy_status::status_db_paths(
                event.transcript_path.as_deref(),
                env.get("HOME").map(String::as_str),
                event
                    .initial_step_count
                    .and(event.provider_session_id.as_deref()),
            )?;
            FollowedTurn::Agy(AgyTurn {
                prompt_observation_id: latest.observation_id,
                prompt_observed_mono_ns: latest.observed_mono_ns,
                invocation_observed_mono_ns,
                summaries_db: summaries_db.display().to_string(),
                conv_db: conv_db.map(|p| p.display().to_string()),
                initial_step_count: event.initial_step_count.unwrap_or(0),
            })
        }
        Provider::Pi => return None,
    };
    let request = FollowRequest {
        address: resolved.address.clone(),
        launch_id: resolved.launch_id.clone(),
        session_id: event.provider_session_id.clone()?,
        host_pid: host.pid,
        host_started_sec: host.start.seconds,
        host_started_usec: host.start.microseconds,
        host_boot_session_id: host.boot_session_id.clone(),
        host_pid_namespace: host.pid_namespace,
        turn,
    };
    ports
        .followers
        .start(&request, env)
        .err()
        .map(|error| error.diagnostic)
}

/// The binding record of `binding_id` while the pane's claim names its launch,
/// the launch's current binding is it, and it has not ended; `None` otherwise.
pub(crate) fn followed_binding(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
) -> Option<Value> {
    let state = BindingState::read(&FileRecords, root, address, launch_id, binding_id);
    if !state.current(launch_id, binding_id) {
        return None;
    }
    read_record_at(
        root,
        "binding",
        &RecordIdentity::binding(address, launch_id, binding_id),
    )
    .ok()
    .flatten()
    .filter(|binding| !state.ended(binding))
}

/// Commits a turn follower's write under the launch and claim locks once it
/// re-verifies that `binding_id` is still current and unended and `host` runs.
fn commit_followed(
    (root, address, launch_id, binding_id): (&Path, &PaneAddress, &str, &str),
    host: &ClaimOwner,
    ports: &RuntimePorts<'_>,
    decide: impl FnOnce(
        &ResolvedLaunch,
        &RecordIdentity,
        &Value,
        BindingState,
    ) -> Result<CommitPlan<Mutation>>,
) -> Result<LifecycleResult> {
    let Some(claim) = read_claim(root, address)? else {
        return Ok(LifecycleResult::stale_claim("the pane has no claim"));
    };
    let resolved = ResolvedLaunch::new(
        root.to_owned(),
        address.clone(),
        launch_id.to_owned(),
        claim,
    );
    let identity = resolved.binding(binding_id);
    let mutation = resolved.commit_launch(
        None,
        "current_binding",
        &resolved.launch(),
        |_| {
            let state = BindingState::read(&FileRecords, root, address, launch_id, binding_id);
            let Some(binding) = state
                .current(launch_id, binding_id)
                .then(|| read_record_at(root, "binding", &identity).ok().flatten())
                .flatten()
                .filter(|binding| !state.ended(binding))
            else {
                return Ok(Mutation::stale(
                    "the followed turn's binding is no longer current",
                ));
            };
            if owner_state(host, ports.processes) != OwnerState::Alive {
                return Ok(Mutation::stale("the turn's agent process is gone"));
            }
            decide(&resolved, &identity, &binding, state)
        },
        |mutation| apply_observed_outputs(&resolved, binding_id, mutation),
    )?;
    Ok(mutation.result)
}

/// Missing history is distinct from an unreadable snapshot: followers refuse
/// failed reads, while hooks may quarantine invalid records.
fn read_snapshot(root: &Path, identity: &RecordIdentity) -> Result<Option<LifecycleSnapshot>> {
    let path = identity.path(root, "lifecycle_snapshot")?;
    read_lifecycle_record_typed(&path, "lifecycle_snapshot", identity).into_result()
}

/// Record a Codex lead turn ending on a model error (as of Codex 0.162.0 no
/// hook fires; as of Codex 0.163.0 a goal continuation may carry from `before`
/// without a prompt hook). Writes `notify` only while this turn is the newest
/// observed; otherwise records the end as superseded.
pub(crate) fn record_codex_turn_failure(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    host: &ClaimOwner,
    before: &[String],
    event: &ProviderEvent,
    ports: &RuntimePorts<'_>,
) -> Result<LifecycleResult> {
    let written_at = ports.clock.unix_ns20()?;
    let provider = event_provider(event)?;
    let binding_id = event_binding_id(event, launch_id)?;
    let turn_id = event
        .observation
        .as_ref()
        .and_then(LifecycleObservation::turn_id);
    commit_followed(
        (root, address, launch_id, &binding_id),
        host,
        ports,
        |resolved, identity, _, _| {
            let snapshot = read_snapshot(root, identity)?;
            let lead = || {
                snapshot
                    .iter()
                    .flat_map(LifecycleSnapshot::lead_observations)
            };
            let prompt = latest_prompt(root, identity);
            // A hook's Stop stays the end unless a newer prompt for this same
            // turn shows a blocked Stop continued (as of Codex 0.162.0/0.163.0).
            let went_on = |end: &LifecycleObservation| {
                !FOLLOWER_SOURCES.iter().any(|(_, s)| *s == end.source_event)
                    && prompt
                        .as_ref()
                        .is_some_and(|p| p.observed_mono_ns > end.observed_mono_ns)
                    && !lead().any(|i| {
                        i.observed_mono_ns > end.observed_mono_ns
                            && i.turn_id().is_some_and(|t| Some(t) != turn_id)
                    })
            };
            let anchor = match latest(lead().filter(|i| i.turn_id() == turn_id)) {
                Some(last) => (!last.ends_turn(provider) || went_on(last)).then_some(last),
                None => latest(
                    lead().filter(|i| i.turn_id().is_some_and(|t| before.iter().any(|e| e == t))),
                ),
            };
            let Some((last, after_turn)) = anchor
                .and_then(|l| Some((l, just_after(iter::once(l.observed_mono_ns.as_str()))?)))
            else {
                return Ok(Mutation::skipped());
            };
            if latest(lead().filter(|i| i.turn_id().is_some()))
                .is_none_or(|newest| newest.observation_id != last.observation_id)
            {
                return Ok(append_observation(
                    resolved,
                    event,
                    &after_turn,
                    &written_at,
                    None,
                    Mutation::plan(turn_end_superseded()),
                ));
            }
            let stamps = || {
                iter::once(last.observed_mono_ns.as_str())
                    .chain(prompt.as_ref().map(|p| p.observed_mono_ns.as_str()))
            };
            let end_obs = just_after(stamps()).unwrap_or_else(|| after_turn.clone());
            let existing = read_record_at(root, "activity", identity)?;
            let clear = read_record_at(root, "activity_clear", identity)?;
            let notify_obs = just_after(
                stamps().chain(
                    [existing.as_ref(), clear.as_ref()]
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r["observed_mono_ns"].as_str()),
                ),
            )
            .unwrap_or_else(|| end_obs.clone());
            let base = activity_base(resolved, event, &binding_id)?;
            let plan = resolved.plan_slot_activity(
                identity,
                existing,
                clear.as_ref(),
                &base,
                &notify_obs,
                &written_at,
            )?;
            Ok(append_observation(
                resolved,
                event,
                &end_obs,
                &written_at,
                None,
                plan,
            ))
        },
    )
}

/// The stored identity of a lead prompt followed by a prompt-keyed turn
/// follower (Claude Code status file or Antigravity CLI status databases).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PromptTurn<'a> {
    pub(crate) observation_id: &'a str,
    pub(crate) observed_mono_ns: &'a str,
    pub(crate) invocation_observed_mono_ns: Option<&'a str>,
    /// For Agy followers: true when the provider's conversation DB recorded an
    /// explicit canceled step (`Reading::Canceled`) rather than an ambiguous
    /// `Working -> Idle` transition (`Reading::Idle`).
    pub(crate) confirmed_canceled: bool,
}

impl PromptTurn<'_> {
    fn matches(&self, prompt: &PromptReference) -> bool {
        prompt.observation_id == self.observation_id
            && prompt.observed_mono_ns == self.observed_mono_ns
    }
}

pub(crate) fn latest_prompt_is(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
    turn: PromptTurn<'_>,
) -> bool {
    latest_prompt(
        root,
        &RecordIdentity::binding(address, launch_id, binding_id),
    )
    .is_some_and(|latest| turn.matches(&latest))
}

/// Whether `item` is an effective Agy lead turn-ending observation. A `Stop`
/// persisted as `TurnEndStatus::Superseded` is kept only as history and must
/// not retire an active invocation's follower.
fn ends_agy_invocation(item: &LifecycleObservation) -> bool {
    item.ends_turn(Provider::Agy)
        && item
            .turn_end
            .as_ref()
            .is_none_or(|end| end.status != TurnEndStatus::Superseded)
}

fn agy_ended_after(snapshot: &LifecycleSnapshot, since: &str) -> bool {
    snapshot
        .lead_observations()
        .any(|item| item.observed_mono_ns.as_str() > since && ends_agy_invocation(item))
}

fn agy_pooled_prompt_obs(snapshot: &LifecycleSnapshot) -> Option<&LifecycleObservation> {
    latest(
        snapshot
            .lead_observations()
            .filter(|item| item.is_lead_prompt()),
    )
}

/// Whether an effective lead turn-ending observation has already been recorded
/// after `invocation_observed_mono_ns`, so an Agy follower for that invocation
/// must exit and must not apply a stale status sample to a later continuation.
pub(crate) fn agy_invocation_ended(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
    invocation_observed_mono_ns: &str,
) -> bool {
    let identity = RecordIdentity::binding(address, launch_id, binding_id);
    lifecycle_snapshot(root, &identity)
        .is_some_and(|snapshot| agy_ended_after(&snapshot, invocation_observed_mono_ns))
}

/// Whether lifecycle history was lost for the active Agy prompt (so a genuine
/// normal `Stop` may be suppressed as `Unknown` and an ambiguous `Idle` status
/// sample must not be recorded as an Esc interrupt).
pub(crate) fn agy_execution_history_lost(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
) -> bool {
    let identity = RecordIdentity::binding(address, launch_id, binding_id);
    match read_prompts(root, &identity) {
        Err(_) => true,
        Ok(None) => false,
        Ok(Some(prompts)) => {
            prompts.execution_history_lost
                || (prompts.latest.is_some() && lifecycle_snapshot(root, &identity).is_none())
        }
    }
}

fn readable<T>(record: &Result<Option<T>>) -> Option<&T> {
    record.as_ref().ok()?.as_ref()
}

fn lifecycle_snapshot(root: &Path, identity: &RecordIdentity) -> Option<LifecycleSnapshot> {
    read_snapshot(root, identity).ok().flatten()
}

type PromptRecordRead = Result<Option<LeadPrompts>>;

fn read_prompts(root: &Path, identity: &RecordIdentity) -> PromptRecordRead {
    read_record_at(root, "lead_prompts", identity)?
        .map(serde_json::from_value)
        .transpose()
        .map_err(AttentionError::record_json)
}

fn latest_in(record: &PromptRecordRead) -> Option<&PromptReference> {
    readable(record)?.latest.as_ref()
}

fn latest_prompt(root: &Path, identity: &RecordIdentity) -> Option<PromptReference> {
    read_prompts(root, identity).ok().flatten()?.latest
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgyStopOwnership {
    /// Positive `executionId` match with the current lead turn.
    Current,
    /// Genuine no-ID turn with intact history (`agy` 1.5.16 and 1.5.25 omit
    /// `executionId` and `finalModelOutput`).
    Anonymous,
    /// Belongs to an older or different execution than the current turn.
    Stale,
    /// Unreadable history, missing ID on an identified turn, or evicted history.
    Unknown,
}

struct EffectiveAgyPrompt {
    prompt: PromptReference,
    last_execution_num: Option<u64>,
    execution_history_lost: bool,
    prompt_behind_snapshot: bool,
}

enum AgyNonterminalDecision {
    Superseded,
    KeepNotify { already_paused: bool },
    Apply,
}

#[derive(Default)]
struct AgyGuardRecovery {
    prompt_to_heal: Option<PromptReference>,
    execution_end: Option<(String, u64)>,
    pooled_prompt: Option<PromptReference>,
    pause_change: Option<(AgyPauseChange, String)>,
}

impl AgyGuardRecovery {
    fn merge_fresh_end(&mut self, turn_id: &str, num: u64, snapshot: &LifecycleSnapshot) {
        let max_num = self
            .execution_end
            .as_ref()
            .filter(|(prev_turn, _)| prev_turn == turn_id)
            .map_or(num, |(_, prev)| num.max(*prev));
        self.execution_end = Some((turn_id.to_owned(), max_num));
        self.pooled_prompt = agy_pooled_prompt_obs(snapshot)
            .map(|item| PromptReference::of_for(Provider::Agy, item));
    }

    fn prepare(
        self,
        resolved: &ResolvedLaunch,
        binding_id: &str,
        prior: PromptRecordRead,
        mark_history_lost: bool,
    ) -> Result<(Option<PreparedRecordWrite>, Option<Diagnostic>)> {
        prepare_prompts(resolved, binding_id, prior.ok().flatten(), |prompts, _| {
            let pooled = self.pooled_prompt.as_ref();
            let mut changed = false;
            if let Some(prompt) = &self.prompt_to_heal {
                if prompts.record_prompt(prompt) {
                    changed = true;
                } else if let Some(latest) = &mut prompts.latest
                    && latest.turn_id.is_none()
                    && prompt.turn_id.is_some()
                    && latest.observation_id == prompt.observation_id
                    && latest.observed_mono_ns == prompt.observed_mono_ns
                {
                    latest.turn_id.clone_from(&prompt.turn_id);
                    changed = true;
                }
            } else if prompts.latest.is_none()
                && let Some(prompt) = pooled
            {
                changed = prompts.record_prompt(prompt);
            }
            if let Some((id, num)) = &self.execution_end {
                changed |= prompts.record_agy_execution_end(id, *num, pooled);
            }
            if let Some((change, at)) = &self.pause_change {
                changed |= match change {
                    AgyPauseChange::Set => prompts.record_agy_pause(at),
                    AgyPauseChange::Clear => prompts.clear_agy_pause(at),
                };
            }
            if mark_history_lost {
                changed |= prompts.mark_execution_history_lost();
            }
            changed
        })
    }
}

fn active_agy_obs(item: &LifecycleObservation) -> bool {
    !item.ends_turn(Provider::Agy) || ends_agy_invocation(item)
}

struct AgyTurnState<'a> {
    usable_snapshot: Option<&'a LifecycleSnapshot>,
    history_lost: bool,
    pooled_prompt: Option<&'a LifecycleObservation>,
    effective: Option<EffectiveAgyPrompt>,
}

impl<'a> AgyTurnState<'a> {
    fn inspect(
        snapshot: Option<&'a LifecycleSnapshot>,
        snapshot_unusable: bool,
        prompt_read: &PromptRecordRead,
    ) -> Option<Self> {
        let record = prompt_read.as_ref().ok()?.as_ref();
        let usable_snapshot = snapshot.filter(|_| !snapshot_unusable);
        let history_lost = snapshot_unusable
            || usable_snapshot.is_some_and(|s| s.pools.general.retention_floor_mono_ns.is_some());
        let pooled_prompt = usable_snapshot.and_then(agy_pooled_prompt_obs);
        let effective = match (record.and_then(|p| p.latest.as_ref()), pooled_prompt) {
            (recorded, Some(pooled))
                if recorded.map_or(!history_lost, |r| {
                    pooled.observed_mono_ns.as_str() > r.observed_mono_ns.as_str()
                }) =>
            {
                Some(EffectiveAgyPrompt {
                    prompt: PromptReference::of_for(Provider::Agy, pooled),
                    last_execution_num: None,
                    execution_history_lost: false,
                    prompt_behind_snapshot: true,
                })
            }
            (Some(recorded), pooled) => {
                let heal = pooled.filter(|p| {
                    recorded.turn_id.is_none()
                        && p.observation_id == recorded.observation_id
                        && p.observed_mono_ns == recorded.observed_mono_ns
                });
                let prompt = heal
                    .map(|p| PromptReference::of_for(Provider::Agy, p))
                    .unwrap_or_else(|| recorded.clone());
                Some(EffectiveAgyPrompt {
                    prompt_behind_snapshot: heal.is_some() && prompt.turn_id.is_some(),
                    prompt,
                    last_execution_num: record.and_then(|p| p.last_execution_num),
                    execution_history_lost: record.is_some_and(|p| p.execution_history_lost),
                })
            }
            (None, _) => None,
        };
        Some(Self {
            usable_snapshot,
            history_lost,
            pooled_prompt,
            effective,
        })
    }

    fn pending_for(
        snapshot: &'a LifecycleSnapshot,
        prompt_read: &PromptRecordRead,
    ) -> Option<AgyGuardRecovery> {
        Self::inspect(Some(snapshot), false, prompt_read)?.pending_recovery()
    }

    fn any_lead(&self, pred: impl FnMut(&LifecycleObservation) -> bool) -> bool {
        self.usable_snapshot
            .is_some_and(|s| s.lead_observations().any(pred))
    }

    fn max_execution_num(&self, turn_id: &str) -> Option<u64> {
        self.usable_snapshot?
            .lead_observations()
            .filter(|i| ends_agy_invocation(i) && i.turn_id() == Some(turn_id))
            .filter_map(|i| {
                if let ObservationBody::ResponseFinished { execution_num, .. } = &i.body {
                    *execution_num
                } else {
                    None
                }
            })
            .max()
    }

    fn pending_recovery(&self) -> Option<AgyGuardRecovery> {
        let effective = self.effective.as_ref()?;
        let prompt_to_heal = effective
            .prompt_behind_snapshot
            .then(|| effective.prompt.clone());
        let execution_end = effective.prompt.turn_id.as_deref().and_then(|turn_id| {
            let max_num = self.max_execution_num(turn_id)?;
            effective
                .last_execution_num
                .is_none_or(|prev| max_num > prev)
                .then(|| (turn_id.to_owned(), max_num))
        });
        (prompt_to_heal.is_some() || execution_end.is_some()).then(|| AgyGuardRecovery {
            prompt_to_heal,
            execution_end,
            pooled_prompt: self
                .pooled_prompt
                .map(|item| PromptReference::of_for(Provider::Agy, item)),
            pause_change: None,
        })
    }

    fn stop_ownership(&self, draft: &LifecycleObservation) -> AgyStopOwnership {
        let (execution_num, check_execution_num) =
            if let ObservationBody::ResponseFinished { execution_num, .. } = &draft.body {
                (*execution_num, true)
            } else {
                (None, false)
            };
        self.response_ownership(draft.turn_id(), execution_num, check_execution_num)
    }

    fn response_ownership(
        &self,
        turn_id: Option<&str>,
        execution_num: Option<u64>,
        check_execution_num: bool,
    ) -> AgyStopOwnership {
        type Own = AgyStopOwnership;
        let stale_or_unknown = |stale| if stale { Own::Stale } else { Own::Unknown };
        let Some(EffectiveAgyPrompt {
            prompt,
            last_execution_num,
            execution_history_lost,
            ..
        }) = &self.effective
        else {
            if self.history_lost {
                return stale_or_unknown(self.pooled_prompt.is_some_and(|p| {
                    p.turn_id()
                        .is_some_and(|pid| turn_id.is_some_and(|did| did != pid))
                }));
            }
            let conflicting = self
                .any_lead(|i| active_agy_obs(i) && i.turn_id().is_some() && i.turn_id() != turn_id);
            return if conflicting {
                stale_or_unknown(turn_id.is_some())
            } else {
                Own::Anonymous
            };
        };
        match (prompt.turn_id.as_deref(), turn_id) {
            (Some(current_id), Some(draft_id)) if current_id == draft_id => {
                if !check_execution_num {
                    return Own::Current;
                }
                let effective_last = (*last_execution_num).max(self.max_execution_num(current_id));
                if *execution_history_lost || self.usable_snapshot.is_none() {
                    return stale_or_unknown(
                        effective_last.is_some_and(|last| execution_num.is_some_and(|c| c <= last)),
                    );
                }
                match (effective_last, execution_num) {
                    (Some(last), Some(candidate)) if candidate <= last => Own::Stale,
                    (None, Some(_))
                        if self
                            .any_lead(|i| active_agy_obs(i) && i.turn_id() == Some(current_id)) =>
                    {
                        Own::Current
                    }
                    (Some(_), None) | (None, Some(_)) => Own::Unknown,
                    (None, None) if self.history_lost => Own::Unknown,
                    (Some(_), Some(_)) | (None, None) => Own::Current,
                }
            }
            (Some(_), Some(_)) => Own::Stale,
            (Some(_), None) => Own::Unknown,
            (None, Some(draft_id)) => stale_or_unknown(self.any_lead(|i| {
                i.observed_mono_ns.as_str() < prompt.observed_mono_ns.as_str()
                    && i.turn_id() == Some(draft_id)
            })),
            (None, None) => {
                if self.usable_snapshot.is_some()
                    && (self.any_lead(|i| i.observation_id == prompt.observation_id)
                        || !self.any_lead(|i| i.turn_id().is_some()))
                {
                    Own::Anonymous
                } else {
                    Own::Unknown
                }
            }
        }
    }
}

fn agy_stop_ownership(
    draft: &LifecycleObservation,
    snapshot: Option<&LifecycleSnapshot>,
    snapshot_unusable: bool,
    prompt_read: &PromptRecordRead,
) -> AgyStopOwnership {
    AgyTurnState::inspect(snapshot, snapshot_unusable, prompt_read)
        .map_or(AgyStopOwnership::Unknown, |state| {
            state.stop_ownership(draft)
        })
}

fn agy_stop_superseded_by_ownership(
    provider: Provider,
    draft: &LifecycleObservation,
    snapshot: Option<&LifecycleSnapshot>,
    snapshot_unusable: bool,
    prompt_read: &PromptRecordRead,
) -> bool {
    provider == Provider::Agy
        && draft.ends_turn(Provider::Agy)
        && matches!(
            agy_stop_ownership(draft, snapshot, snapshot_unusable, prompt_read),
            AgyStopOwnership::Stale | AgyStopOwnership::Unknown
        )
}

/// For `agy`, returns the monotonic order of an uncleared `agy` `thinking` or
/// `notify` record (continuations/wakeups reopen `thinking` without a lifecycle
/// observation).
fn agy_active_order<'a>(
    provider: Provider,
    activity: Option<&'a Value>,
    clear: Option<&Value>,
) -> Option<&'a str> {
    let record = activity.filter(|_| provider == Provider::Agy)?;
    (matches!(record["type"].as_str(), Some("thinking" | "notify"))
        && record["source"] == "agy"
        && uncleared(record, clear))
    .then(|| record["observed_mono_ns"].as_str())
    .flatten()
}

fn agy_continued_at(root: &Path, identity: &RecordIdentity, provider: Provider) -> Option<String> {
    if provider != Provider::Agy {
        return None;
    }
    let activity = read_record_at(root, "activity", identity).ok().flatten();
    let clear = read_record_at(root, "activity_clear", identity)
        .ok()
        .flatten();
    agy_active_order(provider, activity.as_ref(), clear.as_ref()).map(str::to_owned)
}

/// Record an Esc interrupt for a prompt-followed lead turn (Claude Code 2.1.300
/// / `agy` 1.5.16 run no hook on Esc) and clear its activity if still open,
/// ordered just after the prompt, lead observations, and standing activity.
pub(crate) fn record_prompt_turn_interrupt(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    host: &ClaimOwner,
    turn: PromptTurn<'_>,
    event: &ProviderEvent,
    ports: &RuntimePorts<'_>,
) -> Result<LifecycleResult> {
    let written_at = ports.clock.unix_ns20()?;
    let provider = event_provider(event)?;
    let binding_id = event_binding_id(event, launch_id)?;
    commit_followed(
        (root, address, launch_id, &binding_id),
        host,
        ports,
        |resolved, identity, _, _| {
            let prompt_read = read_prompts(root, identity);
            if !latest_in(&prompt_read).is_some_and(|latest| turn.matches(latest)) {
                return Ok(Mutation::skipped());
            }
            let prompt_stamp = turn.observed_mono_ns;
            let snapshot = read_snapshot(root, identity)?;
            // After lifecycle history loss, only an explicit canceled step in
            // the conversation DB proves Esc.
            if provider == Provider::Agy
                && ((!turn.confirmed_canceled
                    && (readable(&prompt_read).is_some_and(|p| p.execution_history_lost)
                        || snapshot.is_none()))
                    || turn.invocation_observed_mono_ns.is_some_and(|since| {
                        snapshot.as_ref().is_some_and(|s| agy_ended_after(s, since))
                    }))
            {
                return Ok(Mutation::skipped());
            }
            let lead = || {
                snapshot
                    .iter()
                    .flat_map(LifecycleSnapshot::lead_observations)
            };
            let mut activity: Option<Option<Value>> = None;
            if let Some(last) = latest(lead().filter(|item| {
                item.observed_mono_ns.as_str() > prompt_stamp
                    && (provider != Provider::Agy || active_agy_obs(item))
            })) && last.ends_turn(provider)
            {
                let since = turn.invocation_observed_mono_ns.unwrap_or(prompt_stamp);
                if provider != Provider::Agy || since <= last.observed_mono_ns.as_str() {
                    return Ok(Mutation::skipped());
                }
                let standing = read_record_at(root, "activity", identity)?;
                let clear = if standing.as_ref().is_some_and(|r| {
                    matches!(r["type"].as_str(), Some("thinking" | "notify"))
                        && r["source"] == "agy"
                }) {
                    read_record_at(root, "activity_clear", identity)?
                } else {
                    None
                };
                if agy_active_order(provider, standing.as_ref(), clear.as_ref())
                    .is_none_or(|order| order < since)
                {
                    return Ok(Mutation::skipped());
                }
                activity = Some(standing);
            }
            let activity = match activity {
                Some(standing) => standing,
                None => read_record_at(root, "activity", identity)?,
            };
            let Some(observation) = just_after(
                iter::once(prompt_stamp)
                    .chain(lead().map(|item| item.observed_mono_ns.as_str()))
                    .chain(
                        activity
                            .as_ref()
                            .and_then(|r| r["observed_mono_ns"].as_str()),
                    ),
            ) else {
                return Ok(Mutation::skipped());
            };
            let (result, clear) = resolved.clear_activity(&binding_id, &observation)?;
            Ok(append_observation(
                resolved,
                event,
                &observation,
                &written_at,
                None,
                Mutation::replacing(result, clear),
            ))
        },
    )
}

/// An untyped or uncounted child can share a notify without a waiting
/// entry in children.json. Its separate history still records the request.
fn child_permission_since(root: &Path, identity: &RecordIdentity, order: &str) -> Option<bool> {
    let Some(value) = read_record_at(root, "child_lifecycle_snapshot", identity).ok()? else {
        return Some(false);
    };
    let snapshot: LifecycleSnapshot = serde_json::from_value(value).ok()?;
    let requests = snapshot.pools.requests;
    (snapshot.provider == Provider::Claude
        && requests
            .retention_floor_mono_ns
            .as_deref()
            .is_none_or(|f| f < order))
    .then(|| {
        requests.observations.iter().any(|item| {
            item.observed_mono_ns.as_str() >= order
                && matches!(item.body, ObservationBody::ApprovalRequested { .. })
        })
    })
}

/// The lead permission observation behind this notify, if unambiguous.
fn claude_permission_id<'a>(snapshot: &'a LifecycleSnapshot, activity: &Value) -> Option<&'a str> {
    if activity["type"] != "notify" || activity["source"] != "claude" {
        return None;
    }
    let order = activity["observed_mono_ns"].as_str()?;
    if snapshot.provider != Provider::Claude
        || snapshot
            .pools
            .general
            .retention_floor_mono_ns
            .as_deref()
            .is_some_and(|floor| floor >= order)
    {
        return None;
    }
    let mut matched = None;
    for item in snapshot
        .lead_observations()
        .filter(|item| item.observed_mono_ns.as_str() >= order)
    {
        if item.observed_mono_ns == order
            && item.written_at_unix_ns == activity["written_at_unix_ns"]
            && matches!(item.body, ObservationBody::ApprovalRequested { .. })
            && matched.is_none()
        {
            matched = Some(item.observation_id.as_str());
        } else if !matches!(
            item.body,
            ObservationBody::Notice {
                subtype: NoticeSubtype::PermissionPrompt
            } | ObservationBody::ToolResult {
                is_error: None | Some(false),
                interrupted: None | Some(false),
                ..
            }
        ) {
            return None;
        }
    }
    matched
}

/// History reaches disk before prompts.json, which can lag behind it.
/// A retained prompt no newer than ours proves that eviction cannot
/// have removed a newer one.
fn claude_permission_event<'a>(
    root: &Path,
    identity: &RecordIdentity,
    activity: &'a Value,
    turn: PromptTurn<'_>,
) -> Option<&'a str> {
    let order = activity["observed_mono_ns"].as_str()?;
    let snapshot = lifecycle_snapshot(root, identity)?;
    claude_permission_id(&snapshot, activity)?;
    let general = &snapshot.pools.general;
    let prompt = general
        .observations
        .iter()
        .rfind(|item| item.is_lead_prompt())?;
    if order <= turn.observed_mono_ns
        || (
            prompt.observed_mono_ns.as_str(),
            prompt.observation_id.as_str(),
        ) > (turn.observed_mono_ns, turn.observation_id)
        || read_child_set(root, identity, |set, end| set.waits_since(end, ""))?
        || child_permission_since(root, identity, order)?
    {
        return None;
    }
    // The status cannot distinguish two requests for the same work. The
    // last evicted entry might itself have been a request, so the prompt
    // or tool preflight must be strictly newer than that entry too.
    let mut prompt_or_preflight = turn.observed_mono_ns;
    let mut prior_request = snapshot.pools.requests.retention_floor_mono_ns.as_deref();
    for item in snapshot
        .lead_observations()
        .filter(|i| i.observed_mono_ns.as_str() < order)
    {
        let stamp = item.observed_mono_ns.as_str();
        if matches!(item.body, ObservationBody::ApprovalRequested { .. }) {
            prior_request = prior_request.max(Some(stamp));
        } else if matches!(item.body, ObservationBody::ToolPreflight { .. }) {
            prompt_or_preflight = prompt_or_preflight.max(stamp);
        }
    }
    prior_request
        .is_none_or(|s| s < prompt_or_preflight)
        .then(|| activity["event_id"].as_str())
        .flatten()
}

/// Pin the activity when the file first shows a permission wait. A later
/// hook cannot inherit the same status sample.
pub(crate) fn claude_permission_notify(
    root: &Path,
    request: &FollowRequest,
    turn: PromptTurn<'_>,
    read_at: &str,
) -> Option<String> {
    let identity =
        RecordIdentity::binding(&request.address, &request.launch_id, &request.binding_id());
    let activity = read_record_at(root, "activity", &identity).ok()??;
    if activity["observed_mono_ns"].as_str()? >= read_at {
        return None;
    }
    claude_permission_event(root, &identity, &activity, turn).map(str::to_owned)
}

/// Update only the display, without recording an answer or a tool outcome.
pub(crate) fn resume_claude_permission(
    root: &Path,
    request: &FollowRequest,
    host: &ClaimOwner,
    turn: PromptTurn<'_>,
    ours: &str,
    still_busy: impl FnOnce() -> bool,
    ports: &RuntimePorts<'_>,
) -> Result<()> {
    let (address, launch_id) = (&request.address, &request.launch_id);
    let binding_id = request.binding_id();
    commit_followed(
        (root, address, launch_id, &binding_id),
        host,
        ports,
        |resolved, identity, binding, state| {
            // A damaged end record cannot establish that this session is still open.
            if state
                .end
                .into_result()?
                .is_some_and(|end| ends_binding(&end, binding))
                || binding["provider"] != "claude"
                || binding["provider_session_id"] != request.session_id
                || binding["observed_mono_ns"]
                    .as_str()
                    .is_none_or(|start| start >= turn.observed_mono_ns)
            {
                return Ok(Mutation::skipped());
            }
            // Check the pinned activity id before reading clear/prompts/history.
            let Some(notify) = read_record_at(root, "activity", identity)?
                .filter(|activity| activity["event_id"].as_str() == Some(ours))
            else {
                return Ok(Mutation::skipped());
            };
            let clear = read_record_at(root, "activity_clear", identity)?;
            if !uncleared(&notify, clear.as_ref())
                || !latest_prompt(root, identity).is_some_and(|p| turn.matches(&p))
                || claude_permission_event(root, identity, &notify, turn).is_none()
                || !still_busy()
            {
                return Ok(Mutation::skipped());
            }
            let Some(after) = just_after(notify["observed_mono_ns"].as_str().into_iter()) else {
                return Ok(Mutation::skipped());
            };
            let mut base = semantic_activity(notify.clone());
            base["type"] = json!("thinking");
            let written_at = ports.clock.unix_ns20()?;
            resolved.plan_slot_activity(
                identity,
                Some(notify),
                clear.as_ref(),
                &base,
                &after,
                &written_at,
            )
        },
    )
    .map(|_| ())
}

/// What an `agy` turn follower read about steps waiting on the user.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AgyUserWait<'a> {
    Asked {
        observation: &'a str,
        ours: Option<&'a str>,
        child: Option<&'a str>,
    },
    ChildResumed {
        child: &'a str,
        marked: &'a str,
    },
    Resumed {
        ours: &'a str,
    },
}

/// Apply an `agy` command-permission wait or resume read from the status DBs
/// (as of `agy` 1.5.25 command permission prompts run no hook in leads or
/// sub-agents). Checks scope, host, latest prompt, and invocation end under
/// the launch and claim locks before mutating activity or `children.json`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_agy_user_wait(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    host: &ClaimOwner,
    turn: PromptTurn<'_>,
    session_id: &str,
    wait: AgyUserWait<'_>,
    ports: &RuntimePorts<'_>,
) -> Result<LifecycleResult> {
    let written_at = ports.clock.unix_ns20()?;
    let event = ProviderEvent::agy_user_wait(session_id, matches!(wait, AgyUserWait::Asked { .. }));
    let binding_id = event_binding_id(&event, launch_id)?;
    commit_followed(
        (root, address, launch_id, &binding_id),
        host,
        ports,
        |resolved, identity, binding, _| {
            let since = turn
                .invocation_observed_mono_ns
                .unwrap_or(turn.observed_mono_ns);
            let prompt_read = read_prompts(root, identity);
            if !latest_in(&prompt_read).is_some_and(|p| turn.matches(p))
                || read_snapshot(root, identity)?.is_some_and(|s| agy_ended_after(&s, since))
            {
                return Ok(Mutation::skipped());
            }
            let existing = read_record_at(root, "activity", identity)?;
            let clear = read_record_at(root, "activity_clear", identity)?;
            let standing_notify = existing
                .as_ref()
                .filter(|a| a["type"] == "notify" && uncleared(a, clear.as_ref()));
            let mut replacements = Vec::new();
            let target = ChildTarget {
                binding_id: &binding_id,
                binding,
                binding_end: None,
            };
            let mut mark_child = |transition| {
                plan_children_transitions(
                    resolved,
                    &event,
                    target,
                    &written_at,
                    &[transition],
                    &mut replacements,
                )
            };
            let observation = match wait {
                AgyUserWait::ChildResumed { child, marked } => {
                    let Some(order) = just_after(iter::once(marked)) else {
                        return Ok(Mutation::skipped());
                    };
                    let result = mark_child(ChildTransition::Tool {
                        agent_id: child,
                        agent_type: None,
                        order: &order,
                    })?;
                    return Ok(Mutation::replacing(result, replacements));
                }
                AgyUserWait::Asked {
                    observation,
                    ours,
                    child,
                } => {
                    if let Some(child) = child
                        && mark_child(ChildTransition::Permission {
                            agent_id: child,
                            agent_type: None,
                            order: observation,
                        })?
                        .disposition
                            != Disposition::Applied
                    {
                        return Ok(Mutation::ignored());
                    }
                    if let Some(notify) = standing_notify
                        && notify["event_id"].as_str() != ours
                    {
                        return Ok(Mutation::replacing(
                            LifecycleResult::from_record(Disposition::Skipped, Some(notify)),
                            replacements,
                        ));
                    }
                    observation.to_owned()
                }
                AgyUserWait::Resumed { ours } => {
                    let Some(notify) =
                        standing_notify.filter(|n| n["event_id"].as_str() == Some(ours))
                    else {
                        return Ok(Mutation::skipped());
                    };
                    if notify_held_by_child(resolved, &binding_id, notify, None) {
                        return Ok(Mutation::skipped());
                    }
                    let paused = readable(&prompt_read).and_then(|p| p.paused_mono_ns.as_deref());
                    let Some(after) = just_after(
                        notify["observed_mono_ns"]
                            .as_str()
                            .into_iter()
                            .chain(paused),
                    ) else {
                        return Ok(Mutation::skipped());
                    };
                    after
                }
            };
            let mut base = activity_base(resolved, &event, &binding_id)?;
            if matches!(wait, AgyUserWait::Resumed { .. })
                && readable(&prompt_read).is_some_and(|p| p.paused_mono_ns.is_some())
            {
                base["label"] = json!(AGY_PAUSED_LABEL);
            }
            let mut plan = resolved.plan_slot_activity(
                identity,
                existing,
                clear.as_ref(),
                &base,
                &observation,
                &written_at,
            )?;
            if !accepted(&plan.result.result) {
                return Ok(Mutation::plan(plan.result.result));
            }
            replacements.extend(plan.replacements);
            plan.replacements = replacements;
            Ok(plan)
        },
    )
}

/// Record the proved host process of an accepted lead event under the launch
/// and claim locks, returning any write error or invalid-record restart.
fn record_host(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    written_at: &str,
) -> Option<Diagnostic> {
    let host = resolved.host.as_ref()?;
    if event.agent_id.is_some() {
        return None;
    }
    let binding_id = event_binding_id(event, &resolved.launch_id).ok()?;
    let identity = resolved.binding(&binding_id);
    if let RecordRead::Present(stored) = read_record_typed_at(&resolved.root, "host", &identity)
        && host.proof.owns(&stored).unwrap_or(false)
    {
        return None;
    }
    let outcome = resolved.commit_current(|pointer| {
        if binding_id_of(pointer.as_ref()) != Some(binding_id.as_str())
            || resolved.lapsed_now()?.is_some()
        {
            return Ok(CommitPlan::reporting(None));
        }
        let path = identity.path(&resolved.root, "host")?;
        let found = read_or_move_aside(&path, "host", &identity, None)?;
        let stored = match &found {
            Replacing::Present(record) => Some(record),
            Replacing::Missing | Replacing::MovedAside => None,
        };
        let next = crate::host::recorded_host(
            stored,
            &host.proof,
            (&resolved.address, &resolved.launch_id, &binding_id),
            &event.source_event,
            written_at,
            host.processes,
        )?;
        Ok(CommitPlan {
            replacements: next
                .map(|r| Replacement::always(path, r))
                .into_iter()
                .collect(),
            ..CommitPlan::reporting(
                matches!(found, Replacing::MovedAside)
                    .then(|| started_again_diagnostic("host_record")),
            )
        })
    });
    outcome
        .unwrap_or_else(|error| Some(error.diagnostic))
        .map(|diagnostic| diagnostic.with("facet", "host"))
}

struct HoldScope {
    scope: HookScope,
    snapshot: Result<Option<LifecycleSnapshot>>,
    prompts: PromptRecordRead,
}

fn prepare_hold_scope(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
) -> Result<Option<HoldScope>> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    resolved.commit_current(|pointer| {
        let Some(binding) = resolved
            .read_current(pointer)?
            .filter(|b| binding_matches_event(b, &binding_id, event))
        else {
            return Ok(CommitPlan::reporting(None));
        };
        let identity = resolved.binding(&binding_id);
        let end = read_record_at(&resolved.root, "binding_end", &identity)?;
        if resolved.lapsed_now()?.is_some()
            || end.as_ref().is_some_and(|e| ends_binding(e, &binding))
        {
            return Ok(CommitPlan::reporting(None));
        }
        Ok(CommitPlan::reporting(Some(HoldScope {
            scope: HookScope {
                address: resolved.address.clone(),
                launch_id: resolved.launch_id.clone(),
                target: BindingTarget::Binding {
                    binding_id: binding_id.clone(),
                },
            },
            snapshot: read_snapshot(&resolved.root, &identity),
            prompts: read_prompts(&resolved.root, &identity),
        })))
    })
}

fn obtain_hold_notes(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    now: &str,
    request: &check_chain::Request<'_>,
) -> Vec<CheckOutcome> {
    let mut outcomes = check_chain::bypass(request.registrations, Bypass::NotApplicable);
    let Some(phase) = check_phase(event, request) else {
        return outcomes;
    };
    let before_thinking = phase == Phase::BeforeThinking;
    if before_thinking
        && event.source_event == "PreToolUse"
        && tool_call_skips_check(resolved, event, now)
    {
        return outcomes;
    }
    let Ok(Some(HoldScope {
        scope,
        snapshot: history,
        prompts,
    })) = prepare_hold_scope(resolved, event)
    else {
        return check_chain::bypass(request.registrations, Bypass::NoCurrentScope);
    };
    let BindingTarget::Binding { binding_id } = &scope.target;
    if !before_thinking
        && child_waits(resolved, binding_id, |set, end| {
            set.waits_through_stop(end, observation, event.in_flight_task_ids.as_deref())
        })
    {
        return check_chain::bypass(request.registrations, Bypass::ChildWaiting);
    }
    let snapshot = readable(&history);
    let lifecycle = snapshot.map(|s| {
        LifecycleView::assemble(Some(s), None, None, vec![]).with_prompts(readable(&prompts))
    });
    let prospective = event.observation.as_ref().and_then(|draft| {
        let recorded_prompt = latest_in(&prompts);
        if snapshot.is_none() && !(before_thinking && matches!(history, Ok(None))) {
            return None;
        }
        let superseded = snapshot.is_some_and(|s| {
            let continued_at = (!before_thinking)
                .then(|| {
                    agy_continued_at(&resolved.root, &resolved.binding(binding_id), s.provider)
                })
                .flatten();
            (!before_thinking
                && (s.repeats_turn_end(
                    draft,
                    observation,
                    recorded_prompt,
                    continued_at.as_deref(),
                ) || agy_stop_superseded_by_ownership(
                    s.provider,
                    draft,
                    Some(s),
                    false,
                    &prompts,
                )))
                || s.pools
                    .general
                    .observations
                    .iter()
                    .chain(&s.pools.requests.observations)
                    .any(|item| item.observed_mono_ns.as_str() >= observation)
        }) || recorded_prompt
            .is_some_and(|p| p.observed_mono_ns.as_str() >= observation);
        if superseded {
            return None;
        }
        let mut value = serde_json::to_value(draft).ok()?;
        let fields = value.as_object_mut()?;
        fields.remove("written_at_unix_ns");
        fields.remove("turn_end");
        fields.insert("observed_mono_ns".into(), json!(observation));
        Some(value)
    });
    if prospective.is_some()
        && let Some(evidence) = &resolved.evidence
    {
        evidence.borrow_mut().quiet_snapshot = Some(snapshot.map(|s| s.snapshot_id.clone()));
    }
    let mut eligible = Vec::new();
    for (reg, outcome) in request.registrations.iter().zip(&mut outcomes) {
        let reason = match reg.purpose {
            Purpose::Hold if !hold_applies(event, request) => Some(Bypass::NotApplicable),
            Purpose::Hold if !matches!(request.reply, HookContent::Available { .. }) => {
                Some(Bypass::ReplyUnavailable)
            }
            Purpose::Quiet if prospective.is_none() => Some(Bypass::HistoryUnavailable),
            Purpose::Hold | Purpose::Quiet => None,
        };
        match reason {
            Some(reason) => outcome.reason = Some(reason),
            None => eligible.push(reg.clone()),
        }
    }
    let completed = check_chain::run(&eligible, request.budget, |reg, id, deadline| {
        let quiet = reg.purpose == Purpose::Quiet;
        let input = CheckInput {
            schema: 1,
            phase,
            check_id: id,
            check_name: &reg.name,
            scope: &scope,
            provider: event.provider?.as_str(),
            provider_session_id: event.provider_session_id.as_deref()?,
            transcript_path: event.transcript_path.as_deref(),
            source_event: &event.source_event,
            actor: Actor::Lead,
            observed_mono_ns: observation,
            deadline_mono_ns: deadline,
            reply: (!before_thinking).then_some(request.reply),
            background_tasks: (!before_thinking).then_some(request.background_tasks.unwrap_or(&[])),
            prompt: (before_thinking && event.is_lead_prompt).then_some(request.prompt),
            lifecycle: quiet.then_some(lifecycle.as_ref()).flatten(),
            prospective_observation: quiet.then_some(prospective.as_ref()).flatten(),
        };
        let mut bytes = serde_json::to_vec(&input).ok()?;
        bytes.push(b'\n');
        (bytes.len() <= manifest().ok()?.limits.max_json_bytes).then_some(bytes)
    });
    for completed in completed {
        if let Some(outcome) = outcomes.iter_mut().find(|o| o.name == completed.name) {
            *outcome = completed;
        }
    }
    outcomes
}

/// Skip quiet checks on a lead `PreToolUse` when a waiting child holds a notify
/// or a tool already ran since the latest prompt (the first tool call is still
/// asked since as of Claude Code 2.1.331 the prompt row lands after the prompt hook).
fn tool_call_skips_check(resolved: &ResolvedLaunch, event: &ProviderEvent, now: &str) -> bool {
    let Ok(binding_id) = event_binding_id(event, &resolved.launch_id) else {
        return false;
    };
    let identity = resolved.binding(&binding_id);
    let Ok(Some(existing)) = read_record_at(&resolved.root, "activity", &identity) else {
        return false;
    };
    let thinking = existing["type"] == "thinking";
    (thinking || notify_held_by_child(resolved, &binding_id, &existing, None))
        && read_record_at(&resolved.root, "activity_clear", &identity).is_ok_and(|clear| {
            activity_visible(
                &resolved.root,
                &identity,
                Some(&existing),
                clear.as_ref(),
                now,
            )
        })
        && (!thinking || tool_called_since_prompt(&resolved.root, &identity))
}

fn tool_called_since_prompt(root: &Path, identity: &RecordIdentity) -> bool {
    let (Some(prompt), Some(snapshot)) = (
        latest_prompt(root, identity),
        lifecycle_snapshot(root, identity),
    ) else {
        return true;
    };
    snapshot.lead_observations().any(|item| {
        matches!(item.body, ObservationBody::ToolPreflight { .. })
            && item.observed_mono_ns > prompt.observed_mono_ns
    })
}

fn notify_held_by_child(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    activity: &Value,
    transition: Option<ChildTransition<'_>>,
) -> bool {
    activity["type"] == "notify"
        && child_waits(resolved, binding_id, |set, end| {
            set.waits_since_after(end, mono_order(activity), transition)
        })
}

fn hold_applies(event: &ProviderEvent, request: &check_chain::Request<'_>) -> bool {
    event.provider == Some(Provider::Claude)
        && event.source_event == "Stop"
        && event.agent_id.is_none()
        && request
            .background_tasks
            .is_some_and(|tasks| !tasks.is_empty())
}

fn check_phase(event: &ProviderEvent, request: &check_chain::Request<'_>) -> Option<Phase> {
    if event.agent_id.is_some() || !event.provider.is_some_and(Provider::supports_quiet_notes) {
        return None;
    }
    let quiet = check_chain::has_quiet(request.registrations);
    if event.source_event == "Stop"
        && event.activity_type.as_deref() == Some("stop")
        && (quiet || hold_applies(event, request))
    {
        return Some(Phase::BeforeTurnEnd);
    }
    (quiet
        && event.activity_type.as_deref() == Some("thinking")
        && (event.is_lead_prompt || event.source_event == "PreToolUse"))
        .then_some(Phase::BeforeThinking)
}

#[cfg(test)]
mod lifecycle_write_tests {
    use super::*;
    use crate::records::LOCK_TIMEOUT;
    #[test]
    fn failure_of_snapshot_write_reports_partial_state() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/v2/protocol-cases.json")).unwrap();
        let samples = &fixture["record_samples"];
        let root = std::env::temp_dir().join(format!("attention-output-fault-{}", Uuid::new_v4()));
        let address: PaneAddress =
            serde_json::from_value(samples["claim"]["address"].clone()).unwrap();
        let launch_id = samples["claim"]["launch_id"].as_str().unwrap().to_owned();
        let binding_id = samples["binding"]["binding_id"].as_str().unwrap();
        let stop = crate::providers::parse_provider_event(
            "claude",
            "Stop",
            &json!({"hook_event_name":"Stop", "session_id":samples["binding"]["provider_session_id"]}),
            &BTreeMap::new(),
        );
        let evidence = Rc::new(RefCell::new(HookEvidence {
            planned_native: Some(true),
            pending_observation_id: Some("11111111-1111-4111-8111-111111111111".into()),
            pending_observation_kind: Some("response_finished".into()),
            pending_turn_end: Some(TurnEnd {
                status: TurnEndStatus::Recorded,
                held: Some(true),
                hold_checks: vec![CheckOutcome {
                    name: "jev".into(),
                    executable: "/opt/example/check".into(),
                    stage: check_chain::Stage::Completed,
                    elapsed_ms: 240,
                    check_id: Some("22222222-2222-4222-8222-222222222222".into()),
                    exit_code: Some(0),
                    reason: None,
                    note: Some(check_chain::CheckNote::Hold(check_chain::HoldNote {
                        hold: true,
                        answer: "waiting_on_own_work".into(),
                    })),
                }],
            }),
            ..HookEvidence::new(&stop, None)
        }));
        let resolved = ResolvedLaunch {
            evidence: Some(evidence.clone()),
            root: root.clone(),
            address: address.clone(),
            launch_id: launch_id.clone(),
            claim: samples["claim"].clone(),
            host: None,
            publication_diagnostic: None,
        };
        let launch = RecordIdentity::launch(&address, &launch_id);
        let binding = RecordIdentity::binding(&address, &launch_id, binding_id);
        crate::records::atomic_replace(
            &RecordIdentity::pane(&address).path(&root, "claim").unwrap(),
            &samples["claim"],
        )
        .unwrap();
        crate::records::atomic_replace(
            &launch.path(&root, "current_binding").unwrap(),
            &samples["current_binding"],
        )
        .unwrap();
        let mut snapshot = crate::snapshot_fixtures::sample("tool_preflight").clone();
        snapshot["provider"] = json!("claude");
        crate::protocol::validate_record(&snapshot, Some("lifecycle_snapshot")).unwrap();
        let path = binding.path(&root, "lifecycle_snapshot").unwrap();
        crate::records::atomic_replace(
            &binding.path(&root, "binding").unwrap(),
            &samples["binding"],
        )
        .unwrap();
        let restart = "an invalid child presence set was moved aside and started again";
        let mut planned = LifecycleResult::new(Disposition::Applied);
        planned.diagnostic = Some(Diagnostic::new(DiagnosticCode::RecordInvalid, restart));
        let mutation = Mutation {
            result: planned,
            lifecycle_replacement: Some(PreparedRecordWrite::new(path.clone(), &snapshot).unwrap()),
            prompts_replacement: None,
            prompt_record_alone: false,
            prompts_before_lifecycle: false,
        };
        let error = crate::records::with_lock(
            &launch_lock(&root, &address, &launch_id),
            LOCK_TIMEOUT,
            || {
                apply_observed_outputs_with(&resolved, binding_id, &mutation, |_| {
                    Err(AttentionError::state_permissions(
                        "synthetic snapshot write failure",
                    ))
                })
            },
        )
        .unwrap_err();
        assert_eq!(error.diagnostic.context["lifecycle_write"], "unconfirmed");
        assert_eq!(error.diagnostic.context["replaced"]["message"], restart);
        assert!(!path.exists());
        let evidence = evidence.borrow();
        assert_eq!(evidence.persistence.native_state, Persistence::Confirmed);
        assert_eq!(evidence.persistence.activity, Persistence::Confirmed);
        assert_eq!(evidence.persistence.lifecycle, Persistence::Unconfirmed);
        assert!(evidence.observation_id.is_none());
        assert!(evidence.turn_end.is_none());
        drop(evidence);

        // A prompt record that fails to be written after the lifecycle file
        // was is reported as its own write, over what the hook planned, and
        // leaves the lifecycle evidence confirmed.
        let prompts_path = binding.path(&root, "lead_prompts").unwrap();
        let mutation = Mutation {
            prompts_replacement: Some(
                PreparedRecordWrite::new(prompts_path.clone(), &samples["lead_prompts"]).unwrap(),
            ),
            ..mutation
        };
        let error = crate::records::with_lock(
            &launch_lock(&root, &address, &launch_id),
            LOCK_TIMEOUT,
            || {
                // The lifecycle file is written first, then the prompt record.
                let mut writes = 0;
                apply_observed_outputs_with(&resolved, binding_id, &mutation, |write| {
                    writes += 1;
                    if writes == 2 {
                        return Err(AttentionError::state_permissions(
                            "synthetic prompt record write failure",
                        ));
                    }
                    write.apply()
                })
            },
        )
        .unwrap_err();
        assert_eq!(error.diagnostic.context["prompts_write"], "unconfirmed");
        assert!(!error.diagnostic.context.contains_key("lifecycle_write"));
        assert_eq!(error.diagnostic.context["replaced"]["message"], restart);
        assert!(path.exists());
        assert!(!prompts_path.exists());
        let evidence = resolved.evidence.as_ref().unwrap().borrow();
        assert_eq!(evidence.persistence.lifecycle, Persistence::Confirmed);
        assert!(evidence.observation_id.is_some());
        drop(evidence);

        check_agy_writes(&resolved, samples);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn check_agy_writes(resolved: &ResolvedLaunch, samples: &Value) {
        let event = |name: &str, mut data: Value| {
            data["hookEventName"] = json!(name);
            data["conversationId"] = json!("order");
            data["lastUserInput"] = json!("test");
            data["executionId"] = json!("exec-1");
            crate::providers::parse_provider_event("agy", name, &data, &BTreeMap::new())
        };
        let prompt = event(
            "PreInvocation",
            json!({"invocationNum":0, "initialNumSteps":1}),
        );
        let stop = |num| {
            event(
                "Stop",
                json!({
                    "fullyIdle":true, "continuationActive":false,
                    "executionNum":num, "terminationReason":"NO_TOOL_CALL"
                }),
            )
        };
        let first = stop(1);
        let second = stop(2);
        let id = event_binding_id(&prompt, &resolved.launch_id).unwrap();
        let binding = resolved.binding(&id);
        let root = &resolved.root;
        let path = binding.path(root, "lifecycle_snapshot").unwrap();
        let prompts_path = binding.path(root, "lead_prompts").unwrap();
        let mut record = samples["binding"].clone();
        record["binding_id"] = json!(id);
        record["provider"] = json!("agy");
        record["provider_session_id"] = json!("order");
        let mut pointer = samples["current_binding"].clone();
        pointer["binding_id"] = json!(id);
        atomic_replace(&binding.path(root, "binding").unwrap(), &record).unwrap();
        atomic_replace(
            &resolved.launch().path(root, "current_binding").unwrap(),
            &pointer,
        )
        .unwrap();

        // Start from an accepted native action. The planner has to choose
        // which file goes first, including when it repairs an earlier Stop.
        let attempt = |input: &ProviderEvent, stamp: u64, fail_at: usize| {
            let at = format!("{stamp:020}");
            let evidence = Rc::new(RefCell::new(HookEvidence::new(input, None)));
            let launch = ResolvedLaunch {
                evidence: Some(evidence.clone()),
                ..resolved.clone()
            };
            let mut writes = 0;
            let result = commit(
                root,
                &[&launch.launch_lock(), &launch.claim_lock()],
                "current_binding",
                &launch.launch(),
                |_| {
                    let selection = ActivitySelection {
                        binding: &record,
                        end: TurnEndHistory::read(&launch, &id, input, &at),
                        pause_change: None,
                    };
                    Ok(append_observation(
                        &launch,
                        input,
                        &at,
                        &at,
                        Some(selection),
                        Mutation::plan(LifecycleResult::new(Disposition::Applied)),
                    ))
                },
                |mutation| {
                    apply_observed_outputs_with(&launch, &id, mutation, |write| {
                        writes += 1;
                        if writes == fail_at {
                            return Err(AttentionError::state_permissions(
                                "synthetic write failure",
                            ));
                        }
                        write.apply()
                    })
                },
            );
            assert_eq!(writes, if fail_at == 0 { 2 } else { fail_at });
            (result.map(|_| ()), evidence)
        };
        let owner = |input: &ProviderEvent, history: Option<&LifecycleSnapshot>| {
            agy_stop_ownership(
                input.observation.as_ref().unwrap(),
                history,
                false,
                &read_prompts(root, &binding),
            )
        };
        attempt(&prompt, 100, 0).0.unwrap();
        let intact = read_snapshot(root, &binding).unwrap().unwrap();
        let original_prompt = std::fs::read(&prompts_path).unwrap();
        let original_history = std::fs::read(&path).unwrap();

        // Refusing the fresh receipt must leave its execution number retryable.
        let (result, evidence) = attempt(&first, 200, 1);
        assert_eq!(
            result.unwrap_err().diagnostic.context["lifecycle_write"],
            "unconfirmed"
        );
        assert_eq!(std::fs::read(&path).unwrap(), original_history);
        assert_eq!(std::fs::read(&prompts_path).unwrap(), original_prompt);
        assert!(evidence.borrow().turn_end.is_none());
        assert_eq!(owner(&first, Some(&intact)), AgyStopOwnership::Current);
        assert_eq!(owner(&first, None), AgyStopOwnership::Unknown);

        let (result, evidence) = attempt(&first, 200, 2);
        assert_eq!(
            result.unwrap_err().diagnostic.context["prompts_write"],
            "unconfirmed"
        );
        assert_eq!(std::fs::read(&prompts_path).unwrap(), original_prompt);
        assert_eq!(
            evidence.borrow().persistence.lifecycle,
            Persistence::Confirmed
        );
        let saved = read_snapshot(root, &binding).unwrap().unwrap();
        let recorded = saved
            .lead_observations()
            .find(|o| o.ends_turn(Provider::Agy))
            .unwrap();
        assert_eq!(
            recorded.observation_id,
            first.observation.as_ref().unwrap().observation_id
        );
        assert_eq!(
            recorded.turn_end.as_ref().unwrap().status,
            TurnEndStatus::Recorded
        );
        let with_stop = std::fs::read(&path).unwrap();

        // Recovery must save the ordinal before further tool traffic can
        // replace the only record that proves the first Stop happened.
        let tool = event(
            "PreToolUse",
            json!({"toolCall":{"name":"run_command","id":"tool-1"}}),
        );
        let (result, _) = attempt(&tool, 300, 1);
        assert_eq!(
            result.unwrap_err().diagnostic.context["prompts_write"],
            "unconfirmed"
        );
        assert_eq!(std::fs::read(&path).unwrap(), with_stop);
        assert_eq!(std::fs::read(&prompts_path).unwrap(), original_prompt);
        let (result, _) = attempt(&tool, 300, 2);
        assert_eq!(
            result.unwrap_err().diagnostic.context["lifecycle_write"],
            "unconfirmed"
        );
        assert_eq!(std::fs::read(&path).unwrap(), with_stop);
        assert_eq!(
            read_prompts(root, &binding)
                .unwrap()
                .unwrap()
                .last_execution_num,
            Some(1)
        );
        assert_eq!(owner(&first, None), AgyStopOwnership::Stale);
        assert_eq!(owner(&second, None), AgyStopOwnership::Unknown);
        assert_eq!(owner(&second, Some(&intact)), AgyStopOwnership::Current);
    }
}
