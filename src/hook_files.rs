//! The files agents read their hooks from, and which of Attention's hooks each
//! one registers. The files are the user's: they are only read, and no command
//! found in one leaves this module.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::protocol::{Diagnostic, DiagnosticCode, HookRegistration, Provider, Result, manifest};
use crate::providers::describe_hooks;
use crate::query::BindingRow;

const SETUP_GUIDE: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/blob/main/docs/setup.md");

/// As of Codex 0.166.0, which prints nothing in the session for a hook it skips.
const CODEX_APPROVAL: &str = "Codex skips a new or edited hook until you approve it in /hooks, \
                              and doctor cannot see whether you have";

/// Where an agent keeps the file its hooks are registered in.
struct HookFile {
    agent: &'static str,
    /// The profile folder: what the variable names, else this folder of the
    /// home directory.
    variable: Option<&'static str>,
    default_folder: &'static str,
    /// The file, in the profile folder.
    file: &'static str,
    /// The object of the file that holds the events, or `None` where each of
    /// its objects holds some.
    events_under: Option<&'static str>,
    /// Entries of the profile folder that the agent makes when it runs. The
    /// folder alone does not show that it ran: a dotfiles or skills manager
    /// makes one for an agent that is not installed.
    made_by_a_run: &'static [&'static str],
    setup_section: &'static str,
}

/// `None` for an agent that reads no hook file. Pi loads Attention as an
/// extension, from a package, a path, a folder or a flag, so no one file shows
/// that it does not.
fn hook_file(provider: Provider) -> Option<HookFile> {
    match provider {
        // Claude Code 2.1.357 makes `sessions` at its first start, before
        // login. `projects` holds its transcripts.
        Provider::Claude => Some(HookFile {
            agent: "Claude Code",
            variable: Some("CLAUDE_CONFIG_DIR"),
            default_folder: ".claude",
            file: "settings.json",
            events_under: Some("hooks"),
            made_by_a_run: &["sessions", "projects"],
            setup_section: "claude-code-hooks",
        }),
        // Codex 0.179.0 makes `installation_id` at its first start, before
        // login. `sessions` holds its rollouts.
        Provider::Codex => Some(HookFile {
            agent: "Codex",
            variable: Some("CODEX_HOME"),
            default_folder: ".codex",
            file: "hooks.json",
            events_under: Some("hooks"),
            made_by_a_run: &["installation_id", "sessions"],
            setup_section: "codex-hooks",
        }),
        // No variable moves the folder of agy 1.5.16. agy 1.6.3 makes
        // `antigravity-cli` before login; Gemini CLI shares `.gemini`.
        Provider::Agy => Some(HookFile {
            agent: "Antigravity CLI (agy)",
            variable: None,
            default_folder: ".gemini",
            file: "config/hooks.json",
            events_under: None,
            made_by_a_run: &["antigravity-cli"],
            setup_section: "antigravity-cli-agy-hooks",
        }),
        Provider::Pi => None,
    }
}

/// What stops a profile's hook file from being seen to register every event.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Gap {
    Unregistered,
    Missing(Vec<String>),
    NotJson,
    Unreadable,
}

/// The file that could not be read, and why.
type Unread = (PathBuf, Gap);

