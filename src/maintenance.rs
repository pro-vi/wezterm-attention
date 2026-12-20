use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::claude_status::{self, Reading};
use crate::identity::{PaneAddress, marker_address, socket_identity};
use crate::launch::{ClaimOwner, OwnerState, owner_state};
use crate::presence::{
    FailedListingOncePerSocket, ListOncePerSocket, PanePresence, ProbeOncePerAssembly,
    kept_history_code, reader_presence, recorded_socket,
};
use crate::protocol::{
    AttentionError, Diagnostic, DiagnosticCode, EMBEDDED_MANIFEST, Result, elapsed_beyond,
    hex64_text, manifest, ns20_text, sha256_hex,
};
use crate::query::{
    BindingFilter, BindingRow, FileStamp, read_bindings_timed, read_tab_publications,
};
use crate::records::{
    AGENTS, BINDING_FILE, BindingState, CommitPlan, FileRecords, RecordIdentity, RecordRead,
    Replacement, atomic_replace_if_different, binding_record_kind, binding_session_entry,
    claim_lock, collect_binding_files, collect_state_files, commit, directory_confined,
    ends_binding, incarnation_dir, is_state_lock, is_turn_follower_lock, launch_lock, name_address,
    naming_record, pane_dir, read_bounded, read_record, record_address, removal_confined,
    remove_file_durable, session_index_marker, session_index_path, state_relative,
};
use crate::wezterm::{
    Clock, ControllingTerminal, PaneLister, Presence, ProcessInspector, ProcessListing,
    ProcessProbe, ProcessRead, resolved_path,
};

pub const ABSENCE_INTERVAL_NS: u128 = 60_000_000_000;
pub const RETENTION_AGE_NS: u128 = 30 * 24 * 60 * 60 * 1_000_000_000;
pub const RETENTION_CAP: usize = 500;

#[derive(Clone, Debug, Serialize)]
pub struct SweepResult {
    pub apply: bool,
    pub operation_id: Option<String>,
    pub scanned: usize,
    pub details: Vec<Value>,
    /// How many steps an apply set out to take and could not: a record it
    /// could not read to decide on, or a removal or write that failed. Any
    /// makes the answer incomplete. A preview counts none.
    #[serde(skip)]
    pub failed_steps: usize,
}

fn invalid_diag(message: &str) -> Diagnostic {
    Diagnostic::new(DiagnosticCode::RecordInvalid, message)
}

fn read_binding_file(root: &Path, path: &Path) -> Result<Option<Value>> {
    let identity = RecordIdentity::from_state_path(root, path, "binding")?;
    read_record(path, Some("binding"), &identity)
}

fn audit_state(root: &Path) -> (Vec<Value>, Vec<Diagnostic>) {
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    collect_state_files(
        root,
        &root.join("v2"),
        &|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"),
        &mut files,
        &mut diagnostics,
    );
    files.sort();
    let mut records = Vec::new();
    for path in files {
        let Some((kind, identity)) = RecordIdentity::locate(root, &path) else {
            let error = AttentionError::invalid_record("unknown v2 state file is uninspected");
            diagnostics.push(naming_record(root, &path, error).diagnostic);
            continue;
        };
        match identity.and_then(|identity| read_record(&path, Some(kind), &identity)) {
            Ok(Some(record)) => records.push(record),
            Ok(None) => {}
            Err(error) => diagnostics.push(naming_record(root, &path, error).diagnostic),
        }
    }
    (records, diagnostics)
}

fn runtime_manifest_bytes() -> Result<Vec<u8>> {
    let executable = std::env::current_exe()
        .map_err(|_| AttentionError::probe_unavailable("current executable path is unavailable"))?;
    // Resolve before walking ancestors: macOS returns a symlink from `current_exe()`.
    let executable = fs::canonicalize(&executable).unwrap_or(executable);
    let path = executable
        .ancestors()
        .find_map(|ancestor| {
            let candidate = ancestor.join("protocol/v2.json");
            candidate.is_file().then_some(candidate)
        })
        .ok_or_else(|| AttentionError::probe_unavailable("installed manifest was not found"))?;
    let unreadable = |_| AttentionError::probe_unavailable("installed manifest is unreadable");
    let file = fs::File::open(path).map_err(unreadable)?;
    let maximum = manifest()?.limits.max_json_bytes;
    let bytes = read_bounded(file, maximum).map_err(unreadable)?;
    if bytes.len() > maximum {
        return Err(AttentionError::probe_unavailable(
            "installed manifest exceeds its size bound",
        ));
    }
    Ok(bytes)
}

