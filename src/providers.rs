use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::hook_content::HookContent;
use crate::observations::{
    Actor, AnsweredQuestion, AttemptOutcome, ElicitationMode, LifecycleObservation,
    NativeCorrelation, NoticeSubtype, ObservationBody, QuestionMode, ResultSurface,
    SelectionAction, classify_tool,
};
use crate::protocol::{AttentionError, Diagnostic, DiagnosticCode, free_of_control, manifest};
use crate::{agy_status, claude_status, codex_rollout};

// Which agents exist is a contract fact — the manifest declares the same set
// as `enums.providers`, and `parse_manifest` checks the two agree.
pub use crate::protocol::Provider;

// Both are manifest vocabulary; `protocol` owns them so `parse_manifest` need
// not reach into the adapter layer that interprets them. Re-exported here
// because a provider's own code is where a reader looks for them.
pub use crate::protocol::{HookRegistration, NativeHookDeclaration};

type DiagResult<T> = std::result::Result<T, Diagnostic>;

const ZERO_NS: &str = "00000000000000000000";

/// Activity label marking an `agy` lead `thinking` record as paused while only
/// background work continues (`Stop` with `fullyIdle: false` and
/// `terminationReason: "NO_TOOL_CALL"`).
pub const AGY_PAUSED_LABEL: &str = "paused";

/// Metadata of a nonterminal lead Agy `Stop` (`fullyIdle: false`), which
/// writes no turn-end observation but still checks ownership of the current
/// open invocation before recording a pause or touching activity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgyNonterminalStop {
    pub execution_id: Option<String>,
    pub execution_num: Option<u64>,
    pub pause: bool,
}

fn bad(message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(DiagnosticCode::RecordInvalid, message)
}

fn ignore<T>(code: DiagnosticCode, message: impl Into<String>) -> DiagResult<T> {
    Err(Diagnostic::new(code, message))
}

fn invalid<T>(message: impl Into<String>) -> DiagResult<T> {
    Err(bad(message))
}

fn mismatch<T>(message: impl Into<String>) -> DiagResult<T> {
    ignore(DiagnosticCode::IntegrationVersionMismatch, message)
}

fn stale<T>(message: impl Into<String>) -> DiagResult<T> {
    ignore(DiagnosticCode::ClaimStale, message)
}

#[derive(Debug, Serialize)]
pub struct NativeHookSpec {
    pub native_event: String,
    pub arguments: Vec<String>,
    pub registration: HookRegistration,
}

#[derive(Debug, Serialize)]
pub struct HookDescription {
    pub manifest_schema: u64,
    pub wire_version: u64,
    pub record_schema: u64,
    pub writer_version: String,
    pub provider: Provider,
    pub native_hooks: Vec<NativeHookSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension_entrypoint: Option<String>,
}

