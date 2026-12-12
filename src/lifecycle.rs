//! Pure lifecycle decisions and their record-application boundary.

pub mod outcome;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::iter;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::children::{ChildPresenceSet, ChildTransition, EndMark};
use crate::hold_check::{self, Bypass, HoldCheckInput, HoldCheckOutcome, Phase};
use crate::identity::{PaneAddress, canonical_uuid, pane_address};
use crate::launch::{ClaimOwner, OwnerState, owner_state};
use crate::lifecycle::outcome::{
    AdmittedHook, BindingTarget, HookPersistence, HookScope, Persistence,
};
use crate::observations::{
    AnsweredQuestion, LeadPrompts, LifecycleObservation, LifecycleSnapshot, ObservationPools,
    PromptReference, TurnEnd, TurnEndStatus,
};
use crate::protocol::{
    AttentionError, Diagnostic, DiagnosticCode, Disposition, Provider, Result, elapsed_beyond,
    free_of_control, manifest,
};
use crate::providers::{ProviderAction, ProviderEvent};
use crate::records::{
    BindingState, CommitPlan, FileRecords, LOCK_TIMEOUT, PLUGIN_LOCK_TIMEOUT, PreparedRecordWrite,
    RecordIdentity, RecordRead, Replacement, atomic_replace, claim_lock, collect_binding_files,
    commit, commit_waiting, ends_binding, launch_lock, pane_dir, read_claim, read_record,
    read_record_at, read_record_typed, read_record_typed_at, removal_confined, remove_file_durable,
    review_lock, reviews_dir, session_binding_files, session_entry, session_entry_path,
    session_index_marker, session_index_path, session_registration_lock, state_root,
    turn_follower_lock, with_lock, within_read_bound,
};
use crate::turn_follower::{
    AgyTurn, ClaudeTurn, CodexTurn, FOLLOWER_SOURCES, FollowRequest, FollowedTurn,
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
    pub hold_checks: Vec<HoldCheckOutcome>,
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
    hold_checks: Vec<HoldCheckOutcome>,
    /// The lifecycle snapshot id a quiet check read, `Some(None)` when the
    /// binding had recorded none yet; checked again under the writer locks.
    quiet_snapshot: Option<Option<String>>,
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
    if evidence.persistence.native_state != Persistence::NotRequested {
        evidence.persistence.native_state =
            if admitted && !evidence.native_refused && !evidence.activity_refused {
                Persistence::Confirmed
            } else {
                Persistence::Rejected
            };
    }
    if evidence.persistence.activity != Persistence::NotRequested {
        evidence.persistence.activity = if admitted && !evidence.activity_refused {
            Persistence::Confirmed
        } else {
            Persistence::Rejected
        };
    }
    let context = (|| -> Result<Option<AdmittedHook>> {
        // The same fence the native write passed: an agent's own claim is
        // admitted only while its process still proves itself.
        if resolved.lapsed_now()?.is_some() {
            return Ok(None);
        }
        let pointer = read_record_at(&resolved.root, "current_binding", &resolved.launch())?;
        let Some(binding) = read_current(
            &resolved.root,
            pointer,
            &resolved.address,
            &resolved.launch_id,
        )?
        .filter(|binding| binding["binding_id"].as_str() == Some(binding_id)) else {
            return Ok(None);
        };
        let event = &evidence.event;
        if binding["provider"].as_str() != event.provider.map(|p| p.as_str())
            || binding["provider_session_id"].as_str() != event.provider_session_id.as_deref()
        {
            return Ok(None);
        }
        let actor = event
            .observation
            .as_ref()
            .map(|o| o.actor.clone())
            .unwrap_or_else(|| match &event.agent_id {
                Some(id) => crate::observations::Actor::Child {
                    agent_id: id.clone(),
                    agent_key: crate::protocol::sha256_hex(id.as_bytes()),
                },
                None => crate::observations::Actor::Lead,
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
    })();
    evidence.admission = context.ok().flatten();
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

    fn diagnosed(disposition: Disposition, code: DiagnosticCode, message: &str) -> Self {
        let mut result = Self::new(disposition);
        result.diagnostic = Some(Diagnostic::new(code, message));
        result
    }

    fn ignored_error(error: AttentionError) -> Self {
        let mut result = Self::new(Disposition::Ignored);
        result.diagnostic = Some(error.diagnostic);
        result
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
    proof: crate::launch::HostProof,
    env: &'a BTreeMap<String, String>,
    processes: &'a dyn crate::wezterm::ProcessInspector,
    tty: &'a dyn crate::wezterm::TtyWriter,
}

impl ResolvedLaunch<'_> {
    fn claim_lock(&self) -> PathBuf {
        claim_lock(&self.root, &self.address)
    }

    fn launch_lock(&self) -> PathBuf {
        launch_lock(&self.root, &self.address, &self.launch_id)
    }

    /// The identity of this launch's own records.
    fn launch(&self) -> RecordIdentity {
        RecordIdentity::launch(&self.address, &self.launch_id)
    }

    /// The identity of the records of this launch's binding `binding_id`.
    fn binding(&self, binding_id: &str) -> RecordIdentity {
        RecordIdentity::binding(&self.address, &self.launch_id, binding_id)
    }

    /// Why this event may no longer write, given the pane's claim as read
    /// under this launch's lock and then the claim lock.
    ///
    /// The claim must be exactly the one the event was resolved against, and
    /// an event that carried no launch id must still come from the agent
    /// process that proved it. Otherwise the event is refused outright: it
    /// writes nothing, and never continues into whatever launch holds the
    /// pane now.
    fn lapsed(&self, current: Option<&Value>) -> Option<LifecycleResult> {
        if current != Some(&self.claim) {
            return Some(LifecycleResult::diagnosed(
                Disposition::Ignored,
                DiagnosticCode::ClaimStale,
                "the pane's claim changed after this event was resolved",
            ));
        }
        let host = self.host.as_ref()?;
        host.proof
            .confirm(host.env, host.processes, host.tty, &self.address)
            .err()
            .map(LifecycleResult::ignored_error)
    }

    /// [`Self::lapsed`] for a caller whose commit did not read the claim.
    fn lapsed_now(&self) -> Result<Option<LifecycleResult>> {
        Ok(self.lapsed(read_claim(&self.root, &self.address)?.as_ref()))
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
    fn plain(result: LifecycleResult) -> Self {
        Self {
            result,
            lifecycle_replacement: None,
            prompts_replacement: None,
            prompt_record_alone: false,
            prompts_before_lifecycle: false,
        }
    }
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
        && crate::launch::ClaimMode::of(claim)
            .is_ok_and(|mode| mode == crate::launch::ClaimMode::Shell)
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
        .ok_or_else(|| {
            AttentionError::new(
                DiagnosticCode::RecordInvalid,
                "current binding pointer is invalid",
            )
        })?;
    read_record_at(
        root,
        "binding",
        &RecordIdentity::binding(address, launch_id, binding_id),
    )?
    .map(Some)
    .ok_or_else(|| {
        AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "current binding record is missing",
        )
    })
}

fn event_provider(event: &ProviderEvent) -> Result<Provider> {
    event
        .provider
        .ok_or_else(|| AttentionError::new(DiagnosticCode::RecordInvalid, "provider is missing"))
}

fn provider_name(event: &ProviderEvent) -> Result<&'static str> {
    event_provider(event).map(Provider::as_str)
}

fn event_binding_id(event: &ProviderEvent, launch_id: &str) -> Result<String> {
    let session = event.provider_session_id.as_deref().ok_or_else(|| {
        AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "provider session id is missing",
        )
    })?;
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
    let Some(claim) = inherited_claim(&root, &address, &launch_id)? else {
        return Ok(None);
    };
    Ok(Some(ResolvedLaunch {
        evidence: None,
        root,
        address,
        launch_id,
        claim,
        host: None,
        publication_diagnostic: None,
    }))
}

/// Resolve the launch an agent event belongs to.
///
/// An inherited `WEZTERM_ATTENTION_LAUNCH_ID` decides which launch: it
/// matches the pane's claim, or the event is refused, whatever else is true.
/// A matching one is still refused when the agent its hook names does not
/// run on that claim's terminal; see
/// [`crate::launch::confirm_inherited_host`]. Without one the event resolves
/// only against a claim its own agent process holds; see
/// [`crate::launch::self_owned_launch`]. Nothing here ever finds a launch by
/// the terminal alone.
fn resolve_launch<'a>(
    event: &ProviderEvent,
    env: &'a BTreeMap<String, String>,
    ports: &RuntimePorts<'a>,
) -> Result<ResolvedLaunch<'a>> {
    let root = state_root(env)?;
    let (address, _) = pane_address(env)?;
    let claim = read_claim(&root, &address)?;
    if let Some(inherited) = env.get("WEZTERM_ATTENTION_LAUNCH_ID") {
        let inherited = canonical_uuid(Some(inherited), "WEZTERM_ATTENTION_LAUNCH_ID")?;
        return match claim {
            Some(claim) if inherited_claim_matches(&claim, &address, &inherited) => {
                let host = crate::launch::confirm_inherited_host(env, ports, &address, &claim)?
                    .map(|proof| HostCheck {
                        proof,
                        env,
                        processes: ports.processes,
                        tty: ports.tty,
                    });
                Ok(ResolvedLaunch {
                    evidence: None,
                    root,
                    address,
                    launch_id: inherited,
                    claim,
                    host,
                    publication_diagnostic: None,
                })
            }
            _ => Err(AttentionError::new(
                DiagnosticCode::ClaimStale,
                "inherited launch does not match the pane claim",
            )),
        };
    }
    let self_claim_mode = if event.action == ProviderAction::Binding {
        crate::launch::SelfClaimMode::Claim
    } else if event.lazy_binding {
        crate::launch::SelfClaimMode::ReuseOrClaim
    } else {
        crate::launch::SelfClaimMode::RequireExisting
    };
    let resolved = crate::launch::self_owned_launch(env, ports, &address, claim, self_claim_mode)?;
    let launch_id = crate::launch::claim_launch_id(&resolved.claim)?;
    Ok(ResolvedLaunch {
        evidence: None,
        root,
        address,
        launch_id,
        claim: resolved.claim,
        host: Some(HostCheck {
            proof: resolved.proof,
            env,
            processes: ports.processes,
            tty: ports.tty,
        }),
        publication_diagnostic: resolved.publication_diagnostic,
    })
}

fn binding_facts(event: &ProviderEvent) -> Vec<(&'static str, String)> {
    [
        ("transcript_path", event.transcript_path.as_ref()),
        ("cwd", event.cwd.as_ref()),
        ("config_dir", event.config_dir.as_ref()),
        ("model", event.model.as_ref()),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|value| (name, value.clone())))
    .collect()
}