/// `attention doctor` as run from a process with `environment`. Only
/// `WEZTERM_UNIX_SOCKET`, `WEZTERM_PANE` and `HOME` are read from it.
///
/// A probe that found nothing to check says `unobserved`, never `healthy`: a
/// setup with no state, no claims and no pane passes every check vacuously,
/// and that is the setup that cannot work.
pub fn doctor_with_environment(
    root: &Path,
    environment: &BTreeMap<String, String>,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    inspector: &dyn ProcessInspector,
) -> Result<(Value, Vec<Diagnostic>)> {
    let probed_once = processes.map(ProbeOncePerAssembly::new);
    let processes = probed_once.as_ref().map(|probe| probe as &dyn ProcessProbe);
    let listed_once = panes.map(ListOncePerSocket::new);
    let panes = listed_once.as_ref().map(|panes| panes as &dyn PaneLister);
    let mut diagnostics = Vec::new();
    let mut probes = Vec::with_capacity(11);
    let mut unobserved = Vec::new();
    let mut push_probe = |name: &'static str, status: &'static str| {
        probes.push(json!({"name": name, "status": status}));
        if status == "unobserved" {
            unobserved.push(name);
        }
    };
    let has_code =
        |items: &[Diagnostic], code: DiagnosticCode| items.iter().any(|item| item.code == code);
    let (audited_records, audit_diagnostics) = audit_state(root);
    let permissions = if !root.exists() {
        "unobserved"
    } else if has_code(&audit_diagnostics, DiagnosticCode::StatePermissions) {
        "finding"
    } else {
        match fs::metadata(root) {
            Ok(metadata) if metadata.permissions().mode() & 0o077 == 0 => "healthy",
            Ok(_) => {
                diagnostics.push(Diagnostic::new(
                    DiagnosticCode::StatePermissions,
                    "state directory is accessible to other users",
                ));
                "finding"
            }
            Err(_) => {
                diagnostics.push(Diagnostic::new(
                    DiagnosticCode::ProbeUnavailable,
                    "state directory cannot be inspected",
                ));
                "unavailable"
            }
        }
    };
    push_probe("permissions", permissions);
    let filter = BindingFilter::default();
    let answer = read_bindings_timed(root, &filter, panes, processes, Some(inspector))?;
    let rows = answer.rows;
    let mut state_diagnostics = audit_diagnostics;
    state_diagnostics.extend(answer.diagnostics);
    let state_files = if !state_diagnostics.is_empty() {
        "finding"
    } else if audited_records.is_empty() {
        "unobserved"
    } else {
        "healthy"
    };
    push_probe("state_files", state_files);
    let realm_sockets: BTreeMap<_, _> = audited_records
        .iter()
        .filter(|r| r["kind"] == "realm")
        .filter_map(|r| {
            Some((
                r["realm_id"].as_str()?.to_owned(),
                r["socket_path"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let mut claimed = audited_records
        .iter()
        .filter(|r| r["kind"] == "claim")
        .filter_map(|r| {
            let address = record_address(r)?;
            Some((realm_sockets.get(&address.realm_id)?, address.pane_id))
        })
        .peekable();
    let process_status = match processes.filter(|p| p.available()) {
        None => "unavailable",
        Some(_) if claimed.peek().is_none() => "unobserved",
        Some(p) if claimed.any(|(s, id)| p.presence(s, &id) == Presence::Unavailable) => {
            "unavailable"
        }
        Some(_) => "healthy",
    };
    if process_status == "unavailable" && !has_code(&diagnostics, DiagnosticCode::ProbeUnavailable)
    {
        diagnostics.push(Diagnostic::new(
            DiagnosticCode::ProbeUnavailable,
            "identity-scoped process evidence is unavailable",
        ));
    }
    push_probe("processes", process_status);
    let embedded_digest = sha256_hex(EMBEDDED_MANIFEST.as_bytes());
    let disk_bytes = match runtime_manifest_bytes() {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            diagnostics.push(error.diagnostic);
            None
        }
    };
    let disk_digest = disk_bytes.as_deref().map(sha256_hex);
    let manifest_matches = disk_bytes.as_deref() == Some(EMBEDDED_MANIFEST.as_bytes());
    if disk_bytes.is_some() && !manifest_matches {
        diagnostics.push(Diagnostic::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "on-disk manifest differs from the embedded manifest",
        ));
    }
    let versions = if has_code(&state_diagnostics, DiagnosticCode::FutureSchema)
        || has_code(&diagnostics, DiagnosticCode::IntegrationVersionMismatch)
    {
        "finding"
    } else {
        "healthy"
    };
    push_probe("versions", versions);
    // A mux that did not answer leaves its panes unknown; a gone, replaced or
    // refusing socket is a finding about the recorded history.
    let socket_status = if has_code(&state_diagnostics, DiagnosticCode::RealmUnavailable) {
        "unavailable"
    } else if state_diagnostics
        .iter()
        .any(|item| kept_history_code(item.code))
    {
        "finding"
    } else if realm_sockets.is_empty() {
        "unobserved"
    } else {
        "healthy"
    };
    push_probe("socket", socket_status);
    let env_status = environment_probe(root, environment, inspector, &mut diagnostics);
    push_probe("environment", env_status);
    let codex_server = codex_server_probe(processes, &mut diagnostics);
    push_probe("codex_server", codex_server);
    let running = running_bindings(root, &audited_records, inspector);
    let codex_rollout = codex_rollout_probe(&running, inspector, &mut diagnostics);
    push_probe("codex_rollout", codex_rollout);
    let home = environment.get("HOME").map(String::as_str);
    // After `versions`, which counts each integration_version_mismatch reported
    // before it: a status file Claude Code changed says nothing of this build.
    let claude_status = claude_status_probe(&running, home, inspector, &mut diagnostics);
    push_probe("claude_status", claude_status);
    let claude_sessions = claude_sessions_probe(
        &rows,
        &realm_sockets,
        home,
        listed_once.as_ref(),
        inspector,
        &mut diagnostics,
    );
    push_probe("claude_sessions", claude_sessions);
    let (checks_status, checks) = match crate::check_file::read(root) {
        crate::check_file::Read::Absent => ("unobserved", json!([])),
        crate::check_file::Read::Valid(entries) => ("healthy", json!(entries)),
        crate::check_file::Read::Invalid(diagnostic) => {
            diagnostics.push(diagnostic);
            ("finding", json!([]))
        }
    };
    push_probe("checks", checks_status);
    diagnostics.extend(state_diagnostics);
    Ok((
        json!({
            "scope": ["state_files","socket","processes","permissions","versions","environment","codex_server","codex_rollout","claude_status","claude_sessions","checks"],
            "unobserved": unobserved, "probes": probes,
            "bindings_scanned": rows.len(), "checks": checks,
            "manifest": {
                "embedded_sha256": embedded_digest, "on_disk_sha256": disk_digest,
                "matches": manifest_matches,
            },
            "diagnostic_codes": manifest()?.enums.diagnostic_codes,
        }),
        fold_kept_history(diagnostics),
    ))
}

/// Checks for a Codex shared server whose `CODEX_HOME` hooks call Attention
/// (or cannot be identified): Codex 0.157.1 runs hooks in the server outside
/// any pane and hides the refusal.
fn codex_server_probe(
    processes: Option<&dyn ProcessProbe>,
    diagnostics: &mut Vec<Diagnostic>,
) -> &'static str {
    let listing = match processes.map(|probe| probe.pane_processes()) {
        Some(ProcessListing::Listed(listing)) => listing,
        Some(ProcessListing::NotOffered) => return "unobserved",
        None | Some(ProcessListing::Failed) => return "unavailable",
    };
    if listing.codex_servers().is_empty() {
        return "unobserved";
    }
    let mut status = "healthy";
    for server in listing.codex_servers() {
        if server.codex_home.as_ref().is_some_and(|home| {
            !settings_call_attention(&home.join("hooks.json"), "hooks event codex")
        }) {
            continue;
        }
        let mut item = Diagnostic::new(
            DiagnosticCode::SessionDetached,
            "a Codex shared server is running, and sessions that join it are refused; \
             stop it with `codex app-server daemon stop` and start Codex with --no-daemon",
        );
        if let Some(home) = &server.codex_home {
            item.set("codex_home", home.display().to_string());
        }
        diagnostics.push(item);
        status = "finding";
    }
    status
}

/// Checks each running Claude Code session's status file (needed for Esc turn
/// clearing; see [`crate::claude_status`]), retrying doubtful reads once after
/// a short wait to avoid catching an in-flight rewrite or exiting host.
fn claude_status_probe(
    running: &[(ClaimOwner, Value)],
    home: Option<&str>,
    inspector: &dyn ProcessInspector,
    diagnostics: &mut Vec<Diagnostic>,
) -> &'static str {
    let mut sessions: Vec<_> = running
        .iter()
        .filter_map(|(owner, binding)| {
            let (Some("claude"), Some(session)) = (
                binding["provider"].as_str(),
                binding["provider_session_id"].as_str(),
            ) else {
                return None;
            };
            let path = claude_status::status_path(binding["config_dir"].as_str(), home, owner.pid)?;
            let reading = claude_status::read(&path, session, owner.pid);
            Some((path, session, owner, reading))
        })
        .collect();
    let doubtful =
        |reading: &Reading| matches!(reading, Reading::Unreadable { .. } | Reading::Gone);
    if sessions.iter().any(|(.., reading)| doubtful(reading)) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        for (path, session, owner, reading) in &mut sessions {
            if doubtful(reading) {
                *reading = claude_status::read(path, session, owner.pid);
            }
        }
        sessions.retain(|(_, _, owner, reading)| {
            *reading != Reading::Gone || owner_state(owner, inspector) == OwnerState::Alive
        });
    }
    if sessions.is_empty() {
        return "unobserved";
    }
    let mut status = "healthy";
    for (_, session, _, reading) in sessions {
        let (reason, version) = match reading {
            Reading::Working { .. } | Reading::Waiting { .. } | Reading::Ended { .. } => continue,
            Reading::Unreadable { reason, version } => (reason.as_str(), version),
            Reading::Foreign(reason) => (reason.as_str(), None),
            Reading::Gone => ("missing", None),
        };
        let mut item = Diagnostic::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "a running Claude Code session's status file is missing or is not one Attention \
             understands, so pressing Esc in it leaves its tab as it was",
        )
        .with("reason", reason)
        .with("provider_session_id", session);
        if let Some(version) = version {
            item.set("claude_code_version", version);
        }
        diagnostics.push(item);
        status = "finding";
    }
    status
}

