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

/// Read in the source of Codex 0.166.0, which keeps approvals in the
/// `hooks.state` table of `config.toml`.
const CODEX_APPROVAL: &str = "Codex skips a new or edited hook until you approve it, on its \
                              startup review screen or in /hooks; doctor does not check whether \
                              you have";

/// The variable through which a hook names its agent's process, which that agent
/// needs to claim its own pane.
const HOST_VARIABLE: &str = "WEZTERM_ATTENTION_HOST_PID";

/// Where an agent keeps the file its hooks are registered in.
struct HookFile {
    provider: Provider,
    agent: &'static str,
    /// The profile folder: what the variable names, else this folder of the
    /// home directory.
    variable: Option<&'static str>,
    default_folder: &'static str,
    /// The file, in the profile folder.
    file: &'static str,
    /// Entries of the profile folder that the agent makes when it runs. The
    /// folder alone does not show that it ran: a dotfiles or skills manager
    /// makes one for an agent that is not installed.
    made_by_a_run: &'static [&'static str],
    setup_section: &'static str,
    /// The events Attention asks to be registered.
    events: Vec<String>,
}

/// The commands a hook file registers, each after the event it is for.
struct Hooks {
    /// Those that run Attention for that event.
    ours: Vec<(String, String)>,
    others: Vec<(String, String)>,
    /// Whether the file switches every hook off.
    disabled: bool,
}

/// `None` for an agent that reads no hook file. Pi loads Attention as an
/// extension, from a package, a path, a folder or a flag, so no one file shows
/// that it does not.
fn hook_file(provider: Provider) -> Result<Option<HookFile>> {
    let events = describe_hooks(provider.as_str())?
        .native_hooks
        .into_iter()
        .filter(|hook| hook.registration == HookRegistration::Register)
        .map(|hook| hook.native_event)
        .collect();
    Ok(match provider {
        // Claude Code 2.1.357 makes `sessions` at its first start, before
        // login. `projects` holds its transcripts.
        Provider::Claude => Some(HookFile {
            provider,
            agent: "Claude Code",
            variable: Some("CLAUDE_CONFIG_DIR"),
            default_folder: ".claude",
            file: "settings.json",
            made_by_a_run: &["sessions", "projects"],
            setup_section: "claude-code-hooks",
            events,
        }),
        // Codex 0.179.0 makes `installation_id` at its first start, before
        // login. `sessions` holds its rollouts.
        Provider::Codex => Some(HookFile {
            provider,
            agent: "Codex",
            variable: Some("CODEX_HOME"),
            default_folder: ".codex",
            file: "hooks.json",
            made_by_a_run: &["installation_id", "sessions"],
            setup_section: "codex-hooks",
            events,
        }),
        // No variable moves the folder of agy 1.5.16. agy 1.6.3 makes
        // `installation_id` at its first start, before login. Other tools put
        // skills and settings in the same folder.
        Provider::Agy => Some(HookFile {
            provider,
            agent: "Antigravity CLI (agy)",
            variable: None,
            default_folder: ".gemini",
            file: "config/hooks.json",
            made_by_a_run: &["antigravity-cli/installation_id"],
            setup_section: "antigravity-cli-agy-hooks",
            events,
        }),
        Provider::Pi => None,
    })
}

/// What doctor reports of a profile's hook file.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Gap {
    Unregistered,
    Missing(Vec<String>),
    Disabled,
    NotJson,
    Unreadable,
}

/// The file that could not be read, and why.
type Unread = (PathBuf, Gap);

/// Whether the profile `folder` of `provider` runs Attention's hooks. One whose
/// hook file cannot be read may.
pub fn calls_attention(provider: Provider, folder: &Path) -> bool {
    hook_file(provider)
        .ok()
        .flatten()
        .is_some_and(|file| match file.hooks(folder) {
            Ok(hooks) => !hooks.disabled && !hooks.ours.is_empty(),
            Err((_, gap)) => gap == Gap::Unreadable,
        })
}