pub fn describe_hooks(provider: &str) -> crate::protocol::Result<HookDescription> {
    let protocol = manifest()?;
    let unsupported = || {
        AttentionError::usage(format!(
            "--provider is not supported; expected one of: {}",
            protocol
                .enums
                .providers
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };
    let hooks = protocol
        .native_hooks
        .get(provider)
        .ok_or_else(unsupported)?;
    let provider = Provider::parse(provider).ok_or_else(unsupported)?;
    let name = provider.as_str();
    Ok(HookDescription {
        manifest_schema: protocol.manifest_schema,
        wire_version: protocol.wire_version,
        record_schema: protocol.record_schema,
        writer_version: protocol.writer_version.clone(),
        provider,
        extension_entrypoint: (provider == Provider::Pi).then(|| "pi/index.ts".into()),
        native_hooks: hooks
            .iter()
            .map(|(event, declaration)| NativeHookSpec {
                native_event: declaration.native_event.clone(),
                arguments: vec!["hooks".into(), "event".into(), name.into(), event.clone()],
                registration: declaration.registration,
            })
            .collect(),
    })
}

fn declared_hook(provider: Provider, event: &str) -> bool {
    manifest().is_ok_and(|protocol| {
        protocol
            .native_hooks
            .get(provider.as_str())
            .is_some_and(|hooks| hooks.contains_key(event))
    })
}

macro_rules! provider_actions {
    ($($(#[$meta:meta])* $variant:ident => $spelling:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum ProviderAction {
            $($(#[$meta])* $variant),+
        }

        impl ProviderAction {
            pub const ALL: [Self; 10] = [$(Self::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $spelling),+
                }
            }
        }
    };
}

provider_actions! {
    Binding => "binding",
    Activity => "activity",
    ParentStop => "parent_stop",
    ChildActive => "child_active",
    ChildStopped => "child_stopped",
    End => "end",
    Review => "review",
    Clear => "clear",
    #[default]
    Ignored => "ignored",
    Observation => "observation",
}

#[derive(Clone, Debug, Default)]
pub struct ProviderEvent {
    pub source_event: String,
    pub observation: Option<LifecycleObservation>,
    pub observation_diagnostic: Option<Diagnostic>,
    pub action: ProviderAction,
    pub provider: Option<Provider>,
    pub provider_session_id: Option<String>,
    pub start_source: Option<String>,
    pub activity_type: Option<String>,
    pub label: Option<String>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    /// The ids of the tasks the provider lists as in flight when the lead
    /// stops. `None` when the event carries no list, or one that cannot be
    /// read in full.
    pub in_flight_task_ids: Option<Vec<String>>,
    /// Child ids explicitly stopped by a tool call (such as an `agy`
    /// `manage_subagents` `kill`).
    pub stopped_child_ids: Vec<String>,
    /// Starting step count reported on an `agy` lead `PreInvocation`, used by
    /// the turn follower to distinguish cancellations in the current turn from
    /// earlier turns.
    pub initial_step_count: Option<i64>,
    /// Whether this event is a lead user prompt (`UserPromptSubmit` for
    /// Claude/Codex, or a confirmed lead `PreInvocation(invocationNum: 0)` for
    /// Agy), independent of whether optional observation correlation fields
    /// parsed cleanly.
    pub is_lead_prompt: bool,
    /// Whether this event is a confirmed intra-turn thinking continuation or
    /// non-prompt wakeup (Agy `PreInvocation(invocationNum > 0)`, Agy
    /// `PreInvocation(invocationNum: 0)` whose transcript confirms a non-prompt
    /// wakeup, Agy lead `PostToolUse` for `manage_subagents` `kill`/`kill_all`,
    /// or Agy `Stop(fullyIdle: false)`).
    pub continues_turn: bool,
    /// Present on a lead Agy `Stop` with `fullyIdle: false`.
    pub agy_nonterminal_stop: Option<AgyNonterminalStop>,
    /// Whether this event may reuse-or-claim a self-owned pane claim and create
    /// or replace the binding lazily without a preceding `SessionStart` (Agy
    /// lead `PreInvocation` carrying a valid `transcriptPath`, since as of
    /// `agy` 1.5.16 `agy --resume` skips `SessionStart`).
    pub lazy_binding: bool,
    /// The questions a Codex lead prompt answers. Only their ids are taken
    /// from the prompt; its text is never kept.
    pub answered_questions: Vec<AnsweredQuestion>,
    pub transcript_path: Option<String>,
    pub cwd: Option<String>,
    pub config_dir: Option<String>,
    pub model: Option<String>,
    pub diagnostic: Option<Diagnostic>,
    /// Why the event was skipped on purpose; never set together with
    /// `diagnostic`.
    pub skip_reason: Option<String>,
}

impl ProviderEvent {
    fn ignored(provider: Option<Provider>, diagnostic: Diagnostic) -> Self {
        Self {
            diagnostic: Some(diagnostic),
            ..Self::inert(provider)
        }
    }

    /// An event the integration knows and deliberately does nothing with:
    /// nothing went wrong, so it says why without a diagnostic.
    fn skipped(provider: Provider, reason: &str) -> Self {
        Self {
            skip_reason: Some(reason.to_owned()),
            ..Self::inert(Some(provider))
        }
    }

    fn inert(provider: Option<Provider>) -> Self {
        Self {
            provider,
            ..Self::default()
        }
    }

    fn synthetic(provider: Provider, source_event: &str, session_id: &str) -> Self {
        Self {
            source_event: source_event.to_owned(),
            provider: Some(provider),
            provider_session_id: Some(session_id.to_owned()),
            ..Self::default()
        }
    }

    fn with_action(mut self, action: ProviderAction) -> Self {
        self.action = action;
        self
    }

    fn with_activity(mut self, activity_type: &str) -> Self {
        self.action = ProviderAction::Activity;
        self.activity_type = Some(activity_type.to_owned());
        self
    }

    fn with_binding(mut self, source: &str) -> Self {
        self.action = ProviderAction::Binding;
        self.start_source = Some(source.to_owned());
        self
    }

    fn attach_observation(&mut self, parsed: DiagResult<Option<LifecycleObservation>>) {
        match parsed {
            Ok(observation) => self.observation = observation,
            Err(problem) => self.observation_diagnostic = Some(problem),
        }
    }

    /// The end of a Codex lead turn whose rollout says it ended on a model
    /// error, which as of Codex 0.162.0 runs no hook: the turn needs the
    /// user, and its attempt failed. `error_code` is Codex's name for the
    /// error; its message is never kept.
    pub fn codex_turn_failure(session_id: &str, turn_id: &str, error_code: Option<String>) -> Self {
        let source_event = codex_rollout::TASK_COMPLETE;
        // As of Codex 0.162.0 a resumed rollout's header names the Codex that
        // created the session, not the one that wrote this end.
        let corr = NativeCorrelation {
            turn_id: Some(turn_id.to_owned()),
            ..NativeCorrelation::default()
        };
        let body = ObservationBody::AttemptOutcome {
            outcome: AttemptOutcome::Failed,
            error_category: None,
            error_code: error_code.clone(),
        };
        Self {
            label: error_code,
            observation: Some(draft_observation(source_event, None, None, corr, body)),
            ..Self::synthetic(Provider::Codex, source_event, session_id).with_activity("notify")
        }
    }

    fn turn_interrupt(
        provider: Provider,
        source_event: &str,
        session_id: &str,
        version: Option<String>,
    ) -> Self {
        let mut obs = draft_observation(
            source_event,
            None,
            None,
            NativeCorrelation::default(),
            ObservationBody::UserInterrupt,
        );
        obs.source_version = version;
        Self {
            observation: Some(obs),
            ..Self::synthetic(provider, source_event, session_id).with_action(ProviderAction::Clear)
        }
    }

    /// The end of a Claude Code lead turn the user stopped with Esc, which
    /// as of Claude Code 2.1.300 runs no hook: the session's status file went
    /// from a working turn to none. Nothing is left to report, so the
    /// activity is cleared, as a Codex `Interrupt` clears it. `version` is
    /// the Claude Code version the file names.
    pub fn claude_turn_interrupt(session_id: &str, version: Option<String>) -> Self {
        Self::turn_interrupt(
            Provider::Claude,
            claude_status::SESSION_STATUS,
            session_id,
            version,
        )
    }

    /// The end of an `agy` lead turn the user stopped with Esc, which as of
    /// `agy` 1.5.16 runs no `Stop` hook: two readings in a row of the
    /// conversation's local status databases showed it idle after working, or
    /// a canceled step of the current turn. Clears the activity, as a Codex `Interrupt` or Claude
    /// status interrupt clears it.
    pub fn agy_turn_interrupt(session_id: &str) -> Self {
        Self::turn_interrupt(Provider::Agy, agy_status::AGY_STATUS, session_id, None)
    }

    /// The activity an `agy` lead turn shows while one of its steps, or a
    /// sub-agent's, waits on the user (`notify`) and once nothing waits any
    /// longer (`thinking`), as the turn follower reads them; it also carries
    /// the follower's marks of a sub-agent in the child set. It carries no
    /// observation, so a prompt read this way is no request event.
    pub fn agy_user_wait(session_id: &str, waiting: bool) -> Self {
        Self::synthetic(Provider::Agy, agy_status::AGY_STATUS, session_id)
            .with_activity(if waiting { "notify" } else { "thinking" })
    }
}

fn safe_label(value: &Value, field: &str) -> DiagResult<String> {
    let Some(text) = value.as_str() else {
        return invalid(format!("{field} is missing or too long"));
    };
    safe_text(text, field)
}

/// `text` when it is a safe label: non-empty, within the manifest's bound,
/// and free of control characters.
pub(crate) fn safe_text(text: &str, field: &str) -> std::result::Result<String, Diagnostic> {
    let maximum = manifest()
        .map_err(|error| error.diagnostic)?
        .limits
        .safe_label_max_bytes;
    if text.is_empty() || text.len() > maximum || !free_of_control(text) {
        return invalid(format!("{field} is missing or too long"));
    }
    Ok(text.to_owned())
}

fn check_path(path: &str, field: &str) -> DiagResult<String> {
    let maximum = manifest()
        .map_err(|error| error.diagnostic)?
        .limits
        .path_max_bytes;
    if path.is_empty()
        || path.len() > maximum
        || !free_of_control(path)
        || !Path::new(path).is_absolute()
    {
        return invalid(format!("{field} must be absolute"));
    }
    Ok(path.to_owned())
}

#[derive(Clone, Copy)]
struct Payload<'a>(&'a Value);

impl<'a> Payload<'a> {
    fn get(self, field: &str) -> Option<&'a Value> {
        self.0.get(field)
    }

    fn non_null(self, field: &str) -> Option<&'a Value> {
        self.get(field).filter(|value| !value.is_null())
    }

    fn str_field(self, field: &str) -> Option<&'a str> {
        self.get(field).and_then(Value::as_str)
    }

    fn req_label(self, field: &str) -> DiagResult<String> {
        safe_label(&self.0[field], field)
    }

    fn opt_label(self, field: &str) -> DiagResult<Option<String>> {
        self.non_null(field)
            .map(|v| safe_label(v, field))
            .transpose()
    }

    fn strict_opt_label(self, field: &str) -> DiagResult<Option<String>> {
        self.get(field).map(|v| safe_label(v, field)).transpose()
    }

    fn nonempty_opt_label(self, field: &str) -> DiagResult<Option<String>> {
        self.non_null(field)
            .filter(|v| v.as_str() != Some(""))
            .map(|v| safe_label(v, field))
            .transpose()
    }

    fn opt_path(self, field: &str) -> DiagResult<Option<String>> {
        self.non_null(field)
            .map(|v| {
                let path = v
                    .as_str()
                    .ok_or_else(|| bad(format!("{field} must be absolute")))?;
                check_path(path, field)
            })
            .transpose()
    }

    fn opt_bool(self, field: &str, message: &str) -> DiagResult<Option<bool>> {
        self.non_null(field)
            .map(|v| v.as_bool().ok_or_else(|| bad(message)))
            .transpose()
    }

    fn strict_opt_bool(self, field: &str, message: &str) -> DiagResult<Option<bool>> {
        self.get(field)
            .map(|v| v.as_bool().ok_or_else(|| bad(message)))
            .transpose()
    }

    fn opt_u64(self, field: &str, message: &str) -> DiagResult<Option<u64>> {
        self.non_null(field)
            .map(|v| v.as_u64().ok_or_else(|| bad(message)))
            .transpose()
    }
}