/// The current binding of each recorded host that still runs, with that host.
fn running_bindings(
    root: &Path,
    records: &[Value],
    inspector: &dyn ProcessInspector,
) -> Vec<(ClaimOwner, Value)> {
    records
        .iter()
        .filter(|record| record["kind"] == "host")
        .filter_map(|host| {
            let owner = ClaimOwner::of(host).ok().flatten()?;
            if owner_state(&owner, inspector) != OwnerState::Alive {
                return None;
            }
            let binding = crate::lifecycle::followed_binding(
                root,
                &record_address(host)?,
                host["launch_id"].as_str()?,
                host["binding_id"].as_str()?,
            )?;
            Some((owner, binding))
        })
        .collect()
}

/// Checks whether each running Codex session writes to the same file its
/// rollout path currently names (as of Codex 0.163.0, a session keeps its open
/// fd across renames/unlinks, starving its turn follower).
fn codex_rollout_probe(
    running: &[(ClaimOwner, Value)],
    inspector: &dyn ProcessInspector,
    diagnostics: &mut Vec<Diagnostic>,
) -> &'static str {
    let (mut checked, mut unanswered, mut found) = (false, false, false);
    for (owner, binding) in running {
        let (Some("codex"), Some(session), Some(rollout), Some(pane)) = (
            binding["provider"].as_str(),
            binding["provider_session_id"].as_str(),
            binding["transcript_path"].as_str(),
            binding.pointer("/address/pane_id").and_then(Value::as_str),
        ) else {
            continue;
        };
        let Some(files) = inspector.open_files(owner.pid) else {
            unanswered = true;
            continue;
        };
        let rollout = resolved_path(rollout).unwrap_or_else(|| PathBuf::from(rollout));
        let mut held = files.iter().filter(|file| file.path == rollout).peekable();
        if held.peek().is_none() {
            continue;
        }
        // As the follower reads it: a link at the path is not the file.
        let named = match fs::symlink_metadata(&rollout) {
            Ok(metadata) => Some((u64::from(metadata.dev() as u32), metadata.ino())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => {
                unanswered = true;
                continue;
            }
        };
        checked = true;
        if held.all(|file| named == Some((file.device, file.inode))) {
            continue;
        }
        diagnostics.push(
            Diagnostic::new(
                DiagnosticCode::TranscriptReplaced,
                "a running Codex session writes to a rollout that is no longer the file at its \
                 path, so a turn of it that ends on a model error is not recorded",
            )
            .with("provider_session_id", session)
            .with("pane_id", pane),
        );
        found = true;
    }
    match (found, unanswered, checked) {
        (true, _, _) => "finding",
        (false, true, _) => "unavailable",
        (false, false, true) => "healthy",
        (false, false, false) => "unobserved",
    }
}

/// Checks whether each interactive Claude Code session running in a listed
/// pane has a current binding there (as of Claude Code 2.1.301, hook stderr on
/// exit 0 is hidden from the user).
fn claude_sessions_probe(
    rows: &[BindingRow],
    realm_sockets: &BTreeMap<String, String>,
    home: Option<&str>,
    panes: Option<&ListOncePerSocket<'_>>,
    inspector: &dyn ProcessInspector,
    diagnostics: &mut Vec<Diagnostic>,
) -> &'static str {
    let Some(panes) = panes else {
        return "unavailable";
    };
    let directories: BTreeSet<PathBuf> = rows
        .iter()
        .filter(|row| row.provider == "claude")
        .filter_map(|row| claude_status::config_directory(row.config_dir.as_deref(), home))
        .chain(claude_status::config_directory(None, home))
        .collect();
    let running: Vec<(String, u64)> = directories
        .iter()
        .filter(|dir| settings_call_attention(&dir.join("settings.json"), "hooks event claude"))
        .flat_map(|dir| claude_status::sessions(dir))
        .filter_map(|(pid, file)| {
            let ProcessRead::Found(facts) = inspector.process(pid) else {
                return None;
            };
            let ControllingTerminal::Device(device) = facts.terminal else {
                return None;
            };
            (!facts.zombie && file.written_by(facts.start)).then_some((file.session_id, device))
        })
        .collect();
    if running.is_empty() {
        return "unobserved";
    }
    let mut realms_at: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (realm, socket) in realm_sockets {
        if fs::symlink_metadata(socket).is_ok() {
            realms_at.entry(socket).or_default().push(realm);
        }
    }
    panes.list_together(realms_at.keys().map(|s| (*s).to_owned()).collect());
    let mut pane_on = BTreeMap::new();
    for (socket, realms) in &realms_at {
        for row in panes.list(socket).unwrap_or_default() {
            if let Some(device) = row
                .tty_name
                .as_deref()
                .and_then(|tty| inspector.terminal_device(tty))
            {
                pane_on.insert(device, (realms, row.pane_id));
            }
        }
    }
    let mut status = "unobserved";
    for (session, device) in running {
        let Some((realms, pane)) = pane_on.get(&device) else {
            continue;
        };
        if rows.iter().any(|row| {
            row.current
                && row.provider == "claude"
                && row.provider_session_id == session
                && row.address.pane_id == *pane
                && realms.contains(&row.address.realm_id.as_str())
        }) {
            if status == "unobserved" {
                status = "healthy";
            }
            continue;
        }
        diagnostics.push(
            Diagnostic::new(
                DiagnosticCode::ClaimStale,
                "a Claude Code session running in a pane has no current binding, so its events \
                 are refused and its tab shows nothing; once no other running agent holds the \
                 pane, /clear or /compact in it, or quitting it and running \
                 `claude --resume <provider_session_id>`, binds it again",
            )
            .with("provider_session_id", session)
            .with("pane_id", pane.as_str()),
        );
        status = "finding";
    }
    status
}