/// Checks that each agent that has run here registers Attention's hooks.
/// Returns the probe's status, with a note on what it could not check.
///
/// A binding recorded from a profile shows that its hooks reach Attention, so
/// any command there may be a wrapper that runs it. Where none runs it plainly,
/// the hooks come from somewhere not read here (a wrapper, a plugin, managed or
/// project settings), which can serve the agent's other profiles too, and
/// nothing is reported. Profiles with the same gap share one diagnostic.
pub fn probe(
    environment: &BTreeMap<String, String>,
    rows: &[BindingRow],
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(&'static str, Option<&'static str>)> {
    let (mut found, mut unread, mut complete) = (false, false, false);
    let mut note = None;
    for name in &manifest()?.enums.providers {
        let Some((provider, file)) =
            Provider::parse(name).and_then(|provider| Some((provider, hook_file(provider)?)))
        else {
            continue;
        };
        let events: Vec<String> = describe_hooks(name)?
            .native_hooks
            .into_iter()
            .filter(|hook| hook.registration == HookRegistration::Register)
            .map(|hook| hook.native_event)
            .collect();
        let ours = |(event, command): &(String, String)| {
            attention_event(provider, command) == Some(event.as_str())
        };
        let profiles: Vec<_> = profiles(provider, &file, environment, rows)
            .into_iter()
            .map(|(folder, bound)| {
                let read = registered_commands(provider, &file, &folder);
                (folder, bound, read)
            })
            .collect();
        if provider == Provider::Codex && !profiles.is_empty() {
            note = Some(CODEX_APPROVAL);
        }
        let from_elsewhere = profiles.iter().any(|(_, bound, read)| {
            *bound && matches!(read, Ok(commands) if !commands.iter().any(ours))
        });
        let mut gaps: BTreeMap<Gap, Vec<String>> = BTreeMap::new();
        for (folder, bound, read) in profiles {
            let works = bound || from_elsewhere;
            let (path, gap) = match read {
                Err(unread) => unread,
                Ok(commands) if !commands.iter().any(ours) => {
                    if works {
                        continue;
                    }
                    (folder.join(file.file), Gap::Unregistered)
                }
                Ok(commands) => {
                    let has_hook = |event: &String| {
                        commands
                            .iter()
                            .any(|hook| hook.0 == *event && (works || ours(hook)))
                    };
                    let missing: Vec<String> = events
                        .iter()
                        .filter(|event| !has_hook(event))
                        .cloned()
                        .collect();
                    if missing.is_empty() {
                        complete = true;
                        continue;
                    }
                    (folder.join(file.file), Gap::Missing(missing))
                }
            };
            unread |= gap == Gap::Unreadable;
            found |= gap != Gap::Unreadable;
            gaps.entry(gap)
                .or_default()
                .push(path.display().to_string());
        }
        diagnostics.extend(
            gaps.into_iter()
                .map(|(gap, files)| describe(provider, &file, gap, files)),
        );
    }
    let status = match (found, unread, complete) {
        (true, _, _) => "finding",
        (false, true, _) => "unavailable",
        (false, false, true) => "healthy",
        (false, false, false) => "unobserved",
    };
    Ok((status, note))
}

fn describe(provider: Provider, file: &HookFile, gap: Gap, files: Vec<String>) -> Diagnostic {
    let (agent, name) = (file.agent, provider.as_str());
    let (code, mut message) = match gap {
        Gap::Unregistered => (
            DiagnosticCode::HooksUnregistered,
            format!(
                "{agent} has run here, but no hook in its settings file runs `attention hooks \
                 event {name}`, so its tabs show nothing unless a wrapper script, a plugin or \
                 another settings file runs it; the setup guide has the lines to add"
            ),
        ),
        Gap::Missing(_) => (
            DiagnosticCode::HooksUnregistered,
            format!(
                "{agent}'s settings file runs `attention hooks event {name}` for some events and \
                 not for the missing ones, so its tabs can show the wrong state; the setup guide \
                 has the lines to add"
            ),
        ),
        Gap::NotJson => (
            DiagnosticCode::RecordInvalid,
            format!(
                "{agent}'s settings file is not valid JSON, so doctor cannot tell which of \
                 Attention's hooks it registers"
            ),
        ),
        Gap::Unreadable => (
            DiagnosticCode::ProbeUnavailable,
            format!(
                "{agent}'s settings file cannot be read, so doctor cannot tell which of \
                 Attention's hooks it registers"
            ),
        ),
    };
    let unregistered = code == DiagnosticCode::HooksUnregistered;
    if unregistered && provider == Provider::Codex {
        message = format!("{message}. {CODEX_APPROVAL}");
    }
    let mut item = Diagnostic::new(code, message)
        .with("provider", name)
        .with("settings_files", files);
    if unregistered {
        item.set("setup", format!("{SETUP_GUIDE}#{}", file.setup_section));
    }
    if let Gap::Missing(events) = gap {
        item.set("missing_events", events);
    }
    item
}

/// Each profile folder the agent has run in and that still exists, once however
/// it is spelled, and whether a binding was recorded from it.
fn profiles(
    provider: Provider,
    file: &HookFile,
    environment: &BTreeMap<String, String>,
    rows: &[BindingRow],
) -> Vec<(PathBuf, bool)> {
    let default = environment
        .get("HOME")
        .map(|home| Path::new(home).join(file.default_folder));
    let named = file
        .variable
        .and_then(|variable| environment.get(variable))
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from);
    let bound: BTreeSet<PathBuf> = rows
        .iter()
        .filter(|row| row.provider == provider.as_str())
        .filter_map(|row| {
            row.config_dir
                .as_ref()
                .map(PathBuf::from)
                .or(default.clone())
        })
        .collect();
    let unbound = named.into_iter().chain(default).filter(|folder| {
        file.made_by_a_run
            .iter()
            .any(|entry| folder.join(entry).exists())
    });
    let mut profiles = BTreeMap::new();
    for (folder, bound) in bound
        .into_iter()
        .map(|folder| (folder, true))
        .chain(unbound.map(|folder| (folder, false)))
        .filter(|(folder, _)| folder.is_absolute())
    {
        if let Ok(resolved) = fs::canonicalize(&folder) {
            profiles.entry(resolved).or_insert((folder, bound));
        }
    }
    profiles.into_values().collect()
}