/// Checks that each agent that has run here registers Attention's hooks.
/// Returns the probe's status, with notes on what it took for granted.
/// `self_claims` says whether an agent can claim its own pane here.
///
/// A binding recorded from a profile shows that its hooks reach Attention, so
/// any command there may be a wrapper that runs it. Where none runs it plainly,
/// the hooks are assumed to come from somewhere not read here (a wrapper, a
/// plugin, managed or project settings), which can serve the agent's other
/// profiles too. Profiles with the same gap share one diagnostic.
pub fn probe(
    environment: &BTreeMap<String, String>,
    rows: &[BindingRow],
    self_claims: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(&'static str, Vec<String>)> {
    let (mut found, mut unread, mut complete) = (false, false, false);
    let mut notes = Vec::new();
    for name in &manifest()?.enums.providers {
        let Some(file) = Provider::parse(name).map(hook_file).transpose()?.flatten() else {
            continue;
        };
        let agent = file.agent;
        let profiles: Vec<_> = file
            .profiles(environment, rows)
            .into_iter()
            .map(|(folder, bound)| (folder.join(file.file), bound, file.hooks(&folder)))
            .collect();
        if file.provider == Provider::Codex && !profiles.is_empty() {
            notes.push(CODEX_APPROVAL.to_owned());
        }
        let from_elsewhere = profiles
            .iter()
            .any(|(_, bound, read)| matches!(read, Ok(hooks) if *bound && hooks.ours.is_empty()));
        let mut gaps: BTreeMap<Gap, Vec<String>> = BTreeMap::new();
        let (mut assumed, mut claimless) = (Vec::new(), Vec::new());
        for (path, bound, read) in profiles {
            let path = path.display().to_string();
            let works = bound || from_elsewhere;
            let hooks = match read {
                Ok(hooks) => hooks,
                Err((unread, gap)) => {
                    gaps.entry(gap)
                        .or_default()
                        .push(unread.display().to_string());
                    continue;
                }
            };
            if hooks.ours.is_empty() {
                if works {
                    assumed.push(path);
                } else {
                    gaps.entry(Gap::Unregistered).or_default().push(path);
                }
                continue;
            }
            let names_host = |(_, command): &(String, String)| command.contains(HOST_VARIABLE);
            if self_claims && !hooks.ours.iter().any(names_host) {
                claimless.push(path.clone());
            }
            let mut missing = file.events.clone();
            missing.retain(|event| {
                let has = |hooks: &[(String, String)]| hooks.iter().any(|(of, _)| of == event);
                !(has(&hooks.ours) || works && has(&hooks.others))
            });
            complete |= missing.is_empty() && !hooks.disabled;
            if hooks.disabled {
                gaps.entry(Gap::Disabled).or_default().push(path.clone());
            }
            if !missing.is_empty() {
                gaps.entry(Gap::Missing(missing)).or_default().push(path);
            }
        }
        if !assumed.is_empty() {
            notes.push(format!(
                "{agent}: no hook in {} runs `attention hooks event {name}`, but sessions of it \
                 were recorded, so its hooks are assumed to come from a wrapper script, a plugin \
                 or another settings file. If its tabs have gone dark, register the hooks there",
                assumed.join(", ")
            ));
        }
        if !claimless.is_empty() {
            notes.push(format!(
                "{agent}: no hook in {} sets {HOST_VARIABLE}=$PPID, so its sessions are recorded \
                 only in panes claimed by a shell",
                claimless.join(", ")
            ));
        }
        unread |= gaps.contains_key(&Gap::Unreadable);
        found |= gaps.keys().any(|gap| *gap != Gap::Unreadable);
        diagnostics.extend(
            gaps.into_iter()
                .map(|(gap, files)| file.describe(gap, files)),
        );
    }
    let status = match (found, unread, complete) {
        (true, _, _) => "finding",
        (false, true, _) => "unavailable",
        (false, false, true) => "healthy",
        (false, false, false) => "unobserved",
    };
    Ok((status, notes))
}

impl HookFile {
    fn describe(&self, gap: Gap, files: Vec<String>) -> Diagnostic {
        let (agent, name) = (self.agent, self.provider.as_str());
        let (code, mut message) = match gap {
            Gap::Unregistered => (
                DiagnosticCode::HooksUnregistered,
                format!(
                    "{agent} has run here, but no hook in its settings file runs `attention \
                     hooks event {name}`, so its tabs show nothing unless a wrapper script, a \
                     plugin or another settings file runs it; the setup guide has the lines to add"
                ),
            ),
            Gap::Missing(_) => (
                DiagnosticCode::HooksUnregistered,
                format!(
                    "{agent}'s settings file runs `attention hooks event {name}` for some events \
                     and not for the missing ones, so its tabs can show the wrong state unless a \
                     plugin or another settings file has the rest; the setup guide has the lines \
                     to add"
                ),
            ),
            Gap::Disabled => (
                DiagnosticCode::HooksDisabled,
                format!(
                    "{agent}'s settings file registers Attention's hooks and switches every hook \
                     off with `disableAllHooks`, so its tabs show nothing unless a project's \
                     settings switch them on"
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
        if unregistered && self.provider == Provider::Codex {
            message = format!("{message}. {CODEX_APPROVAL}");
        }
        let mut item = Diagnostic::new(code, message)
            .with("provider", name)
            .with("settings_files", files);
        if unregistered {
            item.set("setup", format!("{SETUP_GUIDE}#{}", self.setup_section));
        }
        if let Gap::Missing(events) = gap {
            item.set("missing_events", events);
        }
        item
    }

    /// Each profile folder the agent has run in and that still exists, once
    /// however it is spelled, and whether a binding was recorded from it.
    fn profiles(
        &self,
        environment: &BTreeMap<String, String>,
        rows: &[BindingRow],
    ) -> Vec<(PathBuf, bool)> {
        let default = environment
            .get("HOME")
            .map(|home| Path::new(home).join(self.default_folder));
        let named = self
            .variable
            .and_then(|variable| environment.get(variable))
            .map(PathBuf::from);
        let bound: BTreeSet<PathBuf> = rows
            .iter()
            .filter(|row| row.provider == self.provider.as_str())
            .filter_map(|row| {
                row.config_dir
                    .as_ref()
                    .map(PathBuf::from)
                    .or(default.clone())
            })
            .collect();
        let unbound = named.into_iter().chain(default).filter(|folder| {
            self.made_by_a_run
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

    /// The hooks of the profile `folder`, none when there is no file.
    fn hooks(&self, folder: &Path) -> std::result::Result<Hooks, Unread> {
        let path = folder.join(self.file);
        let text = contents(&path)?.unwrap_or_else(|| "{}".to_owned());
        let mut json = text.as_str();
        // Claude Code 2.1.357 skips a byte-order mark, and takes a blank file as
        // one with no settings.
        if self.provider == Provider::Claude {
            json = json.strip_prefix('\u{feff}').unwrap_or(json);
            if json.trim().is_empty() {
                json = "{}";
            }
        }
        let settings: Value = serde_json::from_str(json).map_err(|_| (path, Gap::NotJson))?;
        // agy holds the events under names of the user's choosing, and its form
        // has some hooks outside a matcher group. Whether agy runs a hook
        // written the other way round is not known, so either counts. Claude
        // Code 2.1.357 and Codex (its source at `26ad281f`) skip a hook that is
        // in no group.
        let agy = self.provider == Provider::Agy;
        let named: Vec<&Value> = if agy {
            settings
                .as_object()
                .into_iter()
                .flat_map(|all| all.values())
                .collect()
        } else {
            vec![&settings["hooks"]]
        };
        let mut commands = Vec::new();
        for (event, entries) in named.into_iter().filter_map(Value::as_object).flatten() {
            for entry in entries.as_array().into_iter().flatten() {
                let grouped = entry["hooks"].as_array().into_iter().flatten();
                for hook in grouped.chain(agy.then_some(entry)) {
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
        // Codex also takes hooks written in `config.toml` (its source at
        // `26ad281f`). A line there that runs Attention counts for the event it
        // names, without reading the TOML around it.
        if self.provider == Provider::Codex
            && let Some(text) = contents(&folder.join("config.toml"))?
        {
            let lines = text
                .lines()
                .filter(|line| !line.trim_start().starts_with('#'));
            commands.extend(lines.filter_map(|line| {
                self.attention_event(line)
                    .map(|event| (event.to_owned(), line.to_owned()))
            }));
        }
        let (ours, others) = commands
            .into_iter()
            .partition(|(event, command)| self.attention_event(command) == Some(event));
        Ok(Hooks {
            ours,
            others,
            disabled: self.provider == Provider::Claude && settings["disableAllHooks"] == true,
        })
    }

    /// The event that `command` runs `hooks event <provider>` for: the first
    /// later word that is one, since an option and its value can come between.
    fn attention_event<'a>(&self, command: &'a str) -> Option<&'a str> {
        let words: Vec<&str> = command
            .split(|c: char| c.is_whitespace() || "'\"`\\;&|<>)".contains(c))
            .filter(|word| !word.is_empty())
            .collect();
        let start = words
            .windows(2)
            .position(|pair| pair == ["hooks", "event"])?;
        words[start + 2..]
            .iter()
            .copied()
            .skip_while(|word| *word != self.provider.as_str())
            .find(|word| self.events.iter().any(|event| event == word))
    }
}

/// The file's text, or `None` when there is no file. Only a regular file is
/// opened: reading a pipe can wait for ever.
fn contents(path: &Path) -> std::result::Result<Option<String>, Unread> {
    let unreadable = || (path.to_owned(), Gap::Unreadable);
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            fs::read_to_string(path).map(Some).map_err(|_| unreadable())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err(unreadable()),
    }
}