/// True when `path` mentions `command` or exists and cannot be read.
fn settings_call_attention(path: &Path, command: &str) -> bool {
    match fs::read_to_string(path) {
        Ok(settings) => settings.contains(command),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn environment_probe(
    root: &Path,
    environment: &BTreeMap<String, String>,
    inspector: &dyn ProcessInspector,
    diagnostics: &mut Vec<Diagnostic>,
) -> &'static str {
    let (Some(socket), Some(_)) = (
        environment.get("WEZTERM_UNIX_SOCKET"),
        environment.get("WEZTERM_PANE"),
    ) else {
        return "unobserved";
    };
    let (realm_id, incarnation_id, _) = match socket_identity(socket) {
        Ok(identity) => identity,
        Err(error) => {
            diagnostics.push(error.diagnostic);
            return "finding";
        }
    };
    if matches!(
        recorded_socket(root, &realm_id, &incarnation_id),
        Ok(Some(_))
    ) {
        "healthy"
    } else if crate::launch::self_claim_refusal(environment, inspector).is_none() {
        "unobserved"
    } else {
        diagnostics.push(Diagnostic::new(
            DiagnosticCode::IdentityUnpublished,
            "this pane's mux server identity is not published",
        ));
        "finding"
    }
}

fn ns20(value: &str, code: DiagnosticCode) -> Result<u128> {
    ns20_text(value)
        .then(|| value.parse().ok())
        .flatten()
        .ok_or_else(|| AttentionError::new(code, "timestamp is invalid"))
}

fn wall_age_exceeds(now: &str, written: &str, interval: u128) -> Result<bool> {
    ns20(now, DiagnosticCode::RecordInvalid)?;
    ns20(written, DiagnosticCode::RecordInvalid)?;
    elapsed_beyond(now, written, interval).ok_or_else(|| {
        AttentionError::new(
            DiagnosticCode::ClockSkew,
            "retention timestamp is newer than current UTC",
        )
    })
}

fn record_present(path: &Path, kind: &str, id: &RecordIdentity) -> bool {
    read_record(path, Some(kind), id).is_ok_and(|record| record.is_some())
}

/// Verifies every entry below `directory` is recognised state (valid records,
/// expected locks, or write leftovers) and contains no symlinks.
fn walk_prunable(
    directory: &Path,
    pane_root: Option<&Path>,
    allow_dir: &dyn Fn(&Path, &str) -> bool,
    check_file: &dyn Fn(&Path, &Path, &str) -> std::result::Result<(), &'static str>,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let report = |diagnostics: &mut Vec<Diagnostic>, message: &str, path: &Path| {
        let mut item = invalid_diag(message);
        if let Some(root) = pane_root {
            item.set("path", state_relative(root, path));
        }
        diagnostics.push(item);
        false
    };
    let unknown = if pane_root.is_some() {
        "unknown pane state is preserved"
    } else {
        "unknown binding state is preserved"
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return pane_root.is_some()
            && report(diagnostics, "pane state could not be read", directory);
    };
    for entry in entries {
        let Ok(entry) = entry else {
            if pane_root.is_some() {
                return report(diagnostics, "pane state could not be read", directory);
            }
            continue;
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else {
            return pane_root.is_some() && report(diagnostics, unknown, &path);
        };
        if kind.is_symlink() {
            let msg = if pane_root.is_some() {
                "symlinked pane state is preserved"
            } else if allow_dir(directory, AGENTS) {
                "symlinked binding state is preserved"
            } else {
                unknown
            };
            return report(diagnostics, msg, &path);
        }
        if kind.is_dir() {
            if allow_dir(directory, &name) {
                if !walk_prunable(&path, pane_root, allow_dir, check_file, diagnostics) {
                    return false;
                }
                continue;
            }
            return report(diagnostics, unknown, &path);
        }
        if !kind.is_file() {
            return report(diagnostics, unknown, &path);
        }
        if !write_leftover(&name)
            && let Err(msg) = check_file(directory, &path, &name)
        {
            return report(diagnostics, msg, &path);
        }
    }
    true
}

fn pane_prunable(root: &Path, pane: &Path, diagnostics: &mut Vec<Diagnostic>) -> bool {
    walk_prunable(
        pane,
        Some(root),
        &|_, _| true,
        &|dir, path, name| {
            let ok = is_state_lock(pane, dir, name)
                || RecordIdentity::locate(root, path)
                    .is_some_and(|(kind, id)| id.is_ok_and(|id| record_present(path, kind, &id)));
            ok.then_some(()).ok_or("unknown pane state is preserved")
        },
        diagnostics,
    )
}

fn binding_prunable(
    root: &Path,
    binding_dir: &Path,
    binding: &Value,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    if !directory_confined(root, binding_dir) {
        diagnostics.push(invalid_diag(
            "binding removal target is outside the state root",
        ));
        return false;
    }
    let Some(address) = record_address(binding) else {
        diagnostics.push(invalid_diag("binding address is invalid"));
        return false;
    };
    let (Some(launch), Some(id)) = (
        binding["launch_id"].as_str(),
        binding["binding_id"].as_str(),
    ) else {
        return false;
    };
    let binding_id = RecordIdentity::binding(&address, launch, id);
    walk_prunable(
        binding_dir,
        None,
        &|dir, name| dir == binding_dir && name == AGENTS,
        &|dir, path, name| {
            if dir == binding_dir {
                if is_turn_follower_lock(binding_dir, name) {
                    return Ok(());
                }
                let kind = path
                    .file_name()
                    .and_then(|v| v.to_str())
                    .and_then(binding_record_kind)
                    .ok_or("unknown binding state is preserved")?;
                record_present(path, kind, &binding_id)
                    .then_some(())
                    .ok_or("binding child identity mismatch")
            } else if path.extension().and_then(|v| v.to_str()) != Some("json") {
                Err("unknown binding state is preserved")
            } else {
                let key = path.file_stem().and_then(|v| v.to_str()).unwrap_or("");
                let agent = RecordIdentity::agent(&address, launch, id, key);
                record_present(path, "subagent_presence", &agent)
                    .then_some(())
                    .ok_or("subagent path identity mismatch")
            }
        },
        diagnostics,
    )
}

pub fn binding_cap_paths_by_realm(
    candidates: &BTreeMap<String, Vec<(String, PathBuf, bool)>>,
) -> BTreeSet<PathBuf> {
    let mut selected = BTreeSet::new();
    for rows in candidates.values() {
        let mut rows = rows.clone();
        rows.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
        let excess = rows.len().saturating_sub(RETENTION_CAP);
        selected.extend(rows.into_iter().take(excess).map(|row| row.1));
    }
    selected
}

fn absence_action(
    presence: SweepPresence,
    probe: Option<&Value>,
    observation: &str,
) -> Result<&'static str> {
    match presence {
        SweepPresence::Observed(PanePresence::Present) => Ok(if probe.is_some() {
            "clear_absence"
        } else {
            "present"
        }),
        SweepPresence::Observed(PanePresence::VerifiedAbsent) => {
            let Some(probe) = probe else {
                return Ok("first_absence");
            };
            let prior = ns20(
                probe["observed_mono_ns"].as_str().unwrap_or(""),
                DiagnosticCode::RecordInvalid,
            )?;
            let current = ns20(observation, DiagnosticCode::RecordInvalid)?;
            // Monotonic clock restarts at boot: a probe ahead of `current`
            // predates a restart, so replace it and restart the count.
            Ok(if prior > current {
                "first_absence"
            } else if current - prior < ABSENCE_INTERVAL_NS {
                "too_soon"
            } else {
                "end"
            })
        }
        SweepPresence::Observed(PanePresence::Unavailable)
        | SweepPresence::KeptHistory
        | SweepPresence::NotRecorded => Ok("unavailable"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SweepPresence {
    Observed(PanePresence),
    /// Socket is gone/replaced/refusing without proof the server exited.
    KeptHistory,
    /// Realm or incarnation record is absent from this store.
    NotRecorded,
}

fn name_pane(items: &mut [Diagnostic], address: &PaneAddress, binding_id: &str) {
    name_address(items, address);
    for item in items {
        item.set("binding_id", binding_id);
    }
}

/// Folds kept-history diagnostics to one entry per code (listing incarnations
/// and pane counts) and deduplicates context-bearing diagnostics.
fn fold_kept_history(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    type Held = BTreeMap<(String, String), BTreeSet<String>>;
    let mut folded: Vec<Diagnostic> = Vec::new();
    let mut held: BTreeMap<DiagnosticCode, (usize, Held)> = BTreeMap::new();
    for item in diagnostics {
        let field = |name: &str| item.context.get(name).and_then(Value::as_str);
        if kept_history_code(item.code)
            && let (Some(realm), Some(incarnation), Some(pane)) =
                (field("realm_id"), field("incarnation_id"), field("pane_id"))
        {
            let key = (realm.to_owned(), incarnation.to_owned());
            let pane = pane.to_owned();
            let position = folded.len();
            let (_, incarnations) = held.entry(item.code).or_insert_with(|| {
                folded.push(item.clone());
                (position, BTreeMap::new())
            });
            incarnations.entry(key).or_default().insert(pane);
            continue;
        }
        if item.context.is_empty() || !folded.contains(&item) {
            folded.push(item);
        }
    }
    for (position, incarnations) in held.into_values() {
        let listed: Vec<Value> = incarnations
            .into_iter()
            .map(|((realm_id, incarnation_id), panes)| {
                json!({
                    "realm_id": realm_id, "incarnation_id": incarnation_id,
                    "path": incarnation_dir(Path::new(""), &realm_id, &incarnation_id),
                    "pane_count": panes.len(),
                })
            })
            .collect();
        folded[position].context = BTreeMap::from([("incarnations".to_owned(), json!(listed))]);
    }
    folded
}

struct SweepRun<'a> {
    root: &'a Path,
    apply: bool,
    operation_id: &'a str,
    observation: &'a str,
    now: &'a str,
    clock: &'a dyn Clock,
    panes: &'a dyn PaneLister,
    processes: Option<&'a dyn ProcessProbe>,
}

impl SweepRun<'_> {
    fn binding_state(
        &self,
        address: &PaneAddress,
        launch_id: &str,
        binding_id: &str,
    ) -> BindingState {
        BindingState::read(&FileRecords, self.root, address, launch_id, binding_id)
    }

    /// Whether a binding is its pane's current one: `None` when the pane has no
    /// claim, or a file-named error when the claim or pointer could not be read.
    fn binding_selection(
        &self,
        address: &PaneAddress,
        launch_id: &str,
        binding_id: &str,
        state: &BindingState,
    ) -> Result<Option<bool>> {
        let named = |read: &RecordRead, kind: &str, identity: RecordIdentity| {
            let path = identity.path(self.root, kind)?;
            read.clone()
                .into_result()
                .map_err(|error| naming_record(self.root, &path, error))
        };
        if named(&state.claim, "claim", RecordIdentity::pane(address))?.is_none() {
            return Ok(None);
        }
        named(
            &state.pointer,
            "current_binding",
            RecordIdentity::launch(address, launch_id),
        )?;
        Ok(Some(state.current(launch_id, binding_id)))
    }

    fn presence(
        &self,
        address: &PaneAddress,
        binding_id: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> SweepPresence {
        let before = diagnostics.len();
        let (presence, kept_history) = reader_presence(
            self.root,
            address,
            Some(self.panes),
            self.processes,
            diagnostics,
        );
        name_pane(&mut diagnostics[before..], address, binding_id);
        if kept_history {
            SweepPresence::KeptHistory
        } else {
            SweepPresence::Observed(presence)
        }
    }

    fn commit_binding<T>(
        &self,
        address: &PaneAddress,
        launch_id: &str,
        identity: &RecordIdentity,
        decide: impl FnOnce(Option<Value>) -> Result<CommitPlan<T>>,
    ) -> Result<T> {
        commit(
            self.root,
            &[
                &launch_lock(self.root, address, launch_id),
                &claim_lock(self.root, address),
            ],
            "binding",
            identity,
            decide,
            |_| Ok(()),
        )
        .map(|(value, ())| value)
    }
}

#[derive(Default)]
struct SweepState {
    details: Vec<Value>,
    diagnostics: Vec<Diagnostic>,
    failed: usize,
}

impl SweepState {
    fn detail(&mut self, kind: &str, binding_id: &str, action: &str) {
        self.details
            .push(json!({"kind": kind, "binding_id": binding_id, "action": action}));
    }

    fn push_unavailable(&mut self, message: &str, address: &PaneAddress, binding_id: &str) {
        let mut item = Diagnostic::new(DiagnosticCode::ProbeUnavailable, message);
        name_pane(std::slice::from_mut(&mut item), address, binding_id);
        self.diagnostics.push(item);
    }

    fn try_step<T>(&mut self, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.diagnostics.push(error.diagnostic);
                self.failed += 1;
                None
            }
        }
    }
}