/// Optional metadata that fails its check is dropped, not fatal: the event
/// still means what its name says. Each dropped field is remembered so one
/// diagnostic can name them all.
#[derive(Default)]
struct DroppedFields(Vec<&'static str>);

impl DroppedFields {
    fn keep(&mut self, field: &'static str, checked: DiagResult<Option<String>>) -> Option<String> {
        checked.unwrap_or_else(|_| {
            self.0.push(field);
            None
        })
    }

    fn diagnostic(self) -> Option<Diagnostic> {
        (!self.0.is_empty()).then(|| {
            bad(format!(
                "optional fields were dropped: {}",
                self.0.join(", ")
            ))
            .with("dropped_fields", serde_json::json!(self.0))
        })
    }
}

fn environment_path(env: &BTreeMap<String, String>, field: &str) -> DiagResult<Option<String>> {
    env.get(field)
        .filter(|value| !value.is_empty())
        .map(|value| check_path(value, field))
        .transpose()
}

fn env_nonempty(env: &BTreeMap<String, String>, field: &str) -> bool {
    env.get(field).is_some_and(|value| !value.is_empty())
}

fn check_hook_event(
    provider: Provider,
    event_name: &str,
    payload: Payload<'_>,
    field: &str,
) -> DiagResult<()> {
    if !declared_hook(provider, event_name) {
        return mismatch("provider event is not supported");
    }
    if payload.str_field(field) != Some(event_name) {
        return invalid("hook event name does not match the callback");
    }
    Ok(())
}

fn parse_provider_common(
    provider: Provider,
    event_name: &str,
    payload: Payload<'_>,
    env: &BTreeMap<String, String>,
) -> DiagResult<ProviderEvent> {
    let provider_session_id = payload.req_label("session_id")?;
    let transcript_field = if provider == Provider::Pi {
        "session_file"
    } else {
        "transcript_path"
    };
    let config_field = match provider {
        Provider::Claude => "CLAUDE_CONFIG_DIR",
        Provider::Codex => "CODEX_HOME",
        Provider::Pi => "PI_CODING_AGENT_DIR",
        Provider::Agy => unreachable!("agy uses parse_agy"),
    };
    let mut dropped = DroppedFields::default();
    // Claude Code 2.1.283 sends an empty `agent_type` for the agents it runs
    // for itself; that says no type, and is not malformed.
    let agent_type = dropped.keep("agent_type", payload.nonempty_opt_label("agent_type"));
    let transcript_path = dropped.keep(transcript_field, payload.opt_path(transcript_field));
    let cwd = dropped.keep("cwd", payload.opt_path("cwd"));
    let config_dir = dropped.keep(config_field, environment_path(env, config_field));
    let model = dropped.keep("model", payload.opt_label("model"));
    // Only Pi's bus carries a badge label.
    let label = if provider == Provider::Pi && event_name == "bus" {
        dropped.keep("label", payload.opt_label("label"))
    } else {
        None
    };
    Ok(ProviderEvent {
        provider_session_id: Some(provider_session_id),
        label,
        // Checked before dispatch: a bad child identity ignores the event.
        agent_id: payload
            .get("agent_id")
            .and_then(|value| safe_label(value, "agent_id").ok()),
        agent_type,
        transcript_path,
        cwd,
        config_dir,
        model,
        diagnostic: dropped.diagnostic(),
        ..ProviderEvent::inert(Some(provider))
    })
}

/// The ids of the tasks a Claude Code `Stop` lists in `background_tasks` as in
/// flight. Claude Code 2.1.284 sends the list, sub-agents under the id their
/// hooks carry, and its hooks reference has documented it since 2.1.145.
/// `None` unless the field is an array whose every entry has a string `id`: a
/// list that cannot be read in full says nothing about which children ended.
fn listed_task_ids(payload: Payload<'_>) -> Option<Vec<String>> {
    payload
        .get("background_tasks")?
        .as_array()?
        .iter()
        .map(|task| task.get("id")?.as_str().map(str::to_owned))
        .collect()
}

fn parse_claude_or_codex(
    provider: Provider,
    event_name: &str,
    payload: Payload<'_>,
    env: &BTreeMap<String, String>,
) -> DiagResult<ProviderEvent> {
    use ProviderAction as Action;
    if provider == Provider::Claude && env_nonempty(env, "CLAUDE_JOB_DIR") {
        return stale("Claude background job is not pane authority");
    }
    if provider == Provider::Claude && env_nonempty(env, "CURSOR_AGENT") {
        return stale("Cursor-owned Claude invocation is not pane authority");
    }
    check_hook_event(provider, event_name, payload, "hook_event_name")?;
    let mut event = parse_provider_common(provider, event_name, payload, env)?;
    if provider == Provider::Codex
        && let Some(inherited) = env.get("CODEX_THREAD_ID").filter(|v| !v.is_empty())
        && event.provider_session_id.as_deref() != Some(inherited)
    {
        return stale("Codex hook identity differs from the inherited thread");
    }
    match (event_name, event.agent_id.is_some()) {
        // A lead prompt starts the turn, so it tints the pane the way Pi's agent_start
        // does. Without it a turn that answers without calling a tool shows nothing
        // between the prompt and its Stop. A child actor cannot write lead state, so
        // its prompt stays observation-only.
        ("UserPromptSubmit", false) => {
            event.is_lead_prompt = true;
            Ok(event.with_activity("thinking"))
        }
        // Claude sends StopFailure in place of Stop when an API error ends the
        // turn, and Codex runs no Stop after an interrupt. Either way the turn is
        // over and the prompt's thinking must not outlive it: a failed turn needs
        // the user, and an interrupted one has nothing left to report.
        ("StopFailure", false) => Ok(event.with_activity("notify")),
        ("Interrupt", false) => Ok(event.with_action(Action::Clear)),
        ("Interrupt", true) => invalid("Interrupt is a root-turn observation"),
        (
            "PostToolUse" | "UserPromptSubmit" | "PreCompact" | "PostCompact" | "StopFailure"
            | "PostToolUseFailure" | "PermissionDenied" | "Elicitation" | "ElicitationResult",
            _,
        ) => Ok(event.with_action(Action::Observation)),
        ("SubagentStart", true) => Ok(event.with_action(Action::ChildActive)),
        ("SubagentStart", false) => invalid("SubagentStart requires a valid agent_id"),
        ("SubagentStop", true) => Ok(event.with_action(Action::ChildStopped)),
        ("SubagentStop", false) => invalid("SubagentStop requires a valid agent_id"),
        ("PreToolUse", true) => Ok(event.with_action(Action::ChildActive)),
        // A child blocked on a permission prompt waits for the user as the lead
        // would, and Codex has no Notification hook to say so another way. The
        // lifecycle also marks the child waiting in the binding's child set, so
        // the lead's own tool calls do not repaint the notify while it waits.
        ("PermissionRequest", _) => Ok(event.with_activity("notify")),
        (_, true) => stale("child callback cannot write lead state"),
        ("SessionStart", false) => match payload.str_field("source") {
            Some(source @ ("startup" | "resume" | "clear" | "compact" | "fork")) => {
                Ok(event.with_binding(source))
            }
            _ => mismatch("SessionStart source is not supported"),
        },
        ("SessionEnd", false) => match payload.str_field("reason") {
            Some(
                "clear"
                | "resume"
                | "logout"
                | "prompt_input_exit"
                | "bypass_permissions_disabled"
                | "other",
            ) => Ok(event.with_action(Action::End)),
            _ => mismatch("SessionEnd reason is not supported"),
        },
        ("PreToolUse", false) => {
            let Some(tool_name) = payload.str_field("tool_name") else {
                return invalid("PreToolUse requires tool_name");
            };
            let notify = provider == Provider::Codex
                && matches!(tool_name, "request_user_input" | "request_permissions");
            Ok(event.with_activity(if notify { "notify" } else { "thinking" }))
        }
        ("Notification", false) => match payload.str_field("notification_type") {
            Some("elicitation_url_dialog") => Ok(event.with_action(Action::Observation)),
            Some("idle_prompt") => Ok(ProviderEvent::skipped(
                provider,
                "idle prompt does not replace terminal activity",
            )),
            Some("permission_prompt" | "auth_success" | "elicitation_dialog") => {
                Ok(event.with_activity("notify"))
            }
            _ => mismatch("notification type is not supported"),
        },
        ("Stop", false) => {
            if provider == Provider::Claude {
                event.in_flight_task_ids = listed_task_ids(payload);
            }
            let mut event = event.with_activity("stop");
            if provider == Provider::Codex {
                event.action = Action::ParentStop;
            }
            Ok(event)
        }
        (_, false) => mismatch("provider event has no transition"),
    }
}

fn parse_pi(
    event_name: &str,
    payload: Payload<'_>,
    env: &BTreeMap<String, String>,
) -> DiagResult<ProviderEvent> {
    use ProviderAction as Action;
    if !declared_hook(Provider::Pi, event_name) {
        return mismatch("Pi event is not supported");
    }
    let event = parse_provider_common(Provider::Pi, event_name, payload, env)?;
    match event_name {
        "input" | "session_before_compact" | "session_compact" | "tool_execution_end" => {
            Ok(event.with_action(Action::Observation))
        }
        "message_end" => match (payload.str_field("role"), payload.str_field("stop_reason")) {
            (Some("assistant"), Some("error" | "aborted")) => {
                Ok(event.with_action(Action::Observation))
            }
            // Pi 0.85.1 sends message_end for every message, prompts and tool
            // results included, and its StopReason type lists these besides
            // error and aborted.
            (Some(role), stop)
                if role != "assistant"
                    || matches!(
                        stop,
                        Some("stop" | "length" | "toolUse" | "pending" | "deferred")
                    ) =>
            {
                Ok(ProviderEvent::skipped(
                    Provider::Pi,
                    "Pi message is not a failed or aborted reply",
                ))
            }
            _ => mismatch("Pi message role or stop reason is not supported"),
        },
        "session_start" => match payload.str_field("start_source") {
            Some(source @ ("startup" | "reload" | "new" | "resume" | "fork")) => {
                Ok(event.with_binding(source))
            }
            _ => mismatch("Pi session start source is not supported"),
        },
        "session_shutdown" => match payload.str_field("reason") {
            Some("reload") => Ok(ProviderEvent::skipped(
                Provider::Pi,
                "Pi reload keeps the current binding",
            )),
            Some("quit" | "new" | "resume" | "fork") => Ok(event.with_action(Action::End)),
            _ => mismatch("Pi shutdown reason is not supported"),
        },
        "agent_start" | "tool_execution_start" => Ok(event.with_activity("thinking")),
        "agent_settled" => Ok(event.with_activity("stop")),
        "agent_end" => Ok(ProviderEvent::skipped(
            Provider::Pi,
            "Pi agent_end is not terminal",
        )),
        "bus" => match payload.str_field("state") {
            Some("review") => Ok(event.with_action(Action::Review)),
            Some("clear") => Ok(event.with_action(Action::Clear)),
            Some(state @ ("thinking" | "stop" | "notify")) => Ok(event.with_activity(state)),
            _ => invalid("Pi bus state is invalid"),
        },
        _ => Ok(event),
    }
}

fn draft_observation(
    event_name: &str,
    observation_id: Option<String>,
    agent_id: Option<&str>,
    correlation: NativeCorrelation,
    body: ObservationBody,
) -> LifecycleObservation {
    LifecycleObservation {
        turn_end: None,
        observation_id: observation_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        source_event: event_name.to_owned(),
        source_version: None,
        observed_mono_ns: ZERO_NS.to_owned(),
        written_at_unix_ns: ZERO_NS.to_owned(),
        actor: match agent_id {
            Some(id) => Actor::Child {
                agent_id: id.to_owned(),
                agent_key: crate::protocol::sha256_hex(id.as_bytes()),
            },
            None => Actor::Lead,
        },
        correlation: (correlation != NativeCorrelation::default()).then_some(correlation),
        body,
    }
}

struct AgyToolCall<'a> {
    object: Payload<'a>,
    name: String,
    id: DiagResult<Option<String>>,
}