fn binding_mutation(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
) -> Result<Mutation> {
    let provider = event_provider(event)?;
    let session = event.provider_session_id.as_deref().ok_or_else(|| {
        AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "binding event has no provider session",
        )
    })?;
    with_lock(
        &session_registration_lock(&resolved.root, provider.as_str(), session),
        LOCK_TIMEOUT,
        || {
            let prior = if event.start_source.as_deref() == Some("resume") {
                resume_review_source(resolved, provider.as_str(), session)
            } else {
                Ok(None)
            };
            let (prior, diagnostic) = match prior {
                Ok(prior) => (prior, None),
                Err(error) => (None, Some(error.diagnostic.with("facet", "review_carry"))),
            };
            let mut result = binding_mutation_for_session(
                resolved,
                event,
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

fn resume_review_source(
    resolved: &ResolvedLaunch,
    provider: &str,
    session: &str,
) -> Result<Option<ResumeReview>> {
    let root = &resolved.root;
    let files = match session_binding_files(root, provider, session) {
        Some(files) => files,
        None => {
            let mut files = Vec::new();
            let mut diagnostics = Vec::new();
            collect_binding_files(root, &mut files, &mut diagnostics);
            if !diagnostics.is_empty() {
                return Err(AttentionError::new(
                    DiagnosticCode::StatePermissions,
                    "prior session bindings could not all be read",
                ));
            }
            files
        }
    };
    let mut latest: Option<Value> = None;
    let mut tied = false;
    for file in files {
        let identity = RecordIdentity::from_state_path(root, &file, "binding")?;
        let Some(binding) = read_record(&file, Some("binding"), &identity)? else {
            continue;
        };
        if binding["provider"] != provider || binding["provider_session_id"] != session {
            continue;
        }
        let order = binding["written_at_unix_ns"].as_str().unwrap_or("");
        match latest
            .as_ref()
            .map(|old| order.cmp(old["written_at_unix_ns"].as_str().unwrap_or("")))
        {
            None | Some(std::cmp::Ordering::Greater) => {
                latest = Some(binding);
                tied = false;
            }
            Some(std::cmp::Ordering::Equal) => tied = true,
            Some(std::cmp::Ordering::Less) => {}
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
    let Some(socket) =
        crate::presence::recorded_socket(root, &address.realm_id, &address.incarnation_id)?
    else {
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
        use crate::presence::{RecordedServer, SocketChange, recorded_server};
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
        Ok(vec![
            launch_lock(root, &self.address, &self.launch_id),
            claim_lock(root, &self.address),
            review_slot(root, &self.address, USER_REVIEW_OWNER)?.lock,
        ])
    }

    fn prepare(&self, resolved: &ResolvedLaunch) -> Result<Option<(PathBuf, Replacement)>> {
        let root = &resolved.root;
        if !self.server_retired(root)? {
            return Ok(None);
        }
        let identity = RecordIdentity::binding(&self.address, &self.launch_id, &self.binding_id);
        if read_record_at(root, "binding", &identity)?.as_ref() != Some(&self.binding) {
            return Ok(None);
        }
        let claim = read_claim(root, &self.address)?;
        if claim
            .as_ref()
            .is_none_or(|claim| !record_matches_launch(claim, &self.address, &self.launch_id))
        {
            return Ok(None);
        }
        let pointer = read_record_at(
            root,
            "current_binding",
            &RecordIdentity::launch(&self.address, &self.launch_id),
        )?;
        if pointer.as_ref().and_then(|p| p["binding_id"].as_str()) != Some(self.binding_id.as_str())
        {
            return Ok(None);
        }
        let source = review_slot(root, &self.address, USER_REVIEW_OWNER)?;
        let Some(_) = read_record(&source.path, Some("review"), &source.identity)? else {
            return Ok(None);
        };
        let destination = review_slot(root, &resolved.address, USER_REVIEW_OWNER)?;
        // Preserve an existing destination flag, including its event identity.
        let record = match read_record(&destination.path, Some("review"), &destination.identity)? {
            Some(record) => record,
            None => {
                destination
                    .plan(FlagChange::Set)?
                    .replacements
                    .into_iter()
                    .next()
                    .ok_or_else(|| {
                        AttentionError::new(
                            DiagnosticCode::RecordInvalid,
                            "user review replacement is missing",
                        )
                    })?
                    .value
            }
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
        return Err(AttentionError::new(
            DiagnosticCode::StatePermissions,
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

fn binding_mutation_for_session(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
    prior: Option<&ResumeReview>,
) -> Result<Mutation> {
    let provider = event_provider(event)?;
    let session = event.provider_session_id.as_deref().ok_or_else(|| {
        AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "binding event has no provider session",
        )
    })?;
    let source = event.start_source.as_deref().ok_or_else(|| {
        AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "binding event has no start source",
        )
    })?;
    let binding_id = binding_id(provider.as_str(), session, &resolved.launch_id);
    let binding_path = resolved
        .binding(&binding_id)
        .path(&resolved.root, "binding")?;
    let pointer_path = resolved.launch().path(&resolved.root, "current_binding")?;
    let mut locks = vec![resolved.launch_lock(), resolved.claim_lock()];
    if let Some(prior) = prior {
        locks.push(review_slot(&resolved.root, &resolved.address, USER_REVIEW_OWNER)?.lock);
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
                return Ok(CommitPlan::reporting(Mutation::plain(lapsed)));
            }
            let current = read_current(
                &resolved.root,
                pointer.clone(),
                &resolved.address,
                &resolved.launch_id,
            )?;
            let existing =
                read_record_at(&resolved.root, "binding", &resolved.binding(&binding_id))?;
            let is_new_binding = existing.is_none();
            if let Some(current) = &current
                && current.get("binding_id").and_then(Value::as_str) != Some(binding_id.as_str())
            {
                let current_order = current["observed_mono_ns"].as_str().unwrap_or("");
                if observation < current_order {
                    return Ok(CommitPlan::reporting(Mutation::plain(
                        LifecycleResult::diagnosed(
                            Disposition::Ignored,
                            DiagnosticCode::BindingConflict,
                            "older binding selection was ignored",
                        ),
                    )));
                }
                if observation == current_order {
                    return Ok(CommitPlan::reporting(Mutation::plain(
                        LifecycleResult::diagnosed(
                            Disposition::Conflict,
                            DiagnosticCode::BindingConflict,
                            "equal binding order names a different binding",
                        ),
                    )));
                }
                let current_id = current["binding_id"].as_str().unwrap_or("");
                let current_end =
                    read_record_at(&resolved.root, "binding_end", &resolved.binding(current_id))?;
                let current_ended = current_end
                    .as_ref()
                    .is_some_and(|end| ends_binding(end, current));
                let resumed = matches!(source, "resume" | "clear" | "fork");
                let replace = current_ended
                    || match provider {
                        Provider::Claude => resumed,
                        // As of Codex 0.162.0 an ephemeral session, such as the
                        // memory consolidation worker the same process runs,
                        // names no transcript and is no conversation of the pane.
                        Provider::Codex => {
                            resumed
                                || (source == "startup"
                                    && event.transcript_path.is_some()
                                    && started_by_recorded_host(resolved, current_id))
                        }
                        Provider::Pi => matches!(source, "new" | "resume" | "fork"),
                        // As of agy 1.5.16, `/new` and `/clear` start a new
                        // conversation in the same host process with no
                        // SessionEnd hook, and `--resume` binds on its first
                        // PreInvocation; replacing an active binding requires
                        // a transcript path and the recorded host proof.
                        Provider::Agy => {
                            event.transcript_path.is_some()
                                && started_by_recorded_host(resolved, current_id)
                        }
                    };
                if matches!(source, "compact" | "reload") || !replace {
                    return Ok(CommitPlan::reporting(Mutation::plain(
                        LifecycleResult::diagnosed(
                            Disposition::Conflict,
                            DiagnosticCode::BindingConflict,
                            "provider start cannot replace the active binding",
                        ),
                    )));
                }
            }

            let pointer_record = json!({
                "kind": "current_binding",
                "schema": manifest()?.record_schema,
                "address": resolved.address,
                "launch_id": resolved.launch_id,
                "binding_id": binding_id,
            });
            let mut replacements = Vec::new();
            let result = if let Some(mut existing) = existing {
                let existing_order = existing["observed_mono_ns"].as_str().unwrap_or("");
                if observation < existing_order {
                    LifecycleResult::diagnosed(
                        Disposition::Ignored,
                        DiagnosticCode::BindingConflict,
                        "older binding observation was ignored",
                    )
                } else if observation == existing_order {
                    let conflicts = binding_facts(event).iter().any(|(field, value)| {
                        existing.get(*field).and_then(Value::as_str) != Some(value)
                    });
                    if conflicts {
                        LifecycleResult::diagnosed(
                            Disposition::Conflict,
                            DiagnosticCode::BindingConflict,
                            "equal binding order has different facts",
                        )
                    } else {
                        if pointer
                            .as_ref()
                            .and_then(|value| value.get("binding_id"))
                            .and_then(Value::as_str)
                            != Some(binding_id.as_str())
                        {
                            replacements
                                .push(Replacement::always(pointer_path.clone(), pointer_record));
                        }
                        let mut result = LifecycleResult::new(Disposition::Confirmed);
                        result.event_id = existing["event_id"].as_str().map(str::to_owned);
                        result
                    }
                } else {
                    let event_id = Uuid::new_v4().to_string();
                    existing["event_id"] = json!(event_id);
                    existing["observed_mono_ns"] = json!(observation);
                    existing["written_at_unix_ns"] = json!(written_at);
                    replacements.push(Replacement::always(binding_path.clone(), existing));
                    replacements.push(Replacement::if_different(
                        pointer_path.clone(),
                        pointer_record,
                    ));
                    let mut result = LifecycleResult::new(Disposition::Confirmed);
                    result.event_id = Some(event_id);
                    result
                }
            } else {
                let event_id = Uuid::new_v4().to_string();
                let mut record = json!({
                    "kind": "binding",
                    "schema": manifest()?.record_schema,
                    "address": resolved.address,
                    "launch_id": resolved.launch_id,
                    "binding_id": binding_id,
                    "event_id": event_id,
                    "provider": provider.as_str(),
                    "provider_session_id": session,
                    "start_source": source,
                    "observed_mono_ns": observation,
                    "written_at_unix_ns": written_at,
                    "writer_version": manifest()?.writer_version,
                });
                for (field, value) in binding_facts(event) {
                    record[field] = json!(value);
                }
                replacements.push(Replacement::always(binding_path.clone(), record));
                replacements.push(Replacement::always(pointer_path.clone(), pointer_record));
                let mut result = LifecycleResult::new(if current.is_some() {
                    Disposition::Replaced
                } else {
                    Disposition::Applied
                });
                result.event_id = Some(event_id);
                result
            };
            // The session index names every binding this writer keeps, in
            // the commit that keeps it. The entry is written first: a commit
            // that stops after it leaves an entry whose binding is missing,
            // which a reader takes as no record, never a binding the index
            // does not name.
            if matches!(
                result.disposition,
                Disposition::Applied | Disposition::Replaced | Disposition::Confirmed
            ) {
                replacements.insert(
                    0,
                    Replacement::if_different(
                        session_entry_path(
                            &resolved.root,
                            provider.as_str(),
                            session,
                            &resolved.address,
                            &resolved.launch_id,
                            &binding_id,
                        ),
                        session_entry(&resolved.address, &resolved.launch_id, &binding_id)?,
                    ),
                );
            }
            let mut result = result;
            if is_new_binding
                && matches!(
                    result.disposition,
                    Disposition::Applied | Disposition::Replaced
                )
                && let Some(prior) = prior
            {
                match prior.prepare(resolved) {
                    Ok(prepared) => *carry.borrow_mut() = prepared,
                    Err(error) => {
                        result.diagnostic = Some(error.diagnostic.with("facet", "review_carry"))
                    }
                }
            }
            Ok(CommitPlan {
                replacements,
                ..CommitPlan::reporting(Mutation::plain(result))
            })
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
    let activity_type = event.activity_type.as_deref().ok_or_else(|| {
        AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "provider activity type is missing",
        )
    })?;
    if !manifest()?.enums.activity_types.contains(activity_type) {
        return Err(AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "provider activity type is invalid",
        ));
    }
    let mut value = json!({
        "kind": "activity",
        "schema": manifest()?.record_schema,
        "address": resolved.address,
        "launch_id": resolved.launch_id,
        "target": {"kind": "binding", "binding_id": binding_id},
        "type": activity_type,
        "source": provider_name(event)?,
    });
    if let Some(label) = &event.label {
        value["label"] = json!(label);
    }
    if let Some(evidence) = &resolved.evidence {
        let notes = hold_check::notes(&evidence.borrow().hold_checks);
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

// An acknowledgement names the `event_id` the user was shown in `ack.json`, and
// the plugin shows nothing for that id again, so an acknowledged activity is no
// longer on screen: repeating the same semantic activity has to publish a fresh
// `event_id` rather than report the acknowledged one as still current. The
// acknowledgement is the user's record, not a hook's, so an unreadable one
// counts as no acknowledgement instead of failing the event.
fn acknowledged(root: &Path, identity: &RecordIdentity, existing: &Value) -> bool {
    let RecordRead::Present(ack) = read_record_typed_at(root, "acknowledgement", identity) else {
        return false;
    };
    let Some(event_id) = existing["event_id"].as_str() else {
        return false;
    };
    ack["target"] == existing["target"] && ack["activity_event_id"].as_str() == Some(event_id)
}

/// Whether `activity` is a turn end the user is called to see: a stop that
/// neither a hold check holds nor a quiet check proved an application's.
fn stop_to_see(activity: &Value) -> bool {
    let notes = activity["hold_notes"].as_object();
    activity["type"] == "stop"
        && !notes.is_some_and(|notes| {
            notes
                .values()
                .any(|note| note["hold"] == true || note["quiet"] == true)
        })
}

/// Whether a quiet check proved the turn of `activity` an application's.
fn quiet_activity(activity: &Value) -> bool {
    activity["hold_notes"]
        .as_object()
        .is_some_and(|notes| notes.values().any(|note| note["quiet"] == true))
}

/// The stop the user has not seen that `existing`, the activity a new
/// activity of `source` replaces in its slot, leaves for that new one to
/// keep: `existing` itself, when it is a stop of that same source the user
/// is called to see and still shown, or the stop it already keeps, while
/// neither the slot's clear nor the user's acknowledgement covers it or
/// `existing`. Another publisher's stop is not copied, since only its own
/// `mark clear` withdraws it, and neither is a stop with a time limit, since
/// the copy has none.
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
    clear.is_some_and(|clear| observation <= clear["observed_mono_ns"].as_str().unwrap_or(""))
}

/// Whether `activity` is newer than the clear watermark `clear` of its slot.
fn uncleared(activity: &Value, clear: Option<&Value>) -> bool {
    !covered_by_clear(activity["observed_mono_ns"].as_str().unwrap_or(""), clear)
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
    Ok(
        match current
            .and_then(|record| record.get("binding_id"))
            .and_then(Value::as_str)
        {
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
        },
    )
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

// Repeated thinking can keep the activity stamp unchanged. The lead's
// recorded events still show whether it advanced while a check ran: its
// pooled observations, and the prompt record's latest prompt, where alone
// a prompt typed while its turn runs is kept.
fn has_newer_lead_observation(
    snapshot: Option<&LifecycleSnapshot>,
    prompt: Option<&PromptReference>,
    observation: &str,
) -> bool {
    if prompt.is_some_and(|prompt| prompt.observed_mono_ns.as_str() > observation) {
        return true;
    }
    snapshot.is_some_and(|snapshot| {
        snapshot
            .lead_observations()
            .any(|event| event.observed_mono_ns.as_str() > observation)
    })
}

fn turn_end_draft(event: &ProviderEvent) -> Option<&LifecycleObservation> {
    let provider = event.provider?;
    event
        .observation
        .as_ref()
        .filter(|draft| draft.ends_turn(provider))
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

/// What a turn end reports when newer native state already stands: it is
/// kept as superseded, and the activity is left alone.
fn turn_end_superseded() -> LifecycleResult {
    LifecycleResult::diagnosed(
        Disposition::Ignored,
        DiagnosticCode::BindingConflict,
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

/// The one ordering every activity writer applies. An activity with content
/// `base`, observed at `observation`, meets the activity `existing` in its
/// slot and the slot's `clear` watermark. The same content still `visible`
/// is a replay of it, and a replay of an activity with a time limit renews
/// it: the limit starts again from this write. A `held` activity keeps the
/// slot; otherwise the later observation takes the slot, unless the clear
/// already covers it. An equal observation with other content is a conflict.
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
    let covered = || covered_by_clear(observation, clear);
    if let Some(existing) = existing {
        if visible && semantic_activity(existing.clone()) == *base {
            let mut result = LifecycleResult::new(Disposition::Skipped);
            result.event_id = existing["event_id"].as_str().map(str::to_owned);
            if existing.get("ttl_ms").is_none() {
                return kept(result, Some(existing));
            }
            result.disposition = Disposition::Renewed;
            let mut renewed = existing;
            renewed["written_at_unix_ns"] = json!(written_at);
            return ActivityOutcome {
                result,
                standing: Some(renewed.clone()),
                written: Some(renewed),
            };
        }
        if held {
            return kept(LifecycleResult::new(Disposition::Ignored), Some(existing));
        }
        let order = existing["observed_mono_ns"].as_str().unwrap_or("");
        if observation < order {
            return kept(LifecycleResult::new(Disposition::Ignored), Some(existing));
        }
        if observation == order {
            return kept(
                LifecycleResult::diagnosed(
                    Disposition::Conflict,
                    DiagnosticCode::RecordInvalid,
                    "equal activity order has different content",
                ),
                Some(existing),
            );
        }
        if covered() {
            return kept(
                LifecycleResult::diagnosed(
                    Disposition::Ignored,
                    DiagnosticCode::BindingConflict,
                    "activity observation is covered by activity clear",
                ),
                Some(existing),
            );
        }
    } else if covered() {
        return kept(
            LifecycleResult::diagnosed(
                Disposition::Ignored,
                DiagnosticCode::BindingConflict,
                "activity observation is covered by activity clear",
            ),
            None,
        );
    }
    let event_id = Uuid::new_v4().to_string();
    let mut record = base.clone();
    record["event_id"] = json!(event_id);
    record["observed_mono_ns"] = json!(observation);
    record["written_at_unix_ns"] = json!(written_at);
    let mut result = LifecycleResult::new(Disposition::Applied);
    result.event_id = Some(event_id);
    ActivityOutcome {
        result,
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

// Called inside the selected launch's lock, after `ResolvedLaunch::lapsed`
// passed there, so the claim is still the one the event was resolved against.
// Rich rejection does not discard an independently valid legacy mutation, and
// the sidecars are written last, the prompt record after the lifecycle file.
fn append_observation(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
    mut plan: CommitPlan<Mutation>,
) -> CommitPlan<Mutation> {
    if let Some(evidence) = &resolved.evidence {
        evidence.borrow_mut().planned_native = Some(accepted(&plan.result.result));
    }
    let mut moved_aside = None;
    let mut prompts_problem = None;
    let mut prompts_replacement = None;
    let mut prompt_record_alone = false;
    let mut prompts_before_lifecycle = false;
    let prepared = (|| -> Result<Option<PreparedRecordWrite>> {
        if let Some(diagnostic) = &event.observation_diagnostic {
            return Err(AttentionError {
                diagnostic: diagnostic.clone(),
                exit_code: 3,
            });
        }
        let Some(draft) = &event.observation else {
            if event.provider == Some(Provider::Agy)
                && event.continues_turn
                && accepted(&plan.result.result)
                && let Ok(binding_id) = event_binding_id(event, &resolved.launch_id)
            {
                let identity = resolved.binding(&binding_id);
                if let Some(snapshot) = lifecycle_snapshot(&resolved.root, &identity) {
                    let prompt_read = read_latest_prompt(&resolved.root, &identity);
                    if let Some(recovery) = pending_agy_guard_recovery(&snapshot, &prompt_read) {
                        let (write, restarted) = prepare_agy_guard_write(
                            resolved,
                            &identity,
                            &binding_id,
                            recovery.prompt_to_heal.as_ref(),
                            recovery
                                .execution_end
                                .as_ref()
                                .map(|(id, num)| (id.as_str(), *num)),
                            recovery.pooled_prompt.as_ref(),
                            false,
                        )?;
                        prompts_problem =
                            restarted.then(|| started_again_diagnostic("prompt_record"));
                        prompts_replacement = write;
                    }
                }
            }
            return Ok(None);
        };
        let binding_id = event_binding_id(event, &resolved.launch_id)?;
        let pointer = read_record_at(&resolved.root, "current_binding", &resolved.launch())?;
        let binding = read_current(
            &resolved.root,
            pointer,
            &resolved.address,
            &resolved.launch_id,
        )?;
        if binding
            .as_ref()
            .is_none_or(|record| record["binding_id"].as_str() != Some(binding_id.as_str()))
        {
            return Err(AttentionError::new(
                DiagnosticCode::ClaimStale,
                "lifecycle binding changed",
            ));
        }
        let identity = resolved.binding(&binding_id);
        // The lead and its children keep separate snapshots, so however much
        // the children record, none of it can evict the lead's evidence.
        let kind = match draft.actor {
            crate::observations::Actor::Lead => "lifecycle_snapshot",
            crate::observations::Actor::Child { .. } => "child_lifecycle_snapshot",
        };
        let path = identity.path(&resolved.root, kind)?;
        let provider = event_provider(event)?;
        let found = read_or_move_aside(&path, kind, &identity, Some(provider))?;
        let mut pools = ObservationPools::default();
        if let Replacing::MovedAside = found {
            moved_aside = Some(kind);
            // Readers no longer see what the invalid file held, so both pools
            // of the new one start with a floor just below this observation:
            // they then see that evidence as evicted, not as never recorded.
            let floor = observation
                .parse::<u128>()
                .ok()
                .and_then(|order| order.checked_sub(1))
                .map(|order| format!("{order:020}"));
            pools.requests.retention_floor_mono_ns.clone_from(&floor);
            pools.general.retention_floor_mono_ns = floor;
        }
        let snapshot_was_lost = matches!(found, Replacing::Missing | Replacing::MovedAside);
        let mut snapshot = match found {
            Replacing::Present(value) => serde_json::from_value::<LifecycleSnapshot>(value)
                .map_err(|_| {
                    AttentionError::new(
                        DiagnosticCode::RecordInvalid,
                        "lifecycle snapshot is invalid",
                    )
                })?,
            Replacing::Missing | Replacing::MovedAside => LifecycleSnapshot {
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
        };
        let mut candidate = draft.clone();
        candidate.observed_mono_ns = observation.to_owned();
        candidate.written_at_unix_ns = written_at.to_owned();
        let ends_turn = candidate.ends_turn(provider);
        if ends_turn {
            let checks = resolved
                .evidence
                .as_ref()
                .map(|cell| cell.borrow().hold_checks.clone())
                .unwrap_or_default();
            let recorded = accepted(&plan.result.result);
            candidate.turn_end = Some(TurnEnd {
                status: if recorded {
                    TurnEndStatus::Recorded
                } else {
                    TurnEndStatus::Superseded
                },
                held: Some(
                    recorded
                        && checks
                            .iter()
                            .any(|check| check.note.as_ref().is_some_and(|note| note.holds())),
                ),
                hold_checks: checks,
            });
        }
        let key = candidate.storage_key();
        let pending_end = candidate.turn_end.clone();
        let lead_prompt = candidate
            .is_lead_prompt()
            .then(|| PromptReference::of_for(provider, &candidate));
        // Every lead prompt reaches the prompt record, the ones this file
        // will not store too: the general pool keeps one prompt per turn id,
        // and a prompt typed while a turn runs, an answer among them (see
        // `PromptAnswer`), carries that turn's id. A record that cannot be
        // prepared is reported and left as it is; a prompt the pool stores is
        // written without it, and one the record alone would store is
        // rejected.
        if let Some(prompt) = &lead_prompt {
            match prepare_prompts(
                resolved,
                &identity,
                &binding_id,
                prompt,
                &event.answered_questions,
            ) {
                Ok((write, restarted)) => {
                    prompts_replacement = write;
                    prompts_problem = restarted.then(|| started_again_diagnostic("prompt_record"));
                }
                Err(error) => prompts_problem = Some(error.diagnostic),
            }
        }
        let prompt_read = (ends_turn
            || (provider == Provider::Agy && prompts_replacement.is_none()))
        .then(|| read_latest_prompt(&resolved.root, &identity));
        let recorded_prompt = prompt_read
            .as_ref()
            .and_then(PromptRecordRead::as_reference);
        let agy_snapshot_lost = provider == Provider::Agy
            && draft.actor == crate::observations::Actor::Lead
            && lead_prompt.is_none()
            && snapshot_was_lost
            && recorded_prompt.is_some_and(|prompt| prompt.observed_mono_ns.as_str() < observation);
        let pre_reduce_recovery = if provider == Provider::Agy && prompts_replacement.is_none() {
            prompt_read
                .as_ref()
                .and_then(|read| pending_agy_guard_recovery(&snapshot, read))
        } else {
            None
        };
        let continued_at = ends_turn
            .then(|| agy_continued_at(&resolved.root, &identity, provider))
            .flatten();
        let matches_current_turn = if ends_turn && provider == Provider::Agy {
            prompt_read.as_ref().is_some_and(|read| {
                matches!(
                    agy_stop_ownership(draft, Some(&snapshot), snapshot_was_lost, read),
                    AgyStopOwnership::Current | AgyStopOwnership::Anonymous
                )
            })
        } else {
            false
        };
        if !snapshot.reduce_with_continuation(
            candidate,
            recorded_prompt,
            continued_at.as_deref(),
        )? {
            let stored = snapshot
                .pools
                .general
                .observations
                .iter()
                .find(|item| item.storage_key() == key);
            // A turn end the pools hold is confirmed as that end. A prompt
            // whose turn's prompt the pool holds is kept in the prompt record
            // alone; it is confirmed under its own observation id once that
            // record is written, so consumers still receive the person's prompt.
            if let Some(evidence) = &resolved.evidence {
                let mut evidence = evidence.borrow_mut();
                match stored {
                    Some(stored) if stored.ends_turn(provider) => {
                        evidence.persistence.lifecycle = Persistence::Confirmed;
                        evidence.observation_id = Some(stored.observation_id.clone());
                        evidence.observation_kind = Some(stored.body.kind().to_owned());
                        evidence.turn_end = stored.turn_end.clone();
                    }
                    Some(stored) if stored.is_lead_prompt() && prompts_replacement.is_some() => {
                        evidence.pending_observation_id = Some(draft.observation_id.clone());
                        evidence.pending_observation_kind = Some(draft.body.kind().to_owned());
                        prompt_record_alone = true;
                    }
                    _ => evidence.persistence.lifecycle = Persistence::Rejected,
                }
            }
            if let Some(recovery) = pre_reduce_recovery {
                match prepare_agy_guard_write(
                    resolved,
                    &identity,
                    &binding_id,
                    recovery.prompt_to_heal.as_ref(),
                    recovery
                        .execution_end
                        .as_ref()
                        .map(|(id, num)| (id.as_str(), *num)),
                    recovery.pooled_prompt.as_ref(),
                    agy_snapshot_lost,
                ) {
                    Ok((write, restarted)) => {
                        prompts_replacement = write;
                        prompts_problem =
                            restarted.then(|| started_again_diagnostic("prompt_record"));
                    }
                    Err(error) => prompts_problem = Some(error.diagnostic),
                }
            } else if agy_snapshot_lost {
                match prepare_agy_guard_write(
                    resolved,
                    &identity,
                    &binding_id,
                    None,
                    None,
                    None,
                    true,
                ) {
                    Ok((write, restarted)) => {
                        prompts_replacement = write;
                        prompts_problem =
                            restarted.then(|| started_again_diagnostic("prompt_record"));
                    }
                    Err(error) => prompts_problem = Some(error.diagnostic),
                }
            }
            return Ok(None);
        }
        let fresh_current_turn_end = ends_turn
            && pending_end
                .as_ref()
                .is_some_and(|end| end.status == TurnEndStatus::Recorded)
            && matches_current_turn;
        let fresh_agy_ordinal = if fresh_current_turn_end
            && let crate::observations::ObservationBody::ResponseFinished {
                execution_num: Some(num),
                ..
            } = &draft.body
            && let Some(turn_id) = draft.turn_id()
        {
            let pooled_prompt = latest(
                snapshot
                    .lead_observations()
                    .filter(|item| item.is_lead_prompt()),
            )
            .map(|item| PromptReference::of_for(Provider::Agy, item));
            let prompt_to_heal = pre_reduce_recovery
                .as_ref()
                .and_then(|recovery| recovery.prompt_to_heal.clone());
            let max_num = pre_reduce_recovery
                .as_ref()
                .and_then(|recovery| recovery.execution_end.as_ref())
                .filter(|(prev_turn, _)| prev_turn == turn_id)
                .map_or(*num, |(_, prev)| (*num).max(*prev));
            Some((turn_id.to_owned(), max_num, prompt_to_heal, pooled_prompt))
        } else {
            None
        };
        if let Some((turn_id, num, prompt_to_heal, pooled_prompt)) = fresh_agy_ordinal {
            // Write lifecycle.json first so prompts.json never records an
            // execution ordinal ahead of a confirmed Stop; if the second write
            // fails, continuation and subsequent writes heal prompts.json
            // before lifecycle.json can evict the recorded Stop.
            let (write, restarted) = prepare_agy_guard_write(
                resolved,
                &identity,
                &binding_id,
                prompt_to_heal.as_ref(),
                Some((&turn_id, num)),
                pooled_prompt.as_ref(),
                agy_snapshot_lost,
            )?;
            prompts_problem = restarted.then(|| started_again_diagnostic("prompt_record"));
            prompts_replacement = write;
        } else if pre_reduce_recovery.is_some() || agy_snapshot_lost {
            // Either a prompt/Stop is already in lifecycle.json or
            // lifecycle.json was just lost/rebuilt mid-execution; persist the
            // guard into prompts.json BEFORE this write lands in lifecycle.json.
            let (write, restarted) = prepare_agy_guard_write(
                resolved,
                &identity,
                &binding_id,
                pre_reduce_recovery
                    .as_ref()
                    .and_then(|r| r.prompt_to_heal.as_ref()),
                pre_reduce_recovery
                    .as_ref()
                    .and_then(|r| r.execution_end.as_ref())
                    .map(|(id, num)| (id.as_str(), *num)),
                pre_reduce_recovery
                    .as_ref()
                    .and_then(|r| r.pooled_prompt.as_ref()),
                agy_snapshot_lost,
            )?;
            prompts_problem = restarted.then(|| started_again_diagnostic("prompt_record"));
            if let Some(write) = write {
                prompts_replacement = Some(write);
                prompts_before_lifecycle = true;
            }
        }
        if let Some(evidence) = &resolved.evidence {
            let mut evidence = evidence.borrow_mut();
            evidence.pending_observation_id = Some(draft.observation_id.clone());
            evidence.pending_observation_kind = Some(draft.body.kind().to_owned());
            evidence.pending_turn_end = pending_end;
            evidence.pending_reply_transcript_attributable = fresh_current_turn_end;
        }
        let value = serde_json::to_value(snapshot).map_err(AttentionError::record_json)?;
        Ok(Some(PreparedRecordWrite::new(path, &value)?))
    })();
    // Reported first, so that an error preparing the new file, or a failed
    // write of it, is reported over it and keeps it under `replaced`.
    if let Some(kind) = moved_aside {
        report_instead(
            &mut plan.result.result.diagnostic,
            started_again_diagnostic(kind),
        );
    }
    if let Some(diagnostic) = prompts_problem {
        report_instead(&mut plan.result.result.diagnostic, diagnostic);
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
    let (mutation, _) = commit(
        &resolved.root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |_| {
            if let Some(lapsed) = resolved.lapsed_now()? {
                return Ok(CommitPlan::reporting(Mutation::plain(lapsed)));
            }
            Ok(append_observation(
                resolved,
                event,
                observation,
                written_at,
                CommitPlan::reporting(Mutation::plain(LifecycleResult::new(Disposition::Applied))),
            ))
        },
        |mutation| {
            apply_observed_outputs(
                resolved,
                &event_binding_id(event, &resolved.launch_id)?,
                mutation,
            )
        },
    )?;
    Ok(mutation.result)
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
enum Replacing {
    Present(Value),
    Missing,
    /// The record was invalid and is now under a write-leftover name, so the
    /// hook starts a new one.
    MovedAside,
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
            // A rename moves the file as it stands, a symlink included,
            // without reading it.
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("record");
            let aside = path.with_file_name(format!(".{name}.invalid.{}", Uuid::new_v4()));
            std::fs::rename(path, aside).map_err(|_| {
                AttentionError::new(
                    DiagnosticCode::ProbeUnavailable,
                    format!(
                        "invalid {} could not be moved aside",
                        kind.replace('_', " ")
                    ),
                )
            })?;
            Ok(Replacing::MovedAside)
        }
        RecordRead::Unavailable(error) | RecordRead::Unsupported(error) => Err(error),
    }
}

/// The lead's prompt record with `prompt` and the questions it answered
/// added, prepared for writing unless nothing changed, and whether an invalid
/// record was moved aside first. Runs inside the locks the lifecycle write
/// takes, whether or not that write stores the prompt.
fn prepare_prompts(
    resolved: &ResolvedLaunch,
    identity: &RecordIdentity,
    binding_id: &str,
    prompt: &PromptReference,
    answered: &[AnsweredQuestion],
) -> Result<(Option<PreparedRecordWrite>, bool)> {
    let path = identity.path(&resolved.root, "lead_prompts")?;
    let found = read_or_move_aside(&path, "lead_prompts", identity, None)?;
    let protocol = manifest()?;
    let restarted = matches!(found, Replacing::MovedAside);
    let mut prompts = match found {
        Replacing::Present(value) => {
            serde_json::from_value(value).map_err(AttentionError::record_json)?
        }
        Replacing::Missing | Replacing::MovedAside => LeadPrompts::empty(
            resolved.address.clone(),
            &resolved.launch_id,
            binding_id,
            protocol.record_schema,
        ),
    };
    let moved = prompts.record_prompt(prompt);
    let answered =
        prompts.record_answers(prompt, answered, protocol.limits.lifecycle_pool_max_count);
    if !(moved || answered || restarted) {
        return Ok((None, restarted));
    }
    let value = serde_json::to_value(&prompts).map_err(AttentionError::record_json)?;
    Ok((Some(PreparedRecordWrite::new(path, &value)?), restarted))
}

fn prepare_agy_guard_write(
    resolved: &ResolvedLaunch,
    identity: &RecordIdentity,
    binding_id: &str,
    prompt_to_heal: Option<&PromptReference>,
    execution_end: Option<(&str, u64)>,
    pooled_prompt: Option<&PromptReference>,
    mark_history_lost: bool,
) -> Result<(Option<PreparedRecordWrite>, bool)> {
    let path = identity.path(&resolved.root, "lead_prompts")?;
    let found = read_or_move_aside(&path, "lead_prompts", identity, None)?;
    let protocol = manifest()?;
    let restarted = matches!(found, Replacing::MovedAside);
    let mut prompts = match found {
        Replacing::Present(value) => {
            serde_json::from_value(value).map_err(AttentionError::record_json)?
        }
        Replacing::Missing | Replacing::MovedAside => LeadPrompts::empty(
            resolved.address.clone(),
            &resolved.launch_id,
            binding_id,
            protocol.record_schema,
        ),
    };
    let mut changed = false;
    if let Some(prompt) = prompt_to_heal {
        if prompts.record_prompt(prompt) {
            changed = true;
        } else if let Some(latest) = &mut prompts.latest
            && latest.turn_id.is_none()
            && prompt.turn_id.is_some()
            && latest.observation_id == prompt.observation_id
            && latest.observed_mono_ns == prompt.observed_mono_ns
        {
            latest.turn_id = prompt.turn_id.clone();
            changed = true;
        }
    } else if prompts.latest.is_none()
        && let Some(prompt) = pooled_prompt
        && prompts.record_prompt(prompt)
    {
        changed = true;
    }
    if let Some((turn_id, execution_num)) = execution_end
        && prompts.record_agy_execution_end(turn_id, execution_num, pooled_prompt)
    {
        changed = true;
    }
    if mark_history_lost && prompts.mark_execution_history_lost() {
        changed = true;
    }
    if !(changed || restarted) {
        return Ok((None, restarted));
    }
    let value = serde_json::to_value(&prompts).map_err(AttentionError::record_json)?;
    Ok((Some(PreparedRecordWrite::new(path, &value)?), restarted))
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
    let empty = || {
        ChildPresenceSet::empty(
            resolved.address.clone(),
            &resolved.launch_id,
            target.binding_id,
            provider,
        )
    };
    let found = read_or_move_aside(&path, kind, &identity, Some(provider))?;
    let started_again = matches!(found, Replacing::MovedAside);
    let mut set = match found {
        Replacing::Present(value) => ChildPresenceSet::deserialize(&value).map_err(|_| {
            AttentionError::new(
                DiagnosticCode::RecordInvalid,
                "child presence set could not be decoded",
            )
        })?,
        Replacing::Missing | Replacing::MovedAside => empty(),
    };
    set.schema = manifest()?.record_schema;
    let end_mark = EndMark::of(end, target.binding);
    let mut any_changed = false;
    let mut disposition = Disposition::Skipped;
    let mut diagnostic = None;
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
        if let Some(item) = reduction.diagnostic {
            diagnostic = Some(item);
        }
        if reduction.disposition == Disposition::Conflict {
            break;
        }
    }
    let mut result = LifecycleResult::new(disposition);
    result.diagnostic = diagnostic;
    // Starting again loses what the invalid set held, so the hook reports
    // that instead of anything the transition itself says.
    if started_again {
        report_instead(&mut result.diagnostic, started_again_diagnostic(kind));
    }
    if disposition != Disposition::Conflict && (any_changed || started_again) {
        set.revision = Uuid::new_v4().to_string();
        set.written_at_unix_ns = written_at.to_owned();
        let value = serde_json::to_value(&set).map_err(|_| {
            AttentionError::new(
                DiagnosticCode::RecordInvalid,
                "child presence set could not be encoded",
            )
        })?;
        within_read_bound(&value)?;
        replacements.push(Replacement::always(path, value));
        if result.event_id.is_none() && accepted(&result) {
            result.event_id = Some(set.revision.clone());
        }
    }
    Ok(result)
}

fn apply_activity(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
    parent_stop: bool,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let identity = resolved.binding(&binding_id);
    let activity_path = identity.path(&resolved.root, "activity")?;
    let (mutation, ()) = commit(
        &resolved.root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |pointer| {
            if let Some(lapsed) = resolved.lapsed_now()? {
                return Ok(CommitPlan::reporting(Mutation::plain(lapsed)));
            }
            let current = read_current(
                &resolved.root,
                pointer,
                &resolved.address,
                &resolved.launch_id,
            )?;
            let Some(current_binding) = current.as_ref().filter(|record| {
                record.get("binding_id").and_then(Value::as_str) == Some(binding_id.as_str())
            }) else {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::diagnosed(
                        Disposition::Ignored,
                        DiagnosticCode::ClaimStale,
                        "activity event is not for the current binding",
                    ),
                )));
            };
            let existing = read_record(&activity_path, Some("activity"), &identity)?;
            let clear = read_record_at(&resolved.root, "activity_clear", &identity)?;
            let visible = activity_visible(
                &resolved.root,
                &identity,
                existing.as_ref(),
                clear.as_ref(),
                written_at,
            );
            // A native replay names an end of a turn whose end the pools hold
            // (see `LifecycleSnapshot::repeats`), even when its hook receives a
            // later local timestamp. Keep its stored decision and leave
            // later activity and children untouched.
            let replay = turn_end_draft(event).is_some_and(|draft| {
                lifecycle_snapshot(&resolved.root, &identity).is_some_and(|snapshot| {
                    snapshot.repeats_turn_end(
                        draft,
                        observation,
                        latest_prompt(&resolved.root, &identity).as_ref(),
                        agy_active_order(snapshot.provider, existing.as_ref(), clear.as_ref()),
                    )
                })
            });
            if replay {
                let mut result = LifecycleResult::new(Disposition::Skipped);
                result.event_id = existing
                    .as_ref()
                    .and_then(|activity| activity["event_id"].as_str())
                    .map(str::to_owned);
                return Ok(append_observation(
                    resolved,
                    event,
                    observation,
                    written_at,
                    CommitPlan::reporting(Mutation::plain(result)),
                ));
            }
            // Checks ran without native locks. A decision from an older window
            // cannot suppress a call after a new prompt or permission request.
            if let Some(evidence) = &resolved.evidence {
                let mut evidence = evidence.borrow_mut();
                // Read only when a quiet note is there to keep or discard.
                let quiet_note = evidence
                    .hold_checks
                    .iter()
                    .any(|check| check.note.as_ref().is_some_and(|note| !note.holds()));
                let unchanged = quiet_note
                    && evidence.quiet_snapshot.as_ref().is_some_and(|expected| {
                        read_record_at(&resolved.root, "lifecycle_snapshot", &identity).is_ok_and(
                            |found| {
                                found
                                    .as_ref()
                                    .and_then(|snapshot| snapshot["snapshot_id"].as_str())
                                    == expected.as_deref()
                            },
                        )
                    });
                // Only a turn end waits on a child: a prompt or tool call
                // starts work whatever a child waits for.
                let waiting = event.source_event == "Stop"
                    && known_child_wait(resolved, &binding_id, |set, end| {
                        set.waits_through_stop(
                            end,
                            observation,
                            event.in_flight_task_ids.as_deref(),
                        )
                    }) != Some(false);
                for check in &mut evidence.hold_checks {
                    if check
                        .note
                        .as_ref()
                        .is_some_and(|note| waiting || (!note.holds() && !unchanged))
                    {
                        check.note = None;
                        check.stage = hold_check::Stage::EvidenceChanged;
                    }
                }
            }
            let mut base = activity_base(resolved, event, &binding_id)?;
            // A lead tool call while the pane shows its turn's thinking, or a
            // confirmed Agy intra-turn continuation/wakeup over an uncleared
            // same-source thinking or quiet stop, keeps the quiet notes the
            // turn was given. Only the turn's first tool call runs the quiet
            // checks (`tool_call_skips_check`), and a check that answers it
            // replaces its own note, an empty answer removing it; a check that
            // gave no answer leaves its note as it was.
            let carry_existing_notes = existing.as_ref().is_some_and(|activity| {
                if event.source_event == "PreToolUse" {
                    visible && activity["type"] == "thinking"
                } else if event.continues_turn {
                    activity["source"] == base["source"]
                        && uncleared(activity, clear.as_ref())
                        && ((visible && activity["type"] == "thinking")
                            || (activity["type"] == "stop" && quiet_activity(activity)))
                } else {
                    false
                }
            });
            if event.agent_id.is_none()
                && base["type"] == "thinking"
                && carry_existing_notes
                && let Some(notes) = existing
                    .as_ref()
                    .and_then(|activity| activity["hold_notes"].as_object())
            {
                let answered = |name: &str| {
                    resolved.evidence.as_ref().is_some_and(|evidence| {
                        evidence.borrow().hold_checks.iter().any(|check| {
                            check.name == name && check.stage == hold_check::Stage::Completed
                        })
                    })
                };
                for (name, note) in notes {
                    if !answered(name) && note["quiet"] == true {
                        base["hold_notes"][name] = note.clone();
                    }
                }
            }
            // A lead that waits on a sub-agent keeps calling tools, and each
            // call is thinking. While a child that asked for permission is
            // still waiting (and is not removed by this event's child kill or
            // reconcile at `observation`), its notify is what the user needs to
            // see, and the lead's next tool call is expected, not a conflict. A
            // prompt, a call killing all waiting children, or anything but
            // thinking replaces it as usual.
            let child_cleanup = child_cleanup_transition(event, observation);
            let held = event.agent_id.is_none()
                && base["type"] == "thinking"
                && !event.is_lead_prompt
                && visible
                && existing.as_ref().is_some_and(|activity| {
                    notify_held_by_child(resolved, &binding_id, activity, child_cleanup)
                });
            let unseen = existing.as_ref().and_then(|existing| {
                unseen_stop_under(
                    &resolved.root,
                    &identity,
                    existing,
                    &base["source"],
                    visible,
                    clear.as_ref(),
                )
            });
            // Whether this lead event's checks were asked at all, and whether
            // they answered without claiming the turn: one completed, none
            // left a quiet note, and none had its note discarded.
            let (asked, unclaimed) = resolved
                .evidence
                .as_ref()
                .filter(|_| event.agent_id.is_none())
                .map_or((false, false), |evidence| {
                    let checks = &evidence.borrow().hold_checks;
                    (
                        !checks.is_empty(),
                        checks
                            .iter()
                            .any(|check| check.stage == hold_check::Stage::Completed)
                            && !checks.iter().any(|check| {
                                check.stage == hold_check::Stage::EvidenceChanged
                                    || check.note.as_ref().is_some_and(|note| !note.holds())
                            }),
                    )
                });
            let mut loaded_end: Option<Option<Value>> = None;
            let ActivityOutcome {
                result,
                standing: activity,
                written,
            } = if let Some(draft) = turn_end_draft(event)
                && ({
                    let snapshot_read = read_lifecycle_snapshot(&resolved.root, &identity);
                    let prompt_read = read_latest_prompt(&resolved.root, &identity);
                    existing.as_ref().is_some_and(|a| {
                        a["observed_mono_ns"]
                            .as_str()
                            .is_some_and(|order| order > observation)
                    }) || has_newer_lead_observation(
                        snapshot_read.as_ref(),
                        prompt_read.as_reference(),
                        observation,
                    ) || agy_stop_superseded_by_ownership(
                        event_provider(event)?,
                        draft,
                        snapshot_read.as_ref(),
                        snapshot_read.is_unreadable(),
                        &prompt_read,
                    ) || covered_by_clear(observation, clear.as_ref())
                        || {
                            let end = read_record_at(&resolved.root, "binding_end", &identity)?;
                            let ended = end
                                .as_ref()
                                .is_some_and(|end| ends_binding(end, current_binding));
                            loaded_end = Some(end);
                            ended
                        }
                }) {
                ActivityOutcome {
                    result: turn_end_superseded(),
                    standing: existing,
                    written: None,
                }
            } else {
                plan_activity(
                    existing,
                    clear.as_ref(),
                    visible,
                    held,
                    &base,
                    observation,
                    written_at,
                )
            };
            // The stop the user has not seen stays under a turn a quiet check
            // proved an application's: a person's own turn means they have
            // moved on, and a pane this GUI never acknowledges, such as one
            // read from another machine, would otherwise keep it for good. A
            // prompt the checks were asked about and did not claim keeps it
            // until its turn's first tool call is answered, since as of
            // Claude Code 2.1.331 a check can tell where a prompt came from
            // only then; that call, left unclaimed too, takes it away.
            let prompt_asked = asked && event.is_lead_prompt;
            let (activity, written) = match (unseen, written) {
                (Some(stop), Some(mut record))
                    if result.disposition.as_str() == "applied"
                        && (quiet_activity(&record)
                            || (prompt_asked && record["type"] == "thinking")) =>
                {
                    record["unseen_stop"] = stop;
                    (Some(record.clone()), Some(record))
                }
                (_, None)
                    if result.disposition.as_str() == "skipped"
                        && unclaimed
                        && event.source_event == "PreToolUse"
                        && activity.as_ref().is_some_and(|standing| {
                            standing.get("unseen_stop").is_some() && !quiet_activity(standing)
                        }) =>
                {
                    let mut record = activity.unwrap_or_default();
                    if let Some(object) = record.as_object_mut() {
                        object.remove("unseen_stop");
                    }
                    (Some(record.clone()), Some(record))
                }
                (_, written) => (activity, written),
            };
            let mut replacements: Vec<_> = written
                .map(|record| Replacement::always(activity_path.clone(), record))
                .into_iter()
                .collect();
            // Only a child's permission request or an Agy child's blocking
            // tool (`ask_question`) reaches here with an agent id.
            // It marks the child `waiting` in the binding's child set, which
            // only holds the notify against the lead's tool calls (see the
            // record contract's Child presence), so a set that cannot be
            // changed is reported and the notify still applies.
            let child_target = ChildTarget {
                binding_id: &binding_id,
                binding: current_binding,
                binding_end: loaded_end.as_ref().map(Option::as_ref),
            };
            let mut children_report: std::result::Result<Option<LifecycleResult>, Diagnostic> =
                Ok(None);
            if let Some(agent_id) = event.agent_id.as_deref() {
                children_report = plan_children_beside_activity(
                    resolved,
                    event,
                    child_target,
                    written_at,
                    ChildTransition::Permission {
                        agent_id,
                        agent_type: event.agent_type.as_deref(),
                        order: observation,
                    },
                    &mut replacements,
                )
                .map(Some);
            }
            // A Codex parent's stop ends the children it covers. The stop is
            // the lead's own activity, so a set it cannot change is reported
            // and the stop still applies.
            if parent_stop && !matches!(result.disposition.as_str(), "ignored" | "conflict") {
                let surviving_activity = activity.as_ref().ok_or_else(|| {
                    AttentionError::new(
                        DiagnosticCode::RecordInvalid,
                        "parent stop has no surviving activity",
                    )
                })?;
                children_report = plan_children_beside_activity(
                    resolved,
                    event,
                    child_target,
                    written_at,
                    ChildTransition::ParentClear {
                        order: surviving_activity["observed_mono_ns"]
                            .as_str()
                            .unwrap_or(""),
                        event_id: surviving_activity["event_id"].as_str().unwrap_or(""),
                    },
                    &mut replacements,
                )
                .map(Some);
            }
            // A lead stop carries the tasks the provider still runs (or an
            // empty list on a fully idle `agy` stop or `manage_subagents`
            // `kill_all`), and `manage_subagents kill` names specific child
            // ids. For admitted `PostToolUse` `manage_subagents` results, run
            // child cleanup even when the proposed `thinking` activity was
            // ignored against a held or newer activity so per-child ordering
            // in `children.json` still removes killed children without
            // overwriting the standing activity.
            let post_tool_ignored =
                event.source_event == "PostToolUse" && result.disposition == Disposition::Ignored;
            let run_child_cleanup =
                !matches!(result.disposition.as_str(), "ignored" | "conflict") || post_tool_ignored;
            if run_child_cleanup && let Some(transition) = child_cleanup {
                children_report = plan_children_beside_activity(
                    resolved,
                    event,
                    child_target,
                    written_at,
                    transition,
                    &mut replacements,
                )
                .map(Some);
            }
            let mut result = result;
            let (refused, diagnostic) = match children_report {
                Ok(Some(child_result)) => {
                    if post_tool_ignored && child_result.disposition == Disposition::Applied {
                        result.disposition = Disposition::Applied;
                        result.diagnostic = None;
                        if result.event_id.is_none() {
                            result.event_id = child_result.event_id;
                        }
                        if let Some(evidence) = &resolved.evidence {
                            evidence.borrow_mut().activity_refused = true;
                        }
                    }
                    (false, child_result.diagnostic)
                }
                Ok(None) => (false, None),
                Err(diagnostic) => (true, Some(diagnostic)),
            };
            // What the child set reports, a restart included, replaces the
            // activity's own diagnostic, and a lifecycle failure that
            // append_observation records replaces both, as in apply_child.
            if let Some(diagnostic) = diagnostic {
                report_instead(&mut result.diagnostic, diagnostic);
            }
            if refused && let Some(evidence) = &resolved.evidence {
                evidence.borrow_mut().native_refused = true;
            }
            let mut plan = append_observation(
                resolved,
                event,
                observation,
                written_at,
                CommitPlan {
                    replacements,
                    ..CommitPlan::reporting(Mutation::plain(result))
                },
            );
            // Partial only after the observation is planned, so the activity
            // itself still counts as written.
            let result = &mut plan.result.result;
            if refused && accepted(result) {
                result.disposition = Disposition::Partial;
            }
            Ok(plan)
        },
        |mutation| apply_observed_outputs(resolved, &binding_id, mutation),
    )?;
    Ok(mutation.result)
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
    // A failed write is reported as that file's, with what the hook planned
    // to report kept under it.
    let unconfirmed = |key: &'static str| {
        move |mut error: AttentionError| {
            error.diagnostic.set(key, "unconfirmed");
            error.diagnostic =
                reported_instead(mutation.result.diagnostic.clone(), error.diagnostic);
            error
        }
    };
    let confirm_pending = || {
        if let Some(cell) = &resolved.evidence {
            let mut evidence = cell.borrow_mut();
            evidence.persistence.lifecycle = Persistence::Confirmed;
            evidence.observation_id = evidence.pending_observation_id.clone();
            evidence.observation_kind = evidence.pending_observation_kind.clone();
            evidence.turn_end = evidence.pending_turn_end.clone();
            evidence.reply_transcript_attributable = evidence.pending_reply_transcript_attributable;
        }
    };
    if mutation.prompts_before_lifecycle {
        if let Some(prompts) = &mutation.prompts_replacement {
            replace(prompts).map_err(unconfirmed("prompts_write"))?;
        }
        if let Some(replacement) = &mutation.lifecycle_replacement {
            replace(replacement).map_err(unconfirmed("lifecycle_write"))?;
            confirm_pending();
        }
        return Ok(());
    }
    if let Some(replacement) = &mutation.lifecycle_replacement {
        replace(replacement).map_err(unconfirmed("lifecycle_write"))?;
        confirm_pending();
    }
    // After the lifecycle file. A failed write of the prompt record is a
    // failed sidecar write: reported, and fatal only under `--strict`; for a
    // prompt the record alone stores, it also leaves that prompt unconfirmed.
    if let Some(prompts) = &mutation.prompts_replacement {
        replace(prompts).map_err(unconfirmed("prompts_write"))?;
        if mutation.prompt_record_alone {
            confirm_pending();
        }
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
    let Some(resolved) = inherited_launch(env)? else {
        return Err(AttentionError::new(
            DiagnosticCode::ClaimStale,
            "current launch does not match claim",
        ));
    };
    let (mutation, ()) = commit(
        &resolved.root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |pointer| {
            if resolved.lapsed_now()?.is_some() {
                return Err(AttentionError::new(
                    DiagnosticCode::ClaimStale,
                    "current launch does not match claim",
                ));
            }
            let current = read_current(
                &resolved.root,
                pointer,
                &resolved.address,
                &resolved.launch_id,
            )?;
            let ActivitySlot {
                identity: activity_identity,
                target,
                clear,
            } = activity_slot(
                &resolved.root,
                &resolved.address,
                &resolved.launch_id,
                current.as_ref(),
            )?;
            let path = activity_identity.path(&resolved.root, "activity")?;
            let mut base = json!({
                "kind": "activity",
                "schema": protocol.record_schema,
                "address": resolved.address,
                "launch_id": resolved.launch_id,
                "target": target,
                "type": activity_type,
                "source": source,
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
            let existing = read_record(&path, Some("activity"), &activity_identity)?;
            let visible = activity_visible(
                &resolved.root,
                &activity_identity,
                existing.as_ref(),
                clear.as_ref(),
                written_at,
            );
            let ActivityOutcome {
                result, written, ..
            } = plan_activity(
                existing,
                clear.as_ref(),
                visible,
                false,
                &base,
                observation,
                written_at,
            );
            let replacements: Vec<_> = written
                .map(|record| Replacement::always(path, record))
                .into_iter()
                .collect();
            Ok(CommitPlan {
                replacements,
                ..CommitPlan::reporting(Mutation::plain(result))
            })
        },
        |_| Ok(()),
    )?;
    Ok(mutation.result)
}

pub fn apply_mark_review(env: &BTreeMap<String, String>, source: &str) -> Result<LifecycleResult> {
    safe_mark_source(source)?;
    let (root, address, launch_id) = inherited(env)?;
    let review = review_slot(&root, &address, source)?;
    let (mutation, ()) = commit(
        &root,
        &[&claim_lock(&root, &address), &review.lock],
        "claim",
        &RecordIdentity::pane(&address),
        |claim| {
            if claim
                .as_ref()
                .is_none_or(|claim| !inherited_claim_matches(claim, &address, &launch_id))
            {
                return Err(AttentionError::new(
                    DiagnosticCode::ClaimStale,
                    "current launch does not match claim",
                ));
            }
            review.plan(FlagChange::Set)
        },
        |_| Ok(()),
    )?;
    Ok(mutation.result)
}

/// Where the review of one owner on one pane is kept: the owner's key, the
/// record's identity and path, and the lock its writers take after the
/// pane's claim lock.
struct ReviewSlot<'a> {
    address: &'a PaneAddress,
    owner_id: &'a str,
    owner_key: String,
    identity: RecordIdentity,
    path: PathBuf,
    lock: PathBuf,
}

fn review_slot<'a>(
    root: &Path,
    address: &'a PaneAddress,
    owner_id: &'a str,
) -> Result<ReviewSlot<'a>> {
    let owner_key = crate::protocol::sha256_hex(owner_id.as_bytes());
    let identity = RecordIdentity::review(address, &owner_key);
    let path = identity.path(root, "review")?;
    let lock = review_lock(root, address, &owner_key);
    Ok(ReviewSlot {
        address,
        owner_id,
        owner_key,
        identity,
        path,
        lock,
    })
}

/// What a write does to one of the pane's flags: a review or the mute.
#[derive(Clone, Copy)]
enum FlagChange {
    Set,
    Withdraw,
}

impl ReviewSlot<'_> {
    /// The plan that sets the owner's review, replacing whatever is there,
    /// or withdraws it.
    fn plan(&self, change: FlagChange) -> Result<CommitPlan<Mutation>> {
        plan_flag(&self.path, "review", &self.identity, change, |event_id| {
            Ok(json!({
                "kind": "review",
                "schema": manifest()?.record_schema,
                "address": self.address,
                "owner_id": self.owner_id,
                "owner_key": self.owner_key,
                "event_id": event_id,
            }))
        })
    }
}

/// The plan that sets one of the pane's flags at `path` to `record`, given a
/// new event id, or withdraws it: `applied` when there was one to withdraw,
/// `skipped` when there was none. Never over, or instead of, a flag this
/// version cannot read.
fn plan_flag(
    path: &Path,
    kind: &str,
    identity: &RecordIdentity,
    change: FlagChange,
    record: impl FnOnce(&str) -> Result<Value>,
) -> Result<CommitPlan<Mutation>> {
    let existing = read_record(path, Some(kind), identity)?;
    match change {
        FlagChange::Set => {
            let event_id = Uuid::new_v4().to_string();
            let record = record(&event_id)?;
            let mut result = LifecycleResult::new(Disposition::Applied);
            result.event_id = Some(event_id);
            Ok(CommitPlan {
                replacements: vec![Replacement::always(path.to_owned(), record)],
                ..CommitPlan::reporting(Mutation::plain(result))
            })
        }
        FlagChange::Withdraw => Ok(CommitPlan {
            removals: vec![path.to_owned()],
            ..CommitPlan::reporting(Mutation::plain(LifecycleResult::new(
                if existing.is_some() {
                    Disposition::Applied
                } else {
                    Disposition::Skipped
                },
            )))
        }),
    }
}

/// Withdraws what `source` published in the current launch: its review, and
/// its activity, the way Pi's bus clear withdraws Pi's. Activity is withdrawn
/// where `mark` writes it. With a binding, the slot is shared by every writer
/// of the binding, so the activity-clear watermark is written only when the
/// activity in it is this source's. Without one, `mark` writes the launch's
/// own activity record, and that record is removed when it is this source's;
/// both readers treat an absent launch activity as no activity.
pub fn apply_mark_clear(
    env: &BTreeMap<String, String>,
    source: &str,
    observation: &str,
) -> Result<LifecycleResult> {
    safe_mark_source(source)?;
    let (root, address, launch_id) = inherited(env)?;
    let review = review_slot(&root, &address, source)?;
    let launch = RecordIdentity::launch(&address, &launch_id);
    let (mutation, ()) = commit(
        &root,
        &[
            &launch_lock(&root, &address, &launch_id),
            &claim_lock(&root, &address),
            &review.lock,
        ],
        "claim",
        &RecordIdentity::pane(&address),
        |claim| {
            if claim
                .as_ref()
                .is_none_or(|claim| !inherited_claim_matches(claim, &address, &launch_id))
            {
                return Err(AttentionError::new(
                    DiagnosticCode::ClaimStale,
                    "current launch does not match claim",
                ));
            }
            let withdrawn = review.plan(FlagChange::Withdraw)?;
            let pointer = read_record_at(&root, "current_binding", &launch)?;
            let current = read_current(&root, pointer, &address, &launch_id)?;
            let mut replacements = Vec::new();
            let mut removals = withdrawn.removals;
            let mut cleared = None;
            if current.is_none() {
                let activity_path = launch.path(&root, "activity")?;
                let activity = read_record(&activity_path, Some("activity"), &launch)?;
                if activity.as_ref().is_some_and(|activity| {
                    activity["source"] == source && activity["target"] == json!({"kind":"launch"})
                }) {
                    removals.push(activity_path);
                    cleared = Some(LifecycleResult::new(Disposition::Applied));
                }
            }
            if let Some(binding_id) = current
                .as_ref()
                .and_then(|record| record["binding_id"].as_str())
            {
                let identity = RecordIdentity::binding(&address, &launch_id, binding_id);
                let activity = read_record_at(&root, "activity", &identity)?;
                let clear = read_record_at(&root, "activity_clear", &identity)?;
                let published = activity.as_ref().is_some_and(|activity| {
                    activity["source"] == source && uncleared(activity, clear.as_ref())
                });
                if published {
                    let (result, replacement) =
                        activity_clear_plan(&root, &address, &launch_id, binding_id, observation)?;
                    replacements.extend(replacement);
                    cleared = Some(result);
                }
            }
            let mut result = cleared.unwrap_or_else(|| LifecycleResult::new(Disposition::Skipped));
            if withdrawn.result.result.disposition == Disposition::Applied
                && result.disposition == Disposition::Skipped
            {
                result.disposition = Disposition::Applied;
            }
            Ok(CommitPlan {
                replacements,
                removals,
                ..CommitPlan::reporting(Mutation::plain(result))
            })
        },
        |_| Ok(()),
    )?;
    Ok(mutation.result)
}

/// The claim a write by the plugin needs: one that names the launch the pane
/// published, whichever kind of claim holds it. A reader shows nothing for a
/// pane whose claim names another launch, so a write then would show nothing.
/// The plugin is not a process in the pane, so the inherited-launch rule a
/// hook answers to is not its rule.
fn require_plugin_claim(
    claim: Option<&Value>,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<()> {
    if claim.is_some_and(|claim| record_matches_launch(claim, address, launch_id)) {
        Ok(())
    } else {
        Err(AttentionError::new(
            DiagnosticCode::ClaimStale,
            "the pane's claim does not name the launch the pane published",
        ))
    }
}

/// Sets the user's review, the flag the review key owns, on the pane at
/// `address` whose published launch is `launch_id`. The plugin names the
/// pane itself, because it is not a process in it.
pub fn set_user_review(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<LifecycleResult> {
    commit_user_review(root, address, FlagChange::Set, |claim| {
        require_plugin_claim(claim, address, launch_id)
    })
}

/// Sets the user's review on an unclaimed pane at `address` (or one whose
/// claim arrived after the plugin read it as unclaimed). Unlike
/// [`set_user_review`], it creates the pane's `reviews/` directory when the
/// pane has no records yet, and seeds the session-index completeness marker
/// when starting a fresh `v2/` store so a subsequent claim keeps it complete.
pub fn set_unclaimed_user_review(root: &Path, address: &PaneAddress) -> Result<LifecycleResult> {
    let review = review_slot(root, address, USER_REVIEW_OWNER)?;
    let new_store = !root.join("v2").exists();
    let (mutation, ()) = commit_waiting(
        root,
        &[&claim_lock(root, address), &review.lock],
        PLUGIN_LOCK_TIMEOUT,
        "claim",
        &RecordIdentity::pane(address),
        |_| {
            let mut plan = review.plan(FlagChange::Set)?;
            plan.private_dirs.push(reviews_dir(root, address));
            if new_store {
                plan.replacements.push(Replacement::if_different(
                    session_index_path(root),
                    session_index_marker()?,
                ));
            }
            Ok(plan)
        },
        |_| Ok(()),
    )?;
    Ok(mutation.result)
}

/// Withdraws the user's review from the pane at `address`. It does not look
/// at the claim: a withdrawal lights nothing, and the key withdraws whatever
/// flag it finds on disk, whichever launch the claim names. Only that
/// owner's review is touched: another owner's review is that owner's to
/// withdraw.
pub fn clear_user_review(root: &Path, address: &PaneAddress) -> Result<LifecycleResult> {
    commit_user_review(root, address, FlagChange::Withdraw, |_| Ok(()))
}

fn commit_user_review(
    root: &Path,
    address: &PaneAddress,
    change: FlagChange,
    check_claim: impl FnOnce(Option<&Value>) -> Result<()>,
) -> Result<LifecycleResult> {
    let review = review_slot(root, address, USER_REVIEW_OWNER)?;
    commit_pane_flag(
        root,
        address,
        &[&claim_lock(root, address), &review.lock],
        check_claim,
        || review.plan(change),
    )
}

/// Commits a plugin write of one of the pane's flags under `locks`, the
/// claim lock first, once `check_claim` accepts the claim read under them.
fn commit_pane_flag(
    root: &Path,
    address: &PaneAddress,
    locks: &[&Path],
    check_claim: impl FnOnce(Option<&Value>) -> Result<()>,
    plan: impl FnOnce() -> Result<CommitPlan<Mutation>>,
) -> Result<LifecycleResult> {
    // Taking the locks creates the pane's directory, and sweep reaches a pane
    // tree only through its bindings, so a pane with no records keeps none:
    // it has no claim to flag and no flag to withdraw.
    if !pane_dir(root, address).is_dir() {
        check_claim(None)?;
        return Ok(LifecycleResult::new(Disposition::Skipped));
    }
    let (mutation, ()) = commit_waiting(
        root,
        locks,
        PLUGIN_LOCK_TIMEOUT,
        "claim",
        &RecordIdentity::pane(address),
        |claim| {
            check_claim(claim.as_ref())?;
            plan()
        },
        |_| Ok(()),
    )?;
    Ok(mutation.result)
}

/// Mutes the pane at `address` whose published launch is `launch_id`: the
/// reader then shows its agent only while it waits for the user. The mute is
/// the user's alone, and only `attention plugin` writes it.
pub fn set_user_mute(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<LifecycleResult> {
    commit_user_mute(root, address, FlagChange::Set, |claim| {
        require_plugin_claim(claim, address, launch_id)
    })
}

/// Unmutes the pane at `address`. Like the review's withdrawal, it does not
/// look at the claim: a withdrawal lights nothing.
pub fn clear_user_mute(root: &Path, address: &PaneAddress) -> Result<LifecycleResult> {
    commit_user_mute(root, address, FlagChange::Withdraw, |_| Ok(()))
}

fn commit_user_mute(
    root: &Path,
    address: &PaneAddress,
    change: FlagChange,
    check_claim: impl FnOnce(Option<&Value>) -> Result<()>,
) -> Result<LifecycleResult> {
    let identity = RecordIdentity::pane(address);
    let path = identity.path(root, "mute")?;
    // The mute has no writer but these two, and both hold the claim lock.
    commit_pane_flag(
        root,
        address,
        &[&claim_lock(root, address)],
        check_claim,
        || {
            plan_flag(&path, "mute", &identity, change, |event_id| {
                Ok(json!({
                    "kind": "mute",
                    "schema": manifest()?.record_schema,
                    "address": address,
                    "event_id": event_id,
                }))
            })
        },
    )
}

/// Whether the pane at `address` carries the user's mute now. A mute that
/// cannot be read counts as none: the answer decides only whether a sound
/// plays, and a sound too many is the smaller mistake.
pub fn user_mute_present(root: &Path, address: &PaneAddress) -> bool {
    read_record_at(root, "mute", &RecordIdentity::pane(address))
        .is_ok_and(|record| record.is_some())
}

/// Records that the user has seen the activity `activity_event_id` of launch
/// `launch_id` in the pane at `address`, so the tab stops showing it. It is
/// decided under the locks every activity writer takes, and written only
/// while that activity is still the one the pane shows: a newer activity, or
/// a clear, is something the user has not seen, and the answer is `ignored`
/// with nothing written. The record's `written_at_unix_ns` is `written_at`,
/// the UTC time of the write.
pub fn acknowledge_activity(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    activity_event_id: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    // As for the user's review: taking the locks would create the directory
    // of a pane that has no claim to acknowledge under.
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
                        activity
                            .get("hold_notes")
                            .and_then(Value::as_object)
                            .is_none_or(|notes| !notes.values().any(|note| note["hold"] == true))
                    } else {
                        // The stop kept under the activity, which the pane
                        // shows until the user has acknowledged either.
                        activity["unseen_stop"]["event_id"].as_str() == Some(activity_event_id)
                            && uncleared(&activity["unseen_stop"], clear.as_ref())
                            && !acknowledged(root, &identity, activity)
                    }
            });
            if !shown {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::new(Disposition::Ignored),
                )));
            }
            let ack_path = identity.path(root, "acknowledgement")?;
            // Never over an acknowledgement this version cannot read.
            if let Some(existing) = read_record(&ack_path, Some("acknowledgement"), &identity)?
                && existing["activity_event_id"].as_str() == Some(activity_event_id)
            {
                let mut result = LifecycleResult::new(Disposition::Skipped);
                result.event_id = existing["event_id"].as_str().map(str::to_owned);
                return Ok(CommitPlan::reporting(Mutation::plain(result)));
            }
            let event_id = Uuid::new_v4().to_string();
            let record = json!({
                "kind": "acknowledgement",
                "schema": manifest()?.record_schema,
                "address": address,
                "launch_id": launch_id,
                "target": target,
                "activity_event_id": activity_event_id,
                "event_id": event_id,
                "written_at_unix_ns": written_at,
            });
            let mut result = LifecycleResult::new(Disposition::Applied);
            result.event_id = Some(event_id);
            Ok(CommitPlan {
                replacements: vec![Replacement::always(ack_path, record)],
                ..CommitPlan::reporting(Mutation::plain(result))
            })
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
    let agent_id = event.agent_id.as_deref().ok_or_else(|| {
        AttentionError::new(DiagnosticCode::RecordInvalid, "child event has no agent id")
    })?;
    let self_killed = event.source_event == "PostToolUse"
        && event.stopped_child_ids.iter().any(|id| id == agent_id);
    let mut transitions = Vec::new();
    if !self_killed {
        let transition = match (event.action, event.source_event.as_str()) {
            (ProviderAction::ChildStopped, _) => ChildTransition::Stop {
                agent_id,
                order: observation,
            },
            (_, "SubagentStart" | "SessionStart") => ChildTransition::Start {
                agent_id,
                agent_type: event.agent_type.as_deref(),
                order: observation,
            },
            _ => ChildTransition::Tool {
                agent_id,
                agent_type: event.agent_type.as_deref(),
                order: observation,
            },
        };
        transitions.push(transition);
    }
    if !event.stopped_child_ids.is_empty() {
        transitions.push(ChildTransition::StopIds {
            agent_ids: &event.stopped_child_ids,
            order: observation,
        });
    }
    let (mutation, ()) = commit(
        &resolved.root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "binding",
        &resolved.binding(&binding_id),
        |binding| {
            if let Some(lapsed) = resolved.lapsed_now()? {
                return Ok(CommitPlan::reporting(Mutation::plain(lapsed)));
            }
            let Some(binding) = binding.as_ref() else {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::diagnosed(
                        Disposition::Ignored,
                        DiagnosticCode::ClaimStale,
                        "child event has no matching binding",
                    ),
                )));
            };
            let mut replacements = Vec::new();
            let result = plan_children_transitions(
                resolved,
                event,
                ChildTarget {
                    binding_id: &binding_id,
                    binding,
                    binding_end: None,
                },
                written_at,
                &transitions,
                &mut replacements,
            )?;
            Ok(append_observation(
                resolved,
                event,
                observation,
                written_at,
                CommitPlan {
                    replacements,
                    ..CommitPlan::reporting(Mutation::plain(result))
                },
            ))
        },
        |mutation| apply_observed_outputs(resolved, &binding_id, mutation),
    )?;
    Ok(mutation.result)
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
    let (mutation, ()) = commit(
        &resolved.root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "binding",
        &identity,
        |binding| {
            if let Some(lapsed) = resolved.lapsed_now()? {
                return Ok(CommitPlan::reporting(Mutation::plain(lapsed)));
            }
            let Some(binding) = binding else {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::diagnosed(
                        Disposition::Ignored,
                        DiagnosticCode::ClaimStale,
                        "end event has no matching binding",
                    ),
                )));
            };
            if observation < binding["observed_mono_ns"].as_str().unwrap_or("") {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::diagnosed(
                        Disposition::Ignored,
                        DiagnosticCode::BindingConflict,
                        "end observation predates binding",
                    ),
                )));
            }
            let existing = read_record(&end_path, Some("binding_end"), &identity)?;
            if let Some(existing) = existing {
                let order = existing["observed_mono_ns"].as_str().unwrap_or("");
                let disposition = if observation < order {
                    Disposition::Ignored
                } else if existing["reason"] == "session_end" && ends_binding(&existing, &binding) {
                    Disposition::Skipped
                } else if observation == order {
                    Disposition::Conflict
                } else {
                    Disposition::Applied
                };
                if disposition != Disposition::Applied {
                    let mut result = LifecycleResult::new(disposition);
                    result.event_id = existing["event_id"].as_str().map(str::to_owned);
                    return Ok(CommitPlan::reporting(Mutation::plain(result)));
                }
            }
            let event_id = Uuid::new_v4().to_string();
            let record = json!({
                "kind": "binding_end",
                "schema": manifest()?.record_schema,
                "address": resolved.address,
                "launch_id": resolved.launch_id,
                "binding_id": binding_id,
                "reason": "session_end",
                "event_id": event_id,
                "binding_event_id": binding["event_id"],
                "observed_mono_ns": observation,
                "written_at_unix_ns": written_at,
            });
            let mut result = LifecycleResult::new(Disposition::Applied);
            result.event_id = Some(event_id);
            Ok(CommitPlan {
                replacements: vec![Replacement::always(end_path.clone(), record)],
                ..CommitPlan::reporting(Mutation::plain(result))
            })
        },
        |mutation| {
            confirm_native(resolved, &binding_id, mutation);
            Ok(())
        },
    )?;
    Ok(mutation.result)
}