/// Collects orphaned tab-order files whose named panes are all verified absent
/// (or empty orders left when a window's last tab closes).
fn collect_tab_orders(run: &SweepRun<'_>, out: &mut SweepState) {
    let root = run.root;
    let Some((windows, read_diagnostics)) = out.try_step(read_tab_publications(root)) else {
        return;
    };
    out.diagnostics.extend(read_diagnostics);
    let mut presence_cache: BTreeMap<PaneAddress, SweepPresence> = BTreeMap::new();
    for window in windows {
        let relative = window.relative_path.to_string_lossy().into_owned();
        let mut addresses = BTreeSet::new();
        let mut without_address = false;
        for marker_id in window.tabs.iter().flat_map(|tab| &tab.marker_ids) {
            if let Some(address) = marker_address(marker_id) {
                addresses.insert(address);
            } else {
                without_address = true;
            }
        }
        let mut keep = without_address
            .then_some("no_address")
            .or((addresses.is_empty() && !window.tabs.is_empty()).then_some("no_pane_named"));
        if keep.is_none() {
            for address in &addresses {
                let presence = *presence_cache.entry(address.clone()).or_insert_with(|| {
                    let before = out.diagnostics.len();
                    let observed = if matches!(
                        recorded_socket(root, &address.realm_id, &address.incarnation_id),
                        Ok(None)
                    ) {
                        SweepPresence::NotRecorded
                    } else {
                        let (observed, kept_history) = reader_presence(
                            root,
                            address,
                            Some(run.panes),
                            run.processes,
                            &mut out.diagnostics,
                        );
                        if observed == PanePresence::Unavailable && !kept_history {
                            out.diagnostics.push(Diagnostic::new(
                                DiagnosticCode::ProbeUnavailable,
                                "tab order pane presence cannot be established",
                            ));
                        }
                        SweepPresence::Observed(observed)
                    };
                    name_address(&mut out.diagnostics[before..], address);
                    for item in &mut out.diagnostics[before..] {
                        item.set("path", relative.as_str());
                    }
                    observed
                });
                match presence {
                    SweepPresence::Observed(PanePresence::VerifiedAbsent) => {}
                    SweepPresence::Observed(PanePresence::Present) => {
                        keep = Some("present");
                        break;
                    }
                    SweepPresence::NotRecorded => {
                        keep.get_or_insert("not_recorded");
                    }
                    SweepPresence::Observed(PanePresence::Unavailable)
                    | SweepPresence::KeptHistory => keep = Some("unavailable"),
                }
            }
        }
        let path = root.join(&relative);
        let (action, reason) = match keep {
            Some(reason) => ("keep", Some(reason)),
            None if !run.apply => ("collect", None),
            // A file that changed while panes were probed is a newer draw.
            None if FileStamp::regular_file(&path)
                .ok()
                .flatten()
                .is_none_or(|now| Some(now) != window.stamp) =>
            {
                ("keep", Some("changed"))
            }
            None if !removal_confined(root, &path) => {
                out.diagnostics.push(
                    invalid_diag("tab order outside the state root is preserved")
                        .with("path", relative.as_str()),
                );
                continue;
            }
            None => {
                if out.try_step(remove_file_durable(&path)).is_none() {
                    continue;
                }
                ("collected", None)
            }
        };
        let mut detail = json!({
            "kind": "tab_order_collection", "window_id": window.window_id,
            "path": relative, "action": action,
        });
        if let Some(reason) = reason {
            detail["reason"] = json!(reason);
        }
        out.details.push(detail);
    }
}