fn agy_tool_call<'a>(payload: Payload<'a>, event_name: &str) -> DiagResult<AgyToolCall<'a>> {
    let Some(tool_call) = payload
        .get("toolCall")
        .filter(|v| v.is_object())
        .map(Payload)
    else {
        return invalid(format!("{event_name} requires toolCall"));
    };
    let Some(name_value) = tool_call.get("name") else {
        return invalid(format!("{event_name} requires toolCall.name"));
    };
    Ok(AgyToolCall {
        object: tool_call,
        name: safe_label(name_value, "toolCall.name")?,
        id: tool_call.nonempty_opt_label("id"),
    })
}

fn agy_post_tool_error(payload: Payload<'_>) -> DiagResult<Option<bool>> {
    match payload.non_null("error") {
        None => Ok(None),
        Some(Value::String(s)) => Ok((!s.is_empty()).then_some(true)),
        Some(_) => invalid("PostToolUse error field is invalid"),
    }
}

fn agy_manage_subagents_stops(
    tool_call: Payload<'_>,
    is_lead: bool,
) -> (Option<Vec<String>>, Vec<String>) {
    let Some(args) = tool_call.get("args").map(Payload) else {
        return (None, Vec::new());
    };
    match args.str_field("Action") {
        Some("kill_all") if is_lead => (Some(Vec::new()), Vec::new()),
        Some("kill") => (
            None,
            args.get("ConversationIds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| safe_label(item, "ConversationIds").ok())
                        .collect()
                })
                .unwrap_or_default(),
        ),
        _ => (None, Vec::new()),
    }
}

