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

/// Read in the source of Codex 0.166.0, which keeps approvals and the switch of
/// each hook in the `hooks.state` table of `config.toml`.
const CODEX_APPROVAL: &str = "Codex skips a new or edited hook until you approve it, on its \
                              startup review screen or in /hooks, and a hook you switched off \
                              there; doctor does not check either";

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
    /// How the file switches hooks off, and what else can switch them on.
    switch: &'static str,
    setup_section: &'static str,
    /// The events Attention asks to be registered.
    events: Vec<String>,
}

/// A hook that runs Attention for the event it is registered for.
struct Hook {
    event: String,
    file: PathBuf,
    /// Whether its command names the agent's process.
    names_host: bool,
    /// Whether it has a matcher, or Claude Code's `if`, that can leave some of
    /// the event out.
    matched: bool,
    /// Whether the group of agy's hooks it is in is switched off.
    off: bool,
}

/// What a profile's hook files register.
struct Hooks {
    ours: Vec<Hook>,
    /// The events the JSON file registers a command for that may be a wrapper
    /// around Attention's. One in Codex's `config.toml` is not seen.
    others: BTreeSet<String>,
    /// Where the agent refuses the JSON file: the events it registers there in
    /// vain, which `ours` leaves out.
    refused: Option<BTreeSet<String>>,
    /// The file that switches Attention's hooks off, or every hook.
    switched_off: Option<PathBuf>,
}

impl Hooks {
    /// The events whose every hook is as `doubt` says, and those hooks' files.
    fn only(&self, doubt: impl Fn(&Hook) -> bool) -> (Vec<String>, BTreeSet<PathBuf>) {
        let doubted = |hook: &&Hook| {
            let mut same = self.ours.iter().filter(|other| other.event == hook.event);
            same.all(&doubt)
        };
        let (events, files): (BTreeSet<_>, _) = self
            .ours
            .iter()
            .filter(doubted)
            .map(|hook| (hook.event.clone(), hook.file.clone()))
            .unzip();
        (events.into_iter().collect(), files)
    }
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
            // Claude Code 2.1.357 takes no `false` from a project's
            // `settings.json`, and says that managed hooks run all the same.
            switch: "every hook off with `disableAllHooks`, so its tabs show nothing unless \
                     managed settings register the hooks, or a project's `settings.local.json` or \
                     `--settings` switches them on",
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
            switch: "every hook off with `hooks`, or its old name `codex_hooks`, under \
                     `[features]`, so its tabs show nothing unless a project's `config.toml`, a \
                     profile or the command line switches them on",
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
            switch: "Attention's hooks off with `\"enabled\": false`, so its tabs show nothing or \
                     the wrong state",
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
    /// With the events that no file registers.
    Refused(Vec<String>),
    Unreadable,
}

/// What doctor takes for granted where it reports no gap, with the events it
/// is about.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Assumption {
    HooksElsewhere,
    OtherCommand(Vec<String>),
    ShellClaim(Vec<String>),
    Matcher(Vec<String>),
}

/// Profile folders by where they resolve to: each as it was named, and whether a
/// binding was recorded from it.
type Profiles = BTreeMap<PathBuf, (PathBuf, bool)>;

/// The file that could not be read, and why.
type Unread = (PathBuf, Gap);

/// Whether the profile `folder` of `provider` runs Attention's hooks. True as
/// well when its hook file cannot be read.
pub fn calls_attention(provider: Provider, folder: &Path) -> bool {
    hook_file(provider)
        .ok()
        .flatten()
        .is_some_and(|file| match file.hooks(folder) {
            Ok(hooks) => hooks.switched_off.is_none() && !hooks.ours.is_empty(),
            Err((_, gap)) => gap == Gap::Unreadable,
        })
}