fn complete_session_index(
    root: &Path,
    files: &[PathBuf],
    walked_every_directory: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let mut complete = walked_every_directory;
    let mut failed = false;
    for path in files {
        let Ok(Some(binding)) = read_binding_file(root, path) else {
            complete = false;
            continue;
        };
        let written = binding_session_entry(root, &binding)
            .and_then(|(path, entry)| atomic_replace_if_different(&path, &entry));
        if let Err(error) = written {
            diagnostics.push(error.diagnostic);
            complete = false;
            failed = true;
        }
    }
    if complete
        && let Err(error) = session_index_marker()
            .and_then(|marker| atomic_replace_if_different(&session_index_path(root), &marker))
    {
        diagnostics.push(error.diagnostic);
        failed = true;
    }
    failed
}

/// Returns `dir` followed by the confined session-index entries naming its
/// bindings. Removing `dir` first leaves any stray entry harmlessly skipped.
fn removals_with_session_entries(root: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_state_files(
        root,
        dir,
        &|path| path.file_name().and_then(|name| name.to_str()) == Some(BINDING_FILE),
        &mut files,
        &mut Vec::new(),
    );
    std::iter::once(dir.to_path_buf())
        .chain(files.into_iter().filter_map(|path| {
            let binding = read_binding_file(root, &path).ok()??;
            let (entry_path, entry) = binding_session_entry(root, &binding).ok()?;
            let found = read_record(
                &entry_path,
                Some("session_binding"),
                &RecordIdentity::from_record(&entry),
            )
            .ok()??;
            (found == entry && removal_confined(root, &entry_path)).then_some(entry_path)
        }))
        .collect()
}