fn parse_agy(event_name: &str, payload: Payload<'_>) -> DiagResult<ProviderEvent> {
    use ObservationBody as Body;
    use ProviderAction as Action;
    check_hook_event(Provider::Agy, event_name, payload, "hookEventName")?;
    let conversation_id = payload.req_label("conversationId")?;
    let mut dropped = DroppedFields::default();
    let transcript_checked = payload.opt_path("transcriptPath");
    let transcript_provided = !matches!(transcript_checked, Ok(None));
    let transcript_path = dropped.keep("transcriptPath", transcript_checked);
    let cwd = dropped.keep("cwd", payload.opt_path("cwd"));
    let model = dropped.keep("modelName", payload.opt_label("modelName"));
    let artifact_dir = dropped.keep(
        "artifactDirectoryPath",
        payload.opt_path("artifactDirectoryPath"),
    );

    // As of agy 1.5.16, subagent hooks omit parent/root ids on stdin and carry
    // an empty `lastUserInput`, while lead hooks carry the active prompt. Walk
    // `.system_generated/messages/*.json` upward from `artifactDirectoryPath`
    // to link subagents (including nested grandchildren) to their root lead.
    let has_user_input = payload
        .str_field("lastUserInput")
        .is_some_and(|s| !s.is_empty());

    let (provider_session_id, agent_id, agent_type) = if has_user_input {
        (conversation_id, None, None)
    } else if let Some(lineage) = artifact_dir
        .as_deref()
        .and_then(|dir| agy_status::resolve_subagent_lineage(&conversation_id, Path::new(dir)))
    {
        (
            lineage.root_session_id,
            Some(conversation_id),
            lineage.role.or(lineage.type_name),
        )
    } else {
        // Skip unlinked empty-input events before binding admission so they
        // can never hijack the pane's active lead binding.
        return Ok(ProviderEvent::skipped(
            Provider::Agy,
            "agy event has empty lastUserInput and no resolved parent session",
        ));
    };

    let is_child = agent_id.is_some();
    let execution_id = if is_child {
        Ok(None)
    } else {
        payload.nonempty_opt_label("executionId")
    };
    let mut event = ProviderEvent {
        provider_session_id: Some(provider_session_id),
        agent_id,
        agent_type,
        transcript_path,
        cwd,
        model,
        diagnostic: dropped.diagnostic(),
        ..ProviderEvent::inert(Some(Provider::Agy))
    };

    let agy_obs = match event_name {
        "SessionStart" | "PreInvocation" if is_child => {
            return Ok(event.with_action(Action::ChildActive));
        }
        "SessionStart" => return Ok(event.with_binding("unspecified")),
        "PreInvocation" => {
            let Some(invocation_num) = payload.get("invocationNum").and_then(Value::as_u64) else {
                return invalid("PreInvocation requires invocationNum");
            };
            event.initial_step_count = payload
                .get("initialNumSteps")
                .and_then(Value::as_i64)
                .filter(|&count| count >= 0);
            event.lazy_binding = event.transcript_path.is_some();
            event = event.with_activity("thinking");
            // Fail closed whenever the payload names a transcript path that
            // was rejected, unreadable, symlinked, or does not confirm a
            // fresh USER_INPUT turn; only truly absent transcriptPath
            // (synthetic payloads without a transcript) defaults to prompt.
            let prompt_check = if invocation_num > 0 {
                Some(false)
            } else if !transcript_provided {
                Some(true)
            } else {
                event
                    .transcript_path
                    .as_deref()
                    .and_then(|p| agy_status::is_user_prompt_invocation(Path::new(p)))
            };
            match prompt_check {
                Some(true) => {
                    event.is_lead_prompt = true;
                    Some((Ok(None), Ok(Body::PromptSubmitted { input_source: None })))
                }
                Some(false) => {
                    event.continues_turn = true;
                    None
                }
                None => None,
            }
        }
        "PreToolUse" | "PostToolUse" => {
            let call = agy_tool_call(payload, event_name)?;
            let (tool_class, question_mode) = classify_tool("agy", &call.name);
            let body = if event_name == "PreToolUse" {
                event = if question_mode == Some(QuestionMode::Blocking) {
                    event.with_activity("notify")
                } else if is_child {
                    event.with_action(Action::ChildActive)
                } else {
                    event.with_activity("thinking")
                };
                Ok(Body::ToolPreflight {
                    tool_name: call.name,
                    tool_class,
                    question_mode,
                })
            } else {
                let error_flag = agy_post_tool_error(payload);
                if call.name == "manage_subagents" && matches!(error_flag, Ok(None)) {
                    (event.in_flight_task_ids, event.stopped_child_ids) =
                        agy_manage_subagents_stops(call.object, !is_child);
                }
                let stops_children =
                    event.in_flight_task_ids.is_some() || !event.stopped_child_ids.is_empty();
                event = if question_mode == Some(QuestionMode::Blocking) || stops_children {
                    if is_child {
                        event.with_action(Action::ChildActive)
                    } else {
                        event.continues_turn = stops_children;
                        event.with_activity("thinking")
                    }
                } else {
                    event.with_action(Action::Observation)
                };
                error_flag.map(|is_error| Body::ToolResult {
                    tool_name: call.name,
                    tool_class,
                    question_mode,
                    result_surface: ResultSurface::PostHook,
                    is_error,
                    interrupted: None,
                })
            };
            Some((call.id, body))
        }
        "Stop" => {
            let fully_idle = payload.opt_bool("fullyIdle", "Stop fullyIdle flag is invalid")?;
            if is_child {
                return Ok(event.with_action(if fully_idle == Some(false) {
                    Action::ChildActive
                } else {
                    Action::ChildStopped
                }));
            }
            let execution_num = payload.opt_u64("executionNum", "Stop executionNum is invalid")?;
            // As of agy 1.5.16, `fullyIdle: false` fires when the lead pauses
            // while background subagents or commands are still running; keep
            // the turn open with no turn-end observation and record a pause
            // only for a normal `NO_TOOL_CALL`.
            if fully_idle == Some(false) {
                let pause = payload.str_field("terminationReason") == Some("NO_TOOL_CALL");
                event.continues_turn = true;
                event.agy_nonterminal_stop = Some(AgyNonterminalStop {
                    execution_id: execution_id?,
                    execution_num,
                    pause,
                });
                if pause {
                    event.label = Some(AGY_PAUSED_LABEL.to_owned());
                }
                return Ok(event.with_activity("thinking"));
            }
            let continuation_active = payload
                .opt_bool(
                    "continuationActive",
                    "Stop continuationActive flag is invalid",
                )?
                .unwrap_or(false);
            let body = match payload.str_field("terminationReason") {
                // As of agy 1.6.0 TERMINAL_CUSTOM_HOOK names who ended the turn,
                // not whether it worked: a hook that blocks the turn and a
                // `/compact` that wrote its summary both end with it. Only the
                // blocked turn leaves an error message last in the transcript.
                Some(
                    name @ ("NO_TOOL_CALL"
                    | "TERMINAL_STEP_TYPE"
                    | "INJECTED_RESPONSE"
                    | "TERMINAL_CUSTOM_HOOK"),
                ) if name != "TERMINAL_CUSTOM_HOOK"
                    || !event
                        .transcript_path
                        .as_deref()
                        .is_some_and(|p| agy_status::ends_on_error_message(Path::new(p))) =>
                {
                    event = event.with_activity("stop");
                    Body::ResponseFinished {
                        // As of agy 1.5.16, `continuationActive` stayed false
                        // on a Stop hook continuation while `executionNum`
                        // incremented to 1.
                        stop_hook_active: Some(
                            continuation_active || execution_num.is_some_and(|num| num > 0),
                        ),
                        execution_num,
                    }
                }
                Some("USER_CANCELED") => {
                    event.action = Action::Clear;
                    Body::UserInterrupt
                }
                Some(
                    code @ ("ERROR"
                    | "MAX_INVOCATIONS"
                    | "MAX_FORCED_INVOCATIONS"
                    | "MAX_TOKEN_BUDGET_EXCEEDED"
                    | "TERMINAL_CUSTOM_HOOK"),
                ) => {
                    event = event.with_activity("notify");
                    event.label = Some(code.to_owned());
                    Body::AttemptOutcome {
                        outcome: AttemptOutcome::Failed,
                        error_category: None,
                        error_code: Some(code.to_owned()),
                    }
                }
                _ => return invalid("Stop terminationReason is missing or unsupported"),
            };
            event.in_flight_task_ids = Some(Vec::new());
            Some((Ok(None), Ok(body)))
        }
        _ => return mismatch("provider event has no transition"),
    };
    if let Some((tool_call_id, body)) = agy_obs {
        let agent_id = event.agent_id.as_deref();
        let parsed: DiagResult<_> = (|| {
            let corr = NativeCorrelation {
                tool_call_id: tool_call_id?,
                turn_id: execution_id?,
                ..NativeCorrelation::default()
            };
            Ok(Some(draft_observation(
                event_name, None, agent_id, corr, body?,
            )))
        })();
        event.attach_observation(parsed);
    }
    Ok(event)
}

