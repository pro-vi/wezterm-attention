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

enum TailStep<T> {
    Continue,
    Stop(T),
}

fn scan_tail_jsonl<T>(
    tail: &TailBytes,
    on_partial: impl FnOnce(bool) -> T,
    mut on_step: impl FnMut(&Value, &str) -> TailStep<T>,
    on_malformed: impl FnOnce() -> T,
) -> Option<T> {
    let mut lines = tail.bytes.rsplit(|&byte| byte == b'\n').peekable();
    let mut saw_complete_line = false;
    while let Some(raw) = lines.next() {
        let is_first = lines.peek().is_none();
        let trimmed = raw.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if is_first && tail.partial_first_line {
            return Some(on_partial(saw_complete_line));
        }
        saw_complete_line = true;
        let Some(step) = parse_jsonl_object(trimmed) else {
            return Some(on_malformed());
        };
        let Some(step_type) = step.get("type").and_then(Value::as_str) else {
            return Some(on_malformed());
        };
        if let TailStep::Stop(result) = on_step(&step, step_type) {
            return Some(result);
        }
    }
    None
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
    scan_tail_jsonl(
        &tail,
        |saw| {
            if saw {
                ReplyRead::Absent
            } else {
                ReplyRead::TooLarge
            }
        },
        |step, step_type| match step_type {
            "USER_INPUT" | "ERROR_MESSAGE" => TailStep::Stop(ReplyRead::Absent),
            "PLANNER_RESPONSE" => match step.get("content").and_then(Value::as_str) {
                Some(content) if !content.is_empty() && content.len() > max_text_bytes => {
                    TailStep::Stop(ReplyRead::TooLarge)
                }
                Some(content) if !content.is_empty() => {
                    TailStep::Stop(ReplyRead::Available(content.to_owned()))
                }
                _ => TailStep::Continue,
            },
            _ => TailStep::Continue,
        },
        || ReplyRead::Absent,
    )
    .unwrap_or(ReplyRead::Absent)
}

