//! Bounded lifecycle evidence. No IO, clocks, provider control, or badge policy.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::check_chain::CheckOutcome;

use crate::identity::PaneAddress;
use crate::protocol::{AttentionError, DiagnosticCode, Provider, Result, manifest, vocabulary};

// Defined in `protocol` because the manifest's tool classification is written in
// them: a closed vocabulary the contract declares belongs with the contract.
// Re-exported because the observation model is where callers expect to find them.
pub use crate::protocol::{QuestionMode, ToolClass};

vocabulary!(ResultSurface {
    SuccessHook,
    PostHook,
    ExecutionEnd
});
vocabulary!(AttemptOutcome { Failed, Aborted });
vocabulary!(SelectionAction {
    Accept,
    Decline,
    Cancel
});
vocabulary!(NoticeSubtype {
    PermissionPrompt,
    ElicitationDialog,
    ElicitationUrlDialog
});
vocabulary!(ElicitationMode { Form, Url });

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Actor {
    Lead,
    Child { agent_id: String, agent_key: String },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NativeCorrelation {
    /// Native namespace for elicitation IDs; separate servers may reuse an ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObservationBody {
    PromptSubmitted {
        #[serde(skip_serializing_if = "Option::is_none")]
        input_source: Option<String>,
    },
    ToolPreflight {
        tool_name: String,
        tool_class: ToolClass,
        #[serde(skip_serializing_if = "Option::is_none")]
        question_mode: Option<QuestionMode>,
    },
    ToolResult {
        tool_name: String,
        tool_class: ToolClass,
        #[serde(skip_serializing_if = "Option::is_none")]
        question_mode: Option<QuestionMode>,
        result_surface: ResultSurface,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        interrupted: Option<bool>,
    },
    ApprovalRequested {
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
    },
    AutomaticDenial {
        tool_name: String,
        policy_scope: String,
    },
    ResponseFinished {
        #[serde(skip_serializing_if = "Option::is_none")]
        stop_hook_active: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_num: Option<u64>,
    },
    RunSettled,
    AttemptOutcome {
        outcome: AttemptOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_category: Option<String>,
        /// The provider's own name for the error, where it gives one and
        /// Attention keeps no closed word for it.
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
    },
    UserInterrupt,
    ElicitationRequested {
        mode: ElicitationMode,
    },
    ElicitationActionSelected {
        action: SelectionAction,
    },
    Notice {
        subtype: NoticeSubtype,
    },
    CompactionAttempted {
        #[serde(skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
    },
    CompactionSucceeded {
        #[serde(skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct LifecycleObservation {
    pub observation_id: String,
    pub source_event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_version: Option<String>,
    pub observed_mono_ns: String,
    pub written_at_unix_ns: String,
    pub actor: Actor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correlation: Option<NativeCorrelation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_end: Option<TurnEnd>,
    #[serde(flatten)]
    pub body: ObservationBody,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndStatus {
    Recorded,
    Superseded,
    Unconfirmed,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TurnEnd {
    pub status: TurnEndStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<bool>,
    pub hold_checks: Vec<CheckOutcome>,
}

impl TurnEnd {
    pub fn valid(&self) -> bool {
        let mut names = std::collections::BTreeSet::new();
        let notes = self
            .hold_checks
            .iter()
            .any(|check| check.note.as_ref().is_some_and(|note| note.holds()));
        self.hold_checks
            .iter()
            .all(|check| check.valid() && names.insert(&check.name))
            && match self.status {
                TurnEndStatus::Recorded => self.held == Some(notes),
                TurnEndStatus::Superseded => self.held == Some(false),
                TurnEndStatus::Unconfirmed => self.held.is_none(),
            }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ObservationPool {
    pub observations: Vec<LifecycleObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_floor_mono_ns: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ObservationPools {
    pub requests: ObservationPool,
    pub general: ObservationPool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LifecycleSnapshot {
    pub kind: String,
    pub schema: u64,
    pub address: PaneAddress,
    pub launch_id: String,
    pub binding_id: String,
    pub provider: Provider,
    pub snapshot_id: String,
    pub written_at_unix_ns: String,
    pub pools: ObservationPools,
}

/// The lead's latest prompt and the questions its prompts answered, kept in
/// `prompts.json` beside `lifecycle.json`. Generic tool traffic evicts a
/// prompt from the general pool but never touches this record, where only
/// newer answers push out the oldest; the lifecycle file keeps its shape.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LeadPrompts {
    pub kind: String,
    pub schema: u64,
    pub address: PaneAddress,
    pub launch_id: String,
    pub binding_id: String,
    /// The lead's latest prompt, whether or not the lifecycle file stored it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<PromptReference>,
    /// Highest accepted Agy `ResponseFinished` `execution_num` for `latest`'s
    /// `turn_id`, kept beside `latest` so an evicted or rebuilt replay cannot
    /// close a newer continuation under the same execution id. Omitted for
    /// other providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_execution_num: Option<u64>,
    /// Set for an Agy execution when `lifecycle.json` was missing or moved
    /// aside after `latest` was recorded, so a rebuilt tool observation cannot
    /// re-admit an older Stop whose ordinal write had failed before the loss.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub execution_history_lost: bool,
    /// Monotonic order of an accepted Agy lead pause (`Stop` with
    /// `fullyIdle: false` and `terminationReason: "NO_TOOL_CALL"`), kept across
    /// temporary `notify` overlays so resuming a permission prompt restores the
    /// pause and real lead activity or a turn end clears it. Omitted when not
    /// paused and for other providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_mono_ns: Option<String>,
    pub answers: Vec<PromptAnswer>,
}

/// One question a prompt answered: the question call's native id and the
/// question's index in that call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredQuestion {
    pub tool_call_id: String,
    pub question_index: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PromptReference {
    pub observation_id: String,
    pub observed_mono_ns: String,
    pub written_at_unix_ns: String,
    /// Native `turn_id` (`executionId`) for Agy lead prompts; omitted for other
    /// providers so existing `prompts.json` records stay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

/// A prompt that answered one question of a call: the call's native id, the
/// question's index in it, and the prompt's observation id and order. The
/// lifecycle file may never have held that observation: as of Codex 0.162.0
/// a prompt typed while a turn runs carries the turn's id, and the general
/// pool keeps one per turn id.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PromptAnswer {
    pub tool_call_id: String,
    pub question_index: u64,
    pub observation_id: String,
    pub observed_mono_ns: String,
}

impl PromptReference {
    /// The later of the prompt record's latest and the newest the pools
    /// hold, in observation order; the record's wins a tie, as it is the
    /// one generic traffic cannot evict (filling a missing `turn_id` from
    /// the pooled prompt when both name the same observation).
    pub fn later_of(recorded: Option<Self>, pooled: Option<Self>) -> Option<Self> {
        match (recorded, pooled) {
            (Some(mut recorded), Some(pooled)) => {
                if recorded.order() >= pooled.order() {
                    if recorded.observation_id == pooled.observation_id
                        && recorded.turn_id.is_none()
                    {
                        recorded.turn_id = pooled.turn_id;
                    }
                    Some(recorded)
                } else {
                    Some(pooled)
                }
            }
            (recorded, pooled) => recorded.or(pooled),
        }
    }

    pub fn of(prompt: &LifecycleObservation) -> Self {
        Self {
            observation_id: prompt.observation_id.clone(),
            observed_mono_ns: prompt.observed_mono_ns.clone(),
            written_at_unix_ns: prompt.written_at_unix_ns.clone(),
            turn_id: None,
        }
    }

    pub fn of_for(provider: Provider, prompt: &LifecycleObservation) -> Self {
        let mut reference = Self::of(prompt);
        if provider == Provider::Agy {
            reference.turn_id = prompt.turn_id().map(str::to_owned);
        }
        reference
    }
    /// Observation order: the monotonic stamp, then the id, as pools sort.
    fn order(&self) -> (&str, &str) {
        (&self.observed_mono_ns, &self.observation_id)
    }
}

impl LeadPrompts {
    /// A record with no prompt and no answers yet.
    pub fn empty(address: PaneAddress, launch_id: &str, binding_id: &str, schema: u64) -> Self {
        Self {
            kind: "lead_prompts".to_owned(),
            schema,
            address,
            launch_id: launch_id.to_owned(),
            binding_id: binding_id.to_owned(),
            latest: None,
            last_execution_num: None,
            execution_history_lost: false,
            paused_mono_ns: None,
            answers: vec![],
        }
    }

    /// Makes `prompt` the latest prompt unless the record already names a
    /// later one, so a hook delivered late cannot move it back. Says whether
    /// it changed.
    pub fn record_prompt(&mut self, prompt: &PromptReference) -> bool {
        let later = self
            .latest
            .as_ref()
            .is_none_or(|latest| latest.order() < prompt.order());
        if later {
            self.latest = Some(prompt.clone());
            self.last_execution_num = None;
            self.execution_history_lost = false;
            self.paused_mono_ns = None;
        }
        later
    }

    /// Records the monotonic order of an accepted Agy lead pause unless an
    /// equal or newer pause is already recorded. Says whether it changed.
    pub fn record_agy_pause(&mut self, observed_mono_ns: &str) -> bool {
        if self
            .paused_mono_ns
            .as_deref()
            .is_some_and(|prev| prev >= observed_mono_ns)
        {
            return false;
        }
        self.paused_mono_ns = Some(observed_mono_ns.to_owned());
        true
    }

    /// Clears a recorded Agy lead pause when real lead activity or a turn end
    /// is observed strictly after the pause. Says whether it changed.
    pub fn clear_agy_pause(&mut self, observed_mono_ns: &str) -> bool {
        if self
            .paused_mono_ns
            .as_deref()
            .is_some_and(|prev| observed_mono_ns > prev)
        {
            self.paused_mono_ns = None;
            return true;
        }
        false
    }

    /// Marks that `lifecycle.json` was lost or rebuilt during `latest`'s
    /// execution so subsequent rebuilt tool events cannot re-admit a replayed
    /// Stop whose ordinal was not yet persisted here.
    pub fn mark_execution_history_lost(&mut self) -> bool {
        if self.latest.is_none() || self.execution_history_lost {
            return false;
        }
        self.execution_history_lost = true;
        true
    }

    /// Records the highest accepted Agy `ResponseFinished` `execution_num` for
    /// `latest`'s `turn_id`, backfilling `latest.turn_id` from `pooled_prompt`
    /// when both name the same observation.
    pub fn record_agy_execution_end(
        &mut self,
        turn_id: &str,
        execution_num: u64,
        pooled_prompt: Option<&PromptReference>,
    ) -> bool {
        if let Some(latest) = &mut self.latest
            && latest.turn_id.is_none()
            && let Some(pooled) = pooled_prompt
            && pooled.observation_id == latest.observation_id
            && pooled.observed_mono_ns == latest.observed_mono_ns
        {
            latest.turn_id = pooled.turn_id.clone();
        }
        if self
            .latest
            .as_ref()
            .and_then(|latest| latest.turn_id.as_deref())
            != Some(turn_id)
        {
            return false;
        }
        if self
            .last_execution_num
            .is_some_and(|prev| execution_num <= prev)
        {
            return false;
        }
        self.last_execution_num = Some(execution_num);
        true
    }

    /// Adds the questions `prompt` answered. A question already answered
    /// keeps its first answer, so a hook delivered twice adds no second answer. The
    /// answers stay in observation order, and beyond `limit` the oldest go.
    /// Says whether it changed.
    pub fn record_answers(
        &mut self,
        prompt: &PromptReference,
        answered: &[AnsweredQuestion],
        limit: usize,
    ) -> bool {
        let before = self.answers.clone();
        for question in answered {
            if !self.answers.iter().any(|answer| {
                answer.tool_call_id == question.tool_call_id
                    && answer.question_index == question.question_index
            }) {
                self.answers.push(PromptAnswer {
                    tool_call_id: question.tool_call_id.clone(),
                    question_index: question.question_index,
                    observation_id: prompt.observation_id.clone(),
                    observed_mono_ns: prompt.observed_mono_ns.clone(),
                });
            }
        }
        if self.answers.len() == before.len() {
            return false;
        }
        self.answers.sort_by(|a, b| {
            (&a.observed_mono_ns, &a.tool_call_id, a.question_index).cmp(&(
                &b.observed_mono_ns,
                &b.tool_call_id,
                b.question_index,
            ))
        });
        let excess = self.answers.len().saturating_sub(limit);
        self.answers.drain(..excess);
        self.answers != before
    }
}

vocabulary!(LifecycleAvailability {
    Available,
    Absent,
    Unavailable,
    Invalid,
    Unsupported
});
vocabulary!(RequestKind {
    Question,
    Permission,
    Approval,
    Elicitation,
    Notice
});
vocabulary!(RelationKind {
    ToolResultObserved,
    ElicitationActionSelected,
    AutomaticDenialObserved
});

#[derive(Clone, Debug, Serialize)]
pub struct PooledObservation {
    pub pool: String,
    #[serde(flatten)]
    pub observation: LifecycleObservation,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestRelation {
    pub kind: RelationKind,
    pub observation_id: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestEvidence {
    pub kind: RequestKind,
    pub actor: Actor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correlation: Option<NativeCorrelation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_mode: Option<QuestionMode>,
    pub request_observation_ids: Vec<String>,
    pub result_observation_ids: Vec<String>,
    pub selection_observation_ids: Vec<String>,
    pub denial_observation_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_observation_ids: Option<Vec<String>>,
    /// On a question: the prompts that answered its call, matched by call id
    /// from `prompts.json`, whatever turn they arrived in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_observation_ids: Option<Vec<String>>,
    pub relations: Vec<RequestRelation>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LifecycleView {
    pub availability: LifecycleAvailability,
    pub observations: Vec<PooledObservation>,
    pub requests: Vec<RequestEvidence>,
    /// The lead's latest prompt, whether or not the general pool still holds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_prompt: Option<PromptReference>,
    pub retention_floors: std::collections::BTreeMap<String, String>,
    pub diagnostics: Vec<crate::protocol::Diagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge_acknowledgement: Option<Value>,
}

impl LifecycleView {
    pub fn empty(availability: LifecycleAvailability) -> Self {
        Self {
            availability,
            observations: vec![],
            requests: vec![],
            latest_prompt: None,
            retention_floors: Default::default(),
            diagnostics: vec![],
            snapshot_id: None,
            badge_acknowledgement: None,
        }
    }

    /// The view of a binding's lifecycle evidence: the lead's `lifecycle.json`
    /// and its children's `children-lifecycle.json`, each already validated by
    /// its reader, and `problems` from reading them and the lead's prompt
    /// record, reported first. The view
    /// can hold both files' pools, so it is not a snapshot and is never
    /// validated as one.
    ///
    /// The lead's observations from `lifecycle.json` keep the pool names
    /// `general` and `requests`, the children's file's take `child_general` and
    /// `child_requests`. Each file's floors appear as `lead_<pool>` and
    /// `child_<pool>`. A child's observation found in `lifecycle.json` is left
    /// out: only a writer from before children had their own file put one there.
    pub fn assemble(
        lead: Option<&LifecycleSnapshot>,
        children: Option<&LifecycleSnapshot>,
        now: Option<&str>,
        problems: Vec<crate::protocol::Diagnostic>,
    ) -> Self {
        let mut view = Self::empty(LifecycleAvailability::Available);
        view.diagnostics = problems;
        view.snapshot_id = lead.map(|snapshot| snapshot.snapshot_id.clone());
        for (source, snapshot) in [("lead", lead), ("child", children)] {
            let Some(snapshot) = snapshot else { continue };
            for (name, pool) in [
                ("requests", &snapshot.pools.requests),
                ("general", &snapshot.pools.general),
            ] {
                if let Some(floor) = &pool.retention_floor_mono_ns {
                    view.retention_floors
                        .insert(format!("{source}_{name}"), floor.clone());
                }
                for observation in &pool.observations {
                    if source == "lead" && observation.actor != Actor::Lead {
                        continue;
                    }
                    view.observations.push(PooledObservation {
                        pool: if source == "lead" {
                            name.to_owned()
                        } else {
                            format!("child_{name}")
                        },
                        observation: observation.clone(),
                    });
                }
            }
        }
        for pooled in &view.observations {
            if now.is_some_and(|now| now < pooled.observation.written_at_unix_ns.as_str())
                && view.diagnostics.len() < 8
            {
                view.diagnostics.push(
                    AttentionError::new(
                        DiagnosticCode::ClockSkew,
                        "lifecycle write time is ahead of UTC",
                    )
                    .diagnostic,
                );
            }
        }
        view.observations.sort_by(|a, b| {
            (
                &a.observation.observed_mono_ns,
                &a.observation.observation_id,
            )
                .cmp(&(
                    &b.observation.observed_mono_ns,
                    &b.observation.observation_id,
                ))
        });
        if let Some(snapshot) = lead.or(children) {
            view.requests = request_evidence(&view.observations, snapshot.provider.as_str());
        }
        // Sorted, so the last lead prompt is the newest the pools hold.
        view.latest_prompt = view
            .observations
            .iter()
            .rfind(|pooled| pooled.observation.is_lead_prompt())
            .map(|pooled| {
                lead.map_or_else(
                    || PromptReference::of(&pooled.observation),
                    |snapshot| PromptReference::of_for(snapshot.provider, &pooled.observation),
                )
            });
        view
    }

    /// This view with the lead's `prompts.json` applied. The latest prompt is
    /// the later of the record's and the newest lead prompt the pools still
    /// hold, which covers a binding from before the record existed and a
    /// record whose write failed.
    pub fn with_prompts(mut self, prompts: Option<&LeadPrompts>) -> Self {
        let Some(prompts) = prompts else { return self };
        self.latest_prompt =
            PromptReference::later_of(prompts.latest.clone(), self.latest_prompt.take());
        for group in &mut self.requests {
            let Some(call) = group
                .correlation
                .as_ref()
                .and_then(|correlation| correlation.tool_call_id.as_deref())
            else {
                continue;
            };
            let Some(ids) = group.answer_observation_ids.as_mut() else {
                continue;
            };
            ids.extend(
                prompts
                    .answers
                    .iter()
                    .filter(|answer| answer.tool_call_id == call)
                    .map(|answer| answer.observation_id.clone()),
            );
            ids.sort();
            ids.dedup();
        }
        self
    }
}

/// The part one observation plays in a request for the user.
enum RequestRole {
    Request,
    Result,
    Publication,
    Selection,
    Denial,
}

/// How one observation takes part in a request for the user, read by both
/// `attention inspect`'s request groups and observe's `request` events.
/// `plugin/reader.lua` classifies the same way for the tab bar; change both
/// together, as the relation cases in `tests/rust/lifecycle_spec/pane_facts.rs`
/// require.
pub(crate) struct RequestPart<'a> {
    pub(crate) kind: RequestKind,
    role: RequestRole,
    pub(crate) tool_name: Option<&'a str>,
    /// A stored tool observation matches `classify_tool`, which gives a mode
    /// only to a question tool.
    pub(crate) question_mode: Option<QuestionMode>,
    /// The native id's namespace and the id, when the observation names one.
    native: Option<(&'static str, &'a str)>,
}

fn request_part<'a>(item: &'a LifecycleObservation, provider: &str) -> Option<RequestPart<'a>> {
    let tool_call = item.tool_call_id().map(|id| ("tool", id));
    let elicitation = item
        .correlation
        .as_ref()
        .and_then(|c| c.elicitation_id.as_deref())
        .map(|id| ("elicitation", id));
    let from_class = |class| match class {
        ToolClass::Question => RequestKind::Question,
        ToolClass::Permission => RequestKind::Permission,
        ToolClass::Generic => RequestKind::Approval,
    };
    let part = |kind, role, tool_name, question_mode, native| RequestPart {
        kind,
        role,
        tool_name,
        question_mode,
        native,
    };
    Some(match &item.body {
        ObservationBody::ToolPreflight {
            tool_name,
            tool_class,
            question_mode,
        } if *tool_class != ToolClass::Generic => part(
            from_class(*tool_class),
            RequestRole::Request,
            Some(tool_name.as_str()),
            *question_mode,
            tool_call,
        ),
        ObservationBody::ToolResult {
            tool_name,
            tool_class,
            question_mode,
            ..
        } if *tool_class != ToolClass::Generic => part(
            from_class(*tool_class),
            if *question_mode == Some(QuestionMode::Nonblocking) {
                RequestRole::Publication
            } else {
                RequestRole::Result
            },
            Some(tool_name.as_str()),
            *question_mode,
            tool_call,
        ),
        ObservationBody::ApprovalRequested { tool_name } => part(
            RequestKind::Approval,
            RequestRole::Request,
            tool_name.as_deref(),
            None,
            tool_call,
        ),
        ObservationBody::AutomaticDenial { tool_name, .. } => {
            let (class, mode) = classify_tool(provider, tool_name);
            part(
                from_class(class),
                RequestRole::Denial,
                Some(tool_name.as_str()),
                mode,
                tool_call,
            )
        }
        ObservationBody::ElicitationRequested { .. } => part(
            RequestKind::Elicitation,
            RequestRole::Request,
            None,
            None,
            elicitation,
        ),
        ObservationBody::ElicitationActionSelected { .. } => part(
            RequestKind::Elicitation,
            RequestRole::Selection,
            None,
            None,
            elicitation,
        ),
        ObservationBody::Notice { .. } => {
            part(RequestKind::Notice, RequestRole::Request, None, None, None)
        }
        // A generic tool's call, and the rest of what a turn does, neither
        // opens nor answers a request.
        ObservationBody::ToolPreflight { .. }
        | ObservationBody::ToolResult { .. }
        | ObservationBody::PromptSubmitted { .. }
        | ObservationBody::ResponseFinished { .. }
        | ObservationBody::RunSettled
        | ObservationBody::AttemptOutcome { .. }
        | ObservationBody::UserInterrupt
        | ObservationBody::CompactionAttempted { .. }
        | ObservationBody::CompactionSucceeded { .. } => return None,
    })
}

fn request_evidence(observations: &[PooledObservation], provider: &str) -> Vec<RequestEvidence> {
    use std::collections::BTreeMap;
    let mut indices = BTreeMap::new();
    let mut groups: Vec<RequestEvidence> = Vec::new();
    for pooled in observations {
        let item = &pooled.observation;
        let Some(RequestPart {
            kind,
            role,
            tool_name,
            question_mode,
            native,
        }) = request_part(item, provider)
        else {
            continue;
        };
        let (namespace, native_id) = native.unwrap_or(("observation_id", &item.observation_id));
        let correlation = item.correlation.as_ref();
        let (actor, agent) = match &item.actor {
            Actor::Lead => ("lead", ""),
            Actor::Child { agent_id, .. } => ("child", agent_id.as_str()),
        };
        let key = vec![
            format!("{kind:?}"),
            actor.into(),
            agent.into(),
            namespace.into(),
            native_id.into(),
            item.turn_id().unwrap_or_default().into(),
            correlation
                .and_then(|c| c.mcp_server_name.as_deref())
                .unwrap_or_default()
                .into(),
            tool_name.unwrap_or_default().into(),
            format!("{question_mode:?}"),
        ];
        let index = *indices.entry(key).or_insert_with(|| {
            let index = groups.len();
            groups.push(RequestEvidence {
                kind,
                actor: item.actor.clone(),
                correlation: item.correlation.clone(),
                tool_name: tool_name.map(str::to_owned),
                question_mode,
                request_observation_ids: vec![],
                result_observation_ids: vec![],
                selection_observation_ids: vec![],
                denial_observation_ids: vec![],
                publication_observation_ids: (kind == RequestKind::Question).then(Vec::new),
                answer_observation_ids: (kind == RequestKind::Question).then(Vec::new),
                relations: vec![],
            });
            index
        });
        let group = &mut groups[index];
        let ids = match role {
            RequestRole::Request => &mut group.request_observation_ids,
            RequestRole::Result => &mut group.result_observation_ids,
            RequestRole::Selection => &mut group.selection_observation_ids,
            RequestRole::Denial => &mut group.denial_observation_ids,
            #[expect(
                clippy::expect_used,
                reason = "snapshots are validated before they are assembled, and \
                          `classify_tool` pairs a nonblocking result only with a question"
            )]
            RequestRole::Publication => group
                .publication_observation_ids
                .as_mut()
                .expect("validated nonblocking question"),
        };
        ids.push(item.observation_id.clone());
    }
    for group in &mut groups {
        if group.request_observation_ids.is_empty() {
            continue;
        }
        // Lexical kind order matches the Lua projection, independent of arrival.
        for (kind, ids) in [
            (
                RelationKind::AutomaticDenialObserved,
                &group.denial_observation_ids,
            ),
            (
                RelationKind::ElicitationActionSelected,
                &group.selection_observation_ids,
            ),
            (
                RelationKind::ToolResultObserved,
                &group.result_observation_ids,
            ),
        ] {
            let mut ids = ids.clone();
            ids.sort();
            group
                .relations
                .extend(ids.into_iter().map(|observation_id| RequestRelation {
                    kind,
                    observation_id,
                }));
        }
    }
    groups
}

impl ObservationBody {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::PromptSubmitted { .. } => "prompt_submitted",
            Self::ToolPreflight { .. } => "tool_preflight",
            Self::ToolResult { .. } => "tool_result",
            Self::ApprovalRequested { .. } => "approval_requested",
            Self::AutomaticDenial { .. } => "automatic_denial",
            Self::ResponseFinished { .. } => "response_finished",
            Self::RunSettled => "run_settled",
            Self::AttemptOutcome { .. } => "attempt_outcome",
            Self::UserInterrupt => "user_interrupt",
            Self::ElicitationRequested { .. } => "elicitation_requested",
            Self::ElicitationActionSelected { .. } => "elicitation_action_selected",
            Self::Notice { .. } => "notice",
            Self::CompactionAttempted { .. } => "compaction_attempted",
            Self::CompactionSucceeded { .. } => "compaction_succeeded",
        }
    }
    pub fn pool(&self) -> &'static str {
        match self {
            Self::ToolPreflight { tool_class, .. } | Self::ToolResult { tool_class, .. } => {
                if *tool_class == ToolClass::Generic {
                    "general"
                } else {
                    "requests"
                }
            }
            Self::ApprovalRequested { .. }
            | Self::AutomaticDenial { .. }
            | Self::ElicitationRequested { .. }
            | Self::ElicitationActionSelected { .. }
            | Self::Notice { .. } => "requests",
            Self::PromptSubmitted { .. }
            | Self::ResponseFinished { .. }
            | Self::RunSettled
            | Self::AttemptOutcome { .. }
            | Self::UserInterrupt
            | Self::CompactionAttempted { .. }
            | Self::CompactionSucceeded { .. } => "general",
        }
    }

    fn tool(&self) -> Option<(&str, ToolClass, Option<QuestionMode>)> {
        match self {
            Self::ToolPreflight {
                tool_name,
                tool_class,
                question_mode,
            }
            | Self::ToolResult {
                tool_name,
                tool_class,
                question_mode,
                ..
            } => Some((tool_name, *tool_class, *question_mode)),
            // `ApprovalRequested` (optionally) and `AutomaticDenial` store a tool
            // name but no class, so there is no class to check against
            // `classify_tool`.
            Self::ApprovalRequested { .. } | Self::AutomaticDenial { .. } => None,
            Self::PromptSubmitted { .. }
            | Self::ResponseFinished { .. }
            | Self::RunSettled
            | Self::AttemptOutcome { .. }
            | Self::UserInterrupt
            | Self::ElicitationRequested { .. }
            | Self::ElicitationActionSelected { .. }
            | Self::Notice { .. }
            | Self::CompactionAttempted { .. }
            | Self::CompactionSucceeded { .. } => None,
        }
    }
}

impl LifecycleObservation {
    /// The provider's id of the turn this observation belongs to, when it
    /// names one.
    pub fn turn_id(&self) -> Option<&str> {
        self.correlation.as_ref()?.turn_id.as_deref()
    }

    /// The provider's id of the tool call this observation belongs to, when
    /// it names one.
    pub fn tool_call_id(&self) -> Option<&str> {
        self.correlation.as_ref()?.tool_call_id.as_deref()
    }

    pub fn is_lead_prompt(&self) -> bool {
        self.actor == Actor::Lead && matches!(self.body, ObservationBody::PromptSubmitted { .. })
    }

    /// The request for the user this observation opens; `None` when it
    /// opens none. A nonblocking question opens one when the provider
    /// accepts it, since its preflight is only an attempt.
    pub(crate) fn opened_request(&self, provider: Provider) -> Option<RequestPart<'_>> {
        let part = request_part(self, provider.as_str())?;
        let opens = match part.role {
            RequestRole::Request => part.question_mode != Some(QuestionMode::Nonblocking),
            RequestRole::Publication => true,
            RequestRole::Result | RequestRole::Selection | RequestRole::Denial => false,
        };
        opens.then_some(part)
    }

    /// Whether this is a blocking question's tool result that came back
    /// without an error or an interruption. A nonblocking question's tool
    /// result is its publication, never an answer.
    pub(crate) fn answers_blocking_question(&self, provider: Provider) -> bool {
        let failed = matches!(
            self.body,
            ObservationBody::ToolResult { is_error, interrupted, .. }
                if is_error == Some(true) || interrupted == Some(true)
        );
        !failed
            && request_part(self, provider.as_str()).is_some_and(|part| {
                matches!(part.role, RequestRole::Result) && part.kind == RequestKind::Question
            })
    }

    pub fn ends_turn(&self, provider: Provider) -> bool {
        self.actor == Actor::Lead
            && manifest().is_ok_and(|m| {
                m.turn_end_sources
                    .get(provider.as_str())
                    .and_then(|kinds| kinds.get(self.body.kind()))
                    .is_some_and(|sources| sources.contains(&self.source_event))
            })
    }

    fn observation_sizes(&self) -> Result<(usize, usize)> {
        let size = compact_size(self)?;
        let native_size = match &self.turn_end {
            Some(end) => size.saturating_sub(b",\"turn_end\":".len() + compact_size(end)?),
            None => size,
        };
        Ok((size, native_size))
    }

    fn within_bounds_for(&self, limits: &crate::protocol::Limits) -> Result<Option<usize>> {
        let (size, native_size) = self.observation_sizes()?;
        if native_size <= limits.lifecycle_native_observation_max_bytes
            && size <= limits.lifecycle_observation_max_bytes
            && size.saturating_sub(native_size) <= limits.lifecycle_envelope_max_bytes
        {
            Ok(Some(size))
        } else {
            Ok(None)
        }
    }

    fn within_bounds(&self) -> Result<bool> {
        Ok(self.within_bounds_for(&manifest()?.limits)?.is_some())
    }

    /// Kind is part of storage identity, not of cross-phase relation identity.
    pub fn storage_key(&self) -> String {
        let mut key = String::new();
        for text in self.storage_key_parts() {
            key.push_str(&text.len().to_string());
            key.push(':');
            key.push_str(text);
        }
        key
    }

    // Compare the parts directly. Only the public string key needs length prefixes.
    pub(crate) fn storage_key_parts(&self) -> [&str; 7] {
        let c = self.correlation.as_ref();
        let native = c.and_then(|c| match self.body {
            ObservationBody::ToolPreflight { .. }
            | ObservationBody::ToolResult { .. }
            | ObservationBody::AutomaticDenial { .. }
            | ObservationBody::ApprovalRequested { .. } => {
                c.tool_call_id.as_deref().map(|id| ("tool_call_id", id))
            }
            ObservationBody::ElicitationRequested { .. }
            | ObservationBody::ElicitationActionSelected { .. } => {
                c.elicitation_id.as_deref().map(|id| ("elicitation_id", id))
            }
            ObservationBody::PromptSubmitted { .. }
            | ObservationBody::ResponseFinished { .. }
            | ObservationBody::RunSettled
            | ObservationBody::AttemptOutcome { .. }
            | ObservationBody::UserInterrupt
            | ObservationBody::Notice { .. }
            | ObservationBody::CompactionAttempted { .. }
            | ObservationBody::CompactionSucceeded { .. } => c
                .message_id
                .as_deref()
                .map(|id| ("message_id", id))
                .or_else(|| c.turn_id.as_deref().map(|id| ("turn_id", id))),
        });
        let (actor, actor_id) = match &self.actor {
            Actor::Lead => ("lead", ""),
            Actor::Child { agent_id, .. } => ("child", agent_id.as_str()),
        };
        let (namespace, id) = native.unwrap_or(("observation_id", &self.observation_id));
        [
            self.body.kind(),
            actor,
            actor_id,
            namespace,
            id,
            c.and_then(|c| c.turn_id.as_deref()).unwrap_or(""),
            c.and_then(|c| c.mcp_server_name.as_deref()).unwrap_or(""),
        ]
    }

    // A receipt's local id, clocks and hold checks may differ on a replay.
    fn same_event(&self, other: &Self) -> bool {
        self.source_event == other.source_event
            && self.source_version == other.source_version
            && self.actor == other.actor
            && self.correlation == other.correlation
            && self.body == other.body
    }
}

pub fn classify_tool(provider: &str, name: &str) -> (ToolClass, Option<QuestionMode>) {
    manifest()
        .ok()
        .and_then(|protocol| protocol.tool_classification.get(provider))
        .and_then(|tools| tools.get(name))
        .map(|class| (class.tool_class, class.question_mode))
        .unwrap_or((ToolClass::Generic, None))
}

fn invalid() -> AttentionError {
    AttentionError::invalid_record("lifecycle evidence violates its contract")
}

impl LifecycleSnapshot {
    /// The lead's observations, in both pools.
    pub fn lead_observations(&self) -> impl Iterator<Item = &LifecycleObservation> {
        self.pools
            .general
            .observations
            .iter()
            .chain(&self.pools.requests.observations)
            .filter(|item| item.actor == Actor::Lead)
    }

    /// Whether `draft`, a lead turn end observed at `at`, is an end delivered
    /// again, of a turn the pools hold an end of (see [`Self::repeats`]).
    /// `continued_at`, when present, is the monotonic order of a newer
    /// uncleared activity proving the same turn resumed without emitting a
    /// lifecycle observation (such as an `agy` continuation `PreInvocation`).
    pub fn repeats_turn_end(
        &self,
        draft: &LifecycleObservation,
        at: &str,
        recorded_prompt: Option<&PromptReference>,
        continued_at: Option<&str>,
    ) -> bool {
        let key = draft.storage_key_parts();
        self.pools
            .general
            .observations
            .iter()
            .find(|item| item.storage_key_parts() == key)
            .is_some_and(|stored| self.repeats(stored, draft, at, recorded_prompt, continued_at))
    }

    /// Whether `candidate`, observed at `at`, is `stored`, which has its key,
    /// delivered again. When `stored` ends a turn that has an id, it is if a
    /// prompt of another turn was recorded after `stored` and before `at`,
    /// since that turn is over. Failing that, it is not if the lead went on
    /// with the turn before `at`, as a `Stop` hook that blocks lets it do: a
    /// later `Stop` of the turn is then its new end. Otherwise it is when it
    /// equals `stored`. The pools keep one prompt per turn id, so a prompt
    /// typed while the turn runs is recorded only as the prompt record's
    /// latest, `recorded_prompt`, and counts as the lead going on; a prompt
    /// carrying another turn's id is pooled, under that id. `continued_at`
    /// carries the monotonic order of an uncleared same-turn continuation
    /// activity when the provider reopens `thinking` without a lifecycle
    /// observation.
    fn repeats(
        &self,
        stored: &LifecycleObservation,
        candidate: &LifecycleObservation,
        at: &str,
        recorded_prompt: Option<&PromptReference>,
        continued_at: Option<&str>,
    ) -> bool {
        if stored.turn_id().is_some() && stored.ends_turn(self.provider) {
            let after = || {
                self.lead_observations()
                    .filter(|item| item.observed_mono_ns > stored.observed_mono_ns)
            };
            if after().any(|item| {
                item.is_lead_prompt()
                    && item.turn_id() != stored.turn_id()
                    && item.observed_mono_ns.as_str() < at
            }) || (self.provider == Provider::Agy
                && recorded_prompt.is_some_and(|prompt| {
                    prompt.turn_id.is_some()
                        && prompt.turn_id.as_deref() != stored.turn_id()
                        && prompt.observed_mono_ns.as_str() > stored.observed_mono_ns.as_str()
                        && prompt.observed_mono_ns.as_str() < at
                }))
            {
                return true;
            }
            if let (
                ObservationBody::ResponseFinished {
                    execution_num: Some(stored_num),
                    ..
                },
                ObservationBody::ResponseFinished {
                    execution_num: Some(candidate_num),
                    ..
                },
            ) = (&stored.body, &candidate.body)
                && candidate_num <= stored_num
            {
                return true;
            }
            let continuation_resumed = if self.provider == Provider::Agy {
                matches!(
                    (&stored.body, &candidate.body),
                    (
                        ObservationBody::ResponseFinished {
                            execution_num: Some(stored_num),
                            ..
                        },
                        ObservationBody::ResponseFinished {
                            execution_num: Some(candidate_num),
                            ..
                        }
                    ) if candidate_num > stored_num
                )
            } else {
                false
            };
            let ignore_delayed_tool_result =
                self.provider == Provider::Agy && !continuation_resumed;
            if after()
                .filter(|item| {
                    if self.provider != Provider::Agy {
                        return true;
                    }
                    let not_superseded_end = !item.ends_turn(Provider::Agy)
                        || item
                            .turn_end
                            .as_ref()
                            .is_none_or(|end| end.status != TurnEndStatus::Superseded);
                    let same_execution = item.turn_id() == stored.turn_id();
                    let not_delayed_result = !ignore_delayed_tool_result
                        || !matches!(item.body, ObservationBody::ToolResult { .. });
                    not_superseded_end && same_execution && not_delayed_result
                })
                .map(|item| item.observed_mono_ns.as_str())
                .chain(
                    recorded_prompt
                        .filter(|prompt| {
                            self.provider != Provider::Agy
                                || prompt.turn_id.as_deref() == stored.turn_id()
                        })
                        .map(|prompt| prompt.observed_mono_ns.as_str())
                        .filter(|order| *order > stored.observed_mono_ns.as_str()),
                )
                .chain(
                    continuation_resumed
                        .then_some(continued_at)
                        .flatten()
                        .filter(|order| *order > stored.observed_mono_ns.as_str()),
                )
                .any(|order| order < at)
            {
                return false;
            }
        }
        stored.same_event(candidate)
    }

    pub fn validate_semantics(&self) -> Result<()> {
        let protocol = manifest()?;
        let limits = &protocol.limits;
        let mut keys = std::collections::BTreeSet::new();
        let mut ids = std::collections::BTreeSet::new();
        let mut pools_size = 0usize;
        for (name, pool) in [
            ("requests", &self.pools.requests),
            ("general", &self.pools.general),
        ] {
            if pool.observations.len() > limits.lifecycle_pool_max_count {
                return Err(invalid());
            }
            let mut items_size = 0usize;
            let mut prior = None;
            for item in &pool.observations {
                if let Some(end) = &item.turn_end
                    && (!item.ends_turn(self.provider)
                        || !end.valid()
                        || (end
                            .hold_checks
                            .iter()
                            .any(|check| check.note.as_ref().is_some_and(|note| note.holds()))
                            && (self.provider != Provider::Claude || item.source_event != "Stop"))
                        || (end
                            .hold_checks
                            .iter()
                            .any(|check| check.note.as_ref().is_some_and(|note| !note.holds()))
                            && (!self.provider.supports_quiet_notes()
                                || item.source_event != "Stop"
                                || !matches!(item.body, ObservationBody::ResponseFinished { .. }))))
                {
                    return Err(invalid());
                }
                if !protocol
                    .lifecycle_sources
                    .get(self.provider.as_str())
                    .and_then(|kinds| kinds.get(item.body.kind()))
                    .is_some_and(|events| events.contains(&item.source_event))
                {
                    return Err(invalid());
                }
                if item.correlation.as_ref().is_some_and(|c| {
                    c.mcp_server_name.is_some()
                        && !matches!(
                            item.body,
                            ObservationBody::ElicitationRequested { .. }
                                | ObservationBody::ElicitationActionSelected { .. }
                        )
                }) {
                    return Err(invalid());
                }
                let order = (&item.observed_mono_ns, &item.observation_id);
                let Some(item_size) = item.within_bounds_for(limits)? else {
                    return Err(invalid());
                };
                if prior.is_some_and(|before| before > order)
                    || item.body.pool() != name
                    || pool
                        .retention_floor_mono_ns
                        .as_ref()
                        .is_some_and(|floor| item.observed_mono_ns <= *floor)
                    || !ids.insert(&item.observation_id)
                {
                    return Err(invalid());
                }
                items_size += item_size;
                prior = Some(order);
                if item
                    .correlation
                    .as_ref()
                    .is_some_and(|c| c.elicitation_id.is_some() && c.mcp_server_name.is_none())
                {
                    return Err(invalid());
                }
                let key = item.storage_key_parts();
                if !keys.insert(key) {
                    return Err(invalid());
                }
                // The children's snapshot holds only children's observations.
                // `lifecycle.json` may hold both, from before children had their
                // own file, so it is not checked the other way.
                if self.kind == "child_lifecycle_snapshot" && item.actor == Actor::Lead {
                    return Err(invalid());
                }
                if let Actor::Child {
                    agent_id,
                    agent_key,
                } = &item.actor
                    && (self.provider == Provider::Pi
                        || crate::protocol::sha256_hex(agent_id.as_bytes()) != *agent_key)
                {
                    return Err(invalid());
                }
                if let Some((tool, class, mode)) = item.body.tool() {
                    if classify_tool(self.provider.as_str(), tool) != (class, mode) {
                        return Err(invalid());
                    }
                    if mode == Some(QuestionMode::Nonblocking) {
                        if item.actor != Actor::Lead {
                            return Err(invalid());
                        }
                        if let ObservationBody::ToolResult {
                            result_surface,
                            is_error,
                            interrupted,
                            ..
                        } = &item.body
                            && (*result_surface != ResultSurface::PostHook
                                || *is_error == Some(true)
                                || *interrupted == Some(true)
                                || item.source_event != "PostToolUse")
                        {
                            return Err(invalid());
                        }
                    }
                }
            }
            let pool_size = empty_pool_size(pool.retention_floor_mono_ns.as_deref())?
                + items_size
                + pool.observations.len().saturating_sub(1);
            if pool_size > limits.lifecycle_pool_max_bytes {
                return Err(invalid());
            }
            pools_size += pool_size;
        }
        #[derive(Serialize)]
        struct SnapshotShell<'a> {
            kind: &'a str,
            schema: u64,
            address: &'a PaneAddress,
            launch_id: &'a str,
            binding_id: &'a str,
            provider: Provider,
            snapshot_id: &'a str,
            written_at_unix_ns: &'a str,
            pools: ObservationPools,
        }
        let empty_pools = ObservationPools::default();
        let shell_size = compact_size(&SnapshotShell {
            kind: &self.kind,
            schema: self.schema,
            address: &self.address,
            launch_id: &self.launch_id,
            binding_id: &self.binding_id,
            provider: self.provider,
            snapshot_id: &self.snapshot_id,
            written_at_unix_ns: &self.written_at_unix_ns,
            pools: empty_pools,
        })?;
        let envelope = shell_size - 2 * EMPTY_POOL_NO_FLOOR_BYTES + 1;
        let size = envelope + pools_size;
        if size > limits.lifecycle_max_json_bytes || envelope > limits.lifecycle_envelope_max_bytes
        {
            return Err(invalid());
        }
        Ok(())
    }

    /// Returns false on a duplicate/older/fenced receipt. Conflicts are errors.
    /// `recorded_prompt` is the prompt record's latest, which can show that the
    /// lead went on with a stored end's turn (see [`Self::repeats`]).
    pub fn reduce(
        &mut self,
        candidate: LifecycleObservation,
        recorded_prompt: Option<&PromptReference>,
    ) -> Result<bool> {
        self.validate_semantics()?;
        let Some(next) = self.with_observation(candidate, recorded_prompt, None)? else {
            return Ok(false);
        };
        next.validate_semantics()?;
        *self = next;
        Ok(true)
    }

    /// Propose a change to a valid snapshot. The writer validates the input
    /// on read and the proposed record when it prepares the write. Direct
    /// callers of `reduce` have neither boundary, so it checks both itself.
    pub(crate) fn with_observation(
        &self,
        candidate: LifecycleObservation,
        recorded_prompt: Option<&PromptReference>,
        continued_at: Option<&str>,
    ) -> Result<Option<Self>> {
        let limits = &manifest()?.limits;
        if !candidate.within_bounds()? {
            return Err(invalid());
        }
        let key = candidate.storage_key_parts();
        let requests = candidate.body.pool() == "requests";
        let pool = if requests {
            &self.pools.requests
        } else {
            &self.pools.general
        };
        if pool
            .retention_floor_mono_ns
            .as_ref()
            .is_some_and(|floor| candidate.observed_mono_ns <= *floor)
        {
            return Ok(None);
        }
        let existing = self
            .pools
            .requests
            .observations
            .iter()
            .chain(&self.pools.general.observations)
            .find(|item| item.storage_key_parts() == key);
        if let Some(existing) = existing {
            if existing.body.tool() != candidate.body.tool() {
                return Err(invalid());
            }
            if candidate.observed_mono_ns < existing.observed_mono_ns
                || self.repeats(
                    existing,
                    &candidate,
                    &candidate.observed_mono_ns,
                    recorded_prompt,
                    continued_at,
                )
            {
                return Ok(None);
            }
            if candidate.observed_mono_ns == existing.observed_mono_ns {
                return Err(invalid());
            }
        }
        let mut next = self.clone();
        let pool = if requests {
            &mut next.pools.requests
        } else {
            &mut next.pools.general
        };
        pool.observations
            .retain(|item| item.storage_key_parts() != key);
        next.written_at_unix_ns = candidate.written_at_unix_ns.clone();
        let candidate_id = candidate.observation_id.clone();
        pool.observations.push(candidate);
        pool.observations.sort_by(|a, b| {
            (&a.observed_mono_ns, &a.observation_id).cmp(&(&b.observed_mono_ns, &b.observation_id))
        });
        while pool.observations.len() > limits.lifecycle_pool_max_count
            || compact_size(pool)? > limits.lifecycle_pool_max_bytes
        {
            let floor = pool
                .observations
                .first()
                .ok_or_else(invalid)?
                .observed_mono_ns
                .clone();
            pool.observations
                .retain(|item| item.observed_mono_ns > floor);
            pool.retention_floor_mono_ns = Some(floor);
        }
        // Older than everything a full pool keeps, so the insertion evicted
        // the candidate itself. Nothing was stored, and the pool as it was is
        // still within its bounds.
        if !pool
            .observations
            .iter()
            .any(|item| item.observation_id == candidate_id)
        {
            return Ok(None);
        }
        next.snapshot_id = Uuid::new_v4().to_string();
        Ok(Some(next))
    }
}