pub fn parse_provider_event(
    provider_name: &str,
    event_name: &str,
    payload: &Value,
    env: &BTreeMap<String, String>,
) -> ProviderEvent {
    let Some(provider) = Provider::parse(provider_name) else {
        return ProviderEvent::ignored(
            None,
            Diagnostic::new(
                DiagnosticCode::IntegrationVersionMismatch,
                "provider is not supported",
            ),
        );
    };
    if !payload.is_object() {
        return ProviderEvent::ignored(Some(provider), bad("provider payload is not an object"));
    }
    // Ownership is validated before the legacy dispatcher can choose lead state.
    if let Some(agent) = payload.get("agent_id") {
        if safe_label(agent, "agent_id").is_err() {
            return ProviderEvent::ignored(Some(provider), bad("child identity is invalid"));
        }
        if provider == Provider::Pi {
            return ProviderEvent::ignored(
                Some(provider),
                bad("Pi has no native child identity contract"),
            );
        }
    }
    let payload_view = Payload(payload);
    let mut event = match provider {
        Provider::Pi => parse_pi(event_name, payload_view, env),
        Provider::Claude | Provider::Codex => {
            parse_claude_or_codex(provider, event_name, payload_view, env)
        }
        Provider::Agy => parse_agy(event_name, payload_view),
    }
    .unwrap_or_else(|diagnostic| ProviderEvent::ignored(Some(provider), diagnostic));
    event.source_event = event_name.to_owned();
    if event.action != ProviderAction::Ignored && provider != Provider::Agy {
        let parsed = parse_observation(provider, event_name, payload_view, &event);
        event.attach_observation(parsed);
    }
    if provider == Provider::Codex
        && event.observation.is_some()
        && let HookContent::Available { text } = prompt_content(&event, payload, true)
    {
        event.answered_questions = answered_questions(&text);
    }
    event
}

