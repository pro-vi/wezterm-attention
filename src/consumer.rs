//! Transient executable delivery. No content storage and no consumer output logging.
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::hook_process;
use crate::protocol::{AttentionError, Result, manifest};
use serde::Serialize;
use uuid::Uuid;

// Facts about what a hook did are produced by `lifecycle` and owned there;
// this module reads them to build an envelope. `lifecycle::outcome` is their
// one public home.
use crate::lifecycle::outcome::{AdmittedHook, HookPersistence, Persistence};

use crate::hook_content::HookContent;

#[derive(Serialize)]
pub struct HookDelivery {
    pub schema: u8,
    pub delivery_id: String,
    #[serde(flatten)]
    pub source: AdmittedHook,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation_kind: Option<String>,
    pub persistence: HookPersistence,
    /// Whether the user has muted the pane, so a consumer that makes a sound
    /// can stay quiet.
    pub muted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_end: Option<crate::observations::TurnEnd>,
    pub reply: HookContent,
    pub prompt: HookContent,
}

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStage {
    NotDispatched,
    NotStarted,
    Completed,
    Failed,
    TimedOut,
    StdinFailed,
}

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryEffect {
    None,
    Possible,
}

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NotDispatchedReason {
    NoAdmittedScope,
    NativeStateRejected,
    NativeStateUnconfirmed,
    LifecycleRejected,
    LifecycleUnconfirmed,
    EnvelopeTooLarge,
}

#[derive(Debug, Serialize)]
pub struct DeliveryOutcome {
    pub executable: String,
    pub stage: DeliveryStage,
    pub effect: DeliveryEffect,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<NotDispatchedReason>,
}

pub fn validate_consumers(
    executables: &[String],
    timeout_ms: Option<u64>,
) -> Result<Option<Duration>> {
    let maximum = manifest()?.limits.path_max_bytes;
    for executable in executables {
        if !Path::new(executable).is_absolute()
            || executable.len() > maximum
            || executable.chars().any(char::is_control)
        {
            return Err(AttentionError::usage(
                "--consumer requires an absolute executable path",
            ));
        }
    }
    let timeout = match timeout_ms {
        Some(ms) if ms > 0 => Duration::from_millis(ms),
        None if executables.is_empty() => return Ok(None),
        _ => {
            return Err(AttentionError::usage(
                "--consumer requires a positive --consumer-timeout-ms",
            ));
        }
    };
    if Instant::now().checked_add(timeout).is_none() {
        return Err(AttentionError::usage(
            "--consumer-timeout-ms is not representable",
        ));
    }
    Ok(Some(timeout))
}

pub fn delivery_bytes(
    outcome: &crate::lifecycle::HookOutcome,
    reply: HookContent,
    prompt: HookContent,
) -> std::result::Result<Vec<u8>, NotDispatchedReason> {
    let source = outcome
        .admission
        .clone()
        .ok_or(NotDispatchedReason::NoAdmittedScope)?;
    let confirmed = |value| matches!(value, Persistence::Confirmed | Persistence::NotRequested);
    if outcome.persistence.native_state == Persistence::Rejected
        || outcome.persistence.activity == Persistence::Rejected
    {
        return Err(NotDispatchedReason::NativeStateRejected);
    }
    if !confirmed(outcome.persistence.native_state) || !confirmed(outcome.persistence.activity) {
        return Err(NotDispatchedReason::NativeStateUnconfirmed);
    }
    if outcome.persistence.lifecycle == Persistence::Rejected {
        return Err(NotDispatchedReason::LifecycleRejected);
    }
    if !confirmed(outcome.persistence.lifecycle) {
        return Err(NotDispatchedReason::LifecycleUnconfirmed);
    }
    let mut delivery = HookDelivery {
        schema: 1,
        delivery_id: Uuid::new_v4().to_string(),
        source,
        observation_id: outcome.observation_id.clone(),
        observation_kind: outcome
            .observation_id
            .as_ref()
            .and_then(|_| outcome.observation_kind.clone()),
        persistence: outcome.persistence.clone(),
        muted: outcome.muted,
        turn_end: outcome.turn_end.clone(),
        reply,
        prompt,
    };
    let maximum = manifest()
        .map_err(|_| NotDispatchedReason::EnvelopeTooLarge)?
        .limits
        .max_json_bytes;
    let mut bytes =
        serde_json::to_vec(&delivery).map_err(|_| NotDispatchedReason::EnvelopeTooLarge)?;
    if bytes.len() > maximum {
        for content in [&mut delivery.reply, &mut delivery.prompt] {
            if matches!(content, HookContent::Available { .. }) {
                *content = HookContent::TooLarge;
            }
        }
        bytes = serde_json::to_vec(&delivery).map_err(|_| NotDispatchedReason::EnvelopeTooLarge)?;
    }
    if bytes.len() > maximum {
        return Err(NotDispatchedReason::EnvelopeTooLarge);
    }
    Ok(bytes)
}