fn apply_review_event(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    clear: bool,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let review = review_slot(&resolved.root, &resolved.address, "pi-bus")?;
    let (mutation, ()) = commit(
        &resolved.root,
        &[
            &resolved.launch_lock(),
            &resolved.claim_lock(),
            &review.lock,
        ],
        "claim",
        &RecordIdentity::pane(&resolved.address),
        |claim| {
            if let Some(lapsed) = resolved.lapsed(claim.as_ref()) {
                return Ok(CommitPlan::reporting(Mutation::plain(lapsed)));
            }
            let pointer = read_record_at(&resolved.root, "current_binding", &resolved.launch())?;
            let current = read_current(
                &resolved.root,
                pointer,
                &resolved.address,
                &resolved.launch_id,
            )?;
            if current
                .as_ref()
                .and_then(|record| record.get("binding_id"))
                .and_then(Value::as_str)
                != Some(binding_id.as_str())
            {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::diagnosed(
                        Disposition::Ignored,
                        DiagnosticCode::ClaimStale,
                        "Pi review is not for the current binding",
                    ),
                )));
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
    )?;
    Ok(mutation.result)
}

/// Plans the activity-clear watermark for one binding at `observation`. A
/// watermark already newer wins and an equal one is a replay, so neither
/// writes; either way the result names the stored watermark's event.
fn activity_clear_plan(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
    observation: &str,
) -> Result<(LifecycleResult, Option<Replacement>)> {
    let identity = RecordIdentity::binding(address, launch_id, binding_id);
    let clear_path = identity.path(root, "activity_clear")?;
    let existing = read_record(&clear_path, Some("activity_clear"), &identity)?;
    if let Some(existing) = &existing {
        let order = existing["observed_mono_ns"].as_str().unwrap_or("");
        if observation <= order {
            let mut result = LifecycleResult::new(if observation < order {
                Disposition::Ignored
            } else {
                Disposition::Skipped
            });
            result.event_id = existing["event_id"].as_str().map(str::to_owned);
            return Ok((result, None));
        }
    }
    let event_id = Uuid::new_v4().to_string();
    let record = json!({
        "kind": "activity_clear",
        "schema": manifest()?.record_schema,
        "address": address,
        "launch_id": launch_id,
        "binding_id": binding_id,
        "event_id": event_id,
        "observed_mono_ns": observation,
    });
    let mut result = LifecycleResult::new(Disposition::Applied);
    result.event_id = Some(event_id);
    Ok((result, Some(Replacement::always(clear_path, record))))
}