/// Each command the profile `folder` registers, after the event it is for.
/// Empty when there is no hook file.
fn registered_commands(
    provider: Provider,
    file: &HookFile,
    folder: &Path,
) -> std::result::Result<Vec<(String, String)>, Unread> {
    let mut commands = Vec::new();
    let path = folder.join(file.file);
    if let Some(text) = contents(&path)? {
        let settings: Value = serde_json::from_str(&text).map_err(|_| (path, Gap::NotJson))?;
        let groups = match file.events_under {
            Some(key) => vec![&settings[key]],
            None => settings
                .as_object()
                .map(|groups| groups.values().collect())
                .unwrap_or_default(),
        };
        for (event, entries) in groups.into_iter().filter_map(Value::as_object).flatten() {
            // An entry is a hook, or a matcher group that holds some.
            for entry in entries.as_array().into_iter().flatten() {
                let grouped = entry["hooks"].as_array().into_iter().flatten();
                for hook in std::iter::once(entry).chain(grouped) {
                    let Some(command) = hook["command"].as_str() else {
                        continue;
                    };
                    let arguments = hook["args"].as_array().into_iter().flatten();
                    let words: Vec<&str> = std::iter::once(command)
                        .chain(arguments.filter_map(Value::as_str))
                        .collect();
                    commands.push((event.clone(), words.join(" ")));
                }
            }
        }
    }
    // Codex also takes hooks written in `config.toml` (its source at
    // `26ad281f`). A line there that runs Attention counts for the event it
    // names, without reading the TOML around it.
    if provider == Provider::Codex
        && let Some(text) = contents(&folder.join("config.toml"))?
    {
        let lines = text
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'));
        commands.extend(lines.filter_map(|line| {
            attention_event(provider, line).map(|event| (event.to_owned(), line.to_owned()))
        }));
    }
    Ok(commands)
}

/// The file's text, or `None` when there is no file.
fn contents(path: &Path) -> std::result::Result<Option<String>, Unread> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err((path.to_owned(), Gap::Unreadable)),
    }
}

/// The event that `command` runs `hooks event <provider>` for.
fn attention_event(provider: Provider, command: &str) -> Option<&str> {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || "'\";&|()".contains(c))
        .filter(|word| !word.is_empty())
        .collect();
    let start = words
        .windows(2)
        .position(|pair| pair == ["hooks", "event"])?;
    words[start + 2..]
        .iter()
        .copied()
        .skip_while(|word| *word != provider.as_str())
        .skip(1)
        .find(|word| !word.starts_with('-'))
}