/// Checks that each agent that has run here registers Attention's hooks.
/// Returns the probe's status, with notes on what it took for granted.
/// `self_claims` says whether an agent can claim its own pane here.
///
/// A binding recorded from a profile shows that its hooks reach Attention, so
/// any other command there may be a wrapper that runs it. Where none runs it plainly,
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
        let folders = file.profiles(environment, rows);
        notes.extend(file.passed_over(environment, &folders));
        let profiles: Vec<_> = folders
            .into_values()
            .map(|(folder, bound)| (folder.join(file.file), bound, file.hooks(&folder)))
            .collect();
        if file.provider == Provider::Codex && !profiles.is_empty() {
            notes.push(CODEX_APPROVAL.to_owned());
        }
        let from_elsewhere = profiles.iter().any(|(_, bound, read)| {
            matches!(read, Ok(hooks) if *bound && hooks.refused.is_none() && hooks.ours.is_empty())
        });
        let mut gaps: BTreeMap<Gap, BTreeSet<PathBuf>> = BTreeMap::new();
        let mut assumptions: BTreeMap<Assumption, BTreeSet<PathBuf>> = BTreeMap::new();
        for (path, bound, read) in profiles {
            let hooks = match read {
                Ok(hooks) => hooks,
                Err((unread, gap)) => {
                    gaps.entry(gap).or_default().insert(unread);
                    continue;
                }
            };
            let works = bound || from_elsewhere;
            let runs = hooks.switched_off.is_none();
            if let Some(file) = &hooks.switched_off {
                gaps.entry(Gap::Disabled).or_default().insert(file.clone());
            }
            if hooks.ours.is_empty() && hooks.refused.is_none() {
                if !works {
                    gaps.entry(Gap::Unregistered).or_default().insert(path);
                } else if runs {
                    let known = assumptions.entry(Assumption::HooksElsewhere);
                    known.or_default().insert(path);
                }
                continue;
            }
            let unserved = |event: &&String| hooks.ours.iter().all(|hook| hook.event != **event);
            let (stood_in, missing): (Vec<_>, Vec<_>) = file
                .events
                .iter()
                .filter(unserved)
                .cloned()
                .partition(|event| {
                    works && hooks.refused.is_none() && hooks.others.contains(event)
                });
            let doubts: [(fn(_) -> _, _); 3] = [
                (Assumption::OtherCommand, (stood_in, [path.clone()].into())),
                (
                    Assumption::ShellClaim,
                    hooks.only(|hook| self_claims && !hook.names_host),
                ),
                (Assumption::Matcher, hooks.only(|hook| hook.matched)),
            ];
            for (about, (events, files)) in doubts {
                if !events.is_empty() {
                    assumptions.entry(about(events)).or_default().extend(files);
                }
            }
            complete |= missing.is_empty() && runs;
            if !missing.is_empty() {
                let gap = match hooks.refused {
                    Some(vain) => {
                        // What is assumed of a file that is not refused holds of
                        // this one once its key is gone.
                        let none_named = hooks.ours.is_empty() && vain.is_empty();
                        let assumed =
                            |event: &String| works && (none_named || hooks.others.contains(event));
                        let missing = missing.into_iter();
                        let nowhere = missing.filter(|e| !vain.contains(e) && !assumed(e));
                        Gap::Refused(nowhere.collect())
                    }
                    None => Gap::Missing(missing),
                };
                gaps.entry(gap).or_default().insert(path);
            }
        }
        notes.extend(
            assumptions
                .into_iter()
                .map(|(assumption, files)| file.note(assumption, files)),
        );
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
    fn note(&self, assumption: Assumption, files: BTreeSet<PathBuf>) -> String {
        let (agent, name) = (self.agent, self.provider.as_str());
        let files = shown(files).join(", ");
        match assumption {
            Assumption::HooksElsewhere => format!(
                "{agent}: no hook in {files} runs `attention hooks event {name}`, but sessions of \
                 it were recorded, so its hooks are assumed to come from a wrapper script, a \
                 plugin or another settings file. If its tabs have gone dark, register the hooks \
                 there"
            ),
            Assumption::OtherCommand(events) => format!(
                "{agent}: sessions of it were recorded, so the other command that {files} \
                 registers for {} is assumed to run Attention",
                events.join(", ")
            ),
            Assumption::ShellClaim(events) => format!(
                "{agent}: the hooks for {} in {files} do not set {HOST_VARIABLE}=$PPID, so they \
                 record only in panes claimed by a shell",
                events.join(", ")
            ),
            Assumption::Matcher(events) => format!(
                "{agent}: the hooks for {} in {files} have a matcher or an `if`; doctor does not \
                 check what it leaves out",
                events.join(", ")
            ),
        }
    }

    fn describe(&self, gap: Gap, files: BTreeSet<PathBuf>) -> Diagnostic {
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
                format!("{agent}'s settings file switches {}", self.switch),
            ),
            Gap::NotJson => (
                DiagnosticCode::RecordInvalid,
                format!(
                    "{agent}'s settings file is not valid JSON, so doctor cannot tell which of \
                     Attention's hooks it registers"
                ),
            ),
            Gap::Refused(_) => (
                DiagnosticCode::RecordInvalid,
                format!(
                    "{agent}'s settings file has a key other than `description` and `hooks`, for \
                     which {agent} 0.179.0 runs none of the hooks in it, so its tabs show nothing \
                     or the wrong state unless another file registers them"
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
            .with("settings_files", shown(files));
        let missing = match gap {
            Gap::Missing(events) | Gap::Refused(events) => events,
            Gap::Unregistered | Gap::Disabled | Gap::NotJson | Gap::Unreadable => Vec::new(),
        };
        if unregistered || !missing.is_empty() {
            item.set("setup", format!("{SETUP_GUIDE}#{}", self.setup_section));
        }
        if !missing.is_empty() {
            item.set("missing_events", missing);
        }
        item
    }

    /// The folder the agent's variable names. Codex takes a relative one from the
    /// folder it is started in (its source at `26ad281f`).
    fn named(&self, environment: &BTreeMap<String, String>) -> Option<PathBuf> {
        std::path::absolute(environment.get(self.variable?)?).ok()
    }

    /// Says when the folder the agent's variable names is not one of `profiles`:
    /// whoever set it would take doctor's answer for one about that folder.
    fn passed_over(
        &self,
        environment: &BTreeMap<String, String>,
        profiles: &Profiles,
    ) -> Option<String> {
        let named = self.named(environment)?;
        let why = match fs::canonicalize(&named) {
            Ok(found) if profiles.contains_key(&found) => return None,
            Ok(_) => "nothing in it shows that the agent has run there",
            Err(error) if error.kind() == ErrorKind::NotFound => "it was not found",
            Err(_) => "it cannot be looked into",
        };
        Some(format!(
            "{}: doctor did not check {}, which {} names, because {why}",
            self.agent,
            named.display(),
            self.variable?
        ))
    }

    /// Each profile folder the agent has run in and that still exists, once
    /// however it is spelled, and whether a binding was recorded from it. One
    /// that cannot be looked into may be such a folder.
    fn profiles(&self, environment: &BTreeMap<String, String>, rows: &[BindingRow]) -> Profiles {
        let default = environment
            .get("HOME")
            .map(|home| Path::new(home).join(self.default_folder));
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
        let named = self.named(environment);
        let unbound = named.into_iter().chain(default).filter(|folder| {
            let mut entries = self.made_by_a_run.iter();
            entries.any(|entry| folder.join(entry).try_exists().unwrap_or(true))
        });
        let mut profiles = Profiles::new();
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
        profiles
    }

    /// The hooks of the profile `folder`, none when there is no file.
    fn hooks(&self, folder: &Path) -> std::result::Result<Hooks, Unread> {
        let path = folder.join(self.file);
        let claude = self.provider == Provider::Claude;
        let text = contents(&path, claude)?.unwrap_or_else(|| "{}".to_owned());
        let mut json = text.as_str();
        // Claude Code 2.1.357 skips a byte-order mark, and takes a blank file as
        // one with no settings.
        if claude {
            json = json.strip_prefix('\u{feff}').unwrap_or(json);
            if json.trim().is_empty() {
                json = "{}";
            }
        }
        let settings: Value =
            serde_json::from_str(json).map_err(|_| (path.clone(), Gap::NotJson))?;
        // Codex refuses the whole file for any other key (its source at
        // `26ad281f`, and 0.179.0 does).
        let codex = self.provider == Provider::Codex;
        let known = |key: &String| ["description", "hooks"].contains(&key.as_str());
        let mut objects = settings.as_object().into_iter();
        let refused = codex && objects.any(|all| !all.keys().all(known));
        // agy 1.5.16 holds the events in groups named as the user likes, and its
        // form has some hooks outside a matcher group. Whether agy runs a hook
        // written the other way round is not known, so either counts. Claude
        // Code 2.1.357 and Codex (its source at `26ad281f`) skip a hook that is
        // in no group, and one whose `type` is not `command` runs no command.
        let agy = self.provider == Provider::Agy;
        let groups: Vec<&Value> = if agy {
            settings
                .as_object()
                .into_iter()
                .flat_map(|all| all.values())
                .collect()
        } else {
            vec![&settings["hooks"]]
        };
        let mut hooks = Hooks {
            ours: Vec::new(),
            others: BTreeSet::new(),
            refused: None,
            switched_off: (claude && settings["disableAllHooks"] == true).then(|| path.clone()),
        };
        let entries = groups.into_iter().flat_map(|group| {
            let off = agy && group["enabled"] == false;
            let events = group.as_object().into_iter().flatten();
            events.flat_map(move |(event, entries)| {
                let entries = entries.as_array().into_iter().flatten();
                entries.map(move |entry| (event, entry, off))
            })
        });
        for (event, entry, off) in entries {
            let matcher = entry["matcher"].as_str().unwrap_or_default();
            let matches_all = ["", "*", ".*"].contains(&matcher);
            let grouped = entry["hooks"].as_array().into_iter().flatten();
            for hook in grouped.chain(agy.then_some(entry)) {
                let Some(command) = hook["command"].as_str() else {
                    continue;
                };
                if !agy && hook["type"] != "command" {
                    continue;
                }
                let condition = hook["if"].as_str();
                let arguments = hook["args"].as_array().into_iter().flatten();
                let words: Vec<&str> = std::iter::once(command)
                    .chain(arguments.filter_map(Value::as_str))
                    .collect();
                let command = words.join(" ");
                let mut calls = self.calls(&command).into_iter();
                if let Some((_, names_host)) = calls.find(|(called, _)| called == event) {
                    hooks.ours.push(Hook {
                        event: event.clone(),
                        file: path.clone(),
                        names_host,
                        matched: !matches_all || claude && condition.is_some_and(|c| !c.is_empty()),
                        off,
                    });
                } else if !self.names_an_event(&command) {
                    hooks.others.insert(event.clone());
                }
            }
        }
        if refused {
            let vain = hooks.ours.drain(..).map(|hook| hook.event);
            hooks.refused = Some(vain.collect());
        }
        if codex {
            self.read_codex_config(folder.join("config.toml"), &mut hooks)?;
        }
        if !hooks.only(|hook| hook.off).0.is_empty() {
            hooks.switched_off = Some(path);
        }
        Ok(hooks)
    }

    /// Codex also takes hooks written in `config.toml` (its source at
    /// `26ad281f`), and a switch for all of them. A line that runs Attention
    /// counts for each event it names, without reading the TOML around it. The
    /// switch counts as Codex 0.179.0 writes it, in a `[features]` table, or as
    /// a dotted key; the old name gives way to the new one.
    fn read_codex_config(
        &self,
        file: PathBuf,
        hooks: &mut Hooks,
    ) -> std::result::Result<(), Unread> {
        let text = one_line_strings(&contents(&file, false)?.unwrap_or_default());
        let mut table = String::new();
        let mut settings = BTreeSet::new();
        for line in text.lines() {
            let calls = self.calls(line).into_iter();
            hooks.ours.extend(calls.map(|(event, names_host)| Hook {
                event: event.to_owned(),
                file: file.clone(),
                names_host,
                matched: false,
                off: false,
            }));
            let bare: String = line.split_whitespace().collect();
            if bare.starts_with('[') {
                table = format!("{}.", bare.trim_matches(['[', ']']));
            } else {
                settings.insert(format!("{table}{bare}"));
            }
        }
        if settings.contains("features.hooks=false")
            || settings.contains("features.codex_hooks=false")
                && !settings.contains("features.hooks=true")
        {
            hooks.switched_off = Some(file);
        }
        Ok(())
    }

    /// Each event that `command` runs `hooks event <provider>` for, and whether
    /// a word before that call names the agent's process. The event is the first
    /// later word that is one, since an option and its value can come between.
    fn calls<'a>(&self, command: &'a str) -> Vec<(&'a str, bool)> {
        let words = shell_words(command);
        let mut calls = Vec::new();
        let mut rest = words.as_slice();
        while let Some(start) = next_call(rest) {
            let names_host = rest[..start]
                .iter()
                .any(|word| word.contains(HOST_VARIABLE));
            rest = &rest[start + 2..];
            let event = rest[..next_call(rest).unwrap_or(rest.len())]
                .iter()
                .copied()
                .skip_while(|word| *word != self.provider.as_str())
                .find(|word| self.events.iter().any(|event| event == word));
            calls.extend(event.map(|event| (event, names_host)));
        }
        calls
    }

    /// Whether every `hooks event` that `command` runs plainly names what it is
    /// for, right or wrong. Such a line does not stand in for another event, as
    /// a wrapper might, or a call that takes the event from a variable or from
    /// another command.
    fn names_an_event(&self, command: &str) -> bool {
        let line = command.replace("\\\n", " ");
        let mut calls = line.split([';', '&', '|', '\n']).filter_map(|part| {
            let words: Vec<&str> = part.split_whitespace().collect();
            let bare: Vec<&str> = words.iter().map(|w| w.trim_matches(['"', '\''])).collect();
            Some(words[next_call(&bare)? + 2..].join(" "))
        });
        let plain = |call: String| {
            let mut words = shell_words(&call).into_iter();
            !call.contains(['$', '`'])
                || words.any(|word| Provider::parse(word).is_some())
                    && words.any(|word| self.events.iter().any(|e| e.eq_ignore_ascii_case(word)))
        };
        calls.next().is_some_and(&plain) && calls.all(plain)
    }
}