// Pi's bus `clear` withdraws both its activity and its review. A Codex
// interrupt or Agy `USER_CANCELED` Stop withdraws only the activity: the review
// belongs to another writer.
fn apply_clear_event(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    written_at: &str,
) -> Result<LifecycleResult> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let owner_key = crate::protocol::sha256_hex(b"pi-bus");
    let review_path = (event.provider == Some(crate::providers::Provider::Pi))
        .then(|| {
            RecordIdentity::review(&resolved.address, &owner_key).path(&resolved.root, "review")
        })
        .transpose()?;
    let decide = |pointer: Option<Value>| {
        let ignored = |message| {
            Ok(CommitPlan::reporting(Mutation::plain(
                LifecycleResult::diagnosed(
                    Disposition::Ignored,
                    DiagnosticCode::ClaimStale,
                    message,
                ),
            )))
        };
        let claim = read_claim(&resolved.root, &resolved.address)?;
        if let Some(lapsed) = resolved.lapsed(claim.as_ref()) {
            return Ok(CommitPlan::reporting(Mutation::plain(lapsed)));
        }
        let current = read_current(
            &resolved.root,
            pointer,
            &resolved.address,
            &resolved.launch_id,
        )?;
        let Some(current_binding) = current.as_ref().filter(|record| {
            record.get("binding_id").and_then(Value::as_str) == Some(binding_id.as_str())
        }) else {
            return ignored("clear event is not for the current binding");
        };
        let mut loaded_end: Option<Option<Value>> = None;
        if let Some(draft) = turn_end_draft(event) {
            let identity = resolved.binding(&binding_id);
            let snapshot_read = read_lifecycle_snapshot(&resolved.root, &identity);
            let mut prompt_loaded: Option<PromptRecordRead> = None;
            // A replayed turn-ending clear (such as a repeated USER_CANCELED
            // Stop or Codex Interrupt) must not write a fresh clear watermark
            // over a newer turn's activity.
            if let Some(snapshot) = snapshot_read.as_ref() {
                let prompt = prompt_loaded
                    .get_or_insert_with(|| read_latest_prompt(&resolved.root, &identity))
                    .as_reference();
                if snapshot.repeats_turn_end(draft, observation, prompt, None) {
                    let existing_clear =
                        read_record_at(&resolved.root, "activity_clear", &identity)?;
                    let mut result = LifecycleResult::new(Disposition::Skipped);
                    result.event_id = existing_clear
                        .as_ref()
                        .and_then(|record| record["event_id"].as_str())
                        .map(str::to_owned);
                    return Ok(append_observation(
                        resolved,
                        event,
                        observation,
                        written_at,
                        CommitPlan::reporting(Mutation::plain(result)),
                    ));
                }
            }
            let activity = read_record_at(&resolved.root, "activity", &identity)?;
            let end = read_record_at(&resolved.root, "binding_end", &identity)?;
            let ended = end
                .as_ref()
                .is_some_and(|end| ends_binding(end, current_binding));
            loaded_end = Some(end);
            let prompt_read =
                prompt_loaded.get_or_insert_with(|| read_latest_prompt(&resolved.root, &identity));
            if activity.as_ref().is_some_and(|a| {
                a["observed_mono_ns"]
                    .as_str()
                    .is_some_and(|order| order > observation)
            }) || ended
                || has_newer_lead_observation(
                    snapshot_read.as_ref(),
                    prompt_read.as_reference(),
                    observation,
                )
                || agy_stop_superseded_by_ownership(
                    event_provider(event)?,
                    draft,
                    snapshot_read.as_ref(),
                    snapshot_read.is_unreadable(),
                    prompt_read,
                )
            {
                return Ok(append_observation(
                    resolved,
                    event,
                    observation,
                    written_at,
                    CommitPlan::reporting(Mutation::plain(LifecycleResult::new(
                        Disposition::Ignored,
                    ))),
                ));
            }
        }
        let (mut result, replacement) = activity_clear_plan(
            &resolved.root,
            &resolved.address,
            &resolved.launch_id,
            &binding_id,
            observation,
        )?;
        let mut replacements: Vec<_> = replacement.into_iter().collect();
        let mut refused = false;
        if let Some(in_flight) = event.in_flight_task_ids.as_deref()
            && !matches!(result.disposition.as_str(), "ignored" | "conflict")
        {
            match plan_children_beside_activity(
                resolved,
                event,
                ChildTarget {
                    binding_id: &binding_id,
                    binding: current_binding,
                    binding_end: loaded_end.as_ref().map(Option::as_ref),
                },
                written_at,
                ChildTransition::Reconcile {
                    order: observation,
                    in_flight,
                },
                &mut replacements,
            ) {
                Ok(child) => {
                    if let Some(diagnostic) = child.diagnostic {
                        report_instead(&mut result.diagnostic, diagnostic);
                    }
                }
                Err(diagnostic) => {
                    refused = true;
                    report_instead(&mut result.diagnostic, diagnostic);
                    if let Some(evidence) = &resolved.evidence {
                        evidence.borrow_mut().native_refused = true;
                    }
                }
            }
        }
        let mut removals = Vec::new();
        if result.disposition != Disposition::Ignored
            && let Some(review_path) = &review_path
        {
            if review_path.exists() && result.disposition == Disposition::Skipped {
                result.disposition = Disposition::Applied;
            }
            removals.push(review_path.clone());
        }
        let mut plan = append_observation(
            resolved,
            event,
            observation,
            written_at,
            CommitPlan {
                replacements,
                removals,
                ..CommitPlan::reporting(Mutation::plain(result))
            },
        );
        if refused && accepted(&plan.result.result) {
            plan.result.result.disposition = Disposition::Partial;
        }
        Ok(plan)
    };
    let after_apply = |mutation: &Mutation| apply_observed_outputs(resolved, &binding_id, mutation);
    let (launch_lock, claim_lock) = (resolved.launch_lock(), resolved.claim_lock());
    let review_lock = review_lock(&resolved.root, &resolved.address, &owner_key);
    let locks: &[&Path] = if review_path.is_some() {
        &[&launch_lock, &claim_lock, &review_lock]
    } else {
        &[&launch_lock, &claim_lock]
    };
    let (mutation, ()) = commit(
        &resolved.root,
        locks,
        "current_binding",
        &resolved.launch(),
        decide,
        after_apply,
    )?;
    Ok(mutation.result)
}