enum AbsenceTarget<'a> {
    EndBinding(&'a mut BTreeMap<PaneAddress, SweepPresence>),
    PrunePane(&'a Value),
}

/// Runs the two-observation absence probe preview or locked apply for either
/// ending an active current binding or pruning an aged ended pane's tree.
fn apply_absence_step(
    run: &SweepRun<'_>,
    binding: &Value,
    address: &PaneAddress,
    target: AbsenceTarget<'_>,
    out: &mut SweepState,
) -> Result<()> {
    let root = run.root;
    let launch_id = binding["launch_id"].as_str().unwrap_or("");
    let binding_id = binding["binding_id"].as_str().unwrap_or("");
    let (end_for_prune, presence) = match target {
        AbsenceTarget::EndBinding(cache) => (
            None,
            *cache
                .entry(address.clone())
                .or_insert_with(|| run.presence(address, binding_id, &mut out.diagnostics)),
        ),
        AbsenceTarget::PrunePane(end) => {
            let written = end["written_at_unix_ns"].as_str().unwrap_or("");
            let Some(true) = out.try_step(wall_age_exceeds(run.now, written, RETENTION_AGE_NS))
            else {
                return Ok(());
            };
            (
                Some(end),
                run.presence(address, binding_id, &mut out.diagnostics),
            )
        }
    };
    if presence == SweepPresence::KeptHistory {
        return Ok(());
    }
    let probe_identity = RecordIdentity::pane(address);
    let probe_path = probe_identity.path(root, "absence_probe")?;
    let read_probe = || {
        read_record(&probe_path, Some("absence_probe"), &probe_identity).map(|probe| {
            let Some(end) = end_for_prune else {
                return probe;
            };
            // Pane-retention probes only count after the binding ended and on this boot.
            let ended = end["observed_mono_ns"].as_str().unwrap_or("");
            probe.filter(|p| {
                let observed = p["observed_mono_ns"].as_str().unwrap_or("");
                observed <= run.observation && observed > ended
            })
        })
    };
    let Some(probe) = out.try_step(read_probe()) else {
        return Ok(());
    };
    let preview_action = absence_action(presence, probe.as_ref(), run.observation)?;
    let (kind, unavailable_msg, changed_msg) = if end_for_prune.is_some() {
        (
            "pane_retention",
            "pane absence cannot be established",
            "binding changed before pane retention",
        )
    } else {
        (
            "absence",
            "binding absence cannot be established",
            "binding changed before sweep apply",
        )
    };
    if preview_action == "unavailable" && (!run.apply || end_for_prune.is_some()) {
        out.push_unavailable(unavailable_msg, address, binding_id);
    }
    let pane = pane_dir(root, address);
    if !run.apply {
        let action = if preview_action == "end" && end_for_prune.is_some() {
            if pane_prunable(root, &pane, &mut out.diagnostics) {
                "prune"
            } else {
                "keep"
            }
        } else {
            preview_action
        };
        out.detail(kind, binding_id, action);
        return Ok(());
    }
    // Presence is checked before locking so hook writers do not wait on a pane
    // listing; active bindings take a fresh look before the locks.
    let decision_presence = if end_for_prune.is_none() {
        run.presence(address, binding_id, &mut out.diagnostics)
    } else {
        presence
    };
    let binding_identity = RecordIdentity::binding(address, launch_id, binding_id);
    let applied = run.commit_binding(address, launch_id, &binding_identity, |locked_binding| {
        let plan = |action: &str, local: Vec<Diagnostic>| {
            CommitPlan::reporting((action.to_owned(), local))
        };
        let state = run.binding_state(address, launch_id, binding_id);
        let end_changed = match end_for_prune {
            Some(end) => state.end.clone().into_result()?.as_ref() != Some(end),
            None => false,
        };
        if locked_binding.as_ref() != Some(binding)
            || end_changed
            || run.binding_selection(address, launch_id, binding_id, &state)? != Some(true)
        {
            return Ok(plan("changed", vec![invalid_diag(changed_msg)]));
        }
        let locked_probe = read_probe()?;
        let action = absence_action(decision_presence, locked_probe.as_ref(), run.observation)?;
        match action {
            "clear_absence" if !removal_confined(root, &probe_path) => Ok(plan(
                "keep",
                vec![invalid_diag(
                    "absence probe outside the state root is preserved",
                )],
            )),
            "clear_absence" => Ok(CommitPlan {
                removals: vec![probe_path.clone()],
                ..plan(action, Vec::new())
            }),
            "first_absence" => Ok(CommitPlan {
                replacements: vec![Replacement::always(
                    probe_path.clone(),
                    json!({
                        "kind": "absence_probe", "schema": manifest()?.record_schema,
                        "address": address, "operation_id": run.operation_id,
                        "observed_mono_ns": run.observation,
                    }),
                )],
                ..plan(action, Vec::new())
            }),
            "end" => match end_for_prune {
                Some(_) => {
                    let mut kept = Vec::new();
                    if !directory_confined(root, &pane) {
                        kept.push(invalid_diag(
                            "pane removal target is outside the state root",
                        ));
                    } else if pane_prunable(root, &pane, &mut kept) {
                        return Ok(CommitPlan {
                            removals: removals_with_session_entries(root, &pane),
                            ..plan("prune", kept)
                        });
                    }
                    Ok(plan("keep", kept))
                }
                None if state
                    .end
                    .clone()
                    .into_result()?
                    .as_ref()
                    .is_some_and(|end| ends_binding(end, binding)) =>
                {
                    Ok(plan("already_ended", Vec::new()))
                }
                None => {
                    let end_path = binding_identity.path(root, "binding_end")?;
                    let end_record = json!({
                        "kind": "binding_end", "schema": manifest()?.record_schema,
                        "address": address, "launch_id": launch_id, "binding_id": binding_id,
                        "reason": "sweep_absent", "operation_id": run.operation_id,
                        "event_id": Uuid::new_v4().to_string(),
                        "binding_event_id": binding["event_id"],
                        "observed_mono_ns": run.observation,
                        "written_at_unix_ns": run.clock.unix_ns20()?,
                    });
                    Ok(CommitPlan {
                        replacements: vec![Replacement::always(end_path, end_record)],
                        ..plan("end", Vec::new())
                    })
                }
            },
            other => Ok(plan(other, Vec::new())),
        }
    });
    if let Some((action, locked_diagnostics)) = out.try_step(applied) {
        out.diagnostics.extend(locked_diagnostics);
        if action != "changed" {
            out.detail(kind, binding_id, &action);
            if end_for_prune.is_none()
                && action == "unavailable"
                && decision_presence != SweepPresence::KeptHistory
            {
                out.push_unavailable(unavailable_msg, address, binding_id);
            }
        }
    }
    Ok(())
}

/// Previews or applies retention pruning for one ended non-current binding.
fn binding_retention_step(
    run: &SweepRun<'_>,
    binding_dir: &Path,
    cap_paths: &BTreeSet<PathBuf>,
    out: &mut SweepState,
) -> Result<()> {
    let root = run.root;
    let detail_id = binding_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let binding_path = binding_dir.join(BINDING_FILE);
    if !run.apply {
        let prunable = match read_binding_file(root, &binding_path) {
            Ok(Some(binding)) => {
                binding_prunable(root, binding_dir, &binding, &mut out.diagnostics)
            }
            Ok(None) => false,
            Err(error) => {
                out.diagnostics.push(error.diagnostic);
                false
            }
        };
        let action = if prunable { "prune" } else { "keep" };
        out.detail("binding_retention", detail_id, action);
        return Ok(());
    }
    let Some(identity) = out.try_step(RecordIdentity::from_state_path(
        root,
        &binding_path,
        "binding",
    )) else {
        return Ok(());
    };
    let Some(binding) = read_record(&binding_path, Some("binding"), &identity)? else {
        return Ok(());
    };
    let Some(address) = record_address(&binding) else {
        return Ok(());
    };
    let launch_id = binding["launch_id"].as_str().unwrap_or("");
    let binding_id = binding["binding_id"].as_str().unwrap_or("");
    let outcome = run.commit_binding(&address, launch_id, &identity, |locked_binding| {
        let keep = |local: Vec<Diagnostic>| Ok(CommitPlan::reporting((false, local)));
        let changed = || keep(vec![invalid_diag("binding changed before retention apply")]);
        if locked_binding.as_ref() != Some(&binding) {
            return changed();
        }
        let state = run.binding_state(&address, launch_id, binding_id);
        match run.binding_selection(&address, launch_id, binding_id, &state)? {
            None => {
                return keep(vec![invalid_diag(
                    "pane claim changed before retention apply",
                )]);
            }
            Some(true) => {
                return keep(vec![Diagnostic::new(
                    DiagnosticCode::BindingConflict,
                    "current binding was preserved during retention",
                )]);
            }
            Some(false) => {}
        }
        let still_old = match state.end.clone().into_result()? {
            Some(end) => wall_age_exceeds(
                run.now,
                end["written_at_unix_ns"].as_str().unwrap_or(""),
                RETENTION_AGE_NS,
            )?,
            None => false,
        };
        if !state.ended(&binding) || (!still_old && !cap_paths.contains(binding_dir)) {
            return changed();
        }
        let mut local = Vec::new();
        if !binding_prunable(root, binding_dir, &binding, &mut local) {
            return keep(local);
        }
        Ok(CommitPlan {
            removals: removals_with_session_entries(root, binding_dir),
            ..CommitPlan::reporting((true, local))
        })
    });
    if let Some((pruned, local)) = out.try_step(outcome) {
        out.diagnostics.extend(local);
        if pruned {
            out.detail("binding_retention", detail_id, "prune");
        }
    }
    Ok(())
}

/// Temporary or moved-aside file left beside a record (`.*.json.*`, `*.tmp`,
/// `*.clear`, or `.file.invalid.<uuid>`).
fn write_leftover(name: &str) -> bool {
    name.contains(".json.")
        && (name.starts_with('.') || name.ends_with(".tmp") || name.ends_with(".clear"))
}

#[allow(clippy::too_many_arguments)]
pub fn sweep(
    root: &Path,
    realm_filter: Option<&str>,
    apply: bool,
    clock: &dyn Clock,
    panes: &dyn PaneLister,
    processes: Option<&dyn ProcessProbe>,
) -> Result<(SweepResult, Vec<Diagnostic>)> {
    let operation_id = Uuid::new_v4().to_string();
    if let Some(realm) = realm_filter
        && !hex64_text(realm)
    {
        return Err(AttentionError::usage(
            "realm id must be 64 lowercase hex characters",
        ));
    }
    let observation = clock.monotonic_ns20()?;
    let now = clock.unix_ns20()?;
    ns20(&observation, DiagnosticCode::RecordInvalid)?;
    ns20(&now, DiagnosticCode::RecordInvalid)?;
    // A preview reuses one pane/process listing per socket; an apply takes a
    // fresh look per decision except where a socket's listing already failed.
    let listed_once = ListOncePerSocket::new(panes);
    let failed_once = FailedListingOncePerSocket::new(panes);
    let probed_once = processes.filter(|_| !apply).map(ProbeOncePerAssembly::new);
    let panes: &dyn PaneLister = if apply { &failed_once } else { &listed_once };
    let processes = probed_once
        .as_ref()
        .map(|probe| probe as &dyn ProcessProbe)
        .or(processes);
    let run = SweepRun {
        root,
        apply,
        operation_id: &operation_id,
        observation: &observation,
        now: &now,
        clock,
        panes,
        processes,
    };
    let mut out = SweepState::default();
    let mut files = Vec::new();
    collect_binding_files(root, &mut files, &mut out.diagnostics);
    files.sort();
    // A directory the walk could not read hides the bindings below it.
    out.failed = out.diagnostics.len();
    if apply && realm_filter.is_none() {
        out.failed += usize::from(complete_session_index(
            root,
            &files,
            out.failed == 0,
            &mut out.diagnostics,
        ));
    }
    let mut ended: BTreeMap<String, Vec<(String, PathBuf, bool)>> = BTreeMap::new();
    let mut absence_cache: BTreeMap<PaneAddress, SweepPresence> = BTreeMap::new();
    if realm_filter.is_none() {
        collect_tab_orders(&run, &mut out);
    }
    for binding_path in &files {
        let Some(binding) = out
            .try_step(read_binding_file(root, binding_path))
            .flatten()
        else {
            continue;
        };
        let Some(address) =
            record_address(&binding).filter(|a| realm_filter.is_none_or(|r| r == a.realm_id))
        else {
            continue;
        };
        let launch_id = binding["launch_id"].as_str().unwrap_or("");
        let binding_id = binding["binding_id"].as_str().unwrap_or("");
        #[expect(
            clippy::expect_used,
            reason = "`collect_binding_files` lists paths below the state root"
        )]
        let binding_dir = binding_path.parent().expect("binding parent");
        let state = run.binding_state(&address, launch_id, binding_id);
        let Some(current) = out
            .try_step(run.binding_selection(&address, launch_id, binding_id, &state))
            .flatten()
        else {
            out.detail("binding_selection", binding_id, "unavailable");
            continue;
        };
        let Some(end) = out.try_step(state.end.clone().into_result()) else {
            continue;
        };
        let ended_now = state.ended(&binding);
        if !current {
            if let Some(end) = &end
                && ended_now
            {
                let written = end["written_at_unix_ns"].as_str().unwrap_or("");
                if let Some(old) = out.try_step(wall_age_exceeds(&now, written, RETENTION_AGE_NS)) {
                    ended.entry(address.realm_id.clone()).or_default().push((
                        written.to_owned(),
                        binding_dir.to_path_buf(),
                        old,
                    ));
                }
            }
            continue;
        }
        let target = if ended_now {
            out.detail("absence", binding_id, "already_ended");
            let Some(end) = &end else {
                continue;
            };
            AbsenceTarget::PrunePane(end)
        } else {
            AbsenceTarget::EndBinding(&mut absence_cache)
        };
        apply_absence_step(&run, &binding, &address, target, &mut out)?;
    }
    let cap_paths = binding_cap_paths_by_realm(&ended);
    let mut ordered_candidates: Vec<_> = ended.into_values().flatten().collect();
    ordered_candidates.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    for (_, binding_dir, old) in ordered_candidates {
        if old || cap_paths.contains(&binding_dir) {
            binding_retention_step(&run, &binding_dir, &cap_paths, &mut out)?;
        }
    }
    Ok((
        SweepResult {
            apply,
            operation_id: apply.then_some(operation_id),
            scanned: files.len(),
            details: out.details,
            failed_steps: if apply { out.failed } else { 0 },
        },
        fold_kept_history(out.diagnostics),
    ))
}