fn shown(files: BTreeSet<PathBuf>) -> Vec<String> {
    let files = files.iter().map(|file| file.display().to_string());
    files.collect()
}

fn shell_words(command: &str) -> Vec<&str> {
    command
        .split(|c: char| c.is_whitespace() || "'\"`\\;&|<>)".contains(c))
        .filter(|word| !word.is_empty())
        .collect()
}

/// Where the first `hooks event` of `words` is.
fn next_call(words: &[&str]) -> Option<usize> {
    words.windows(2).position(|pair| pair == ["hooks", "event"])
}

/// The TOML `text` without its comments and with each string on one line,
/// between double quotes.
fn one_line_strings(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    // The quotes that end the string `rest` starts in.
    let mut open: Option<&str> = None;
    while let Some(first) = rest.chars().next() {
        let mut taken = first.len_utf8();
        let quotes = ["\"\"\"", "'''", "\"", "'"]
            .into_iter()
            .find(|quotes| rest.starts_with(quotes) && open.is_none_or(|open| open == *quotes));
        if let Some(quotes) = quotes {
            taken = quotes.len();
            // Long quotes can follow one or two that the string ends in.
            if open.is_some() && taken == 3 {
                let inside = rest[taken..].chars().take(2);
                taken += inside.take_while(|quote| *quote == first).count();
            }
            open = open.xor(Some(quotes));
            plain.push('"');
        } else if first == '#' && open.is_none() {
            taken = rest.find('\n').unwrap_or(rest.len());
        } else if first == '\n' {
            // Only the long quotes hold a string over several lines.
            open = open.filter(|quotes| quotes.len() == 3);
            plain.push(if open.is_some() { ' ' } else { '\n' });
        } else {
            let escapes = first == '\\' && open.is_some_and(|quotes| quotes.starts_with('"'));
            if escapes && rest[1..].starts_with(['"', '\\']) {
                taken = 2;
            }
            plain.push_str(&rest[..taken]);
        }
        rest = &rest[taken..];
    }
    plain
}

/// The file's text, or `None` when there is no file. Only a regular file is
/// opened: reading a pipe can wait for ever. `lossy` takes bytes that are not
/// UTF-8, as Claude Code 2.1.357 does. Codex (its source at `26ad281f`) refuses
/// them; what agy does is not known.
fn contents(path: &Path, lossy: bool) -> std::result::Result<Option<String>, Unread> {
    let text = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::read(path).ok().and_then(|bytes| {
            if lossy {
                Some(String::from_utf8_lossy(&bytes).into_owned())
            } else {
                String::from_utf8(bytes).ok()
            }
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        _ => None,
    };
    text.map(Some)
        .ok_or_else(|| (path.to_owned(), Gap::Unreadable))
}