pub fn prompt_return(env: &BTreeMap<String, String>, observation: &str) -> Result<LifecycleResult> {
    let Some(resolved) = inherited_launch(env)? else {
        return Ok(LifecycleResult::diagnosed(
            Disposition::Ignored,
            DiagnosticCode::ClaimStale,
            "prompt return has no matching claim",
        ));
    };
    clear_at_prompt(&resolved, observation)
}

/// Prompt return in a pane whose shell carries no launch id, as the shell of
/// a pane an agent claimed for itself does.
///
/// That agent's activity is cleared only once its process is proven to have
/// exited, since nothing else ends it when the agent is killed or crashes. A
/// suspended agent, or one whose state cannot be read, keeps its activity.
/// Any other claim, or none, gives `None` and writes nothing.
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
    if !crate::launch::owner_proven_gone(&claim, ports.processes) {
        return Ok(None);
    }
    let launch_id = crate::launch::claim_launch_id(&claim)?;
    let resolved = ResolvedLaunch {
        evidence: None,
        root,
        address,
        launch_id,
        claim,
        host: None,
        publication_diagnostic: None,
    };
    clear_at_prompt(&resolved, observation).map(Some)
}

/// Clear the lead activity of `launch_id`'s current binding at a prompt,
/// under the launch lock then the claim lock, while the pane's claim is still
/// `claim`.
fn clear_at_prompt(resolved: &ResolvedLaunch, observation: &str) -> Result<LifecycleResult> {
    let ResolvedLaunch {
        root,
        address,
        launch_id,
        claim,
        ..
    } = resolved;
    let launch = resolved.launch();
    let (mutation, ()) = commit(
        root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &launch,
        |pointer| {
            if read_claim(root, address)?.as_ref() != Some(claim) {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::diagnosed(
                        Disposition::Ignored,
                        DiagnosticCode::ClaimStale,
                        "prompt return has no matching claim",
                    ),
                )));
            }
            let current = read_current(root, pointer, address, launch_id)?;
            let Some(current) = current else {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::new(Disposition::Applied),
                )));
            };
            let binding_id = current["binding_id"].as_str().unwrap_or("");
            let (result, replacement) =
                activity_clear_plan(root, address, launch_id, binding_id, observation)?;
            Ok(CommitPlan {
                replacements: replacement.into_iter().collect(),
                ..CommitPlan::reporting(Mutation::plain(result))
            })
        },
        |_| Ok(()),
    )?;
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
    request: &hold_check::Request<'_>,
) -> HookOutcome {
    apply_provider_event_with_request(event, env, observation, ports, Some(request))
}

fn apply_provider_event_with_request(
    event: &ProviderEvent,
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
    request: Option<&hold_check::Request<'_>>,
) -> HookOutcome {
    let requested = |yes| {
        if yes {
            Persistence::Unconfirmed
        } else {
            Persistence::NotRequested
        }
    };
    let cell = Rc::new(RefCell::new(HookEvidence {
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
        hold_checks: request
            .map(|r| {
                hold_check::bypass(
                    r.registrations,
                    if check_phase(event, r).is_some() {
                        Bypass::NoCurrentScope
                    } else {
                        Bypass::NotApplicable
                    },
                )
            })
            .unwrap_or_default(),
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
    }));
    let result =
        apply_provider_event_inner(event, env, observation, ports, Some(cell.clone()), request);
    let mut evidence = cell.borrow_mut();
    if result
        .as_ref()
        .is_ok_and(|r| matches!(r.disposition.as_str(), "ignored" | "conflict"))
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
    Bound {
        written_at: String,
        host_diagnostic: Option<Diagnostic>,
    },
    Refused(LifecycleResult),
}

/// Lazily bind an `agy` lead session on `PreInvocation` when no active binding
/// exists for `conversationId` yet (as of `agy` 1.5.16, `agy --resume <id>`
/// skips `SessionStart` and begins on `PreInvocation`).
///
/// Returns `LazyBind::Refused` if creating or replacing the binding was refused
/// (such as a foreign `agy` process attempting to replace another active
/// binding), so the caller aborts without running checks or writing activity.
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
    if pointer
        .as_ref()
        .and_then(|record| record["binding_id"].as_str())
        == Some(binding_id.as_str())
    {
        return Ok(LazyBind::Unneeded);
    }
    let written_at = clock.unix_ns20()?;
    let mut binding_resolved = resolved.clone();
    binding_resolved.evidence = None;
    let binding_event = ProviderEvent {
        action: ProviderAction::Binding,
        start_source: Some("unspecified".to_owned()),
        observation: None,
        observation_diagnostic: None,
        ..event.clone()
    };
    let result =
        binding_mutation(&binding_resolved, &binding_event, observation, &written_at)?.result;
    if accepted(&result) {
        let host_diagnostic = record_host(&binding_resolved, &binding_event, &written_at);
        Ok(LazyBind::Bound {
            written_at,
            host_diagnostic,
        })
    } else {
        Ok(LazyBind::Refused(result))
    }
}

fn apply_provider_event_inner(
    event: &ProviderEvent,
    env: &BTreeMap<String, String>,
    observation: &str,
    ports: &RuntimePorts<'_>,
    evidence: Option<Rc<RefCell<HookEvidence>>>,
    request: Option<&hold_check::Request<'_>>,
) -> Result<LifecycleResult> {
    if event.action == ProviderAction::Ignored {
        // An event skipped on purpose is accepted with nothing to write, and
        // `skipped` is not a disposition --strict counts as a failure.
        let mut result = LifecycleResult::new(if event.skip_reason.is_some() {
            Disposition::Skipped
        } else {
            Disposition::Ignored
        });
        result.diagnostic = event.diagnostic.clone();
        result.message = event.skip_reason.clone();
        return Ok(result);
    }
    if !crate::protocol::ns20_text(observation) {
        return Err(AttentionError::new(
            DiagnosticCode::RecordInvalid,
            "observation is invalid",
        ));
    }
    let mut resolved = match resolve_launch(event, env, ports) {
        Ok(resolved) => resolved,
        Err(error) => return Ok(LifecycleResult::ignored_error(error)),
    };
    resolved.evidence = evidence;
    let (bound_at, lazy_host_diagnostic) =
        match ensure_lazy_binding(&resolved, event, observation, ports.clock)? {
            LazyBind::Unneeded => (None, None),
            LazyBind::Bound {
                written_at,
                host_diagnostic,
            } => (Some(written_at), host_diagnostic),
            LazyBind::Refused(refused) => return Ok(refused),
        };
    if let Some(request) = request {
        // Whether the pane's activity is still shown, before the checks: a
        // clock that cannot be read counts it as inside any time limit.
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
        ProviderAction::Activity => {
            apply_activity(&resolved, event, observation, &written_at, false)
        }
        ProviderAction::ParentStop => {
            apply_activity(&resolved, event, observation, &written_at, true)
        }
        ProviderAction::ChildActive | ProviderAction::ChildStopped => {
            apply_child(&resolved, event, observation, &written_at)
        }
        ProviderAction::End => apply_end(&resolved, event, observation, &written_at),
        ProviderAction::Review => apply_review_event(&resolved, event, false),
        ProviderAction::Clear => apply_clear_event(&resolved, event, observation, &written_at),
        ProviderAction::Ignored => unreachable!(),
    };
    // Metadata the parser dropped is reported unless the lifecycle has a
    // finding of its own, which says more about what happened to the event.
    // A claim this event made and could not publish says less than either.
    // A host record the event could not keep, or moved aside, is reported
    // over all of them.
    result.map(|mut result| {
        if result.diagnostic.is_none() {
            result.diagnostic = event
                .diagnostic
                .clone()
                .or_else(|| resolved.publication_diagnostic.clone());
        }
        if accepted(&result) {
            if let Some(problem) = lazy_host_diagnostic {
                report_instead(&mut result.diagnostic, problem);
            }
            if let Some(problem) = record_host(&resolved, event, &written_at) {
                report_instead(&mut result.diagnostic, problem);
            }
        }
        // A follower that could not start leaves the hook's record as written,
        // and says so only where nothing else is reported.
        if let Some(problem) =
            start_turn_follower(&resolved, event, observation, accepted(&result), env, ports)
        {
            result.diagnostic.get_or_insert(problem);
        }
        result
    })
}

