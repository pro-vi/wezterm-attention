//! Private on-disk readers for Antigravity CLI (`agy`).
//!
//! As of `agy` 1.5.16, four runtime facts live in `agy`'s own on-disk files
//! rather than in hook stdin JSON:
//! 1. The final assistant reply text at `Stop` time (`transcript_full.jsonl`,
//!    flushed synchronously before `Stop` runs; `Stop.finalModelOutput` is
//!    unset).
//! 2. Whether a lead `PreInvocation(invocationNum: 0)` started from a new user
//!    prompt or from a background subagent/task wakeup (`transcript_full.jsonl`,
//!    where `USER_INPUT` is flushed before `PreInvocation` runs).
//! 3. Subagent parent/root lineage and role/type (`brain/<id>/.system_generated/
//!    messages/*.json`, written before child `SessionStart` fires; hook stdin
//!    omits parent/root conversation ids).
//! 4. Whether an open lead turn was stopped with Esc, which runs no `Stop` hook,
//!    and, as of `agy` 1.5.25, whether one of its steps, or a step of one of
//!    its sub-agents, waits on the user at a command permission prompt, which
//!    runs no hook either (`conversation_summaries.db`, and the lead's and each
//!    sub-agent's `conversations/<id>.db`, polled by the turn follower).
//!
//! All of these files are `agy`'s own, private and undocumented, and treated as
//! untrusted. This module is the only code that knows their paths, schemas, and
//! status values; every reader fails closed on unexpected or oversized data.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::providers::safe_text;
use crate::records::read_bounded;

/// The `source_event` of what the turn follower reads from `agy`'s status
/// databases: a turn end (see [`crate::turn_follower::FOLLOWER_SOURCES`]), and
/// the activity and sub-agent marks of a step, the lead's or a sub-agent's,
/// waiting on the user.
pub const AGY_STATUS: &str = "agy_status";

/// Upper bound on bytes read from the start of `transcript.jsonl` to test
/// whether a conversation began with a `USER_INPUT` step (a root lead).
const TRANSCRIPT_FIRST_LINE_MAX_BYTES: usize = 256 << 10;

/// Default tail window read from `transcript_full.jsonl` when inspecting the
/// latest prompt step.
const TRANSCRIPT_PROMPT_WINDOW_BYTES: usize = 512 << 10;

/// Upper bound on tail bytes scanned from `transcript_full.jsonl` when reading
/// a final assistant reply (large enough to exceed `max_json_bytes` = 1 MiB
/// plus sibling JSON fields without scanning arbitrary multi-GB logs).
const TRANSCRIPT_MAX_TAIL_BYTES: usize = 4 << 20;

/// Maximum size of one `.system_generated/messages/*.json` file inspected while
/// resolving subagent lineage.
const MAX_MESSAGE_BYTES: usize = 256 << 10;

/// Maximum number of message files inspected in one conversation directory.
const MAX_MESSAGE_FILES: usize = 256;

/// Maximum directory entries enumerated from `.system_generated/messages/` per
/// lookup, keeping `lstat` work bounded on busy sessions.
const MAX_MESSAGE_DIR_SCAN: usize = 512;

/// Maximum subagent ancestry depth walked toward the root lead session.
const MAX_SUBAGENT_DEPTH: usize = 8;

/// Result of extracting the final assistant reply from an `agy` transcript.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplyRead {
    Available(String),
    Absent,
    TooLarge,
}

/// Root linkage recovered for an `agy` subagent conversation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubagentLineage {
    pub root_session_id: String,
    pub role: Option<String>,
    pub type_name: Option<String>,
}

/// What one poll of `agy`'s local databases says about a lead turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reading {
    /// The turn is running, generating, or waiting on background work
    /// (`not_fully_idle != 0`), or one of its steps is
    /// `CORTEX_STEP_STATUS_WAITING` (`9`) without naming what it waits on.
    Working,
    /// Step `step` of this turn is `CORTEX_STEP_STATUS_WAITING` (`9`) on the
    /// user: its `step_payload` carries a `requested_interaction`, as a step
    /// held at a command permission prompt does as of `agy` 1.5.25. Takes
    /// precedence over every other active step; the first such step is named.
    Waiting { step: i64 },
    /// The conversation is idle with no pending background work.
    Idle,
    /// A step created during this turn carries `CORTEX_STEP_STATUS_CANCELED`
    /// (`6`) or `CORTEX_STEP_STATUS_INTERRUPTED` (`12`) with no active step
    /// running and no active summary row.
    Canceled,
    /// Neither database held a row for this conversation yet.
    Absent,
    /// Reading failed: `ReadFailed` and `UnknownStatus` defer to a later poll,
    /// while `Foreign` and `PlatformUnsupported` stop the follower.
    Unreadable(Unreadable),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unreadable {
    ReadFailed,
    Foreign,
    UnknownStatus,
    PlatformUnsupported,
}

/// Derive the `agy` application data directory from a `transcriptPath` such as
/// `<appDataDir>/brain/<conversationId>/.system_generated/logs/transcript_full.jsonl`,
/// falling back to `<home>/.gemini/antigravity-cli`.
pub fn app_data_dir(transcript_path: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = transcript_path.map(Path::new)
        && path.is_absolute()
        && let Some(dir) = app_data_dir_from_brain_descendant(path)
    {
        return Some(dir);
    }
    let home = Path::new(home?);
    home.is_absolute()
        .then(|| home.join(".gemini").join("antigravity-cli"))
}

fn app_data_dir_from_brain_descendant(path: &Path) -> Option<PathBuf> {
    let mut current = path;
    while let Some(parent) = current.parent() {
        if current.file_name().and_then(|name| name.to_str()) == Some("brain")
            && parent.is_absolute()
        {
            return Some(parent.to_path_buf());
        }
        current = parent;
    }
    None
}

/// Validate that `id` is a safe single path segment (rejecting empty strings,
/// control characters, `.`, `..`, and path separators).
fn valid_conversation_segment(id: &str) -> bool {
    safe_text(id, "conversationId").is_ok()
        && id != "."
        && id != ".."
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains('\0')
}

/// Resolve `conversation_summaries.db` and (when `conversation_id` is a valid
/// segment) `conversations/<id>.db` from a single `app_data_dir` walk.
pub fn status_db_paths(
    transcript_path: Option<&str>,
    home: Option<&str>,
    conversation_id: Option<&str>,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let dir = app_data_dir(transcript_path, home)?;
    let summaries = dir.join("conversation_summaries.db");
    let conv = conversation_id.and_then(|id| conversation_db(&summaries, id));
    Some((summaries, conv))
}

/// `conversations/<conversation_id>.db` beside `summaries_db`, when
/// `conversation_id` is a safe path segment: as of `agy` 1.5.25 a sub-agent's
/// steps sit there beside its lead's, under its own conversation id.
pub fn conversation_db(summaries_db: &Path, conversation_id: &str) -> Option<PathBuf> {
    valid_conversation_segment(conversation_id).then(|| {
        summaries_db
            .with_file_name("conversations")
            .join(format!("{conversation_id}.db"))
    })
}