/// Whether the last row of `transcript_full.jsonl` is an `ERROR_MESSAGE` step,
/// which a hook that ends a turn with a block message leaves last (`agy`
/// 1.5.16 probe, where that `Stop` also carried an empty `error`). `false` when
/// the last row cannot be read whole.
pub fn ends_on_error_message(path: &Path) -> bool {
    let Some(tail) = read_tail_bytes(path, TRANSCRIPT_PROMPT_WINDOW_BYTES) else {
        return false;
    };
    scan_tail_jsonl(
        &tail,
        |_| false,
        |_, step_type| TailStep::Stop(step_type == "ERROR_MESSAGE"),
        || false,
    )
    .unwrap_or(false)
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
    let mut state = Scan::Tail;
    scan_tail_jsonl(
        &tail,
        |_| None,
        |_, step_type| match (&state, step_type) {
            (Scan::Tail, "USER_INPUT") => TailStep::Stop(Some(true)),
            (Scan::Tail, "SYSTEM_MESSAGE") => {
                state = Scan::SystemTail;
                TailStep::Continue
            }
            (Scan::SystemTail, "SYSTEM_MESSAGE") => TailStep::Continue,
            (Scan::SystemTail, "USER_INPUT") => {
                state = Scan::UserBeforeSystem;
                TailStep::Continue
            }
            (Scan::Tail | Scan::SystemTail, _) => TailStep::Stop(Some(false)),
            (Scan::UserBeforeSystem, "PLANNER_RESPONSE") => TailStep::Stop(Some(false)),
            (Scan::UserBeforeSystem, _) => TailStep::Continue,
        },
        || None,
    )
    .unwrap_or_else(|| {
        (matches!(state, Scan::UserBeforeSystem) && !tail.omitted_prefix).then_some(true)
    })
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

    impl StmtGuard {
        fn bind_text(&self, idx: c_int, value: &str) -> Result<(), c_int> {
            let len = c_int::try_from(value.len()).map_err(|_| SQLITE_ERROR)?;
            // SAFETY: `self.0` is prepared; `value` stays valid across bind with SQLITE_TRANSIENT.
            let rc = unsafe {
                sqlite3_bind_text(
                    self.0,
                    idx,
                    value.as_ptr().cast::<c_char>(),
                    len,
                    SQLITE_TRANSIENT as *const c_void,
                )
            };
            if rc == SQLITE_OK { Ok(()) } else { Err(rc) }
        }

        fn bind_i64(&self, idx: c_int, value: i64) -> Result<(), c_int> {
            // SAFETY: `self.0` is prepared.
            let rc = unsafe { sqlite3_bind_int64(self.0, idx, value) };
            if rc == SQLITE_OK { Ok(()) } else { Err(rc) }
        }

        fn step_row(&self) -> Result<bool, c_int> {
            // SAFETY: `self.0` is a bound prepared statement.
            match unsafe { sqlite3_step(self.0) } {
                SQLITE_ROW => Ok(true),
                SQLITE_DONE => Ok(false),
                rc => Err(rc),
            }
        }

        fn col_i64(&self, col: c_int) -> Option<i64> {
            // SAFETY: called after `step_row()` returned `Ok(true)`; type checked before reading.
            (unsafe { sqlite3_column_type(self.0, col) } == SQLITE_INTEGER)
                .then(|| unsafe { sqlite3_column_int64(self.0, col) })
        }

        fn col_str(&self, col: c_int) -> Option<&str> {
            // SAFETY: called after `step_row()` returned `Ok(true)`; verified SQLITE_TEXT and length.
            unsafe {
                if sqlite3_column_type(self.0, col) != SQLITE_TEXT {
                    return None;
                }
                let ptr = sqlite3_column_text(self.0, col);
                let len = usize::try_from(sqlite3_column_bytes(self.0, col)).ok()?;
                (!ptr.is_null())
                    .then(|| std::str::from_utf8(std::slice::from_raw_parts(ptr, len)).ok())
                    .flatten()
            }
        }

        fn col_blob(&self, col: c_int) -> Option<&[u8]> {
            // SAFETY: called after `step_row()` returned `Ok(true)`; verified SQLITE_BLOB and non-empty length.
            unsafe {
                if sqlite3_column_type(self.0, col) != SQLITE_BLOB {
                    return None;
                }
                let ptr = sqlite3_column_blob(self.0, col).cast::<u8>();
                let len = usize::try_from(sqlite3_column_bytes(self.0, col)).ok()?;
                (!ptr.is_null() && len > 0).then(|| std::slice::from_raw_parts(ptr, len))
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
            if c_int::try_from(conversation_id.len()).is_err() {
                return Ok(Reading::Unreadable(Unreadable::ReadFailed));
            }
            let stmt = prepare_stmt(
                db,
                c"SELECT status, not_fully_idle FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
            )?;
            stmt.bind_text(1, conversation_id)?;
            if !stmt.step_row()? {
                return Ok(Reading::Absent);
            }
            let (Some(status), Some(not_fully_idle)) = (stmt.col_str(0), stmt.col_i64(1)) else {
                return Ok(Reading::Unreadable(Unreadable::UnknownStatus));
            };
            Ok(match status {
                "CASCADE_RUN_STATUS_RUNNING"
                | "CASCADE_RUN_STATUS_BUSY"
                | "CASCADE_RUN_STATUS_CANCELING" => Reading::Working,
                "CASCADE_RUN_STATUS_IDLE" if not_fully_idle != 0 => Reading::Working,
                "CASCADE_RUN_STATUS_IDLE" => Reading::Idle,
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
    /// the statuses, so a `steps` table without `step_payload` (`SQLITE_ERROR`)
    /// still gives the statuses and names no waiting step.
    fn waiting_step(db: *mut Sqlite3, initial_step_count: i64) -> Result<Option<i64>, c_int> {
        let stmt = match prepare_stmt(
            db,
            c"SELECT idx, step_payload FROM steps WHERE idx >= ?1 AND status = ?2 ORDER BY idx ASC",
        ) {
            Ok(stmt) => stmt,
            Err(SQLITE_ERROR) => return Ok(None),
            Err(rc) => return Err(rc),
        };
        stmt.bind_i64(1, initial_step_count)?;
        stmt.bind_i64(2, STEP_STATUS_WAITING)?;
        while stmt.step_row()? {
            if let (Some(idx), Some(payload)) = (stmt.col_i64(0), stmt.col_blob(1))
                && requests_interaction(payload)
            {
                return Ok(Some(idx));
            }
        }
        Ok(None)
    }

    fn read_conv_steps(conv_db: &Path, initial_step_count: i64) -> Reading {
        let query = |db: *mut Sqlite3| -> Result<Reading, c_int> {
            let stmt = prepare_stmt(
                db,
                c"SELECT status FROM steps WHERE idx >= ?1 ORDER BY idx ASC",
            )?;
            stmt.bind_i64(1, initial_step_count)?;
            let (mut saw_canceled, mut saw_active, mut saw_waiting) = (false, false, false);
            while stmt.step_row()? {
                match stmt.col_i64(0) {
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
                    Some(STEP_STATUS_CANCELED | STEP_STATUS_INTERRUPTED) => saw_canceled = true,
                    Some(
                        STEP_STATUS_UNSPECIFIED
                        | STEP_STATUS_DONE
                        | STEP_STATUS_INVALID
                        | STEP_STATUS_CLEARED
                        | STEP_STATUS_ERROR,
                    ) => {}
                    _ if saw_active => {}
                    _ => return Ok(Reading::Unreadable(Unreadable::UnknownStatus)),
                }
            }
            drop(stmt);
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
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{
        Reading, ReplyRead, SubagentLineage, Unreadable, app_data_dir, is_user_prompt_invocation,
        last_reply_from_transcript, read_status, resolve_subagent_lineage, status_db_paths,
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("attention-agy-{name}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn join(&self, path: &str) -> PathBuf {
            self.0.join(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn step_row(step_index: usize, kind: &str, content: Option<&str>) -> Value {
        let mut row = json!({"step_index": step_index, "type": kind, "status": "DONE"});
        if let Some(content) = content {
            row["content"] = json!(content);
        }
        row
    }

    fn write_jsonl(path: &Path, rows: &[Value]) {
        let body = rows
            .iter()
            .map(|value| serde_json::to_string(value).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(path, body).unwrap();
    }

    #[test]
    fn tail_reply_reads_normal_continuation_and_stops_at_error_message() {
        let dir = Scratch::new("reply");
        let tx = dir.join("transcript_full.jsonl");
        let mut lines = vec![
            step_row(0, "USER_INPUT", Some("hi")),
            step_row(1, "PLANNER_RESPONSE", Some("")),
            step_row(2, "GENERIC", Some("tool")),
            step_row(3, "PLANNER_RESPONSE", Some("FIRST_REPLY")),
        ];
        write_jsonl(&tx, &lines);
        assert_eq!(
            last_reply_from_transcript(&tx, 1024),
            ReplyRead::Available("FIRST_REPLY".into())
        );
        assert_eq!(last_reply_from_transcript(&tx, 4), ReplyRead::TooLarge);

        // Appending a terminated turn with ERROR_MESSAGE must not leak FIRST_REPLY.
        lines.push(step_row(4, "USER_INPUT", Some("next")));
        lines.push(step_row(5, "ERROR_MESSAGE", Some("")));
        write_jsonl(&tx, &lines);
        assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);
    }

    #[test]
    fn tail_reply_handles_large_replies_invalid_utf8_and_corrupt_turn_boundary() {
        let dir = Scratch::new("reply-edge");
        let tx = dir.join("transcript_full.jsonl");

        // >512 KiB valid reply succeeds when within max_bytes and reports TooLarge when over.
        let big = "a".repeat(600 * 1024);
        write_jsonl(
            &tx,
            &[
                step_row(0, "USER_INPUT", Some("hi")),
                step_row(1, "PLANNER_RESPONSE", Some(&big)),
            ],
        );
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
                step_row(0, "USER_INPUT", Some("turn1")),
                step_row(1, "PLANNER_RESPONSE", Some("PRIOR_TURN_REPLY")),
                step_row(3, "PLANNER_RESPONSE", Some(""))
            ),
        )
        .unwrap();
        assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);

        // Invalid UTF-8 in the tail fails closed for both reply and prompt checks.
        let mut raw = format!(
            "{}\n{}\n",
            step_row(0, "USER_INPUT", Some("turn1")),
            step_row(1, "PLANNER_RESPONSE", Some("PRIOR_TURN_REPLY"))
        )
        .into_bytes();
        raw.extend_from_slice(b"{\"type\":\"USER_INPUT\",\"content\":\"\xff\xfe\"}\n");
        fs::write(&tx, raw).unwrap();
        assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);
        assert_eq!(is_user_prompt_invocation(&tx), None);
    }

    #[test]
    fn user_prompt_invocation_distinguishes_prompts_from_wakeups() {
        let dir = Scratch::new("preinv");
        let tx = dir.join("transcript_full.jsonl");
        assert_eq!(is_user_prompt_invocation(&tx), None);

        // Turn 1: ends on USER_INPUT; SessionStart SYSTEM_MESSAGE before PLANNER_RESPONSE stays a prompt;
        // background wakeup after PLANNER_RESPONSE is not; new USER_INPUT is a prompt again.
        for (rows, expected) in [
            (vec![step_row(0, "USER_INPUT", None)], Some(true)),
            (
                vec![
                    step_row(0, "USER_INPUT", None),
                    step_row(1, "SYSTEM_MESSAGE", None),
                ],
                Some(true),
            ),
            (
                vec![
                    step_row(0, "USER_INPUT", None),
                    step_row(1, "PLANNER_RESPONSE", Some("LAUNCHED")),
                    step_row(2, "SYSTEM_MESSAGE", None),
                ],
                Some(false),
            ),
            (
                vec![
                    step_row(0, "USER_INPUT", None),
                    step_row(1, "PLANNER_RESPONSE", Some("LAUNCHED")),
                    step_row(2, "SYSTEM_MESSAGE", None),
                    step_row(3, "USER_INPUT", None),
                ],
                Some(true),
            ),
        ] {
            write_jsonl(&tx, &rows);
            assert_eq!(is_user_prompt_invocation(&tx), expected);
        }
    }

    fn write_spawn_msg(
        brain: &Path,
        recipient: &str,
        filename: &str,
        sender: &str,
        role: &str,
        type_name: &str,
    ) -> PathBuf {
        let mdir = brain.join(recipient).join(".system_generated/messages");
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
    fn run_sql(db: &Path, sql: &str) {
        let out = std::process::Command::new("/usr/bin/sqlite3")
            .arg(db)
            .arg(sql)
            .output()
            .expect("sqlite3 binary available on macOS");
        assert!(
            out.status.success(),
            "sqlite3 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    fn run_sql_and_close_wal(db: &Path, sql: &str) {
        run_sql(db, &format!("{sql}\nPRAGMA wal_checkpoint(TRUNCATE);"));
        // Match non-persisted WAL clean-close state (as `agy` 1.5.16 leaves
        // on disk when its writer closes: WAL header, no -wal/-shm sidecars).
        for suffix in ["-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", db.display()));
        }
    }

    #[cfg(target_os = "macos")]
    fn init_summary(db: &Path, wal: bool, id: &str, status: &str, nfi: i64) {
        let pragma = if wal {
            "PRAGMA journal_mode=WAL;\n"
        } else {
            ""
        };
        let sql = format!(
            "{pragma}CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, status TEXT, not_fully_idle INTEGER);
             INSERT INTO conversation_summaries VALUES ('{id}', '{status}', {nfi});"
        );
        if wal {
            run_sql_and_close_wal(db, &sql);
        } else {
            run_sql(db, &sql);
        }
    }

    #[cfg(target_os = "macos")]
    fn set_summary(db: &Path, wal: bool, id: &str, status_expr: &str, nfi_expr: &str) {
        let sql = format!(
            "UPDATE conversation_summaries SET status={status_expr}, not_fully_idle={nfi_expr} WHERE conversation_id='{id}';"
        );
        if wal {
            run_sql_and_close_wal(db, &sql);
        } else {
            run_sql(db, &sql);
        }
    }

    #[test]
    fn subagent_lineage_walks_grandchild_to_root_lead() {
        let dir = Scratch::new("lineage");
        let brain = dir.join("brain");
        let (lead, child, grand) = ("lead-1111", "child-2222", "grand-3333");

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
    }

    #[test]
    fn subagent_lineage_rejects_traversal_cycles_and_excess_depth() {
        let dir = Scratch::new("lineage-guard");
        let brain = dir.join("brain");
        let write_spawn = |recipient: &str, sender: &str| {
            write_spawn_msg(&brain, recipient, "spawn.json", sender, "Worker", "self");
        };

        // Path traversal, absolute sender ids, cyclic ancestry, and depth > MAX_SUBAGENT_DEPTH (8) fail closed.
        write_spawn("child-rel", "../escape");
        write_spawn("child-abs", "/tmp/escape");
        write_spawn("cyc-a", "cyc-b");
        write_spawn("cyc-b", "cyc-a");
        fs::create_dir_all(brain.join("deep-0")).unwrap();
        for idx in 1..=10 {
            write_spawn(&format!("deep-{idx}"), &format!("deep-{}", idx - 1));
        }
        for rejected in ["child-rel", "child-abs", "cyc-a", "deep-10"] {
            assert_eq!(
                resolve_subagent_lineage(rejected, &brain.join(rejected)),
                None,
                "{rejected}"
            );
        }
    }

    #[test]
    fn subagent_lineage_finds_earliest_spawn_message_past_32_uuid_files() {
        let dir = Scratch::new("lineage-many");
        let brain = dir.join("brain");
        let (lead, child) = ("lead-many", "child-many");
        fs::create_dir_all(brain.join(lead)).unwrap();
        let mdir = brain.join(child).join(".system_generated/messages");

        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let set_mtime = |path: &Path, time: SystemTime| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        // Lexicographically late filename, but earliest mtime holds invoke_subagent.
        let spawn_path = write_spawn_msg(
            &brain,
            child,
            "ffffffff-ffff-4fff-8fff-ffffffffffff.json",
            lead,
            "Scout",
            "research",
        );
        set_mtime(&spawn_path, base_time);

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
            set_mtime(&p, base_time + Duration::from_secs(idx + 1));
        }

        let expected = Some(SubagentLineage {
            root_session_id: lead.into(),
            role: Some("Scout".into()),
            type_name: Some("research".into()),
        });
        assert_eq!(
            resolve_subagent_lineage(child, &brain.join(child)),
            expected
        );

        // When the root lead has a transcript.jsonl starting with USER_INPUT,
        // lineage resolution short-circuits without reading the lead's messages/.
        let write_first_log = |conv: &str, row: Value| {
            let logs = brain.join(conv).join(".system_generated/logs");
            fs::create_dir_all(&logs).unwrap();
            write_jsonl(&logs.join("transcript.jsonl"), &[row]);
        };
        write_first_log(
            lead,
            json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "hi"}),
        );
        write_spawn_msg(&brain, lead, "decoy.json", "decoy-parent", "Decoy", "self");
        assert_eq!(
            resolve_subagent_lineage(child, &brain.join(child)),
            expected
        );

        // Subagents start transcript.jsonl with SYSTEM_MESSAGE, so they still scan messages/.
        write_first_log(
            child,
            json!({"step_index": 0, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "content": "prompt"}),
        );
        assert_eq!(
            resolve_subagent_lineage(child, &brain.join(child)),
            expected
        );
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
        let dir = Scratch::new("non-macos");
        assert_eq!(
            read_status(&dir.join("summaries.db"), None, "conv-1", 0),
            Reading::Unreadable(Unreadable::PlatformUnsupported)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_status_tracks_running_nfi_idle_and_canceled_steps() {
        let dir = Scratch::new("sqlite");
        let summaries = dir.join("conversation_summaries.db");
        let conv = dir.join("conv-1.db");

        init_summary(&summaries, false, "conv-1", "CASCADE_RUN_STATUS_RUNNING", 1);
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
        set_summary(
            &summaries,
            false,
            "conv-1",
            "'CASCADE_RUN_STATUS_IDLE'",
            "1",
        );
        run_sql(&conv, "UPDATE steps SET status=3 WHERE idx=1;");
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-1", 1),
            Reading::Working
        );

        // Canceled step stays Working while not_fully_idle=1, then reads Canceled at IDLE+0.
        run_sql(&conv, "INSERT INTO steps VALUES (2, 6);");
        assert_eq!(
            read_status(&summaries, Some(&conv), "conv-1", 1),
            Reading::Working
        );
        set_summary(
            &summaries,
            false,
            "conv-1",
            "'CASCADE_RUN_STATUS_IDLE'",
            "0",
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
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_wal_cleanly_closed_db_reads_working_idle_and_canceled() {
        let dir = Scratch::new("sqlite-wal");
        let summaries = dir.join("conversation_summaries.db");
        let conv = dir.join("conv-wal.db");

        init_summary(
            &summaries,
            true,
            "conv-wal",
            "CASCADE_RUN_STATUS_RUNNING",
            1,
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

        set_summary(
            &summaries,
            true,
            "conv-wal",
            "'CASCADE_RUN_STATUS_IDLE'",
            "0",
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
    }

    /// A `CortexStep` payload holding field 1, then `requested_interaction`
    /// (field 56) wrapping a `permission` member (field 21), then field 140.
    #[cfg(target_os = "macos")]
    const WAITING_PAYLOAD: &str = "0801C20305AA01020801E00800";
    /// The same step once its prompt was approved: field 56 is gone.
    #[cfg(target_os = "macos")]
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
        for (hex, expected) in [
            (WAITING_PAYLOAD, true),
            (ANSWERED_PAYLOAD, false),
            ("", false),
            ("0801C20300", false),
            ("0801C20305AA01", false),
            ("08FFFFFFFFFFFFFFFFFFFF", false),
            ("C20305AA010208010B", false),
            ("0D01020304C20301AA", true),
            ("0D010203", false),
        ] {
            assert_eq!(requests_interaction(&bytes(hex)), expected, "{hex}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_waiting_step_reads_waiting_only_with_a_requested_interaction() {
        let dir = Scratch::new("sqlite-waiting");
        let summaries = dir.join("conversation_summaries.db");
        let conv = dir.join("conv-wait.db");
        let reading = || read_status(&summaries, Some(&conv), "conv-wait", 1);

        init_summary(
            &summaries,
            true,
            "conv-wait",
            "CASCADE_RUN_STATUS_RUNNING",
            1,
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
        assert_eq!(reading(), Reading::Waiting { step: 1 });

        run_sql_and_close_wal(
            &conv,
            "UPDATE steps SET idx = 3 WHERE idx = 1; UPDATE steps SET idx = 1 WHERE idx = 2;",
        );
        assert_eq!(reading(), Reading::Waiting { step: 3 });

        for (sql, expected) in [
            (
                format!(
                    "UPDATE steps SET status = 2, step_payload = X'{ANSWERED_PAYLOAD}' WHERE idx = 3;"
                ),
                Reading::Working,
            ),
            (
                "INSERT INTO steps VALUES (4, 10, NULL);".into(),
                Reading::Working,
            ),
            (
                "UPDATE steps SET status = 3 WHERE idx IN (1, 3);".into(),
                Reading::Unreadable(Unreadable::UnknownStatus),
            ),
            (
                format!(
                    "DELETE FROM steps WHERE idx = 4; UPDATE steps SET status = 9, step_payload = X'{ANSWERED_PAYLOAD}' WHERE idx = 3;"
                ),
                Reading::Working,
            ),
            (
                "UPDATE steps SET status = 9, step_payload = NULL WHERE idx = 3;".into(),
                Reading::Working,
            ),
        ] {
            run_sql_and_close_wal(&conv, &sql);
            assert_eq!(reading(), expected, "{sql}");
        }

        // Refused from the menu: the step ends in ERROR (7) and the summary settles to idle.
        run_sql_and_close_wal(&conv, "UPDATE steps SET status = 7 WHERE idx >= 1;");
        set_summary(
            &summaries,
            true,
            "conv-wait",
            "'CASCADE_RUN_STATUS_IDLE'",
            "0",
        );
        assert_eq!(reading(), Reading::Idle);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_unreadable_or_symlinked_dbs_fail_closed() {
        use std::os::unix::fs::symlink;

        let dir = Scratch::new("sqlite-guard");
        let summaries = dir.join("conversation_summaries.db");
        let conv_corrupt = dir.join("conv-corrupt.db");
        let conv_real = dir.join("conv-real.db");
        let conv_link = dir.join("conv-link.db");
        let summaries_link = dir.join("summaries-link.db");

        init_summary(&summaries, false, "conv-1", "CASCADE_RUN_STATUS_IDLE", 0);

        fs::write(&conv_corrupt, b"not a sqlite database").unwrap();
        assert!(matches!(
            read_status(&summaries, Some(&conv_corrupt), "conv-1", 0),
            Reading::Unreadable(_)
        ));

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
    }

    #[test]
    fn transcript_readers_fail_closed_on_missing_type_and_newline_aligned_truncation() {
        let dir = Scratch::new("tx-fail-closed");
        let tx = dir.join("transcript_full.jsonl");

        // JSON object missing/non-string "type" stops reverse reply scan instead of leaking PRIOR_REPLY.
        for bad_row in [
            json!({"step_index": 2, "status": "DONE", "content": "missing type"}),
            json!({"step_index": 2, "type": null, "status": "DONE"}),
            json!({"step_index": 2, "type": 42, "status": "DONE"}),
        ] {
            write_jsonl(
                &tx,
                &[
                    step_row(0, "USER_INPUT", Some("t1")),
                    step_row(1, "PLANNER_RESPONSE", Some("PRIOR_REPLY")),
                    bad_row,
                    step_row(3, "PLANNER_RESPONSE", Some("")),
                ],
            );
            assert_eq!(last_reply_from_transcript(&tx, 1024), ReplyRead::Absent);
        }

        // >512 KiB transcript where truncation lands right on a newline boundary
        // after an earlier PLANNER_RESPONSE must return None (never Some(true)).
        let earlier = format!(
            "{}\n{}\n",
            step_row(0, "USER_INPUT", Some("t1")),
            step_row(1, "PLANNER_RESPONSE", Some("done"))
        );
        let tail_template = format!(
            "{}\n{}\n",
            step_row(2, "USER_INPUT", Some("")),
            step_row(3, "SYSTEM_MESSAGE", Some("msg"))
        );
        let pad_len = super::TRANSCRIPT_PROMPT_WINDOW_BYTES - tail_template.len();
        let tail = format!(
            "{}\n{}\n",
            step_row(2, "USER_INPUT", Some(&"x".repeat(pad_len))),
            step_row(3, "SYSTEM_MESSAGE", Some("msg"))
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
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sqlite_non_ascii_wal_paths_unknown_statuses_and_nonempty_wal_guard() {
        let dir = Scratch::new("sqlite-utf8-status");
        let nested = dir.join("café 用户 %20#?");
        fs::create_dir_all(&nested).unwrap();
        let summaries = nested.join("conversation_summaries.db");
        let conv = nested.join("conv-utf8.db");
        let read = || read_status(&summaries, Some(&conv), "conv-utf8", 1);

        init_summary(&summaries, true, "conv-utf8", "CASCADE_RUN_STATUS_IDLE", 0);
        run_sql_and_close_wal(
            &conv,
            "PRAGMA journal_mode=WAL;
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, status);
             INSERT INTO steps VALUES (0, 3), (1, 9);",
        );
        assert_eq!(read(), Reading::Working);

        // Non-empty -wal in a read-only directory refuses the immutable=1 fallback.
        use std::os::unix::fs::PermissionsExt;
        let conv_wal = PathBuf::from(format!("{}-wal", conv.display()));
        fs::write(&conv_wal, vec![0x37u8; 4096]).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
        let wal_guard_reading = read();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_file(&conv_wal);
        assert_eq!(
            wal_guard_reading,
            Reading::Unreadable(Unreadable::ReadFailed)
        );

        // Unknown integer, TEXT, and NULL in steps.status fail closed as UnknownStatus.
        for bad_sql in [
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 99);",
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 6), (2, 99);",
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 'CORTEX_STEP_STATUS_WAITING');",
            "DELETE FROM steps; INSERT INTO steps VALUES (1, NULL);",
        ] {
            run_sql_and_close_wal(&conv, bad_sql);
            assert_eq!(
                read(),
                Reading::Unreadable(Unreadable::UnknownStatus),
                "{bad_sql}"
            );
        }

        // NULL, BLOB, and unknown values in conversation_summaries fail closed as UnknownStatus.
        run_sql_and_close_wal(&conv, "DELETE FROM steps; INSERT INTO steps VALUES (1, 3);");
        for (status_expr, nfi_expr) in [
            ("NULL", "0"),
            ("CAST('CASCADE_RUN_STATUS_IDLE' AS BLOB)", "0"),
            ("'CASCADE_RUN_STATUS_FUTURE'", "0"),
            ("'CASCADE_RUN_STATUS_IDLE' || char(0) || 'INVALID'", "0"),
            ("'CASCADE_RUN_STATUS_IDLE'", "NULL"),
            ("'CASCADE_RUN_STATUS_IDLE'", "'true'"),
            ("'CASCADE_RUN_STATUS_IDLE'", "0.5"),
            ("'CASCADE_RUN_STATUS_IDLE'", "X'00'"),
        ] {
            set_summary(&summaries, true, "conv-utf8", status_expr, nfi_expr);
            assert_eq!(
                read(),
                Reading::Unreadable(Unreadable::UnknownStatus),
                "{status_expr} / {nfi_expr}"
            );
        }

        set_summary(
            &summaries,
            true,
            "conv-utf8",
            "'CASCADE_RUN_STATUS_IDLE'",
            "1",
        );
        assert_eq!(read(), Reading::Working);
        set_summary(
            &summaries,
            true,
            "conv-utf8",
            "'CASCADE_RUN_STATUS_IDLE'",
            "0",
        );
        assert_eq!(read(), Reading::Idle);

        // Canceled step does not preempt active or malformed summary; reports Canceled on IDLE+0 or absent.
        run_sql_and_close_wal(
            &conv,
            "DELETE FROM steps; INSERT INTO steps VALUES (1, 6), (2, 3);",
        );
        for (status_expr, nfi_expr, expected) in [
            ("'CASCADE_RUN_STATUS_IDLE'", "1", Reading::Working),
            ("'CASCADE_RUN_STATUS_RUNNING'", "0", Reading::Working),
            (
                "'CASCADE_RUN_STATUS_IDLE'",
                "'true'",
                Reading::Unreadable(Unreadable::UnknownStatus),
            ),
            ("'CASCADE_RUN_STATUS_IDLE'", "0", Reading::Canceled),
        ] {
            set_summary(&summaries, true, "conv-utf8", status_expr, nfi_expr);
            assert_eq!(read(), expected, "{status_expr} / {nfi_expr}");
        }
        run_sql_and_close_wal(
            &summaries,
            "DELETE FROM conversation_summaries WHERE conversation_id='conv-utf8';",
        );
        assert_eq!(read(), Reading::Canceled);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_active_lead_step_alone_reports_working() {
        let dir = Scratch::new("lead-step");
        let summary = dir.join("summary.db");
        let conv = dir.join("conv.db");
        init_summary(&summary, false, "lead", "CASCADE_RUN_STATUS_IDLE", 0);
        run_sql(
            &conv,
            "CREATE TABLE steps(idx INTEGER PRIMARY KEY, status INTEGER, step_payload BLOB);
             INSERT INTO steps VALUES(7, 2, NULL);",
        );
        let lead = |first| read_status(&summary, Some(&conv), "lead", first);
        for nfi in ["0", "1"] {
            set_summary(&summary, false, "lead", "'CASCADE_RUN_STATUS_IDLE'", nfi);
            assert_eq!(lead(7), Reading::Working, "IDLE+{nfi}");
        }
        set_summary(&summary, false, "lead", "'CASCADE_RUN_STATUS_IDLE'", "0");
        assert_eq!(lead(8), Reading::Idle);
        assert_eq!(read_status(&summary, None, "lead", 7), Reading::Idle);
        assert_eq!(
            super::read_child_status(&summary, Some(&conv), "lead"),
            Reading::Idle
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_summary_without_a_current_step_still_matters() {
        let dir = Scratch::new("summary-alone");
        let summary = dir.join("summary.db");
        init_summary(&summary, false, "lead", "CASCADE_RUN_STATUS_IDLE", 1);
        assert_eq!(read_status(&summary, None, "lead", 0), Reading::Working);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_idle_lead_must_not_change_which_child_still_counts() {
        let dir = Scratch::new("child-summary");
        let summary = dir.join("summary.db");
        init_summary(&summary, false, "child", "CASCADE_RUN_STATUS_IDLE", 1);
        assert_eq!(
            super::read_child_status(&summary, None, "child"),
            Reading::Working
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_old_cancellation_does_not_prove_the_lead_was_interrupted() {
        let dir = Scratch::new("canceled-command");
        let summary = dir.join("summary.db");
        let conv = dir.join("conv.db");
        init_summary(&summary, false, "lead", "CASCADE_RUN_STATUS_IDLE", 1);
        run_sql(
            &conv,
            "CREATE TABLE steps(idx INTEGER PRIMARY KEY, status INTEGER);
             INSERT INTO steps VALUES(7, 6), (8, 3);",
        );
        assert_eq!(
            read_status(&summary, Some(&conv), "lead", 7),
            Reading::Working
        );
        set_summary(&summary, false, "lead", "'CASCADE_RUN_STATUS_IDLE'", "0");
        assert_eq!(
            read_status(&summary, Some(&conv), "lead", 7),
            Reading::Canceled
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn permission_wait_wins_over_running_and_idle() {
        let dir = Scratch::new("wait-and-run");
        let summary = dir.join("summary.db");
        let conv = dir.join("conv.db");
        init_summary(&summary, false, "lead", "CASCADE_RUN_STATUS_IDLE", 1);
        run_sql(
            &conv,
            &format!(
                "CREATE TABLE steps(idx INTEGER PRIMARY KEY, status INTEGER, step_payload BLOB);
                 INSERT INTO steps VALUES(7, 2, NULL), (8, 9, X'{WAITING_PAYLOAD}');"
            ),
        );
        let expected = Reading::Waiting { step: 8 };
        assert_eq!(read_status(&summary, Some(&conv), "lead", 7), expected);
        assert_eq!(
            super::read_child_status(&summary, Some(&conv), "lead"),
            expected
        );
    }
}