/// Start the follower of a lead turn, for an end its provider runs no hook
/// for, and on Agy also for a step of the lead or of a sub-agent waiting on
/// the user (see [`crate::turn_follower`]). As of Codex 0.162.0 a turn that ends on
/// a model error runs no hook, and only the session rollout says it ended; the
/// follower reads it from where the rollout stands now. As of Claude Code
/// 2.1.300 a turn the user stops with Esc runs no hook, and the host's status
/// file shows it. As of `agy` 1.5.16 a turn the user stops with Esc runs no
/// `Stop` hook, and its local SQLite status databases show it; as of `agy`
/// 1.5.25 so do they a step, the lead's or a sub-agent's, held at a command
/// permission prompt, which runs no hook either. A follower needs
/// the hook's proof of its host, because it lives no longer than that process.
///
/// A lead Codex prompt starts one, which waits for a follower that holds the
/// binding's follower lock to leave or to name the prompt's turn. Any other
/// lead Codex hook that names its turn starts one only while no follower holds
/// that lock: as of Codex 0.163.0 a turn that continues a goal runs no prompt
/// hook, and its tool hooks name it, and the follower that holds the lock goes
/// on to each later turn. A Codex follower starts whatever the hook's
/// disposition: a prompt whose thinking lost the activity slot still began its
/// turn, and the follower writes only for a turn the binding recorded or one
/// it carried into. A Claude or Agy follower follows a prompt, whether or not
/// it carries a turn id, and starts only once the prompt record names it as the
/// lead's latest prompt: it writes only while that holds. On Agy, each
/// follower is also scoped to the invocation timestamp that started it; an
/// accepted lead continuation or wakeup `PreInvocation` starts a replacement
/// follower whenever no follower holds the lock for an invocation after the
/// prompt's latest turn end. A `CLAUDE_CONFIG_DIR` the hook could not keep
/// starts no Claude follower, since the status file is in that directory, not
/// in `~/.claude`; an Agy prompt derives `<appDataDir>` from
/// `transcriptPath`'s `brain/` ancestor or falls back to
/// `$HOME/.gemini/antigravity-cli`, starting no follower when neither gives an
/// absolute directory.
fn start_turn_follower(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    event_observation: &str,
    event_accepted: bool,
    env: &BTreeMap<String, String>,
    ports: &RuntimePorts<'_>,
) -> Option<Diagnostic> {
    let observation = event.observation.as_ref();
    let host = &resolved.host.as_ref()?.proof.owner;
    let confirmed_latest_prompt = |obs: &LifecycleObservation| {
        if !obs.is_lead_prompt() {
            return None;
        }
        let binding_id = event_binding_id(event, &resolved.launch_id).ok()?;
        latest_prompt(&resolved.root, &resolved.binding(&binding_id))
            .filter(|latest| latest.observation_id == obs.observation_id)
    };
    let turn = match event.provider? {
        Provider::Codex => {
            let observation = observation?;
            if observation.actor != crate::observations::Actor::Lead {
                return None;
            }
            let turn_id = observation.turn_id()?;
            let rollout = event.transcript_path.as_ref()?;
            let binding_id = event_binding_id(event, &resolved.launch_id).ok()?;
            // A holder can leave without reading the next turn's start: one
            // that Attention 1.10.0 or earlier started leaves at its turn's
            // end, and one whose write failed leaves at once. So a prompt does
            // not trust the lock.
            if !observation.is_lead_prompt()
                && crate::turn_follower::is_followed(&turn_follower_lock(
                    &resolved.root,
                    &resolved.address,
                    &resolved.launch_id,
                    &binding_id,
                ))
            {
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
                && env
                    .get("CLAUDE_CONFIG_DIR")
                    .is_some_and(|directory| !directory.is_empty())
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
                let binding_id = event_binding_id(event, &resolved.launch_id).ok()?;
                let identity = resolved.binding(&binding_id);
                let latest = latest_prompt(&resolved.root, &identity)?;
                let last_end = lifecycle_snapshot(&resolved.root, &identity).and_then(|snapshot| {
                    snapshot
                        .lead_observations()
                        .filter(|item| {
                            item.observed_mono_ns.as_str() > latest.observed_mono_ns.as_str()
                                && ends_agy_invocation(item)
                        })
                        .map(|item| item.observed_mono_ns.clone())
                        .max()
                });
                let covered = crate::turn_follower::followed_key(&turn_follower_lock(
                    &resolved.root,
                    &resolved.address,
                    &resolved.launch_id,
                    &binding_id,
                ))
                .is_some_and(|key| {
                    key.strip_prefix(&latest.observation_id)
                        .and_then(|rest| rest.strip_prefix(':'))
                        .is_some_and(|stamp| last_end.as_deref().is_none_or(|end| stamp > end))
                });
                if covered {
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
                conv_db: conv_db.map(|path| path.display().to_string()),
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
        turn,
    };
    ports
        .followers
        .start(&request, env)
        .err()
        .map(|error| error.diagnostic)
}

/// The binding record of `binding_id` while the pane's claim names its
/// launch, the launch's current binding is it, and it has not ended; `None`
/// otherwise. A follower reads it without locks; its write reads it again
/// under them.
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

/// The pane's claim as it stands now, around the launch a turn follower was
/// handed; when the pane has no claim, what the follower reports instead. A
/// follower carries no hook's proof, so its write checks again under the locks
/// that the claim still names this launch and that the host still runs
/// ([`follower_refusal`]).
fn follower_launch(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
) -> Result<std::result::Result<ResolvedLaunch<'static>, LifecycleResult>> {
    let Some(claim) = read_claim(root, address)? else {
        return Ok(Err(LifecycleResult::diagnosed(
            Disposition::Ignored,
            DiagnosticCode::ClaimStale,
            "the pane has no claim",
        )));
    };
    Ok(Ok(ResolvedLaunch {
        evidence: None,
        root: root.to_owned(),
        address: address.clone(),
        launch_id: launch_id.to_owned(),
        claim,
        host: None,
        publication_diagnostic: None,
    }))
}

/// What a turn follower's write reports instead of writing, read under the
/// launch and claim locks: its binding is no longer current or has ended, or
/// the agent process `host` is gone or cannot be read.
fn follower_refusal(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    host: &ClaimOwner,
    ports: &RuntimePorts<'_>,
) -> Option<CommitPlan<Mutation>> {
    let message = if followed_binding(
        &resolved.root,
        &resolved.address,
        &resolved.launch_id,
        binding_id,
    )
    .is_none()
    {
        "the followed turn's binding is no longer current"
    } else if owner_state(host, ports.processes) != OwnerState::Alive {
        "the turn's agent process is gone"
    } else {
        return None;
    };
    Some(CommitPlan::reporting(Mutation::plain(
        LifecycleResult::diagnosed(Disposition::Ignored, DiagnosticCode::ClaimStale, message),
    )))
}

/// The lead's lifecycle snapshot of the binding `identity` names, as a
/// follower's write reads it under the locks: an invalid one fails the write.
fn followed_snapshot(root: &Path, identity: &RecordIdentity) -> Result<Option<LifecycleSnapshot>> {
    read_record_at(root, "lifecycle_snapshot", identity)?
        .map(serde_json::from_value::<LifecycleSnapshot>)
        .transpose()
        .map_err(|_| {
            AttentionError::new(
                DiagnosticCode::RecordInvalid,
                "lifecycle snapshot is invalid",
            )
        })
}

/// Record the end of a Codex lead turn that ended on a model error, from
/// `event`, which [`ProviderEvent::codex_turn_failure`] made for it. As of
/// Codex 0.162.0 no hook reports such an end, so this is not a hook's write:
/// it holds the scope and the host it was handed and checks both again under
/// the launch and claim locks, as `apply_activity` takes them.
///
/// Nothing is written once [`followed_binding`] finds the binding no longer
/// current or ended, once the host is gone or cannot be read, or when the
/// turn's last record is already an end that nothing recorded after shows the
/// turn went on from. A turn with no record is written only when the follower
/// carried into it from the turns `before`, which it followed earlier, and
/// the binding recorded one of those. The `notify` it writes says the turn
/// needs the user; it is written only while this turn is the newest one the
/// binding observed, and otherwise the end is kept as superseded.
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
    let resolved = match follower_launch(root, address, launch_id)? {
        Ok(resolved) => resolved,
        Err(refused) => return Ok(refused),
    };
    let provider = event_provider(event)?;
    let binding_id = event_binding_id(event, launch_id)?;
    let identity = resolved.binding(&binding_id);
    let activity_path = identity.path(root, "activity")?;
    let turn_id = event
        .observation
        .as_ref()
        .and_then(LifecycleObservation::turn_id);
    let (mutation, ()) = commit(
        root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |_| {
            if let Some(refused) = follower_refusal(&resolved, &binding_id, host, ports) {
                return Ok(refused);
            }
            let snapshot = followed_snapshot(root, &identity)?;
            let lead_turns = || {
                snapshot
                    .iter()
                    .flat_map(LifecycleSnapshot::lead_observations)
            };
            // The pools keep one prompt per turn, so a prompt typed while this
            // turn ran survives only as the lead's latest prompt, and the end
            // also comes after that. A prompt record that cannot be read gives
            // the end none.
            let prompt = latest_prompt(root, &identity);
            // An end, its own hook's or an earlier follower's, stays the turn's
            // end unless the lead went on from a hook's end: as of Codex 0.162.0
            // a Stop hook that blocks lets Codex go on with the same turn, and a
            // prompt typed into it then is kept only as the lead's latest prompt.
            // Nothing else shows it: as of Codex 0.163.0 a post-turn compaction
            // that hits the usage limit after a Stop that did not block also ends
            // the turn on an error, and leaves nothing after the Stop.
            let went_on = |end: &LifecycleObservation| {
                !FOLLOWER_SOURCES
                    .iter()
                    .any(|(_, source)| *source == end.source_event)
                    && prompt
                        .as_ref()
                        .is_some_and(|latest| latest.observed_mono_ns > end.observed_mono_ns)
                    && !lead_turns().any(|item| {
                        item.observed_mono_ns > end.observed_mono_ns
                            && item.turn_id().is_some_and(|turn| Some(turn) != turn_id)
                    })
            };
            // The turn's last record, or for a turn that ran no hook, as one
            // that continues a goal can as of Codex 0.163.0, the latest record
            // of the turns the follower carried into it from.
            let anchor = match latest(lead_turns().filter(|item| item.turn_id() == turn_id)) {
                Some(last) => (!last.ends_turn(provider) || went_on(last)).then_some(last),
                None => latest(lead_turns().filter(|item| {
                    item.turn_id()
                        .is_some_and(|turn| before.iter().any(|earlier| earlier == turn))
                })),
            };
            // Codex wrote the end after that record and before any hook that
            // began after the end, so the end is ordered just after it, not
            // when this follower read it.
            let Some((last, after_turn)) = anchor.and_then(|last| {
                Some((
                    last,
                    just_after(iter::once(last.observed_mono_ns.as_str()))?,
                ))
            }) else {
                return Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::new(Disposition::Skipped),
                )));
            };
            // Current while the record the end follows is the newest that names
            // a turn.
            if latest(lead_turns().filter(|item| item.turn_id().is_some()))
                .is_none_or(|newest| newest.observation_id != last.observation_id)
            {
                return Ok(append_observation(
                    &resolved,
                    event,
                    &after_turn,
                    &written_at,
                    CommitPlan::reporting(Mutation::plain(turn_end_superseded())),
                ));
            }
            let turn_stamps = || {
                iter::once(last.observed_mono_ns.as_str()).chain(
                    prompt
                        .as_ref()
                        .map(|latest| latest.observed_mono_ns.as_str()),
                )
            };
            let end_observation = just_after(turn_stamps()).unwrap_or_else(|| after_turn.clone());
            let existing = read_record(&activity_path, Some("activity"), &identity)?;
            let clear = read_record_at(root, "activity_clear", &identity)?;
            // Only the notify takes the slot from what stands in it.
            let notify_observation = just_after(
                turn_stamps().chain(
                    [existing.as_ref(), clear.as_ref()]
                        .into_iter()
                        .flatten()
                        .filter_map(|record| record["observed_mono_ns"].as_str()),
                ),
            )
            .unwrap_or_else(|| end_observation.clone());
            let visible = activity_visible(
                root,
                &identity,
                existing.as_ref(),
                clear.as_ref(),
                &written_at,
            );
            let base = activity_base(&resolved, event, &binding_id)?;
            let ActivityOutcome {
                result, written, ..
            } = plan_activity(
                existing,
                clear.as_ref(),
                visible,
                false,
                &base,
                &notify_observation,
                &written_at,
            );
            Ok(append_observation(
                &resolved,
                event,
                &end_observation,
                &written_at,
                CommitPlan {
                    replacements: written
                        .map(|record| Replacement::always(activity_path.clone(), record))
                        .into_iter()
                        .collect(),
                    ..CommitPlan::reporting(Mutation::plain(result))
                },
            ))
        },
        |mutation| apply_observed_outputs(&resolved, &binding_id, mutation),
    )?;
    Ok(mutation.result)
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

/// Whether the lead's latest prompt in the binding `binding_id` is the
/// prompt `turn` follows. A prompt record that cannot be read names no
/// prompt. A follower reads it without locks; its write reads it again under
/// them.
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
    .is_some_and(|latest| {
        latest.observation_id == turn.observation_id
            && latest.observed_mono_ns == turn.observed_mono_ns
    })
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
    lifecycle_snapshot(root, &identity).is_some_and(|snapshot| {
        snapshot.lead_observations().any(|item| {
            item.observed_mono_ns.as_str() > invocation_observed_mono_ns
                && ends_agy_invocation(item)
        })
    })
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
    match read_latest_prompt(root, &identity) {
        PromptRecordRead::Present {
            execution_history_lost: true,
            ..
        }
        | PromptRecordRead::Unreadable => true,
        PromptRecordRead::Present {
            latest: Some(_), ..
        } => !matches!(
            read_lifecycle_snapshot(root, &identity),
            SnapshotRead::Present(_)
        ),
        PromptRecordRead::Present { latest: None, .. } | PromptRecordRead::Missing => false,
    }
}

enum SnapshotRead {
    Present(Box<LifecycleSnapshot>),
    Missing,
    Unreadable,
}

impl SnapshotRead {
    fn as_ref(&self) -> Option<&LifecycleSnapshot> {
        match self {
            Self::Present(snapshot) => Some(snapshot),
            Self::Missing | Self::Unreadable => None,
        }
    }

    fn is_unreadable(&self) -> bool {
        matches!(self, Self::Unreadable)
    }
}

fn read_lifecycle_snapshot(root: &Path, identity: &RecordIdentity) -> SnapshotRead {
    match read_record_at(root, "lifecycle_snapshot", identity) {
        Ok(None) => SnapshotRead::Missing,
        Ok(Some(value)) => match serde_json::from_value(value) {
            Ok(snapshot) => SnapshotRead::Present(Box::new(snapshot)),
            Err(_) => SnapshotRead::Unreadable,
        },
        Err(_) => SnapshotRead::Unreadable,
    }
}

/// The lead's lifecycle snapshot of the binding `identity` names; `None` when
/// there is none or it cannot be read.
fn lifecycle_snapshot(root: &Path, identity: &RecordIdentity) -> Option<LifecycleSnapshot> {
    match read_lifecycle_snapshot(root, identity) {
        SnapshotRead::Present(snapshot) => Some(*snapshot),
        SnapshotRead::Missing | SnapshotRead::Unreadable => None,
    }
}

enum PromptRecordRead {
    Present {
        latest: Option<PromptReference>,
        last_execution_num: Option<u64>,
        execution_history_lost: bool,
    },
    Missing,
    Unreadable,
}

impl PromptRecordRead {
    fn as_reference(&self) -> Option<&PromptReference> {
        match self {
            Self::Present { latest, .. } => latest.as_ref(),
            Self::Missing | Self::Unreadable => None,
        }
    }

    fn last_execution_num(&self) -> Option<u64> {
        match self {
            Self::Present {
                last_execution_num, ..
            } => *last_execution_num,
            Self::Missing | Self::Unreadable => None,
        }
    }

    fn execution_history_lost(&self) -> bool {
        match self {
            Self::Present {
                execution_history_lost,
                ..
            } => *execution_history_lost,
            Self::Missing | Self::Unreadable => false,
        }
    }
}

fn read_latest_prompt(root: &Path, identity: &RecordIdentity) -> PromptRecordRead {
    match read_record_at(root, "lead_prompts", identity) {
        Ok(None) => PromptRecordRead::Missing,
        Ok(Some(value)) => match serde_json::from_value::<LeadPrompts>(value) {
            Ok(prompts) => PromptRecordRead::Present {
                latest: prompts.latest,
                last_execution_num: prompts.last_execution_num,
                execution_history_lost: prompts.execution_history_lost,
            },
            Err(_) => PromptRecordRead::Unreadable,
        },
        Err(_) => PromptRecordRead::Unreadable,
    }
}