/// Open a regular file owned by the effective user without following symlinks
/// or blocking on FIFOs, returning the handle and its byte length.
fn open_owned_regular(path: &Path) -> Option<(File, u64)> {
    if !path.is_absolute() {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.file_type().is_file() || metadata.uid() != crate::identity::effective_uid() {
        return None;
    }
    Some((file, metadata.len()))
}

struct TailBytes {
    bytes: Vec<u8>,
    /// True when `bytes` starts mid-line (the byte immediately before the
    /// window was not `\n`).
    partial_first_line: bool,
    /// True whenever the file was larger than `max_window` so earlier lines
    /// were omitted before `bytes`.
    omitted_prefix: bool,
}

/// Read up to `max_window` trailing bytes from an owned regular transcript file.
fn read_tail_bytes(path: &Path, max_window: usize) -> Option<TailBytes> {
    let (mut file, size) = open_owned_regular(path)?;
    let window = u64::try_from(max_window).unwrap_or(u64::MAX);
    if size > window {
        let offset = size - window;
        file.seek(SeekFrom::Start(offset - 1)).ok()?;
        let mut prev = [0u8; 1];
        file.read_exact(&mut prev).ok()?;
        let mut bytes = Vec::with_capacity(max_window);
        file.take(window).read_to_end(&mut bytes).ok()?;
        Some(TailBytes {
            bytes,
            partial_first_line: prev[0] != b'\n',
            omitted_prefix: true,
        })
    } else {
        let cap = usize::try_from(size).unwrap_or(max_window).min(max_window);
        let mut bytes = Vec::with_capacity(cap);
        file.take(window.saturating_add(1))
            .read_to_end(&mut bytes)
            .ok()?;
        Some(TailBytes {
            bytes,
            partial_first_line: false,
            omitted_prefix: false,
        })
    }
}

fn parse_jsonl_object(trimmed: &[u8]) -> Option<Value> {
    let line = std::str::from_utf8(trimmed).ok()?;
    let value = serde_json::from_str::<Value>(line).ok()?;
    value.is_object().then_some(value)
}

/// Extract the latest assistant reply written for the current turn in
/// `transcript_full.jsonl`. Scans backward line-by-line, stopping fail-closed
/// at `USER_INPUT`, `ERROR_MESSAGE`, or any malformed non-blank row so a
/// terminated or corrupt turn boundary never leaks an earlier turn's reply.
pub fn last_reply_from_transcript(path: &Path, max_text_bytes: usize) -> ReplyRead {
    let window = max_text_bytes
        .saturating_mul(2)
        .clamp(TRANSCRIPT_PROMPT_WINDOW_BYTES, TRANSCRIPT_MAX_TAIL_BYTES);
    let Some(tail) = read_tail_bytes(path, window) else {
        return ReplyRead::Absent;
    };
    let mut lines = tail.bytes.rsplit(|&byte| byte == b'\n').peekable();
    let mut saw_complete_line = false;
    while let Some(raw) = lines.next() {
        let is_first = lines.peek().is_none();
        let trimmed = raw.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if is_first && tail.partial_first_line {
            return if !saw_complete_line {
                ReplyRead::TooLarge
            } else {
                ReplyRead::Absent
            };
        }
        saw_complete_line = true;
        let Some(step) = parse_jsonl_object(trimmed) else {
            return ReplyRead::Absent;
        };
        let Some(step_type) = step.get("type").and_then(Value::as_str) else {
            return ReplyRead::Absent;
        };
        match step_type {
            "USER_INPUT" | "ERROR_MESSAGE" => return ReplyRead::Absent,
            "PLANNER_RESPONSE" => {
                if let Some(content) = step.get("content").and_then(Value::as_str)
                    && !content.is_empty()
                {
                    if content.len() > max_text_bytes {
                        return ReplyRead::TooLarge;
                    }
                    return ReplyRead::Available(content.to_owned());
                }
            }
            _ => {}
        }
    }
    ReplyRead::Absent
}

/// Whether the last row of `transcript_full.jsonl` is an `ERROR_MESSAGE` step,
/// which a hook that ends a turn with a block message leaves last (`agy`
/// 1.5.16 probe, where that `Stop` also carried an empty `error`). `false` when
/// the last row cannot be read whole.
pub fn ends_on_error_message(path: &Path) -> bool {
    let Some(tail) = read_tail_bytes(path, TRANSCRIPT_PROMPT_WINDOW_BYTES) else {
        return false;
    };
    let mut lines = tail.bytes.rsplit(|&byte| byte == b'\n').peekable();
    while let Some(raw) = lines.next() {
        let trimmed = raw.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if lines.peek().is_none() && tail.partial_first_line {
            return false;
        }
        return parse_jsonl_object(trimmed)
            .is_some_and(|step| step.get("type").and_then(Value::as_str) == Some("ERROR_MESSAGE"));
    }
    false
}

/// Determine whether `transcript_full.jsonl` at `PreInvocation(invocationNum: 0)`
/// ends on a freshly submitted user prompt rather than a background subagent or
/// background-task wakeup.
///
/// Returns `None` when the file is absent, rejected, unreadable, malformed, or
/// truncated across the deciding boundary so callers fail closed.
pub fn is_user_prompt_invocation(path: &Path) -> Option<bool> {
    enum Scan {
        Tail,
        SystemTail,
        UserBeforeSystem,
    }

    let tail = read_tail_bytes(path, TRANSCRIPT_PROMPT_WINDOW_BYTES)?;
    let mut lines = tail.bytes.rsplit(|&byte| byte == b'\n').peekable();
    let mut state = Scan::Tail;
    while let Some(raw) = lines.next() {
        let is_first = lines.peek().is_none();
        let trimmed = raw.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if is_first && tail.partial_first_line {
            return None;
        }
        let step = parse_jsonl_object(trimmed)?;
        let step_type = step.get("type").and_then(Value::as_str)?;
        // After finding USER_INPUT before trailing SYSTEM_MESSAGE(s), confirm
        // no earlier PLANNER_RESPONSE exists (SessionStart systemMessage runs
        // before any planner response; background wakeups follow one).
        match (&state, step_type) {
            (Scan::Tail, "USER_INPUT") => return Some(true),
            (Scan::Tail, "SYSTEM_MESSAGE") => state = Scan::SystemTail,
            (Scan::SystemTail, "SYSTEM_MESSAGE") => {}
            (Scan::SystemTail, "USER_INPUT") => state = Scan::UserBeforeSystem,
            (Scan::Tail | Scan::SystemTail, _) => return Some(false),
            (Scan::UserBeforeSystem, "PLANNER_RESPONSE") => return Some(false),
            (Scan::UserBeforeSystem, _) => {}
        }
    }
    (matches!(state, Scan::UserBeforeSystem) && !tail.omitted_prefix).then_some(true)
}

struct DirectParent {
    parent_id: String,
    role: Option<String>,
    type_name: Option<String>,
}

/// Fast O(1) check for whether `conv_brain_dir` is a user-started root lead:
/// as of `agy` 1.5.16, root leads start `transcript.jsonl` with `USER_INPUT`,
/// whereas subagents start with `SYSTEM_MESSAGE`. Returning `false` falls back
/// to scanning `.system_generated/messages/`.
fn is_root_lead_transcript(conv_brain_dir: &Path) -> bool {
    let tx_path = conv_brain_dir
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let Some((file, _)) = open_owned_regular(&tx_path) else {
        return false;
    };
    let mut buf = Vec::new();
    let Ok(read) = BufReader::new(file.take((TRANSCRIPT_FIRST_LINE_MAX_BYTES + 1) as u64))
        .read_until(b'\n', &mut buf)
    else {
        return false;
    };
    if read == 0 || (buf.len() > TRANSCRIPT_FIRST_LINE_MAX_BYTES && !buf.ends_with(b"\n")) {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(&buf) else {
        return false;
    };
    value.get("type").and_then(Value::as_str) == Some("USER_INPUT")
}

fn direct_parent_from_messages(
    conversation_id: &str,
    conv_brain_dir: &Path,
    extract_type: bool,
) -> Option<DirectParent> {
    if is_root_lead_transcript(conv_brain_dir) {
        return None;
    }
    let messages_dir = conv_brain_dir.join(".system_generated").join("messages");
    let entries = fs::read_dir(&messages_dir).ok()?;
    let mut candidates: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .take(MAX_MESSAGE_DIR_SCAN)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json")
                || path.file_name().and_then(|name| name.to_str()) == Some("read.json")
            {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    // `agy` 1.5.16 names message files with random UUIDv4s and writes the
    // `invoke_subagent` spawn message before child `SessionStart`, so sorting
    // by earliest modification time keeps the spawn message first even in busy
    // subagent directories.
    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    for (_, path) in candidates.into_iter().take(MAX_MESSAGE_FILES) {
        let Some((file, size)) = open_owned_regular(&path) else {
            continue;
        };
        if size > MAX_MESSAGE_BYTES as u64 {
            continue;
        }
        let Ok(bytes) = read_bounded(&file, MAX_MESSAGE_BYTES) else {
            continue;
        };
        if bytes.len() > MAX_MESSAGE_BYTES
            || !bytes
                .windows(b"invoke_subagent".len())
                .any(|window| window == b"invoke_subagent")
            || !bytes
                .windows(b"toolCall".len())
                .any(|window| window == b"toolCall")
        {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(tool) = value
            .get("sourceMetadata")
            .and_then(|meta| meta.get("tool"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let Some(tool_call) = tool.get("toolCall").and_then(Value::as_object) else {
            continue;
        };
        if tool_call.get("name").and_then(Value::as_str) != Some("invoke_subagent") {
            continue;
        }
        let raw_parent = value
            .get("sender")
            .and_then(Value::as_str)
            .filter(|sender| !sender.is_empty())
            .or_else(|| {
                tool.get("conversationId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
            });
        let Some(parent_id) = raw_parent
            .filter(|id| valid_conversation_segment(id) && *id != conversation_id)
            .map(str::to_owned)
        else {
            continue;
        };
        let (role, type_name) = if extract_type {
            tool_call
                .get("argumentsJson")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .map(|args| {
                    let field = |name| {
                        args.get(name)
                            .and_then(Value::as_str)
                            .and_then(|text| safe_text(text, name).ok())
                    };
                    (field("Role"), field("TypeName"))
                })
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        return Some(DirectParent {
            parent_id,
            role,
            type_name,
        });
    }
    None
}

/// Resolve a subagent conversation's root lead conversation id and
/// `Role`/`TypeName` from `<artifactDir>/.system_generated/messages/*.json`.
/// Walks upward from its direct parent through
/// `<brain>/<parentId>/.system_generated/messages/*.json` so nested
/// grandchildren map to the pane's root lead session. Fails closed (`None`)
/// on invalid segments, cycles, or depth beyond `MAX_SUBAGENT_DEPTH`.
pub fn resolve_subagent_lineage(
    conversation_id: &str,
    artifact_dir: &Path,
) -> Option<SubagentLineage> {
    if !artifact_dir.is_absolute() || !valid_conversation_segment(conversation_id) {
        return None;
    }
    let brain_dir = artifact_dir.parent()?;
    if brain_dir.file_name().and_then(|name| name.to_str()) != Some("brain") {
        return None;
    }
    let first = direct_parent_from_messages(conversation_id, artifact_dir, true)?;
    let mut visited = BTreeSet::new();
    visited.insert(conversation_id.to_owned());
    visited.insert(first.parent_id.clone());
    let mut root_id = first.parent_id;
    for step in 1..=MAX_SUBAGENT_DEPTH {
        let next_dir = brain_dir.join(&root_id);
        let Some(next) = direct_parent_from_messages(&root_id, &next_dir, false) else {
            return Some(SubagentLineage {
                root_session_id: root_id,
                role: first.role,
                type_name: first.type_name,
            });
        };
        if step == MAX_SUBAGENT_DEPTH || !visited.insert(next.parent_id.clone()) {
            return None;
        }
        root_id = next.parent_id;
    }
    None
}

/// Check that a SQLite database path is a regular file owned by the effective
/// user and not a symlink. Returns `Err(None)` when absent and
/// `Err(Some(reason))` when unreadable or foreign.
#[cfg(target_os = "macos")]
fn check_owned_regular_path(path: &Path) -> Result<(), Option<Unreadable>> {
    if !path.is_absolute() {
        return Err(Some(Unreadable::Foreign));
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(None),
        Err(_) => return Err(Some(Unreadable::ReadFailed)),
    };
    if !metadata.file_type().is_file() || metadata.uid() != crate::identity::effective_uid() {
        return Err(Some(Unreadable::Foreign));
    }
    Ok(())
}

/// Read the current status of `agy` conversation `conversation_id` from
/// `summaries_db` (`conversation_summaries.db`) and optionally `conv_db`
/// (`conversations/<id>.db`), taking `initial_step_count` as the first step
/// index that can belong to the followed turn.
pub fn read_status(
    summaries_db: &Path,
    conv_db: Option<&Path>,
    conversation_id: &str,
    initial_step_count: i64,
) -> Reading {
    platform::read_status(summaries_db, conv_db, conversation_id, initial_step_count)
}

/// Read a counted sub-agent's status when the lead reads idle. Unlike a lead
/// turn, the follower has no `initialNumSteps` for a sub-agent, so an old
/// historical step left `PENDING` or `QUEUED` must not override a settled
/// `CASCADE_RUN_STATUS_IDLE` (`not_fully_idle = 0`) summary row: an open
/// waiting step with a `requested_interaction` wins, otherwise the summary row
/// decides when present and `conv_db` steps are consulted when it is absent.
pub fn read_child_status(
    summaries_db: &Path,
    conv_db: Option<&Path>,
    conversation_id: &str,
) -> Reading {
    platform::read_child_status(summaries_db, conv_db, conversation_id)
}

/// The first step in `conv_db`, from step 0, that waits on the user as
/// [`Reading::Waiting`] names one. A sub-agent's turn starts at a step the
/// lead's follower does not know, so no `initialNumSteps` bounds the read. As
/// of `agy` 1.5.25 a lead's step stops waiting once its prompt is answered; a
/// sub-agent's was not observed. `Ok(None)` when no step waits or the database
/// is not there yet.
pub fn first_waiting_step(conv_db: &Path) -> Result<Option<i64>, Unreadable> {
    platform::first_waiting_step(conv_db)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{CStr, CString, OsString, c_char, c_int, c_void};
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use super::{Reading, Unreadable, check_owned_regular_path};

    #[repr(C)]
    struct Sqlite3 {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct Sqlite3Stmt {
        _private: [u8; 0],
    }

    const SQLITE_OK: c_int = 0;
    const SQLITE_ERROR: c_int = 1;
    const SQLITE_INTEGER: c_int = 1;
    const SQLITE_TEXT: c_int = 3;
    const SQLITE_BLOB: c_int = 4;
    const SQLITE_CANTOPEN: c_int = 14;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_URI: c_int = 0x0000_0040;
    const SQLITE_OPEN_NOFOLLOW: c_int = 0x0100_0000;
    // SQLITE_TRANSIENT tells SQLite to copy the bound text immediately.
    const SQLITE_TRANSIENT: isize = -1;

    // `CORTEX_STEP_STATUS_*` enum values verified from `agy` 1.5.16's protobuf
    // descriptors (`conversations/<id>.db` `steps.status`):
    //   1 = PENDING, 2 = RUNNING, 8 = GENERATING, 9 = WAITING, 11 = QUEUED
    //   6 = CANCELED, 12 = INTERRUPTED
    //   0 = UNSPECIFIED, 3 = DONE, 4 = INVALID, 5 = CLEARED, 7 = ERROR
    const STEP_STATUS_UNSPECIFIED: i64 = 0;
    const STEP_STATUS_PENDING: i64 = 1;
    const STEP_STATUS_RUNNING: i64 = 2;
    const STEP_STATUS_DONE: i64 = 3;
    const STEP_STATUS_INVALID: i64 = 4;
    const STEP_STATUS_CLEARED: i64 = 5;
    const STEP_STATUS_CANCELED: i64 = 6;
    const STEP_STATUS_ERROR: i64 = 7;
    const STEP_STATUS_GENERATING: i64 = 8;
    const STEP_STATUS_WAITING: i64 = 9;
    const STEP_STATUS_QUEUED: i64 = 11;
    const STEP_STATUS_INTERRUPTED: i64 = 12;

    /// `CortexStep.requested_interaction` (`exa.cortex_pb.RequestedInteraction`),
    /// the field number in `agy` 1.5.25's protobuf descriptors. A step waiting
    /// at a command permission prompt carries it, holding the `permission`
    /// member (field 21), and loses it once the prompt is approved. Any member
    /// counts; only `permission` was observed.
    const REQUESTED_INTERACTION_FIELD: u64 = 56;

    /// Read one protobuf base-128 varint from the front of `bytes`.
    fn take_varint(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    /// Whether the serialized `CortexStep` `payload` carries a non-empty
    /// `requested_interaction` among its top-level fields. Only the wire
    /// format is read, never a field's content, and a payload that does not
    /// parse to its end names no interaction.
    pub(super) fn requests_interaction(payload: &[u8]) -> bool {
        fn walk(mut payload: &[u8]) -> Option<bool> {
            let mut found = false;
            while !payload.is_empty() {
                let key = take_varint(&mut payload)?;
                payload = match key & 7 {
                    0 => {
                        take_varint(&mut payload)?;
                        payload
                    }
                    1 => payload.get(8..)?,
                    5 => payload.get(4..)?,
                    2 => {
                        let len = usize::try_from(take_varint(&mut payload)?).ok()?;
                        found |= key >> 3 == REQUESTED_INTERACTION_FIELD && len > 0;
                        payload.get(len..)?
                    }
                    _ => return None,
                };
            }
            Some(found)
        }
        walk(payload).unwrap_or(false)
    }

    #[link(name = "sqlite3")]
    unsafe extern "C" {
        fn sqlite3_open_v2(
            filename: *const c_char,
            pp_db: *mut *mut Sqlite3,
            flags: c_int,
            z_vfs: *const c_char,
        ) -> c_int;
        fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
        fn sqlite3_busy_timeout(db: *mut Sqlite3, ms: c_int) -> c_int;
        fn sqlite3_prepare_v2(
            db: *mut Sqlite3,
            z_sql: *const c_char,
            n_byte: c_int,
            pp_stmt: *mut *mut Sqlite3Stmt,
            pz_tail: *mut *const c_char,
        ) -> c_int;
        fn sqlite3_bind_text(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            text: *const c_char,
            n_bytes: c_int,
            destructor: *const c_void,
        ) -> c_int;
        fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
        fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
        fn sqlite3_column_blob(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_void;
        fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
        fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
    }

    struct DbGuard(*mut Sqlite3);
    impl Drop for DbGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `sqlite3_open_v2` and is closed once here.
                unsafe {
                    let _ = sqlite3_close_v2(self.0);
                }
            }
        }
    }

    struct StmtGuard(*mut Sqlite3Stmt);
    impl Drop for StmtGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was prepared by `sqlite3_prepare_v2` and finalized once here.
                unsafe {
                    let _ = sqlite3_finalize(self.0);
                }
            }
        }
    }

    fn file_stamp(path: &Path) -> Option<(u64, u64, u64, i64, i64)> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() || meta.uid() != crate::identity::effective_uid() {
            return None;
        }
        Some((
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
        ))
    }

    fn wal_absent_or_empty(db_path: &Path) -> bool {
        let mut raw = OsString::from(db_path.as_os_str());
        raw.push("-wal");
        let wal_path = PathBuf::from(raw);
        match fs::symlink_metadata(&wal_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Ok(meta) => {
                meta.file_type().is_file()
                    && meta.uid() == crate::identity::effective_uid()
                    && meta.len() == 0
            }
            Err(_) => false,
        }
    }

    fn immutable_file_uri(path: &Path) -> Option<CString> {
        use std::fmt::Write;
        let text = path.to_str()?;
        let mut uri = String::with_capacity(text.len() + 24);
        uri.push_str("file:");
        for byte in text.bytes() {
            match byte {
                b'%' | b'?' | b'#' | b' ' | 0x00..=0x1F | 0x7F..=0xFF => {
                    let _ = write!(uri, "%{byte:02X}");
                }
                _ => uri.push(char::from(byte)),
            }
        }
        uri.push_str("?immutable=1");
        CString::new(uri).ok()
    }

    fn open_with_flags(target: &CStr, flags: c_int) -> Result<DbGuard, c_int> {
        let mut db = ptr::null_mut();
        // SAFETY: `target` is NUL-terminated and `db` is a valid out-pointer.
        let rc = unsafe { sqlite3_open_v2(target.as_ptr(), &mut db, flags, ptr::null()) };
        let guard = DbGuard(db);
        if rc != SQLITE_OK || guard.0.is_null() {
            return Err(if rc == SQLITE_OK { SQLITE_CANTOPEN } else { rc });
        }
        // SAFETY: `guard.0` is an open sqlite3 handle.
        unsafe {
            let _ = sqlite3_busy_timeout(guard.0, 200);
        }
        Ok(guard)
    }

    fn prepare_stmt(db: *mut Sqlite3, sql: &'static CStr) -> Result<StmtGuard, c_int> {
        let mut stmt = ptr::null_mut();
        // SAFETY: `db` is open, `sql` is a static NUL-terminated string, `stmt` is a valid out-pointer.
        let prep_rc =
            unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
        if prep_rc != SQLITE_OK {
            return Err(prep_rc);
        }
        Ok(StmtGuard(stmt))
    }

    /// Resolve parent directory symlinks (e.g. `/var` -> `/private/var` on
    /// macOS) without following the leaf filename itself: as of macOS
    /// libsqlite3 3.51.0, `SQLITE_OPEN_NOFOLLOW` fails with `SQLITE_CANTOPEN`
    /// if any ancestor component is a symlink, whereas canonicalizing only the
    /// parent lets `SQLITE_OPEN_NOFOLLOW` enforce atomic `O_NOFOLLOW` on the
    /// database file itself.
    fn resolve_parent_keeping_leaf(path: &Path) -> Result<Option<PathBuf>, Unreadable> {
        if !path.is_absolute() {
            return Err(Unreadable::Foreign);
        }
        let parent = path.parent().ok_or(Unreadable::Foreign)?;
        let leaf = path.file_name().ok_or(Unreadable::Foreign)?;
        let real_parent = match fs::canonicalize(parent) {
            Ok(real) => real,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Unreadable::ReadFailed),
        };
        Ok(Some(real_parent.join(leaf)))
    }

    /// Run `query` against a read-only connection to `path`.
    ///
    /// Returns `Ok(None)` when `path` (or its parent directory) does not exist.
    /// As of `agy` 1.5.16, SQLite databases use `journal_mode=wal`: when the
    /// last writer closes cleanly, SQLite deletes `-wal` and `-shm` while the
    /// database header stays in WAL format, so a read-only open returns
    /// `SQLITE_CANTOPEN` on `prepare`/`step` because it cannot create `-shm`.
    /// When `SQLITE_CANTOPEN` occurs and `-wal` is absent or empty, re-read
    /// via `file:<path>?immutable=1` and verify before returning that `-wal`
    /// stayed absent/empty and the main database file's metadata did not move.
    fn with_readonly_db<T>(
        path: &Path,
        query: impl Fn(*mut Sqlite3) -> Result<T, c_int>,
    ) -> Result<Option<T>, Unreadable> {
        let Some(resolved) = resolve_parent_keeping_leaf(path)? else {
            return Ok(None);
        };
        match check_owned_regular_path(&resolved) {
            Ok(()) => {}
            Err(None) => return Ok(None),
            Err(Some(reason)) => return Err(reason),
        }
        let c_path = CString::new(resolved.to_str().ok_or(Unreadable::ReadFailed)?)
            .map_err(|_| Unreadable::ReadFailed)?;
        let primary = open_with_flags(&c_path, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOFOLLOW)
            .and_then(|db| query(db.0));
        match primary {
            Ok(value) => Ok(Some(value)),
            Err(SQLITE_CANTOPEN) if wal_absent_or_empty(&resolved) => {
                let before = file_stamp(&resolved).ok_or(Unreadable::ReadFailed)?;
                let uri = immutable_file_uri(&resolved).ok_or(Unreadable::ReadFailed)?;
                let db = open_with_flags(
                    &uri,
                    SQLITE_OPEN_READONLY | SQLITE_OPEN_URI | SQLITE_OPEN_NOFOLLOW,
                )
                .map_err(|_| Unreadable::ReadFailed)?;
                let value = query(db.0).map_err(|_| Unreadable::ReadFailed)?;
                drop(db);
                if !wal_absent_or_empty(&resolved) || file_stamp(&resolved) != Some(before) {
                    return Err(Unreadable::ReadFailed);
                }
                Ok(Some(value))
            }
            Err(_) => Err(Unreadable::ReadFailed),
        }
    }

    fn read_summary(summaries_db: &Path, conversation_id: &str) -> Reading {
        let query = |db: *mut Sqlite3| -> Result<Reading, c_int> {
            let Ok(cid_len) = c_int::try_from(conversation_id.len()) else {
                return Ok(Reading::Unreadable(Unreadable::ReadFailed));
            };
            let stmt = prepare_stmt(
                db,
                c"SELECT status, not_fully_idle FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
            )?;
            // SAFETY: `stmt.0` is valid, `conversation_id` bytes stay valid across bind with SQLITE_TRANSIENT.
            let bind_rc = unsafe {
                sqlite3_bind_text(
                    stmt.0,
                    1,
                    conversation_id.as_ptr().cast::<c_char>(),
                    cid_len,
                    SQLITE_TRANSIENT as *const c_void,
                )
            };
            if bind_rc != SQLITE_OK {
                return Err(bind_rc);
            }
            // SAFETY: `stmt.0` is a bound prepared statement.
            let step_rc = unsafe { sqlite3_step(stmt.0) };
            if step_rc == SQLITE_DONE {
                return Ok(Reading::Absent);
            }
            if step_rc != SQLITE_ROW {
                return Err(step_rc);
            }
            // SAFETY: `stmt.0` returned SQLITE_ROW; verify exact column storage
            // classes before decoding so NULL/TEXT/REAL/BLOB cannot coerce to 0.
            let (status_type, idle_type) = unsafe {
                (
                    sqlite3_column_type(stmt.0, 0),
                    sqlite3_column_type(stmt.0, 1),
                )
            };
            if status_type != SQLITE_TEXT || idle_type != SQLITE_INTEGER {
                return Ok(Reading::Unreadable(Unreadable::UnknownStatus));
            }
            // SAFETY: column 0 was just confirmed to hold SQLITE_TEXT.
            let status_ptr = unsafe { sqlite3_column_text(stmt.0, 0) };
            // SAFETY: called after `sqlite3_column_text` on the same SQLITE_TEXT column.
            let status_len = unsafe { sqlite3_column_bytes(stmt.0, 0) };
            let Ok(status_len) = usize::try_from(status_len) else {
                return Ok(Reading::Unreadable(Unreadable::UnknownStatus));
            };
            if status_ptr.is_null() {
                return Ok(Reading::Unreadable(Unreadable::UnknownStatus));
            }
            // SAFETY: SQLite guarantees `sqlite3_column_text` points to at least
            // `sqlite3_column_bytes` UTF-8 bytes valid until the next step or finalize.
            // Decoding the exact byte slice avoids truncating at embedded NUL bytes.
            let status_bytes = unsafe { std::slice::from_raw_parts(status_ptr, status_len) };
            let Ok(status) = std::str::from_utf8(status_bytes) else {
                return Ok(Reading::Unreadable(Unreadable::UnknownStatus));
            };
            // SAFETY: column 1 was just confirmed to hold SQLITE_INTEGER.
            let not_fully_idle = unsafe { sqlite3_column_int64(stmt.0, 1) };
            Ok(match status {
                "CASCADE_RUN_STATUS_RUNNING"
                | "CASCADE_RUN_STATUS_BUSY"
                | "CASCADE_RUN_STATUS_CANCELING" => Reading::Working,
                "CASCADE_RUN_STATUS_IDLE" => {
                    if not_fully_idle != 0 {
                        Reading::Working
                    } else {
                        Reading::Idle
                    }
                }
                _ => Reading::Unreadable(Unreadable::UnknownStatus),
            })
        };
        match with_readonly_db(summaries_db, query) {
            Ok(Some(reading)) => reading,
            Ok(None) => Reading::Absent,
            Err(reason) => Reading::Unreadable(reason),
        }
    }

    /// The index of the first step at or after `initial_step_count` that is
    /// `WAITING` with a `requested_interaction` in its payload. Read apart from
    /// the statuses, so a `steps` table without `step_payload` (a query
    /// SQLite refuses with `SQLITE_ERROR`) still gives the statuses and names
    /// no waiting step; any other failed read is an error.
    fn waiting_step(db: *mut Sqlite3, initial_step_count: i64) -> Result<Option<i64>, c_int> {
        let stmt = match prepare_stmt(
            db,
            c"SELECT idx, step_payload FROM steps WHERE idx >= ?1 AND status = ?2 ORDER BY idx ASC",
        ) {
            Ok(stmt) => stmt,
            Err(SQLITE_ERROR) => return Ok(None),
            Err(rc) => return Err(rc),
        };
        for (index, value) in [(1, initial_step_count), (2, STEP_STATUS_WAITING)] {
            // SAFETY: `stmt.0` is valid.
            let bind_rc = unsafe { sqlite3_bind_int64(stmt.0, index, value) };
            if bind_rc != SQLITE_OK {
                return Err(bind_rc);
            }
        }
        loop {
            // SAFETY: `stmt.0` is a bound prepared statement.
            match unsafe { sqlite3_step(stmt.0) } {
                SQLITE_ROW => {}
                SQLITE_DONE => return Ok(None),
                rc => return Err(rc),
            }
            // SAFETY: `stmt.0` returned SQLITE_ROW; column 0 is `idx` and
            // column 1 is `step_payload`.
            let (idx_type, payload_type) = unsafe {
                (
                    sqlite3_column_type(stmt.0, 0),
                    sqlite3_column_type(stmt.0, 1),
                )
            };
            if idx_type != SQLITE_INTEGER || payload_type != SQLITE_BLOB {
                continue;
            }
            // SAFETY: column 1 was just confirmed to hold SQLITE_BLOB.
            let data = unsafe { sqlite3_column_blob(stmt.0, 1) }.cast::<u8>();
            // SAFETY: called after `sqlite3_column_blob` on the same column.
            let len = unsafe { sqlite3_column_bytes(stmt.0, 1) };
            let Ok(len) = usize::try_from(len) else {
                continue;
            };
            if data.is_null() || len == 0 {
                continue;
            }
            // SAFETY: SQLite guarantees `data` points to `len` bytes valid
            // until the next step or finalize, and the slice ends before both.
            let payload = unsafe { std::slice::from_raw_parts(data, len) };
            if requests_interaction(payload) {
                // SAFETY: column 0 was just confirmed to hold SQLITE_INTEGER.
                return Ok(Some(unsafe { sqlite3_column_int64(stmt.0, 0) }));
            }
        }
    }

    fn read_conv_steps(conv_db: &Path, initial_step_count: i64) -> Reading {
        let query = |db: *mut Sqlite3| -> Result<Reading, c_int> {
            let stmt = prepare_stmt(
                db,
                c"SELECT status FROM steps WHERE idx >= ?1 ORDER BY idx ASC",
            )?;
            // SAFETY: `stmt.0` is valid.
            let bind_rc = unsafe { sqlite3_bind_int64(stmt.0, 1, initial_step_count) };
            if bind_rc != SQLITE_OK {
                return Err(bind_rc);
            }
            let mut saw_canceled = false;
            let mut saw_active = false;
            let mut saw_waiting = false;
            loop {
                // SAFETY: `stmt.0` is a bound prepared statement.
                match unsafe { sqlite3_step(stmt.0) } {
                    SQLITE_ROW => {
                        // SAFETY: `stmt.0` returned SQLITE_ROW; column 0 is `status`.
                        let integer = unsafe { sqlite3_column_type(stmt.0, 0) } == SQLITE_INTEGER;
                        // SAFETY: read only when column 0 holds SQLITE_INTEGER.
                        let st = integer.then(|| unsafe { sqlite3_column_int64(stmt.0, 0) });
                        match st {
                            Some(STEP_STATUS_WAITING) => {
                                saw_active = true;
                                saw_waiting = true;
                            }
                            Some(
                                STEP_STATUS_PENDING
                                | STEP_STATUS_RUNNING
                                | STEP_STATUS_GENERATING
                                | STEP_STATUS_QUEUED,
                            ) => saw_active = true,
                            Some(STEP_STATUS_CANCELED | STEP_STATUS_INTERRUPTED) => {
                                saw_canceled = true;
                            }
                            Some(
                                STEP_STATUS_UNSPECIFIED
                                | STEP_STATUS_DONE
                                | STEP_STATUS_INVALID
                                | STEP_STATUS_CLEARED
                                | STEP_STATUS_ERROR,
                            ) => {}
                            // After an active step the turn reads working, as
                            // it did when the scan stopped at that step.
                            _ if saw_active => {}
                            _ => return Ok(Reading::Unreadable(Unreadable::UnknownStatus)),
                        }
                    }
                    SQLITE_DONE => break,
                    rc => return Err(rc),
                }
            }
            drop(stmt);
            // Another active step can sit on either side of the one held at
            // its prompt (as of `agy` 1.5.25 a second command of the same
            // response waits `PENDING` behind it), so every step is read
            // before deciding.
            let waiting = if saw_waiting {
                waiting_step(db, initial_step_count)?
            } else {
                None
            };
            Ok(if let Some(step) = waiting {
                Reading::Waiting { step }
            } else if saw_active {
                Reading::Working
            } else if saw_canceled {
                Reading::Canceled
            } else {
                Reading::Idle
            })
        };
        match with_readonly_db(conv_db, query) {
            Ok(Some(reading)) => reading,
            Ok(None) => Reading::Absent,
            Err(reason) => Reading::Unreadable(reason),
        }
    }

    pub(super) fn first_waiting_step(conv_db: &Path) -> Result<Option<i64>, Unreadable> {
        with_readonly_db(conv_db, |db| waiting_step(db, 0)).map(Option::flatten)
    }

    pub(super) fn read_status(
        summaries_db: &Path,
        conv_db: Option<&Path>,
        conversation_id: &str,
        initial_step_count: i64,
    ) -> Reading {
        let canceled = match conv_db.map(|path| read_conv_steps(path, initial_step_count)) {
            Some(reading @ (Reading::Working | Reading::Waiting { .. })) => return reading,
            Some(Reading::Unreadable(reason)) => return Reading::Unreadable(reason),
            Some(Reading::Canceled) => true,
            Some(Reading::Idle | Reading::Absent) | None => false,
        };
        // Even when an earlier tool step in this turn was canceled (e.g., a
        // killed background command), consult `conversation_summaries.db` first
        // so active turns (`RUNNING` or `not_fully_idle != 0` while waiting on
        // subagents) still report `Working` and malformed summary rows still
        // fail closed.
        match read_summary(summaries_db, conversation_id) {
            Reading::Idle | Reading::Absent if canceled => Reading::Canceled,
            reading @ (Reading::Working
            | Reading::Waiting { .. }
            | Reading::Idle
            | Reading::Canceled
            | Reading::Absent
            | Reading::Unreadable(_)) => reading,
        }
    }

    pub(super) fn read_child_status(
        summaries_db: &Path,
        conv_db: Option<&Path>,
        conversation_id: &str,
    ) -> Reading {
        if let Some(path) = conv_db
            && let Ok(Some(step)) = first_waiting_step(path)
        {
            return Reading::Waiting { step };
        }
        match read_summary(summaries_db, conversation_id) {
            Reading::Absent => match conv_db {
                Some(path) => read_conv_steps(path, 0),
                None => Reading::Absent,
            },
            reading @ (Reading::Working
            | Reading::Waiting { .. }
            | Reading::Idle
            | Reading::Canceled
            | Reading::Unreadable(_)) => reading,
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use std::path::Path;

    use super::{Reading, Unreadable};

    pub(super) fn read_status(
        _summaries_db: &Path,
        _conv_db: Option<&Path>,
        _conversation_id: &str,
        _initial_step_count: i64,
    ) -> Reading {
        Reading::Unreadable(Unreadable::PlatformUnsupported)
    }

    pub(super) fn read_child_status(
        _summaries_db: &Path,
        _conv_db: Option<&Path>,
        _conversation_id: &str,
    ) -> Reading {
        Reading::Unreadable(Unreadable::PlatformUnsupported)
    }

    pub(super) fn first_waiting_step(_conv_db: &Path) -> Result<Option<i64>, Unreadable> {
        Err(Unreadable::PlatformUnsupported)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use serde_json::json;
    use uuid::Uuid;

    use super::{
        Reading, ReplyRead, SubagentLineage, Unreadable, app_data_dir, is_user_prompt_invocation,
        last_reply_from_transcript, read_status, resolve_subagent_lineage, status_db_paths,
    };

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("attention-agy-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tail_reply_reads_normal_continuation_and_stops_at_error_message() {
        let dir = scratch("reply");
        let tx = dir.join("transcript_full.jsonl");
        let lines = [
            json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": "hi"}),
            json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": ""}),
            json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "content": "tool"}),
            json!({"step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "FIRST_REPLY"}),
        ];
        fs::write(
            &tx,
            lines
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        assert_eq!(
            last_reply_from_transcript(&tx, 1024),
            ReplyRead::Available("FIRST_REPLY".into())
        );
        assert_eq!(last_reply_from_transcript(&tx, 4), ReplyRead::TooLarge);

        // Appending a terminated turn with ERROR_MESSAGE must not leak FIRST_REPLY.
        let with_err = format!(
            "{}{}\n{}\n",
            fs::read_to_string(&tx).unwrap(),
            json!({"step_index": 4, "type": "USER_INPUT", "status": "DONE", "content": "next"}),
            json!({"step_index": 5, "type": "ERROR_MESSAGE", "status": "DONE", "content": ""})
        );
        fs::write(&tx, with_err).unwrap();
        assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tail_reply_handles_large_replies_invalid_utf8_and_corrupt_turn_boundary() {
        let dir = scratch("reply-edge");
        let tx = dir.join("transcript_full.jsonl");

        // >512 KiB valid reply succeeds when within max_bytes and reports TooLarge when over.
        let big = "a".repeat(600 * 1024);
        fs::write(
            &tx,
            format!(
                "{}\n{}\n",
                json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": "hi"}),
                json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": big})
            ),
        )
        .unwrap();
        assert_eq!(
            last_reply_from_transcript(&tx, 1_048_576),
            ReplyRead::Available(big.clone())
        );
        assert_eq!(
            last_reply_from_transcript(&tx, 600 * 1024 - 1),
            ReplyRead::TooLarge
        );

        // Corrupt USER_INPUT line between an earlier reply and an empty current
        // PLANNER_RESPONSE must stop scanning and never leak the earlier reply.
        fs::write(
            &tx,
            format!(
                "{}\n{}\n{{\"step_index\":2,\"type\":\"USER_INPUT\",BROKEN\n{}\n",
                json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": "turn1"}),
                json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "PRIOR_TURN_REPLY"}),
                json!({"step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE", "content": ""})
            ),
        )
        .unwrap();
        assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);

        // Invalid UTF-8 in the tail fails closed for both reply and prompt checks.
        let mut raw = format!(
            "{}\n{}\n",
            json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": "turn1"}),
            json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "PRIOR_TURN_REPLY"})
        )
        .into_bytes();
        raw.extend_from_slice(b"{\"type\":\"USER_INPUT\",\"content\":\"\xff\xfe\"}\n");
        fs::write(&tx, raw).unwrap();
        assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);
        assert_eq!(is_user_prompt_invocation(&tx), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn user_prompt_invocation_distinguishes_prompts_from_wakeups() {
        let dir = scratch("preinv");
        let tx = dir.join("transcript_full.jsonl");
        assert_eq!(is_user_prompt_invocation(&tx), None);

        // Turn 1: ends on USER_INPUT
        fs::write(
            &tx,
            format!(
                "{}\n",
                json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE"})
            ),
        )
        .unwrap();
        assert_eq!(is_user_prompt_invocation(&tx), Some(true));

        // SessionStart injected SYSTEM_MESSAGE before any PLANNER_RESPONSE -> still user prompt
        fs::write(
            &tx,
            format!(
                "{}\n{}\n",
                json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE"}),
                json!({"step_index": 1, "type": "SYSTEM_MESSAGE", "status": "DONE"})
            ),
        )
        .unwrap();
        assert_eq!(is_user_prompt_invocation(&tx), Some(true));

        // Background subagent wakeup: PLANNER_RESPONSE followed by SYSTEM_MESSAGE -> NOT a user prompt
        fs::write(
            &tx,
            format!(
                "{}\n{}\n{}\n",
                json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE"}),
                json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "LAUNCHED"}),
                json!({"step_index": 2, "type": "SYSTEM_MESSAGE", "status": "DONE"})
            ),
        )
        .unwrap();
        assert_eq!(is_user_prompt_invocation(&tx), Some(false));

        // Turn 2: new USER_INPUT appended -> user prompt again
        let next = format!(
            "{}{}\n",
            fs::read_to_string(&tx).unwrap(),
            json!({"step_index": 3, "type": "USER_INPUT", "status": "DONE"})
        );
        fs::write(&tx, next).unwrap();
        assert_eq!(is_user_prompt_invocation(&tx), Some(true));
        let _ = fs::remove_dir_all(dir);
    }

    fn write_spawn_msg(
        brain: &std::path::Path,
        recipient: &str,
        filename: &str,
        sender: &str,
        role: &str,
        type_name: &str,
    ) -> PathBuf {
        let mdir = brain
            .join(recipient)
            .join(".system_generated")
            .join("messages");
        fs::create_dir_all(&mdir).unwrap();
        let args = json!({"Role": role, "TypeName": type_name}).to_string();
        let path = mdir.join(filename);
        fs::write(
            &path,
            serde_json::to_string(&json!({
                "sender": sender,
                "recipient": recipient,
                "sourceMetadata": {
                    "tool": {
                        "conversationId": sender,
                        "toolCall": {
                            "id": "call_1",
                            "name": "invoke_subagent",
                            "argumentsJson": args
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        path
    }

    #[cfg(target_os = "macos")]
    fn run_sql_and_close_wal(db: &std::path::Path, sql: &str) {
        let out = std::process::Command::new("/usr/bin/sqlite3")
            .arg(db)
            .arg(format!("{sql}\nPRAGMA wal_checkpoint(TRUNCATE);"))
            .output()
            .expect("sqlite3 binary available on macOS");
        assert!(
            out.status.success(),
            "sqlite3 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Match non-persisted WAL clean-close state (as `agy` 1.5.16 leaves
        // on disk when its writer closes: WAL header, no -wal/-shm sidecars).
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{}{suffix}", db.display()));
            let _ = fs::remove_file(sidecar);
        }
    }

    #[test]
    fn subagent_lineage_walks_grandchild_to_root_lead() {
        let dir = scratch("lineage");
        let brain = dir.join("brain");
        let lead = "lead-1111";
        let child = "child-2222";
        let grand = "grand-3333";

        fs::create_dir_all(brain.join(lead)).unwrap();
        write_spawn_msg(&brain, child, "0001.json", lead, "Coordinator", "self");
        write_spawn_msg(&brain, grand, "0001.json", child, "Worker", "research");

        assert_eq!(resolve_subagent_lineage(lead, &brain.join(lead)), None);
        assert_eq!(
            resolve_subagent_lineage(child, &brain.join(child)),
            Some(SubagentLineage {
                root_session_id: lead.into(),
                role: Some("Coordinator".into()),
                type_name: Some("self".into()),
            })
        );
        assert_eq!(
            resolve_subagent_lineage(grand, &brain.join(grand)),
            Some(SubagentLineage {
                root_session_id: lead.into(),
                role: Some("Worker".into()),
                type_name: Some("research".into()),
            })
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn subagent_lineage_rejects_traversal_cycles_and_excess_depth() {
        let dir = scratch("lineage-guard");
        let brain = dir.join("brain");
        let write_spawn = |recipient: &str, sender: &str| {
            write_spawn_msg(&brain, recipient, "spawn.json", sender, "Worker", "self");
        };

        // Path traversal or absolute sender ids fail closed.
        write_spawn("child-rel", "../escape");
        write_spawn("child-abs", "/tmp/escape");
        assert_eq!(
            resolve_subagent_lineage("child-rel", &brain.join("child-rel")),
            None
        );
        assert_eq!(
            resolve_subagent_lineage("child-abs", &brain.join("child-abs")),
            None
        );

        // Cyclic ancestry A -> B -> A fails closed.
        write_spawn("cyc-a", "cyc-b");
        write_spawn("cyc-b", "cyc-a");
        assert_eq!(
            resolve_subagent_lineage("cyc-a", &brain.join("cyc-a")),
            None
        );

        // Depth > MAX_SUBAGENT_DEPTH (8) fails closed instead of returning an intermediate node.
        fs::create_dir_all(brain.join("deep-0")).unwrap();
        for idx in 1..=10 {
            write_spawn(&format!("deep-{idx}"), &format!("deep-{}", idx - 1));
        }
        assert_eq!(
            resolve_subagent_lineage("deep-10", &brain.join("deep-10")),
            None
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn subagent_lineage_finds_earliest_spawn_message_past_32_uuid_files() {
        let dir = scratch("lineage-many");
        let brain = dir.join("brain");
        let lead = "lead-many";
        let child = "child-many";
        fs::create_dir_all(brain.join(lead)).unwrap();
        let mdir = brain.join(child).join(".system_generated").join("messages");

        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Lexicographically late filename, but earliest mtime holds invoke_subagent.
        let spawn_path = write_spawn_msg(
            &brain,
            child,
            "ffffffff-ffff-4fff-8fff-ffffffffffff.json",
            lead,
            "Scout",
            "research",
        );
        fs::File::options()
            .write(true)
            .open(&spawn_path)
            .unwrap()
            .set_modified(base_time)
            .unwrap();

        // Write 40 newer messages with lexicographically earlier filenames.
        for idx in 0..40u64 {
            let p = mdir.join(format!("00000000-0000-4000-8000-{idx:012}.json"));
            fs::write(
                &p,
                serde_json::to_string(&json!({
                    "sender": lead,
                    "sourceMetadata": { "tool": { "toolCall": { "name": "send_message" } } }
                }))
                .unwrap(),
            )
            .unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(base_time + Duration::from_secs(idx + 1))
                .unwrap();
        }

        assert_eq!(
            resolve_subagent_lineage(child, &brain.join(child)),
            Some(SubagentLineage {
                root_session_id: lead.into(),
                role: Some("Scout".into()),
                type_name: Some("research".into()),
            })
        );

        // When the root lead has a transcript.jsonl starting with USER_INPUT,
        // lineage resolution short-circuits without reading the lead's
        // messages/ directory (verified by placing a decoy invoke_subagent
        // message inside it).
        let lead_logs = brain.join(lead).join(".system_generated").join("logs");
        fs::create_dir_all(&lead_logs).unwrap();
        fs::write(
            lead_logs.join("transcript.jsonl"),
            format!(
                "{}\n",
                json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "hi"})
            ),
        )
        .unwrap();
        let lead_msgs = brain.join(lead).join(".system_generated").join("messages");
        fs::create_dir_all(&lead_msgs).unwrap();
        fs::write(
            lead_msgs.join("decoy.json"),
            serde_json::to_string(&json!({
                "sender": "decoy-parent",
                "sourceMetadata": {
                    "tool": {
                        "conversationId": "decoy-parent",
                        "toolCall": { "name": "invoke_subagent", "argumentsJson": "{}" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            resolve_subagent_lineage(child, &brain.join(child)),
            Some(SubagentLineage {
                root_session_id: lead.into(),
                role: Some("Scout".into()),
                type_name: Some("research".into()),
            })
        );
        // Subagents start transcript.jsonl with SYSTEM_MESSAGE, so they still
        // scan their own messages/ directory to find their parent.
        let child_logs = brain.join(child).join(".system_generated").join("logs");
        fs::create_dir_all(&child_logs).unwrap();
        fs::write(
            child_logs.join("transcript.jsonl"),
            format!(
                "{}\n",
                json!({"step_index": 0, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "content": "prompt"})
            ),
        )
        .unwrap();
        assert_eq!(
            resolve_subagent_lineage(child, &brain.join(child)),
            Some(SubagentLineage {
                root_session_id: lead.into(),
                role: Some("Scout".into()),
                type_name: Some("research".into()),
            })
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn app_data_paths_derive_from_transcript_or_home() {
        let tx = "/tmp/agy-app/brain/conv-1/.system_generated/logs/transcript_full.jsonl";
        assert_eq!(
            app_data_dir(Some(tx), Some("/Users/x")),
            Some(PathBuf::from("/tmp/agy-app"))
        );
        assert_eq!(
            status_db_paths(Some(tx), Some("/Users/x"), Some("conv-1")),
            Some((
                PathBuf::from("/tmp/agy-app/conversation_summaries.db"),
                Some(PathBuf::from("/tmp/agy-app/conversations/conv-1.db")),
            ))
        );
        assert_eq!(
            status_db_paths(Some(tx), Some("/Users/x"), Some("../escape")),
            Some((
                PathBuf::from("/tmp/agy-app/conversation_summaries.db"),
                None,
            ))
        );
        assert_eq!(
            status_db_paths(None, Some("/Users/x"), None),
            Some((
                PathBuf::from("/Users/x/.gemini/antigravity-cli/conversation_summaries.db"),
                None,
            ))
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_read_status_reports_platform_unsupported() {
        let dir = scratch("non-macos");
        assert_eq!(
            read_status(&dir.join("summaries.db"), None, "conv-1", 0),
            Reading::Unreadable(Unreadable::PlatformUnsupported)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_status_tracks_running_nfi_idle_and_canceled_steps() {
        use std::process::Command;

        let dir = scratch("sqlite");
        let summaries = dir.join("conversation_summaries.db");
        let conv = dir.join("conv-1.db");

        let run_sql = |db: &PathBuf, sql: &str| {
            let status = Command::new("/usr/bin/sqlite3")
                .arg(db)
                .arg(sql)
                .status()
                .expect("sqlite3 binary available on macOS");
            assert!(status.success(), "sqlite3 failed on {sql}");
        };

        run_sql(
            &summaries,
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT NOT NULL, not_fully_idle INTEGER NOT NULL);
             INSERT INTO conversation_summaries VALUES ('conv-1', 'CASCADE_RUN_STATUS_RUNNING', 1);",
        );
        run_sql(
            &conv,
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER NOT NULL);
             INSERT INTO steps VALUES (0, 3), (1, 8);",
        );
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-1", 1),
            Reading::Working
        );
        assert_eq!(
            read_status(&summaries, None, "missing-conv", 0),
            Reading::Absent
        );

        // Background subagent wait: IDLE with not_fully_idle=1 stays Working.
        run_sql(
            &summaries,
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=1 WHERE conversation_id='conv-1';",
        );
        run_sql(&conv, "UPDATE steps SET status=3 WHERE idx=1;");
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-1", 1),
            Reading::Working
        );

        // A canceled step (status=6, e.g. killed background command) while
        // summaries still reports not_fully_idle=1 stays Working until the
        // summary settles to IDLE with not_fully_idle=0, when it reads Canceled.
        run_sql(&conv, "INSERT INTO steps VALUES (2, 6);");
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-1", 1),
            Reading::Working
        );
        run_sql(
            &summaries,
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=0 WHERE conversation_id='conv-1';",
        );
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-1", 1),
            Reading::Canceled
        );

        // ERROR (7) is quiescent, not active: IDLE with not_fully_idle=0 -> Idle.
        run_sql(&conv, "INSERT INTO steps VALUES (3, 7);");
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-1", 3),
            Reading::Idle
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_wal_cleanly_closed_db_reads_working_idle_and_canceled() {
        let dir = scratch("sqlite-wal");
        let summaries = dir.join("conversation_summaries.db");
        let conv = dir.join("conv-wal.db");

        run_sql_and_close_wal(
            &summaries,
            "PRAGMA journal_mode=WAL;
             CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT NOT NULL, not_fully_idle INTEGER NOT NULL);
             INSERT INTO conversation_summaries VALUES ('conv-wal', 'CASCADE_RUN_STATUS_RUNNING', 1);",
        );
        run_sql_and_close_wal(
            &conv,
            "PRAGMA journal_mode=WAL;
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER NOT NULL);
             INSERT INTO steps VALUES (0, 3), (1, 9);",
        );
        assert!(!PathBuf::from(format!("{}-wal", summaries.display())).exists());
        assert!(!PathBuf::from(format!("{}-wal", conv.display())).exists());
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-wal", 1),
            Reading::Working
        );

        run_sql_and_close_wal(
            &summaries,
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=0 WHERE conversation_id='conv-wal';",
        );
        run_sql_and_close_wal(&conv, "UPDATE steps SET status=6 WHERE idx=1;");
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-wal", 1),
            Reading::Canceled
        );

        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-wal", 2),
            Reading::Idle
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// A `CortexStep` payload holding field 1, then `requested_interaction`
    /// (field 56) wrapping a `permission` member (field 21), then field 140.
    const WAITING_PAYLOAD: &str = "0801C20305AA01020801E00800";
    /// The same step once its prompt was approved: field 56 is gone.
    const ANSWERED_PAYLOAD: &str = "0801E00800";

    #[cfg(target_os = "macos")]
    #[test]
    fn step_payload_names_an_interaction_only_when_it_parses_and_holds_one() {
        use super::platform::requests_interaction;

        let bytes = |hex: &str| -> Vec<u8> {
            (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect()
        };
        assert!(requests_interaction(&bytes(WAITING_PAYLOAD)));
        assert!(!requests_interaction(&bytes(ANSWERED_PAYLOAD)));
        assert!(!requests_interaction(&[]));
        // An empty field 56 names nothing.
        assert!(!requests_interaction(&bytes("0801C20300")));
        // A field 56 whose length runs past the payload, a varint that never
        // ends, and a group wire type do not parse.
        assert!(!requests_interaction(&bytes("0801C20305AA01")));
        assert!(!requests_interaction(&bytes("08FFFFFFFFFFFFFFFFFFFF")));
        assert!(!requests_interaction(&bytes("C20305AA010208010B")));
        // Fixed-width fields are skipped by their width.
        assert!(requests_interaction(&bytes("0D01020304C20301AA")));
        assert!(!requests_interaction(&bytes("0D010203")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_waiting_step_reads_waiting_only_with_a_requested_interaction() {
        let dir = scratch("sqlite-waiting");
        let summaries = dir.join("conversation_summaries.db");
        let conv = dir.join("conv-wait.db");
        let reading = || read_status(&summaries, Some(&conv), "conv-wait", 1);

        run_sql_and_close_wal(
            &summaries,
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT NOT NULL, not_fully_idle INTEGER NOT NULL);
             INSERT INTO conversation_summaries VALUES ('conv-wait', 'CASCADE_RUN_STATUS_RUNNING', 1);",
        );
        run_sql_and_close_wal(
            &conv,
            &format!(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER NOT NULL, step_payload BLOB);
                 INSERT INTO steps VALUES (0, 9, X'{WAITING_PAYLOAD}'), (1, 9, X'{WAITING_PAYLOAD}'), (2, 1, X'{ANSWERED_PAYLOAD}');"
            ),
        );
        // A step before the turn's first is not this turn's wait.
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-wait", 2),
            Reading::Working
        );
        // The waiting step wins over the pending step queued behind it.
        assert_eq!(reading(), Reading::Waiting { step: 1 });

        run_sql_and_close_wal(
            &conv,
            "UPDATE steps SET idx = 3 WHERE idx = 1;
             UPDATE steps SET idx = 1 WHERE idx = 2;",
        );
        // Also when the pending step comes first.
        assert_eq!(reading(), Reading::Waiting { step: 3 });

        // Answered: running again, field 56 gone.
        run_sql_and_close_wal(
            &conv,
            &format!(
                "UPDATE steps SET status = 2, step_payload = X'{ANSWERED_PAYLOAD}' WHERE idx = 3;"
            ),
        );
        assert_eq!(reading(), Reading::Working);

        // A status this reader does not know reads unreadable, unless an
        // active step comes before it.
        run_sql_and_close_wal(&conv, "INSERT INTO steps VALUES (4, 10, NULL);");
        assert_eq!(reading(), Reading::Working);
        run_sql_and_close_wal(&conv, "UPDATE steps SET status = 3 WHERE idx IN (1, 3);");
        assert_eq!(reading(), Reading::Unreadable(Unreadable::UnknownStatus));
        run_sql_and_close_wal(
            &conv,
            "DELETE FROM steps WHERE idx = 4; UPDATE steps SET status = 2 WHERE idx = 3;",
        );

        // Waiting with no interaction, or with no payload, is only working.
        run_sql_and_close_wal(
            &conv,
            &format!(
                "UPDATE steps SET status = 9, step_payload = X'{ANSWERED_PAYLOAD}' WHERE idx = 3;"
            ),
        );
        assert_eq!(reading(), Reading::Working);
        run_sql_and_close_wal(
            &conv,
            "UPDATE steps SET status = 9, step_payload = NULL WHERE idx = 3;",
        );
        assert_eq!(reading(), Reading::Working);

        // Refused from the menu: the step ends in ERROR (7) and the summary
        // settles, which reads idle.
        run_sql_and_close_wal(&conv, "UPDATE steps SET status = 7 WHERE idx >= 1;");
        run_sql_and_close_wal(
            &summaries,
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0;",
        );
        assert_eq!(reading(), Reading::Idle);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_unreadable_or_symlinked_dbs_fail_closed() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        let dir = scratch("sqlite-guard");
        let summaries = dir.join("conversation_summaries.db");
        let conv_corrupt = dir.join("conv-corrupt.db");
        let conv_real = dir.join("conv-real.db");
        let conv_link = dir.join("conv-link.db");
        let summaries_link = dir.join("summaries-link.db");

        let status = Command::new("/usr/bin/sqlite3")
            .arg(&summaries)
            .arg("CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT NOT NULL, not_fully_idle INTEGER NOT NULL);
                  INSERT INTO conversation_summaries VALUES ('conv-1', 'CASCADE_RUN_STATUS_IDLE', 0);")
            .status()
            .unwrap();
        assert!(status.success());

        // Corrupt conv_db must fail closed instead of falling through to Idle.
        fs::write(&conv_corrupt, b"not a sqlite database").unwrap();
        assert!(matches!(
            read_status(&summaries, Some(&conv_corrupt), "conv-1", 0),
            Reading::Unreadable(_)
        ));

        // Symlinked conv_db and summaries_db return Foreign.
        fs::write(&conv_real, b"").unwrap();
        symlink(&conv_real, &conv_link).unwrap();
        symlink(&summaries, &summaries_link).unwrap();
        assert_eq!(
            read_status(&summaries, Some(&conv_link), "conv-1", 0),
            Reading::Unreadable(Unreadable::Foreign)
        );
        assert_eq!(
            read_status(&summaries_link, None, "conv-1", 0),
            Reading::Unreadable(Unreadable::Foreign)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn transcript_readers_fail_closed_on_missing_type_and_newline_aligned_truncation() {
        let dir = scratch("tx-fail-closed");
        let tx = dir.join("transcript_full.jsonl");

        // JSON object missing/non-string "type" stops reverse reply scan instead
        // of falling through to PRIOR_REPLY.
        for bad_row in [
            json!({"step_index": 2, "status": "DONE", "content": "missing type"}),
            json!({"step_index": 2, "type": null, "status": "DONE"}),
            json!({"step_index": 2, "type": 42, "status": "DONE"}),
        ] {
            fs::write(
                &tx,
                format!(
                    "{}\n{}\n{}\n{}\n",
                    json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": "t1"}),
                    json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "PRIOR_REPLY"}),
                    bad_row,
                    json!({"step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE", "content": ""})
                ),
            )
            .unwrap();
            assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);
        }

        // >512 KiB transcript where truncation lands right on a newline boundary
        // after an earlier PLANNER_RESPONSE must return None (never Some(true)).
        let earlier = format!(
            "{}\n{}\n",
            json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": "t1"}),
            json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "done"})
        );
        let tail_template = format!(
            "{}\n{}\n",
            json!({"step_index": 2, "type": "USER_INPUT", "status": "DONE", "content": ""}),
            json!({"step_index": 3, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "msg"})
        );
        let pad_len = super::TRANSCRIPT_PROMPT_WINDOW_BYTES - tail_template.len();
        let tail = format!(
            "{}\n{}\n",
            json!({"step_index": 2, "type": "USER_INPUT", "status": "DONE", "content": "x".repeat(pad_len)}),
            json!({"step_index": 3, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "msg"})
        );
        assert_eq!(tail.len(), super::TRANSCRIPT_PROMPT_WINDOW_BYTES);
        let content = format!("{earlier}{tail}");
        assert_eq!(
            content.as_bytes()[content.len() - super::TRANSCRIPT_PROMPT_WINDOW_BYTES - 1],
            b'\n'
        );
        fs::write(&tx, &content).unwrap();
        let tail_read = super::read_tail_bytes(&tx, super::TRANSCRIPT_PROMPT_WINDOW_BYTES)
            .expect("newline-aligned tail should read");
        assert!(tail_read.omitted_prefix && !tail_read.partial_first_line);
        assert_eq!(is_user_prompt_invocation(&tx), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_non_ascii_wal_paths_unknown_statuses_and_nonempty_wal_guard() {
        let dir = scratch("sqlite-utf8-status");
        let nested = dir.join("café 用户 %20#?");
        fs::create_dir_all(&nested).unwrap();
        let summaries = nested.join("conversation_summaries.db");
        let conv = nested.join("conv-utf8.db");

        run_sql_and_close_wal(
            &summaries,
            "PRAGMA journal_mode=WAL;
             CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT, not_fully_idle INTEGER);
             INSERT INTO conversation_summaries VALUES ('conv-utf8', 'CASCADE_RUN_STATUS_IDLE', 0);",
        );
        run_sql_and_close_wal(
            &conv,
            "PRAGMA journal_mode=WAL;
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, status);
             INSERT INTO steps VALUES (0, 3), (1, 9);",
        );
        // Cleanly-closed WAL under non-ASCII UTF-8 + URI-special characters reads cleanly.
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-utf8", 1),
            Reading::Working
        );

        // Non-empty -wal in a read-only directory forces SQLITE_CANTOPEN on the
        // primary handle (cannot create -shm) and refuses the immutable=1 fallback.
        use std::os::unix::fs::PermissionsExt;
        let conv_wal = PathBuf::from(format!("{}-wal", conv.display()));
        fs::write(&conv_wal, vec![0x37u8; 4096]).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
        let wal_guard_reading = read_status(&summaries, Some(&conv), "conv-utf8", 1);
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_file(&conv_wal);
        assert_eq!(
            wal_guard_reading,
            Reading::Unreadable(Unreadable::ReadFailed)
        );

        // Unknown integer (99), TEXT, and NULL in steps.status fail closed as UnknownStatus
        // (both alone and alongside a CANCELED=6 step).
        for bad_sql in [
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 99);",
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 6), (2, 99);",
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 'CORTEX_STEP_STATUS_WAITING');",
            "DELETE FROM steps; INSERT INTO steps VALUES (1, NULL);",
        ] {
            run_sql_and_close_wal(&conv, bad_sql);
            assert_eq!(
                read_status(&summaries, Some(&conv), "conv-utf8", 1),
                Reading::Unreadable(Unreadable::UnknownStatus),
                "expected UnknownStatus for {bad_sql}"
            );
        }

        // NULL, BLOB, and unknown text in conversation_summaries.status, as
        // well as NULL, TEXT, REAL, and BLOB in not_fully_idle, fail closed as
        // UnknownStatus instead of coercing to `Idle`.
        run_sql_and_close_wal(&conv, "DELETE FROM steps; INSERT INTO steps VALUES (1, 3);");
        for bad_summary in [
            "UPDATE conversation_summaries SET status=NULL, not_fully_idle=0 WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status=CAST('CASCADE_RUN_STATUS_IDLE' AS BLOB), not_fully_idle=0 WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_FUTURE', not_fully_idle=0 WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE' || char(0) || 'INVALID', not_fully_idle=0 WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=NULL WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle='true' WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=0.5 WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=X'00' WHERE conversation_id='conv-utf8';",
        ] {
            run_sql_and_close_wal(&summaries, bad_summary);
            assert_eq!(
                read_status(&summaries, Some(&conv), "conv-utf8", 1),
                Reading::Unreadable(Unreadable::UnknownStatus),
                "expected UnknownStatus for {bad_summary}"
            );
        }

        // Valid integer not_fully_idle still distinguishes Working (nonzero) from Idle (0).
        run_sql_and_close_wal(
            &summaries,
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=1 WHERE conversation_id='conv-utf8';",
        );
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-utf8", 1),
            Reading::Working
        );
        run_sql_and_close_wal(
            &summaries,
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=0 WHERE conversation_id='conv-utf8';",
        );
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-utf8", 1),
            Reading::Idle
        );

        // An earlier canceled tool step (status=6) in steps must not override
        // an active summary row (IDLE + not_fully_idle=1 while waiting on
        // subagents, or RUNNING between steps) or a malformed summary row; it
        // reports Canceled only once the summary is IDLE+0 or absent.
        run_sql_and_close_wal(
            &conv,
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 6), (2, 3);",
        );
        for active_summary in [
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=1 WHERE conversation_id='conv-utf8';",
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_RUNNING', not_fully_idle=0 WHERE conversation_id='conv-utf8';",
        ] {
            run_sql_and_close_wal(&summaries, active_summary);
            assert_eq!(
                read_status(&summaries, Some(&conv), "conv-utf8", 1),
                Reading::Working,
                "canceled step must not preempt {active_summary}"
            );
        }
        run_sql_and_close_wal(
            &summaries,
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle='true' WHERE conversation_id='conv-utf8';",
        );
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-utf8", 1),
            Reading::Unreadable(Unreadable::UnknownStatus)
        );
        run_sql_and_close_wal(
            &summaries,
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=0 WHERE conversation_id='conv-utf8';",
        );
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-utf8", 1),
            Reading::Canceled
        );
        run_sql_and_close_wal(
            &summaries,
            "DELETE FROM conversation_summaries WHERE conversation_id='conv-utf8';",
        );
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-utf8", 1),
            Reading::Canceled
        );
        let _ = fs::remove_dir_all(dir);
    }
}