const EMPTY_POOL_NO_FLOOR_BYTES: usize = b"{\"observations\":[]}".len();

fn empty_pool_size(floor: Option<&str>) -> Result<usize> {
    match floor {
        None => Ok(EMPTY_POOL_NO_FLOOR_BYTES),
        Some(floor) => Ok(EMPTY_POOL_NO_FLOOR_BYTES
            + b",\"retention_floor_mono_ns\":".len()
            + compact_size(floor)?),
    }
}

fn compact_size<T: Serialize + ?Sized>(value: &T) -> Result<usize> {
    struct ByteCount(usize);
    impl std::io::Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = ByteCount(0);
    serde_json::to_writer(&mut count, value).map_err(|_| invalid())?;
    Ok(count.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_keys_preserve_namespaces_and_public_encoding() {
        let fixtures = crate::snapshot_fixtures::all();
        let snapshot: LifecycleSnapshot =
            serde_json::from_value(crate::snapshot_fixtures::sample("tool_preflight").clone())
                .unwrap();
        let original = snapshot.pools.general.observations[0].clone();
        assert_eq!(
            original.storage_key(),
            "14:tool_preflight4:lead0:14:observation_id36:00000000-0000-4000-8000-0000000000110:0:"
        );
        let mut native = original.clone();
        native.correlation = Some(NativeCorrelation {
            tool_call_id: Some(original.observation_id.clone()),
            turn_id: Some("turn:一".into()),
            ..Default::default()
        });
        assert_eq!(
            native.storage_key_parts(),
            [
                "tool_preflight",
                "lead",
                "",
                "tool_call_id",
                original.observation_id.as_str(),
                "turn:一",
                ""
            ]
        );
        assert_ne!(original.storage_key_parts(), native.storage_key_parts());
        let mut retry = native.clone();
        retry.observation_id = Uuid::new_v4().to_string();
        retry.observed_mono_ns = "00000000000000000999".into();
        assert_eq!(native.storage_key_parts(), retry.storage_key_parts());
        retry.actor = Actor::Child {
            agent_id: "child:一".into(),
            agent_key: crate::protocol::sha256_hex("child:一".as_bytes()),
        };
        assert_ne!(native.storage_key_parts(), retry.storage_key_parts());
        let mut server_a = native.clone();
        server_a.body = ObservationBody::ElicitationRequested {
            mode: ElicitationMode::Form,
        };
        server_a.correlation = Some(NativeCorrelation {
            elicitation_id: Some("request:1".into()),
            mcp_server_name: Some("server:a".into()),
            ..Default::default()
        });
        let mut server_b = server_a.clone();
        server_b.correlation.as_mut().unwrap().mcp_server_name = Some("server:b".into());
        assert_ne!(server_a.storage_key_parts(), server_b.storage_key_parts());

        let mut corpus = vec![original, native, retry, server_a, server_b];
        for case in fixtures["cases"].as_array().unwrap() {
            if case["expected"] == "valid" {
                let snapshot: LifecycleSnapshot =
                    serde_json::from_value(case["value"].clone()).unwrap();
                corpus.extend(snapshot.pools.requests.observations);
                corpus.extend(snapshot.pools.general.observations);
            }
        }
        for a in &corpus {
            for b in &corpus {
                assert_eq!(
                    a.storage_key_parts() == b.storage_key_parts(),
                    a.storage_key() == b.storage_key()
                );
            }
        }
    }

    #[test]
    fn a_candidate_evicted_by_its_own_insertion_is_not_reported_stored() {
        let mut snapshot: LifecycleSnapshot =
            serde_json::from_value(crate::snapshot_fixtures::sample("tool_preflight").clone())
                .unwrap();
        let template = snapshot.pools.general.observations[0].clone();
        snapshot.pools.general.observations.clear();
        let maximum = manifest().unwrap().limits.lifecycle_pool_max_count;
        for index in 0..maximum {
            let mut item = template.clone();
            item.observation_id = Uuid::new_v4().to_string();
            item.observed_mono_ns = format!("{:020}", 1000 + index);
            assert!(snapshot.reduce(item, None).unwrap());
        }
        assert!(snapshot.pools.general.retention_floor_mono_ns.is_none());
        let full = snapshot.clone();
        let mut late = template;
        late.observation_id = Uuid::new_v4().to_string();
        late.observed_mono_ns = format!("{:020}", 500);
        assert!(!snapshot.reduce(late, None).unwrap());
        assert_eq!(snapshot, full);
    }

    #[test]
    fn single_pass_size_accounting_matches_compact_serialization() {
        let mut snapshot: LifecycleSnapshot =
            serde_json::from_value(crate::snapshot_fixtures::sample("tool_preflight").clone())
                .unwrap();
        snapshot.pools.general.retention_floor_mono_ns = Some("00000000000000000001".into());
        let mut ended = snapshot.pools.general.observations[0].clone();
        ended.observation_id = Uuid::new_v4().to_string();
        ended.source_event = "Stop".into();
        ended.observed_mono_ns = "00000000000000000900".into();
        ended.body = ObservationBody::ResponseFinished {
            stop_hook_active: None,
            execution_num: None,
        };
        ended.turn_end = Some(TurnEnd {
            status: TurnEndStatus::Recorded,
            held: Some(false),
            hold_checks: vec![],
        });
        let (total, native) = ended.observation_sizes().unwrap();
        assert_eq!(total, compact_size(&ended).unwrap());
        let mut stripped = ended.clone();
        stripped.turn_end = None;
        assert_eq!(native, compact_size(&stripped).unwrap());
        snapshot.pools.general.observations.push(ended);
        let pool = &snapshot.pools.general;
        let summed = empty_pool_size(pool.retention_floor_mono_ns.as_deref()).unwrap()
            + pool
                .observations
                .iter()
                .map(|o| compact_size(o).unwrap())
                .sum::<usize>()
            + pool.observations.len().saturating_sub(1);
        assert_eq!(summed, compact_size(pool).unwrap());
        assert!(snapshot.validate_semantics().is_ok());
    }
}