/// The lead's latest prompt, from the binding's prompt record; `None` when
/// the record names none or cannot be read.
fn latest_prompt(root: &Path, identity: &RecordIdentity) -> Option<PromptReference> {
    match read_latest_prompt(root, identity) {
        PromptRecordRead::Present { latest, .. } => latest,
        PromptRecordRead::Missing | PromptRecordRead::Unreadable => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgyStopOwnership {
    /// Positive match between the Stop's `executionId` and the current turn's
    /// lead prompt boundary: may transition activity, run Stop checks, retire
    /// the follower, and fall back to the transcript tail for `--include-reply`.
    Current,
    /// Genuine no-ID turn with intact history (or a fresh binding before any
    /// prompt with no conflicting execution): may transition activity, run Stop
    /// checks, retire the follower, and fall back to the transcript tail for
    /// `--include-reply` when freshly recorded (`agy` 1.5.16 and 1.5.25 omit
    /// `executionId` and `finalModelOutput`).
    Anonymous,
    /// Proven to belong to an older or different execution than the current turn.
    Stale,
    /// Ownership cannot be established (unreadable prompt or lifecycle record,
    /// missing ID on an identified turn, or evicted history without a matching
    /// current prompt): must not change activity, clear it, run Stop checks,
    /// retire a follower, or read transcript fallback.
    Unknown,
}

struct EffectiveAgyPrompt {
    prompt: PromptReference,
    last_execution_num: Option<u64>,
    execution_history_lost: bool,
    prompt_behind_snapshot: bool,
}

fn effective_agy_prompt(
    usable_snapshot: Option<&LifecycleSnapshot>,
    history_lost: bool,
    prompt_read: &PromptRecordRead,
) -> Option<EffectiveAgyPrompt> {
    if matches!(prompt_read, PromptRecordRead::Unreadable) {
        return None;
    }
    let pooled_prompt = usable_snapshot.and_then(|snapshot| {
        latest(
            snapshot
                .lead_observations()
                .filter(|item| item.is_lead_prompt()),
        )
    });
    match (prompt_read.as_reference(), pooled_prompt) {
        (Some(recorded), Some(pooled))
            if pooled.observed_mono_ns.as_str() > recorded.observed_mono_ns.as_str() =>
        {
            Some(EffectiveAgyPrompt {
                prompt: PromptReference::of_for(Provider::Agy, pooled),
                last_execution_num: None,
                execution_history_lost: false,
                prompt_behind_snapshot: true,
            })
        }
        (Some(recorded), Some(pooled))
            if recorded.turn_id.is_none()
                && pooled.observation_id == recorded.observation_id
                && pooled.observed_mono_ns == recorded.observed_mono_ns =>
        {
            let prompt = PromptReference::of_for(Provider::Agy, pooled);
            let prompt_behind_snapshot = prompt.turn_id.is_some();
            Some(EffectiveAgyPrompt {
                prompt,
                last_execution_num: prompt_read.last_execution_num(),
                execution_history_lost: prompt_read.execution_history_lost(),
                prompt_behind_snapshot,
            })
        }
        (Some(recorded), _) => Some(EffectiveAgyPrompt {
            prompt: recorded.clone(),
            last_execution_num: prompt_read.last_execution_num(),
            execution_history_lost: prompt_read.execution_history_lost(),
            prompt_behind_snapshot: false,
        }),
        (None, Some(pooled)) if !history_lost => Some(EffectiveAgyPrompt {
            prompt: PromptReference::of_for(Provider::Agy, pooled),
            last_execution_num: None,
            execution_history_lost: false,
            prompt_behind_snapshot: true,
        }),
        (None, _) => None,
    }
}

struct AgyGuardRecovery {
    prompt_to_heal: Option<PromptReference>,
    execution_end: Option<(String, u64)>,
    pooled_prompt: Option<PromptReference>,
}

fn pending_agy_guard_recovery(
    snapshot: &LifecycleSnapshot,
    prompt_read: &PromptRecordRead,
) -> Option<AgyGuardRecovery> {
    let history_lost = snapshot.pools.general.retention_floor_mono_ns.is_some();
    let effective = effective_agy_prompt(Some(snapshot), history_lost, prompt_read)?;
    let prompt_to_heal = effective
        .prompt_behind_snapshot
        .then(|| effective.prompt.clone());
    let execution_end = effective.prompt.turn_id.as_deref().and_then(|turn_id| {
        let max_num = snapshot_max_agy_execution_num(snapshot, turn_id)?;
        effective
            .last_execution_num
            .is_none_or(|prev| max_num > prev)
            .then(|| (turn_id.to_owned(), max_num))
    });
    if prompt_to_heal.is_none() && execution_end.is_none() {
        return None;
    }
    let pooled_prompt = latest(
        snapshot
            .lead_observations()
            .filter(|item| item.is_lead_prompt()),
    )
    .map(|item| PromptReference::of_for(Provider::Agy, item));
    Some(AgyGuardRecovery {
        prompt_to_heal,
        execution_end,
        pooled_prompt,
    })
}

fn snapshot_max_agy_execution_num(snapshot: &LifecycleSnapshot, turn_id: &str) -> Option<u64> {
    snapshot
        .lead_observations()
        .filter(|item| ends_agy_invocation(item) && item.turn_id() == Some(turn_id))
        .filter_map(|item| {
            if let crate::observations::ObservationBody::ResponseFinished {
                execution_num, ..
            } = &item.body
            {
                *execution_num
            } else {
                None
            }
        })
        .max()
}

fn agy_stop_ownership(
    draft: &LifecycleObservation,
    snapshot: Option<&LifecycleSnapshot>,
    snapshot_unusable: bool,
    prompt_read: &PromptRecordRead,
) -> AgyStopOwnership {
    if matches!(prompt_read, PromptRecordRead::Unreadable) {
        return AgyStopOwnership::Unknown;
    }
    let usable_snapshot = snapshot.filter(|_| !snapshot_unusable);
    let history_lost = snapshot_unusable
        || usable_snapshot
            .is_some_and(|snapshot| snapshot.pools.general.retention_floor_mono_ns.is_some());
    let effective = effective_agy_prompt(usable_snapshot, history_lost, prompt_read);
    let Some(EffectiveAgyPrompt {
        prompt,
        last_execution_num,
        execution_history_lost,
        ..
    }) = effective
    else {
        if history_lost {
            let pooled_prompt = usable_snapshot.and_then(|snapshot| {
                latest(
                    snapshot
                        .lead_observations()
                        .filter(|item| item.is_lead_prompt()),
                )
            });
            return if pooled_prompt.is_some_and(|pooled| {
                pooled
                    .turn_id()
                    .is_some_and(|pid| draft.turn_id().is_some_and(|did| did != pid))
            }) {
                AgyStopOwnership::Stale
            } else {
                AgyStopOwnership::Unknown
            };
        }
        let conflicting_turn = usable_snapshot.is_some_and(|snapshot| {
            snapshot.lead_observations().any(|item| {
                (!item.ends_turn(Provider::Agy) || ends_agy_invocation(item))
                    && item.turn_id().is_some()
                    && item.turn_id() != draft.turn_id()
            })
        });
        if conflicting_turn {
            return if draft.turn_id().is_some() {
                AgyStopOwnership::Stale
            } else {
                AgyStopOwnership::Unknown
            };
        }
        return AgyStopOwnership::Anonymous;
    };
    match (prompt.turn_id.as_deref(), draft.turn_id()) {
        (Some(current_id), Some(draft_id)) if current_id == draft_id => {
            if let crate::observations::ObservationBody::ResponseFinished {
                execution_num, ..
            } = &draft.body
            {
                let snapshot_num = usable_snapshot
                    .and_then(|snapshot| snapshot_max_agy_execution_num(snapshot, current_id));
                let effective_last = match (last_execution_num, snapshot_num) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                if execution_history_lost || usable_snapshot.is_none() {
                    return if effective_last
                        .is_some_and(|last| execution_num.is_some_and(|c| c <= last))
                    {
                        AgyStopOwnership::Stale
                    } else {
                        AgyStopOwnership::Unknown
                    };
                }
                match (effective_last, execution_num) {
                    (Some(last), Some(candidate)) if *candidate <= last => AgyStopOwnership::Stale,
                    (Some(_), None) => AgyStopOwnership::Unknown,
                    (None, Some(_)) => {
                        let has_turn_evidence = usable_snapshot.is_some_and(|snapshot| {
                            snapshot.lead_observations().any(|item| {
                                (!item.ends_turn(Provider::Agy) || ends_agy_invocation(item))
                                    && item.turn_id() == Some(current_id)
                            })
                        });
                        if has_turn_evidence {
                            AgyStopOwnership::Current
                        } else {
                            AgyStopOwnership::Unknown
                        }
                    }
                    (None, None) if history_lost || usable_snapshot.is_none() => {
                        AgyStopOwnership::Unknown
                    }
                    _ => AgyStopOwnership::Current,
                }
            } else {
                AgyStopOwnership::Current
            }
        }
        (Some(_), Some(_)) => AgyStopOwnership::Stale,
        (Some(_), None) => AgyStopOwnership::Unknown,
        (None, Some(draft_id)) => {
            let seen_before_prompt = usable_snapshot.is_some_and(|snapshot| {
                snapshot.lead_observations().any(|item| {
                    item.observed_mono_ns.as_str() < prompt.observed_mono_ns.as_str()
                        && item.turn_id() == Some(draft_id)
                })
            });
            if seen_before_prompt {
                AgyStopOwnership::Stale
            } else {
                AgyStopOwnership::Unknown
            }
        }
        (None, None) => {
            if snapshot_unusable {
                return AgyStopOwnership::Unknown;
            }
            let Some(snapshot) = usable_snapshot else {
                return AgyStopOwnership::Unknown;
            };
            let prompt_in_pool = snapshot
                .lead_observations()
                .any(|item| item.observation_id == prompt.observation_id);
            let pool_has_identified = snapshot
                .lead_observations()
                .any(|item| item.turn_id().is_some());
            if prompt_in_pool || !pool_has_identified {
                AgyStopOwnership::Anonymous
            } else {
                AgyStopOwnership::Unknown
            }
        }
    }
}

fn agy_stop_superseded_by_ownership(
    provider: Provider,
    draft: &LifecycleObservation,
    snapshot: Option<&LifecycleSnapshot>,
    snapshot_unusable: bool,
    prompt_read: &PromptRecordRead,
) -> bool {
    if provider != Provider::Agy || !draft.ends_turn(Provider::Agy) {
        return false;
    }
    matches!(
        agy_stop_ownership(draft, snapshot, snapshot_unusable, prompt_read),
        AgyStopOwnership::Stale | AgyStopOwnership::Unknown
    )
}

/// For `agy`, a Stop-hook continuation or wakeup (`PreInvocation` or
/// non-terminal `Stop(fullyIdle: false)`) reopens `thinking` in `activity.json`
/// without writing a lifecycle observation. Returns that activity's monotonic
/// order when `activity` is an uncleared `agy` `thinking` or `notify` record.
/// Callers compare strictly against the prior `Stop` (or `>= invocation_stamp`
/// for interrupts), so an error `Stop`'s own `notify` never matches.
fn agy_active_order<'a>(
    provider: Provider,
    activity: Option<&'a Value>,
    clear: Option<&Value>,
) -> Option<&'a str> {
    if provider != Provider::Agy {
        return None;
    }
    let record = activity?;
    if !matches!(record["type"].as_str(), Some("thinking" | "notify"))
        || record["source"] != "agy"
        || !uncleared(record, clear)
    {
        return None;
    }
    record["observed_mono_ns"].as_str()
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

/// Record that the user stopped the prompt-followed lead turn `turn` follows
/// (Claude Code or Antigravity CLI), from `event`, and clear the activity.
/// Both providers run no hook on Esc (as of Claude Code 2.1.300 and `agy`
/// 1.5.16); the follower observed the provider's own status store transition
/// away from working, an Agy follower on two readings in a row (see
/// [`crate::claude_status`] and [`crate::agy_status`]).
/// It holds the scope and the host it was handed and checks both again under
/// the launch and claim locks, as `apply_activity` takes them.
///
/// The turn must still be open: its prompt is the lead's latest prompt, and
/// the lead's last record after it is not a turn end, its `Stop`, its
/// `StopFailure` or another follower's interrupt. A `Stop` hook that blocks
/// lets the provider go on with the same turn, whose next records then come
/// after that `Stop`, so the last record decides, as it does for a Codex turn
/// unless a prompt typed after a hook's end shows the turn went on
/// ([`record_codex_turn_failure`]).
/// The prompt's own observation may have left the pools; only stamps are
/// compared. The end and the clear are ordered just
/// after the latest of the prompt, the lead's observations and the activity,
/// not when the follower read the file, so a prompt whose hook began before
/// this write and is recorded after it still shows.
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
    let resolved = match follower_launch(root, address, launch_id)? {
        Ok(resolved) => resolved,
        Err(refused) => return Ok(refused),
    };
    let provider = event_provider(event)?;
    let binding_id = event_binding_id(event, launch_id)?;
    let identity = resolved.binding(&binding_id);
    let (mutation, ()) = commit(
        root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |_| {
            if let Some(refused) = follower_refusal(&resolved, &binding_id, host, ports) {
                return Ok(refused);
            }
            let skipped = || {
                Ok(CommitPlan::reporting(Mutation::plain(
                    LifecycleResult::new(Disposition::Skipped),
                )))
            };
            let prompt_read = read_latest_prompt(root, &identity);
            if !prompt_read.as_reference().is_some_and(|latest| {
                latest.observation_id == turn.observation_id
                    && latest.observed_mono_ns == turn.observed_mono_ns
            }) {
                return skipped();
            }
            let prompt_stamp = turn.observed_mono_ns;
            let snapshot = followed_snapshot(root, &identity)?;
            // After lifecycle history loss, a genuine normal Stop for this
            // execution may be suppressed (`Unknown`); only an explicit
            // canceled step in the conversation DB proves Esc.
            if provider == Provider::Agy
                && !turn.confirmed_canceled
                && (prompt_read.execution_history_lost() || snapshot.is_none())
            {
                return skipped();
            }
            let lead = || {
                snapshot
                    .iter()
                    .flat_map(LifecycleSnapshot::lead_observations)
            };
            if provider == Provider::Agy
                && let Some(invocation_stamp) = turn.invocation_observed_mono_ns
                && lead().any(|item| {
                    item.observed_mono_ns.as_str() > invocation_stamp && ends_agy_invocation(item)
                })
            {
                return skipped();
            }
            let mut activity: Option<Option<Value>> = None;
            if let Some(last) = latest(lead().filter(|item| {
                item.observed_mono_ns.as_str() > prompt_stamp
                    && (provider != Provider::Agy
                        || !item.ends_turn(Provider::Agy)
                        || ends_agy_invocation(item))
            })) && last.ends_turn(provider)
            {
                let invocation_stamp = turn.invocation_observed_mono_ns.unwrap_or(prompt_stamp);
                let resumed_active = if provider == Provider::Agy
                    && invocation_stamp > last.observed_mono_ns.as_str()
                {
                    let standing = read_record_at(root, "activity", &identity)?;
                    let clear = if standing.as_ref().is_some_and(|record| {
                        matches!(record["type"].as_str(), Some("thinking" | "notify"))
                            && record["source"] == "agy"
                    }) {
                        read_record_at(root, "activity_clear", &identity)?
                    } else {
                        None
                    };
                    let resumed = agy_active_order(provider, standing.as_ref(), clear.as_ref())
                        .is_some_and(|order| order >= invocation_stamp);
                    activity = Some(standing);
                    resumed
                } else {
                    false
                };
                if !resumed_active {
                    return skipped();
                }
            }
            let activity = match activity {
                Some(standing) => standing,
                None => read_record_at(root, "activity", &identity)?,
            };
            let Some(observation) = just_after(
                iter::once(prompt_stamp)
                    .chain(lead().map(|item| item.observed_mono_ns.as_str()))
                    .chain(
                        activity
                            .as_ref()
                            .and_then(|record| record["observed_mono_ns"].as_str()),
                    ),
            ) else {
                return skipped();
            };
            let (result, clear) =
                activity_clear_plan(root, address, launch_id, &binding_id, &observation)?;
            Ok(append_observation(
                &resolved,
                event,
                &observation,
                &written_at,
                CommitPlan {
                    replacements: clear.into_iter().collect(),
                    ..CommitPlan::reporting(Mutation::plain(result))
                },
            ))
        },
        |mutation| apply_observed_outputs(&resolved, &binding_id, mutation),
    )?;
    Ok(mutation.result)
}

/// What an `agy` turn follower read about the steps that wait on the user, the
/// lead's and its sub-agents'.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AgyUserWait<'a> {
    /// A step waits on the user: the lead's, or the sub-agent `child`'s.
    /// `observation` is the monotonic time read before the status database
    /// was, and `ours` the notify this follower wrote for an earlier wait, if
    /// it did.
    Asked {
        observation: &'a str,
        ours: Option<&'a str>,
        child: Option<&'a str>,
    },
    /// The sub-agent `child`, which this follower marked waiting at `marked`,
    /// no longer waits.
    ChildResumed { child: &'a str, marked: &'a str },
    /// Nothing this follower read waits any longer; `ours` is the notify it
    /// wrote for what waited.
    Resumed { ours: &'a str },
}

/// Show that the `agy` lead turn `turn`, or a sub-agent of its binding, waits
/// on the user, or that nothing does any longer. As of `agy` 1.5.25 a command
/// permission prompt runs no hook, in a lead or in a sub-agent, so the turn
/// follower reads both from the conversations' status databases; this is not
/// a hook's write, and it checks the scope and host it was handed again under
/// the launch and claim locks.
///
/// [`AgyUserWait::Asked`] writes a `notify`, ordered at its `observation`, so
/// a hook that ran after the read orders after it. It writes none while a
/// `notify` other than `ours` stands uncleared, such as an `ask_question`
/// hook's, and then reports that notify's event id. For a sub-agent it also
/// marks the child `waiting` at `observation`, as a Claude or Codex child's
/// `PermissionRequest` does, which holds the notify against the lead's tool
/// calls; it writes nothing when the child set does not take the mark (the
/// child has a later event, or is no longer counted) or the notify is
/// covered, so the follower asks again at its next reading.
/// [`AgyUserWait::ChildResumed`] sets the child `running` again, ordered just
/// after the mark, so the child set ignores it once any event of the child
/// observed since has changed the entry, whichever commits first.
/// [`AgyUserWait::Resumed`] writes `thinking` only over the notify `ours`
/// names, and not while a sub-agent marked waiting since then holds it; it
/// orders just after that notify, so every hook observed after the notify
/// keeps its place whichever commits first. Nothing is written once the
/// lead's latest prompt is another or once an end of the turn was recorded
/// after its invocation began, and a lifecycle snapshot that cannot be read
/// fails the write.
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
    let resolved = match follower_launch(root, address, launch_id)? {
        Ok(resolved) => resolved,
        Err(refused) => return Ok(refused),
    };
    let event = ProviderEvent::agy_user_wait(session_id, matches!(wait, AgyUserWait::Asked { .. }));
    let binding_id = event_binding_id(&event, launch_id)?;
    let identity = resolved.binding(&binding_id);
    let activity_path = identity.path(root, "activity")?;
    let (mutation, ()) = commit(
        root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |_| {
            if let Some(refused) = follower_refusal(&resolved, &binding_id, host, ports) {
                return Ok(refused);
            }
            let reporting = |disposition, event_id: Option<&str>, replacements| {
                let mut result = LifecycleResult::new(disposition);
                result.event_id = event_id.map(str::to_owned);
                Ok(CommitPlan {
                    replacements,
                    ..CommitPlan::reporting(Mutation::plain(result))
                })
            };
            let skipped = |event_id| reporting(Disposition::Skipped, event_id, Vec::new());
            if !latest_prompt_is(root, address, launch_id, &binding_id, turn) {
                return skipped(None);
            }
            let since = turn
                .invocation_observed_mono_ns
                .unwrap_or(turn.observed_mono_ns);
            if followed_snapshot(root, &identity)?.is_some_and(|snapshot| {
                snapshot
                    .lead_observations()
                    .any(|item| item.observed_mono_ns.as_str() > since && ends_agy_invocation(item))
            }) {
                return skipped(None);
            }
            let existing = read_record(&activity_path, Some("activity"), &identity)?;
            let clear = read_record_at(root, "activity_clear", &identity)?;
            let standing_notify = existing.as_ref().filter(|activity| {
                activity["type"] == "notify" && uncleared(activity, clear.as_ref())
            });
            let mut replacements = Vec::new();
            let mut mark_child = |transition: ChildTransition<'_>| {
                let binding =
                    followed_binding(root, address, launch_id, &binding_id).ok_or_else(|| {
                        AttentionError::new(
                            DiagnosticCode::ClaimStale,
                            "the followed turn's binding is no longer current",
                        )
                    })?;
                plan_children_transitions(
                    &resolved,
                    &event,
                    ChildTarget {
                        binding_id: &binding_id,
                        binding: &binding,
                        binding_end: None,
                    },
                    &written_at,
                    &[transition],
                    &mut replacements,
                )
            };
            let observation = match wait {
                AgyUserWait::ChildResumed { child, marked } => {
                    // Just after the mark: a child event observed since then
                    // orders after it, so the set ignores this one.
                    let Some(order) = just_after(iter::once(marked)) else {
                        return skipped(None);
                    };
                    let result = mark_child(ChildTransition::Tool {
                        agent_id: child,
                        agent_type: None,
                        order: &order,
                    })?;
                    return Ok(CommitPlan {
                        replacements,
                        ..CommitPlan::reporting(Mutation::plain(result))
                    });
                }
                AgyUserWait::Asked {
                    observation,
                    ours,
                    child,
                } => {
                    // No agent type: a child that stopped since the read is
                    // not counted again.
                    if let Some(child) = child
                        && mark_child(ChildTransition::Permission {
                            agent_id: child,
                            agent_type: None,
                            order: observation,
                        })?
                        .disposition
                            != Disposition::Applied
                    {
                        return reporting(Disposition::Ignored, None, Vec::new());
                    }
                    if let Some(notify) = standing_notify
                        && notify["event_id"].as_str() != ours
                    {
                        // The child's mark holds the notify that stands.
                        return reporting(
                            Disposition::Skipped,
                            notify["event_id"].as_str(),
                            replacements,
                        );
                    }
                    observation.to_owned()
                }
                AgyUserWait::Resumed { ours } => {
                    let Some(notify) =
                        standing_notify.filter(|notify| notify["event_id"].as_str() == Some(ours))
                    else {
                        return skipped(None);
                    };
                    if notify_held_by_child(&resolved, &binding_id, notify, None) {
                        return skipped(None);
                    }
                    let Some(after) = notify["observed_mono_ns"]
                        .as_str()
                        .and_then(|stamp| just_after(iter::once(stamp)))
                    else {
                        return skipped(None);
                    };
                    after
                }
            };
            let visible = activity_visible(
                root,
                &identity,
                existing.as_ref(),
                clear.as_ref(),
                &written_at,
            );
            let base = activity_base(&resolved, &event, &binding_id)?;
            let ActivityOutcome {
                result, written, ..
            } = plan_activity(
                existing,
                clear.as_ref(),
                visible,
                false,
                &base,
                &observation,
                &written_at,
            );
            if !accepted(&result) {
                // Covered, as by a newer activity or a clear: the follower asks
                // again, the child's mark with it.
                return Ok(CommitPlan::reporting(Mutation::plain(result)));
            }
            replacements
                .extend(written.map(|record| Replacement::always(activity_path.clone(), record)));
            Ok(CommitPlan {
                replacements,
                ..CommitPlan::reporting(Mutation::plain(result))
            })
        },
        |mutation| apply_observed_outputs(&resolved, &binding_id, mutation),
    )?;
    Ok(mutation.result)
}