/// The questions a Codex prompt answers. As of Codex 0.162.0 a person's
/// answer to a `request_user_input_async` question is submitted as a prompt
/// that is a `<send_user_message_question_reply>` wrapper around a JSON
/// array, after IDE context when there is any; each item's `questionItemId`
/// is the JSON text of `["request_user_input_async", <call id>, <question
/// index>]`. The wrapper is the whole request, matched by its outer tags,
/// because a question or answer inside it can hold the same tags. Anything
/// else answers nothing, and so does an index the record could not hold.
fn answered_questions(prompt: &str) -> Vec<AnsweredQuestion> {
    const OPEN: &str = "<send_user_message_question_reply>";
    const CLOSE: &str = "</send_user_message_question_reply>";
    let mut text = prompt.trim();
    if text.starts_with("# Context from my IDE setup:\n") {
        // JSON escapes newlines, so an answer cannot hold this separator.
        text = text
            .rsplit_once("\n## My request for Codex:\n")
            .map_or("", |(_, request)| request.trim());
    }
    let Some(body) = text
        .strip_prefix(OPEN)
        .and_then(|rest| rest.strip_suffix(CLOSE))
    else {
        return vec![];
    };
    let (Ok(items), Ok(protocol)) = (serde_json::from_str::<Vec<Value>>(body), manifest()) else {
        return vec![];
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("questionItemId")?.as_str()?;
            let (tool, call, question_index): (String, Value, u64) =
                serde_json::from_str(id).ok()?;
            if classify_tool("codex", &tool).1 != Some(QuestionMode::Nonblocking)
                || question_index > protocol.limits.frame_max
            {
                return None;
            }
            Some(AnsweredQuestion {
                tool_call_id: safe_label(&call, "questionItemId").ok()?,
                question_index,
            })
        })
        .take(protocol.limits.lifecycle_pool_max_count)
        .collect()
}

pub fn reply_content(event: &ProviderEvent, payload: &Value, requested: bool) -> HookContent {
    reply_content_with_transcript_fallback(event, payload, requested, true)
}

/// Extract reply content for a transient hook delivery, gating mutable
/// on-disk transcript fallback (`agy` when `finalModelOutput` is absent/empty)
/// on `outcome.reply_transcript_attributable` so a replayed or superseded
/// `Stop` never attributes a newer turn's transcript tail to an earlier
/// observation id.
pub fn reply_content_for_outcome(
    event: &ProviderEvent,
    payload: &Value,
    requested: bool,
    outcome: &crate::lifecycle::HookOutcome,
) -> HookContent {
    reply_content_with_transcript_fallback(
        event,
        payload,
        requested,
        outcome.reply_transcript_attributable,
    )
}

fn reply_content_with_transcript_fallback(
    event: &ProviderEvent,
    payload: &Value,
    requested: bool,
    allow_transcript_fallback: bool,
) -> HookContent {
    if !requested {
        return HookContent::NotRequested;
    }
    if event.agent_id.is_some() || event.source_event != "Stop" {
        return HookContent::Unsupported;
    }
    match event.provider {
        Some(Provider::Claude | Provider::Codex) => {
            // Codex declares this field nullable and sends null when a turn ends
            // without final text; that is a turn with no reply, not a malformed one.
            if payload.get("last_assistant_message") == Some(&Value::Null) {
                return HookContent::Absent;
            }
            text_content(payload, "last_assistant_message")
        }
        Some(Provider::Agy) => {
            if event.activity_type.as_deref() != Some("stop") {
                return HookContent::Unsupported;
            }
            let Ok(protocol) = manifest() else {
                return HookContent::Absent;
            };
            let max_bytes = protocol.limits.max_json_bytes;
            match payload.get("finalModelOutput") {
                Some(Value::String(text)) if !text.is_empty() => {
                    return if text.len() <= max_bytes {
                        HookContent::Available { text: text.clone() }
                    } else {
                        HookContent::TooLarge
                    };
                }
                None | Some(Value::Null) | Some(Value::String(_)) => {}
                Some(_) => return HookContent::Invalid,
            }
            let Some(path) = event
                .transcript_path
                .as_deref()
                .filter(|_| allow_transcript_fallback)
            else {
                return HookContent::Absent;
            };
            match agy_status::last_reply_from_transcript(Path::new(path), max_bytes) {
                agy_status::ReplyRead::Available(text) => HookContent::Available { text },
                agy_status::ReplyRead::Absent => HookContent::Absent,
                agy_status::ReplyRead::TooLarge => HookContent::TooLarge,
            }
        }
        Some(Provider::Pi) | None => HookContent::Unsupported,
    }
}

pub fn prompt_content(event: &ProviderEvent, payload: &Value, requested: bool) -> HookContent {
    if !requested {
        return HookContent::NotRequested;
    }
    if event.agent_id.is_some() {
        return HookContent::Unsupported;
    }
    match event.provider {
        Some(Provider::Claude | Provider::Codex) if event.source_event == "UserPromptSubmit" => {
            text_content(payload, "prompt")
        }
        Some(Provider::Agy) if event.is_lead_prompt => text_content(payload, "lastUserInput"),
        Some(Provider::Claude | Provider::Codex | Provider::Pi | Provider::Agy) | None => {
            HookContent::Unsupported
        }
    }
}

fn text_content(payload: &Value, field: &str) -> HookContent {
    match payload.get(field) {
        None => HookContent::Absent,
        Some(Value::String(text))
            if manifest().is_ok_and(|p| text.len() <= p.limits.max_json_bytes) =>
        {
            HookContent::Available { text: text.clone() }
        }
        Some(Value::String(_)) => HookContent::TooLarge,
        Some(_) => HookContent::Invalid,
    }
}

// Codex 0.154.0 collapses one InputText item to FunctionCallOutputBody::Text.
// Native contact pins tool_response to a JSON string containing this receipt.
// It acknowledges publication, not a human answer; no output is retained.
fn accepted_async_receipt(value: &Value) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Receipt {
        accepted: bool,
    }
    value.as_str().is_some_and(|text| {
        serde_json::from_str::<Receipt>(text).is_ok_and(|receipt| receipt.accepted)
    })
}

fn optional_observation_enum(
    payload: Payload<'_>,
    field: &str,
    vocabulary: &str,
) -> DiagResult<Option<String>> {
    let value = payload.strict_opt_label(field)?;
    let known = &manifest()
        .map_err(|error| error.diagnostic)?
        .lifecycle_enums[vocabulary];
    // Providers add values before this writer learns them. The observation is
    // still true without the detail, so an unknown value becomes "unknown"
    // where the vocabulary has that word and is left out where it does not.
    Ok(value.and_then(|value| {
        known
            .contains(&value)
            .then_some(value)
            .or_else(|| known.get("unknown").cloned())
    }))
}