pub fn not_dispatched(executable: &str, reason: NotDispatchedReason) -> DeliveryOutcome {
    DeliveryOutcome {
        executable: executable.into(),
        stage: DeliveryStage::NotDispatched,
        effect: DeliveryEffect::None,
        exit_code: None,
        reason: Some(reason),
    }
}

/// The deadline covers nonblocking stdin writes and child completion. Descendants
/// are not supervised; only this invocation's direct child is killed and reaped.
///
/// The consumer's stdout and stderr are both discarded, and deliberately: the
/// hook's own stderr under `--debug` is a single JSON document that a reader
/// parses, and the delivery envelope carries prompt and reply content that must
/// not return through a child's output. `docs/consumer-guide.md` says where a
/// consumer puts its reasons instead.
pub fn dispatch(executable: &str, mut bytes: &[u8], timeout: Duration) -> DeliveryOutcome {
    let mut outcome = DeliveryOutcome {
        executable: executable.into(),
        stage: DeliveryStage::NotStarted,
        effect: DeliveryEffect::None,
        exit_code: None,
        reason: None,
    };
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return outcome;
    };
    let Some(mut command) = hook_process::command(executable, Stdio::null()) else {
        return outcome;
    };
    let Ok(mut child) = command.spawn() else {
        return outcome;
    };
    outcome.effect = DeliveryEffect::Possible;
    outcome.stage = DeliveryStage::StdinFailed;
    let Some(stdin) = child.stdin.take() else {
        outcome.exit_code = terminate_child(&mut child);
        return outcome;
    };
    if !hook_process::nonblocking(&stdin) {
        outcome.exit_code = terminate_child(&mut child);
        return outcome;
    }
    let mut input = Some(stdin);
    loop {
        if Instant::now() >= deadline {
            outcome.stage = DeliveryStage::TimedOut;
            outcome.exit_code = terminate_child(&mut child);
            return outcome;
        }
        let Ok(wrote) = hook_process::write_input(&mut input, &mut bytes) else {
            outcome.exit_code = terminate_child(&mut child);
            return outcome;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                outcome.exit_code = status.code();
                outcome.stage = if input.is_some() {
                    DeliveryStage::StdinFailed
                } else if status.success() {
                    DeliveryStage::Completed
                } else {
                    DeliveryStage::Failed
                };
                return outcome;
            }
            Ok(None) if wrote => {}
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => {
                outcome.stage = DeliveryStage::Failed;
                outcome.exit_code = terminate_child(&mut child);
                return outcome;
            }
        }
    }
}

fn terminate_child(child: &mut std::process::Child) -> Option<i32> {
    let _ = child.kill();
    child.wait().ok().and_then(|status| status.code())
}

#[cfg(test)]
mod tests {
    use super::validate_consumers;
    use crate::protocol::DiagnosticCode;

    #[test]
    fn a_consumer_path_with_any_control_character_is_refused() {
        for path in [
            "/bin/\u{1b}x",
            "/bin/\u{7f}x",
            "/bin/\u{85}x",
            "/bin/\u{9b}x",
        ] {
            let error = validate_consumers(&[path.to_owned()], Some(100))
                .expect_err("control characters are refused");
            assert_eq!(error.diagnostic.code, DiagnosticCode::BadUsage, "{path:?}");
        }
        assert!(validate_consumers(&["/bin/caf\u{e9}".to_owned()], Some(100)).is_ok());
    }
}