/// Keep the host the hook of an accepted lead event proved as its binding's
/// host, under the launch and claim locks, in a commit of its own after the
/// event's. Nothing is written for an event whose proof no longer holds, or
/// whose binding is not the launch's current one; what a record already there
/// decides is [`crate::host::recorded_host`]'s. Returns what to report beside
/// the event's result: a failed write, or an invalid record moved aside.
fn record_host(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    written_at: &str,
) -> Option<Diagnostic> {
    let host = resolved.host.as_ref()?;
    // A sub-agent's event speaks for the sub-agent, not the binding's lead.
    if event.agent_id.is_some() {
        return None;
    }
    let binding_id = event_binding_id(event, &resolved.launch_id).ok()?;
    let identity = resolved.binding(&binding_id);
    // Most hooks prove the host already recorded. That writes nothing, so it
    // needs no lock.
    if let RecordRead::Present(stored) = read_record_typed_at(&resolved.root, "host", &identity)
        && host.proof.owns(&stored).unwrap_or(false)
    {
        return None;
    }
    let outcome = commit(
        &resolved.root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |pointer| {
            // The binding id names its provider and session, so the pointer
            // naming it is the event's binding being current.
            if pointer
                .as_ref()
                .and_then(|pointer| pointer["binding_id"].as_str())
                != Some(binding_id.as_str())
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
                    .map(|record| Replacement::always(path, record))
                    .into_iter()
                    .collect(),
                ..CommitPlan::reporting(
                    matches!(found, Replacing::MovedAside)
                        .then(|| started_again_diagnostic("host_record")),
                )
            })
        },
        |_| Ok(()),
    );
    match outcome {
        Ok((moved_aside, ())) => moved_aside,
        Err(error) => Some(error.diagnostic),
    }
    .map(|diagnostic| diagnostic.with("facet", "host"))
}

/// What a hold check reads of the hook's binding under its locks: the scope,
/// and the lead's lifecycle file and prompt record when they can be read.
struct HoldScope {
    scope: HookScope,
    snapshot: Option<LifecycleSnapshot>,
    /// The binding has no lifecycle file yet, as before its first prompt;
    /// false when one exists but could not be read.
    snapshot_absent: bool,
    prompts: Option<LeadPrompts>,
    prompts_read: PromptRecordRead,
}

fn prepare_hold_scope(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
) -> Result<Option<HoldScope>> {
    let binding_id = event_binding_id(event, &resolved.launch_id)?;
    let (scope, ()) = commit(
        &resolved.root,
        &[&resolved.launch_lock(), &resolved.claim_lock()],
        "current_binding",
        &resolved.launch(),
        |pointer| {
            let current = read_current(
                &resolved.root,
                pointer,
                &resolved.address,
                &resolved.launch_id,
            )?;
            let Some(binding) = current.filter(|binding| {
                binding["binding_id"].as_str() == Some(binding_id.as_str())
                    && binding["provider"].as_str() == event.provider.map(|p| p.as_str())
                    && binding["provider_session_id"].as_str()
                        == event.provider_session_id.as_deref()
            }) else {
                return Ok(CommitPlan::reporting(None));
            };
            let end = read_record_at(
                &resolved.root,
                "binding_end",
                &resolved.binding(&binding_id),
            )?;
            if resolved.lapsed_now()?.is_some()
                || end.as_ref().is_some_and(|end| ends_binding(end, &binding))
            {
                return Ok(CommitPlan::reporting(None));
            }
            // A record that cannot be read gives the check none of its history.
            let found = read_record_at(
                &resolved.root,
                "lifecycle_snapshot",
                &resolved.binding(&binding_id),
            );
            let snapshot_absent = matches!(found, Ok(None));
            let snapshot = found
                .ok()
                .flatten()
                .and_then(|value| serde_json::from_value(value).ok());
            let (prompts, prompts_read) = match read_record_at(
                &resolved.root,
                "lead_prompts",
                &resolved.binding(&binding_id),
            ) {
                Ok(None) => (None, PromptRecordRead::Missing),
                Ok(Some(value)) => match serde_json::from_value::<LeadPrompts>(value) {
                    Ok(record) => {
                        let latest = record.latest.clone();
                        let last_execution_num = record.last_execution_num;
                        let execution_history_lost = record.execution_history_lost;
                        (
                            Some(record),
                            PromptRecordRead::Present {
                                latest,
                                last_execution_num,
                                execution_history_lost,
                            },
                        )
                    }
                    Err(_) => (None, PromptRecordRead::Unreadable),
                },
                Err(_) => (None, PromptRecordRead::Unreadable),
            };
            Ok(CommitPlan::reporting(Some(HoldScope {
                scope: HookScope {
                    address: resolved.address.clone(),
                    launch_id: resolved.launch_id.clone(),
                    target: BindingTarget::Binding {
                        binding_id: binding_id.clone(),
                    },
                },
                snapshot,
                snapshot_absent,
                prompts,
                prompts_read,
            })))
        },
        |_| Ok(()),
    )?;
    Ok(scope)
}

fn obtain_hold_notes(
    resolved: &ResolvedLaunch,
    event: &ProviderEvent,
    observation: &str,
    now: &str,
    request: &hold_check::Request<'_>,
) -> Vec<HoldCheckOutcome> {
    let mut outcomes = hold_check::bypass(request.registrations, Bypass::NotApplicable);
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
        snapshot,
        snapshot_absent,
        prompts,
        prompts_read,
    })) = prepare_hold_scope(resolved, event)
    else {
        return hold_check::bypass(request.registrations, Bypass::NoCurrentScope);
    };
    let BindingTarget::Binding { binding_id } = &scope.target;
    if !before_thinking
        && child_waits(resolved, binding_id, |set, end| {
            set.waits_through_stop(end, observation, event.in_flight_task_ids.as_deref())
        })
    {
        return hold_check::bypass(request.registrations, Bypass::ChildWaiting);
    }
    let lifecycle = snapshot.as_ref().map(|snapshot| {
        crate::observations::LifecycleView::assemble(Some(snapshot), None, None, vec![])
            .with_prompts(prompts.as_ref())
    });
    // A draft is not yet a persisted observation. Its eventual write time is
    // not known, and a replay or newer event makes it unsuitable for a check.
    // A turn's start may be the binding's first observation, so before
    // thinking a lifecycle file not yet written is no history, not history
    // that could not be read.
    let prospective = event.observation.as_ref().and_then(|draft| {
        let recorded_prompt = prompts_read.as_reference();
        if snapshot.is_none() && !(before_thinking && snapshot_absent) {
            return None;
        }
        // A turn end delivered again keeps its stored decision. A turn's
        // start has none to keep: a Codex prompt typed while its turn runs
        // shares the turn id of the prompt that started it.
        let superseded = snapshot.as_ref().is_some_and(|snapshot| {
            let continued_at = (!before_thinking)
                .then(|| {
                    agy_continued_at(
                        &resolved.root,
                        &resolved.binding(binding_id),
                        snapshot.provider,
                    )
                })
                .flatten();
            (!before_thinking
                && (snapshot.repeats_turn_end(
                    draft,
                    observation,
                    recorded_prompt,
                    continued_at.as_deref(),
                ) || agy_stop_superseded_by_ownership(
                    snapshot.provider,
                    draft,
                    Some(snapshot),
                    false,
                    &prompts_read,
                )))
                || snapshot
                    .pools
                    .general
                    .observations
                    .iter()
                    .chain(&snapshot.pools.requests.observations)
                    .any(|item| item.observed_mono_ns.as_str() >= observation)
        }) || recorded_prompt
            .is_some_and(|prompt| prompt.observed_mono_ns.as_str() >= observation);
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
        evidence.borrow_mut().quiet_snapshot =
            Some(snapshot.as_ref().map(|s| s.snapshot_id.clone()));
    }
    let eligible: Vec<_> = request
        .registrations
        .iter()
        .enumerate()
        .filter_map(|(index, registration)| {
            let reason = match registration.purpose {
                hold_check::Purpose::Hold if !hold_applies(event, request) => {
                    Some(Bypass::NotApplicable)
                }
                hold_check::Purpose::Hold
                    if !matches!(
                        request.reply,
                        crate::hook_content::HookContent::Available { .. }
                    ) =>
                {
                    Some(Bypass::ReplyUnavailable)
                }
                hold_check::Purpose::Quiet if prospective.is_none() => {
                    Some(Bypass::HistoryUnavailable)
                }
                hold_check::Purpose::Hold | hold_check::Purpose::Quiet => None,
            };
            if let Some(reason) = reason {
                outcomes[index].reason = Some(reason);
                None
            } else {
                Some(registration.clone())
            }
        })
        .collect();
    let completed = hold_check::run(&eligible, request.budget, |registration, id, deadline| {
        let quiet = registration.purpose == hold_check::Purpose::Quiet;
        let input = HoldCheckInput {
            schema: 1,
            phase,
            check_id: id,
            check_name: &registration.name,
            scope: &scope,
            provider: event.provider?.as_str(),
            provider_session_id: event.provider_session_id.as_deref()?,
            transcript_path: event.transcript_path.as_deref(),
            source_event: &event.source_event,
            actor: crate::observations::Actor::Lead,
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
        if let Some(outcome) = outcomes
            .iter_mut()
            .find(|outcome| outcome.name == completed.name)
        {
            *outcome = completed;
        }
    }
    outcomes
}

/// Whether a lead tool call runs no quiet check: it finds its pane showing a
/// waiting child's notify, which it does not replace (see `apply_activity`),
/// or showing thinking after the lead already called a tool since its latest
/// prompt. The turn's first tool call is asked again on its prompt's
/// thinking, because the prompt's transcript row is not yet written when the
/// prompt's hook runs (as of Claude Code 2.1.331). Read without the writer
/// locks: the call applies under them by what it finds there, and tool calls
/// that start at the same moment as the first each run the check.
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

/// Whether the lead's lifecycle holds a tool call after its latest prompt.
/// With no prompt recorded, or a lifecycle that cannot be read, it answers
/// yes, so the call keeps the note it finds.
fn tool_called_since_prompt(root: &Path, identity: &RecordIdentity) -> bool {
    let (Some(prompt), Some(snapshot)) = (
        latest_prompt(root, identity),
        lifecycle_snapshot(root, identity),
    ) else {
        return true;
    };
    snapshot.lead_observations().any(|item| {
        matches!(
            item.body,
            crate::observations::ObservationBody::ToolPreflight { .. }
        ) && item.observed_mono_ns > prompt.observed_mono_ns
    })
}

/// Whether `activity` is a `notify` that a child's permission prompt, still
/// waiting after `transition` (if any), holds against the lead's tool calls.
fn notify_held_by_child(
    resolved: &ResolvedLaunch,
    binding_id: &str,
    activity: &Value,
    transition: Option<ChildTransition<'_>>,
) -> bool {
    activity["type"] == "notify"
        && child_waits(resolved, binding_id, |set, end| {
            set.waits_since_after(
                end,
                activity["observed_mono_ns"].as_str().unwrap_or(""),
                transition,
            )
        })
}

fn hold_applies(event: &ProviderEvent, request: &hold_check::Request<'_>) -> bool {
    event.provider == Some(Provider::Claude)
        && event.source_event == "Stop"
        && event.agent_id.is_none()
        && request
            .background_tasks
            .is_some_and(|tasks| !tasks.is_empty())
}

/// When the registered checks run for `event`, if they do: before a lead
/// Claude, Codex, or Antigravity CLI `Stop` that ends normally
/// (`ResponseFinished`), and, for quiet checks, before a lead prompt or tool
/// call writes `thinking`. `obtain_hold_notes` then skips the tool calls after
/// a turn's first (`tool_call_skips_check`).
fn check_phase(event: &ProviderEvent, request: &hold_check::Request<'_>) -> Option<Phase> {
    if event.agent_id.is_some() || !event.provider.is_some_and(Provider::supports_quiet_notes) {
        return None;
    }
    let quiet = hold_check::has_quiet(request.registrations);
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
        let evidence = Rc::new(RefCell::new(HookEvidence {
            event: crate::providers::parse_provider_event(
                "claude",
                "Stop",
                &json!({"hook_event_name":"Stop", "session_id":samples["binding"]["provider_session_id"]}),
                &BTreeMap::new(),
            ),
            admission: None,
            planned_native: Some(true),
            native_refused: false,
            activity_refused: false,
            pending_observation_id: Some("11111111-1111-4111-8111-111111111111".into()),
            observation_id: None,
            pending_observation_kind: Some("response_finished".into()),
            observation_kind: None,
            pending_turn_end: Some(TurnEnd {
                status: TurnEndStatus::Recorded,
                held: Some(true),
                hold_checks: vec![HoldCheckOutcome {
                    name: "jev".into(),
                    executable: "/opt/example/check".into(),
                    stage: hold_check::Stage::Completed,
                    elapsed_ms: 240,
                    check_id: Some("22222222-2222-4222-8222-222222222222".into()),
                    exit_code: Some(0),
                    reason: None,
                    note: Some(hold_check::TurnEndNote::Hold(hold_check::HoldNote {
                        hold: true,
                        answer: "waiting_on_own_work".into(),
                    })),
                }],
            }),
            turn_end: None,
            pending_reply_transcript_attributable: false,
            reply_transcript_attributable: false,
            hold_checks: Vec::new(),
            quiet_snapshot: None,
            persistence: HookPersistence {
                native_state: Persistence::Unconfirmed,
                activity: Persistence::Unconfirmed,
                lifecycle: Persistence::Unconfirmed,
            },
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
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/lifecycle/observations.json"
        ))
        .unwrap();
        let mut snapshot = cases["cases"][1]["value"].clone();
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
                    Err(AttentionError::new(
                        DiagnosticCode::StatePermissions,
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
                        return Err(AttentionError::new(
                            DiagnosticCode::StatePermissions,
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

        // On a fresh Stop (`prompts_before_lifecycle = false`), lifecycle.json
        // is written first so a failed write #1 leaves prompts.json without
        // last_execution_num and retrying Stop(1) still classifies as Current.
        // Once Stop(1) is recorded in lifecycle.json and write #2 fails, a
        // later healing write (`prompts_before_lifecycle = true`) writes
        // prompts.json BEFORE lifecycle.json can evict Stop(1): failing write
        // #1 refuses to overwrite lifecycle.json, and once prompts.json lands,
        // Stop(1) is Stale even after eviction while Stop(2) is Current.
        std::fs::remove_file(&path).unwrap();
        let mut initial_prompts = samples["lead_prompts"].clone();
        initial_prompts["latest"]["turn_id"] = json!("exec-1");
        crate::records::atomic_replace(&prompts_path, &initial_prompts).unwrap();
        let mut agy_prompts = initial_prompts.clone();
        agy_prompts["last_execution_num"] = json!(1);
        let stop_draft = |num: u64| LifecycleObservation {
            observation_id: Uuid::new_v4().to_string(),
            observed_mono_ns: "00000000000000000000".into(),
            written_at_unix_ns: "00000000000000000000".into(),
            source_event: "Stop".into(),
            source_version: None,
            actor: crate::observations::Actor::Lead,
            correlation: Some(crate::observations::NativeCorrelation {
                turn_id: Some("exec-1".into()),
                ..Default::default()
            }),
            turn_end: None,
            body: crate::observations::ObservationBody::ResponseFinished {
                stop_hook_active: Some(true),
                execution_num: Some(num),
            },
        };
        let fresh_stop_mutation = Mutation {
            prompts_replacement: Some(
                PreparedRecordWrite::new(prompts_path.clone(), &agy_prompts).unwrap(),
            ),
            prompts_before_lifecycle: false,
            ..mutation.clone()
        };
        let err_fresh = crate::records::with_lock(
            &launch_lock(&root, &address, &launch_id),
            LOCK_TIMEOUT,
            || {
                apply_observed_outputs_with(&resolved, binding_id, &fresh_stop_mutation, |_| {
                    Err(AttentionError::new(
                        DiagnosticCode::StatePermissions,
                        "synthetic fresh stop lifecycle failure",
                    ))
                })
            },
        )
        .unwrap_err();
        assert_eq!(
            err_fresh.diagnostic.context["lifecycle_write"],
            "unconfirmed"
        );
        assert!(!path.exists());
        let untouched_prompts = read_latest_prompt(&root, &binding);
        assert_eq!(untouched_prompts.last_execution_num(), None);
        // With the prior turn's snapshot intact (carrying exec-1's prompt),
        // retrying Stop(1) still classifies as Current; when both lifecycle.json
        // and last_execution_num are absent (rebuild after lost ordinal), Stop(1)
        // classifies as Unknown so an old replay cannot close a continuation.
        let mut intact_snapshot: LifecycleSnapshot = serde_json::from_value(snapshot).unwrap();
        intact_snapshot.provider = Provider::Agy;
        intact_snapshot.pools.general.observations = vec![LifecycleObservation {
            observation_id: initial_prompts["latest"]["observation_id"]
                .as_str()
                .unwrap()
                .to_owned(),
            observed_mono_ns: initial_prompts["latest"]["observed_mono_ns"]
                .as_str()
                .unwrap()
                .to_owned(),
            written_at_unix_ns: initial_prompts["latest"]["written_at_unix_ns"]
                .as_str()
                .unwrap()
                .to_owned(),
            source_event: "PreInvocation".into(),
            source_version: None,
            actor: crate::observations::Actor::Lead,
            correlation: Some(crate::observations::NativeCorrelation {
                turn_id: Some("exec-1".into()),
                ..Default::default()
            }),
            turn_end: None,
            body: crate::observations::ObservationBody::PromptSubmitted { input_source: None },
        }];
        assert_eq!(
            agy_stop_ownership(
                &stop_draft(1),
                Some(&intact_snapshot),
                false,
                &untouched_prompts
            ),
            AgyStopOwnership::Current
        );
        assert_eq!(
            agy_stop_ownership(&stop_draft(1), None, false, &untouched_prompts),
            AgyStopOwnership::Unknown
        );

        let heal_mutation = Mutation {
            prompts_replacement: Some(
                PreparedRecordWrite::new(prompts_path.clone(), &agy_prompts).unwrap(),
            ),
            prompts_before_lifecycle: true,
            ..mutation
        };
        let err1 = crate::records::with_lock(
            &launch_lock(&root, &address, &launch_id),
            LOCK_TIMEOUT,
            || {
                apply_observed_outputs_with(&resolved, binding_id, &heal_mutation, |_| {
                    Err(AttentionError::new(
                        DiagnosticCode::StatePermissions,
                        "synthetic guard heal failure",
                    ))
                })
            },
        )
        .unwrap_err();
        assert_eq!(err1.diagnostic.context["prompts_write"], "unconfirmed");
        assert!(!path.exists());
        let err2 = crate::records::with_lock(
            &launch_lock(&root, &address, &launch_id),
            LOCK_TIMEOUT,
            || {
                let mut writes = 0;
                apply_observed_outputs_with(&resolved, binding_id, &heal_mutation, |write| {
                    writes += 1;
                    if writes == 2 {
                        return Err(AttentionError::new(
                            DiagnosticCode::StatePermissions,
                            "synthetic lifecycle write failure",
                        ));
                    }
                    write.apply()
                })
            },
        )
        .unwrap_err();
        assert_eq!(err2.diagnostic.context["lifecycle_write"], "unconfirmed");
        assert!(!path.exists());
        let saved_guard = read_latest_prompt(&root, &binding);
        assert_eq!(saved_guard.last_execution_num(), Some(1));
        assert_eq!(
            agy_stop_ownership(&stop_draft(1), None, false, &saved_guard),
            AgyStopOwnership::Stale
        );
        assert_eq!(
            agy_stop_ownership(&stop_draft(2), None, false, &saved_guard),
            AgyStopOwnership::Unknown
        );
        assert_eq!(
            agy_stop_ownership(&stop_draft(2), Some(&intact_snapshot), false, &saved_guard),
            AgyStopOwnership::Current
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