fn parse_observation(
    provider: Provider,
    event_name: &str,
    payload: Payload<'_>,
    event: &ProviderEvent,
) -> DiagResult<Option<LifecycleObservation>> {
    use ObservationBody as Body;
    const REQUEST_META_INVALID: &str = "request observation metadata is invalid";
    let body = match event_name {
        "PreToolUse"
        | "tool_execution_start"
        | "PostToolUse"
        | "PostToolUseFailure"
        | "tool_execution_end" => {
            let tool_name = payload.req_label("tool_name")?;
            let (tool_class, question_mode) = classify_tool(provider.as_str(), &tool_name);
            if matches!(event_name, "PreToolUse" | "tool_execution_start") {
                Body::ToolPreflight {
                    tool_name,
                    tool_class,
                    question_mode,
                }
            } else {
                let is_error = if provider == Provider::Pi {
                    let Some(flag) = payload.get("is_error").and_then(Value::as_bool) else {
                        return invalid("Pi tool result requires is_error");
                    };
                    Some(flag)
                } else {
                    (event_name == "PostToolUseFailure").then_some(true)
                };
                let interrupted =
                    payload.strict_opt_bool("is_interrupt", "tool interruption flag is invalid")?;
                if question_mode == Some(QuestionMode::Nonblocking)
                    && (event.agent_id.is_some()
                        || interrupted == Some(true)
                        || payload
                            .get("is_error")
                            .is_some_and(|v| v != &Value::Bool(false))
                        || !accepted_async_receipt(&payload.0["tool_response"]))
                {
                    return invalid("async question publication receipt is invalid");
                }
                Body::ToolResult {
                    tool_name,
                    tool_class,
                    question_mode,
                    result_surface: match provider {
                        Provider::Pi => ResultSurface::ExecutionEnd,
                        Provider::Claude if event_name == "PostToolUse" => {
                            ResultSurface::SuccessHook
                        }
                        Provider::Claude | Provider::Codex | Provider::Agy => {
                            ResultSurface::PostHook
                        }
                    },
                    is_error,
                    interrupted,
                }
            }
        }
        "PermissionRequest" => Body::ApprovalRequested {
            tool_name: payload.strict_opt_label("tool_name")?,
        },
        "PermissionDenied" => {
            if payload.str_field("permission_mode") != Some("auto") {
                return invalid(REQUEST_META_INVALID);
            }
            Body::AutomaticDenial {
                tool_name: payload.req_label("tool_name")?,
                policy_scope: "auto_mode".into(),
            }
        }
        "Elicitation" => Body::ElicitationRequested {
            mode: match payload.str_field("mode") {
                Some("form") => ElicitationMode::Form,
                Some("url") => ElicitationMode::Url,
                _ => return invalid(REQUEST_META_INVALID),
            },
        },
        "ElicitationResult" => Body::ElicitationActionSelected {
            action: match payload.str_field("action") {
                Some("accept") => SelectionAction::Accept,
                Some("decline") => SelectionAction::Decline,
                Some("cancel") => SelectionAction::Cancel,
                _ => return invalid(REQUEST_META_INVALID),
            },
        },
        "Notification" => Body::Notice {
            subtype: match payload.str_field("notification_type") {
                Some("permission_prompt") => NoticeSubtype::PermissionPrompt,
                Some("elicitation_dialog") => NoticeSubtype::ElicitationDialog,
                Some("elicitation_url_dialog") => NoticeSubtype::ElicitationUrlDialog,
                _ => return Ok(None),
            },
        },
        "UserPromptSubmit" => Body::PromptSubmitted { input_source: None },
        "input" => Body::PromptSubmitted {
            input_source: optional_observation_enum(payload, "source", "input_source")?,
        },
        "Stop" => Body::ResponseFinished {
            stop_hook_active: payload
                .strict_opt_bool("stop_hook_active", "stop continuation flag is invalid")?,
            execution_num: None,
        },
        // Among hook events, one kind with two meanings. Claude Code 2.1.284
        // sends StopFailure instead of Stop, so for Claude this ends the turn.
        // Pi 0.85.1 still sends agent_settled after a failed or aborted
        // message_end, and can retry an error first, so for Pi it does not. A
        // Codex errored end read from the rollout
        // (`ProviderEvent::codex_turn_failure`) also ends the turn. The
        // consumer guide lists the turn-end kinds.
        "StopFailure" => Body::AttemptOutcome {
            outcome: AttemptOutcome::Failed,
            error_category: optional_observation_enum(payload, "error", "error_category")?,
            error_code: None,
        },
        "message_end" => Body::AttemptOutcome {
            outcome: if payload.str_field("stop_reason") == Some("error") {
                AttemptOutcome::Failed
            } else {
                AttemptOutcome::Aborted
            },
            error_category: None,
            error_code: None,
        },
        "Interrupt" => Body::UserInterrupt,
        "agent_settled" => Body::RunSettled,
        "PreCompact" | "PostCompact" | "session_before_compact" | "session_compact" => {
            let (field, allowed): (&str, &[&str]) = if provider == Provider::Pi {
                ("reason", &["manual", "threshold", "overflow"])
            } else {
                ("trigger", &["manual", "auto"])
            };
            let trigger = optional_observation_enum(payload, field, "compaction_trigger")?;
            if trigger.as_deref().is_some_and(|v| !allowed.contains(&v)) {
                return mismatch("provider compaction trigger is unsupported");
            }
            if matches!(event_name, "PreCompact" | "session_before_compact") {
                Body::CompactionAttempted { trigger }
            } else {
                Body::CompactionSucceeded { trigger }
            }
        }
        _ => return Ok(None),
    };

    let mut correlation = NativeCorrelation::default();
    if matches!(
        body,
        Body::ToolPreflight { .. } | Body::ToolResult { .. } | Body::AutomaticDenial { .. }
    ) {
        correlation.tool_call_id = payload.strict_opt_label("tool_use_id")?;
    }
    correlation.turn_id = match provider {
        Provider::Codex => payload.strict_opt_label("turn_id")?,
        // As of Claude Code 2.1.310 a prompt typed while a turn runs, and
        // every Stop of that turn, carry the turn's `prompt_id`; any other
        // input starts a new one. Only the lead's prompts and turn ends
        // take it as their turn id. Request groups and stored compactions
        // are keyed by turn id too, and with it two compactions in one
        // turn would be stored as one.
        Provider::Claude
            if event.agent_id.is_none()
                && matches!(
                    body,
                    Body::PromptSubmitted { .. }
                        | Body::ResponseFinished { .. }
                        | Body::AttemptOutcome { .. }
                ) =>
        {
            payload.strict_opt_label("prompt_id")?
        }
        Provider::Claude | Provider::Pi | Provider::Agy => None,
    };
    if matches!(
        body,
        Body::ElicitationRequested { .. } | Body::ElicitationActionSelected { .. }
    ) {
        correlation.elicitation_id = payload.strict_opt_label("elicitation_id")?;
        correlation.mcp_server_name = Some(payload.req_label("mcp_server_name")?);
    }
    let observation_id = if provider == Provider::Pi
        && let Some(id) = payload.strict_opt_label("transport_id")?
    {
        if !uuid::Uuid::parse_str(&id).is_ok_and(|parsed| parsed.to_string() == id) {
            return invalid("Pi transport ID is invalid");
        }
        Some(id)
    } else {
        None
    };
    Ok(Some(draft_observation(
        event_name,
        observation_id,
        event.agent_id.as_deref(),
        correlation,
        body,
    )))
}
