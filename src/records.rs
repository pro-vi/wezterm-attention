use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use crate::identity::{PaneAddress, effective_uid};
use crate::observations::{LifecycleObservation, LifecycleSnapshot};
use crate::protocol::{
    AttentionError, Diagnostic, DiagnosticCode, Manifest, Result, free_of_control, manifest,
    validate_lifecycle_observation, validate_lifecycle_shape, validate_record,
};

#[derive(Clone, Debug, Default)]
pub struct RecordIdentity {
    address: Option<PaneAddress>,
    realm_id: Option<String>,
    incarnation_id: Option<String>,
    launch_id: Option<String>,
    binding_id: Option<String>,
    key: Option<(String, String)>,
    launch_target: bool,
}

impl RecordIdentity {
    pub fn unscoped() -> Self {
        Self::default()
    }

    pub fn realm(realm_id: &str) -> Self {
        Self {
            realm_id: Some(realm_id.to_owned()),
            ..Self::default()
        }
    }

    pub fn incarnation(realm_id: &str, incarnation_id: &str) -> Self {
        Self {
            realm_id: Some(realm_id.to_owned()),
            incarnation_id: Some(incarnation_id.to_owned()),
            ..Self::default()
        }
    }

    pub fn pane(address: &PaneAddress) -> Self {
        Self {
            address: Some(address.clone()),
            ..Self::default()
        }
    }

    pub fn launch(address: &PaneAddress, launch_id: &str) -> Self {
        Self {
            address: Some(address.clone()),
            launch_id: Some(launch_id.to_owned()),
            launch_target: true,
            ..Self::default()
        }
    }

    pub fn binding(address: &PaneAddress, launch_id: &str, binding_id: &str) -> Self {
        Self {
            address: Some(address.clone()),
            launch_id: Some(launch_id.to_owned()),
            binding_id: Some(binding_id.to_owned()),
            ..Self::default()
        }
    }

    pub fn review(address: &PaneAddress, owner_key: &str) -> Self {
        Self::pane(address).keyed(REVIEW_KEY, owner_key)
    }

    pub fn agent(
        address: &PaneAddress,
        launch_id: &str,
        binding_id: &str,
        agent_key: &str,
    ) -> Self {
        Self::binding(address, launch_id, binding_id).keyed(AGENT_KEY, agent_key)
    }

    pub fn from_record(value: &Value) -> Self {
        let address = value
            .get("address")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        let realm_id = value
            .get("realm_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let incarnation_id = value
            .get("incarnation_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let launch_id = value
            .get("launch_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let target = value.get("target").and_then(Value::as_object);
        let binding_id = value
            .get("binding_id")
            .and_then(Value::as_str)
            .or_else(|| {
                target
                    .and_then(|target| target.get("binding_id"))
                    .and_then(Value::as_str)
            })
            .map(str::to_owned);
        let key = [REVIEW_KEY, AGENT_KEY].into_iter().find_map(|field| {
            value
                .get(field)
                .and_then(Value::as_str)
                .map(|value| (field.to_owned(), value.to_owned()))
        });
        Self {
            address,
            realm_id,
            incarnation_id,
            launch_id,
            binding_id,
            key,
            launch_target: target
                .is_some_and(|target| target.get("kind").and_then(Value::as_str) == Some("launch")),
        }
    }

    /// The identity the path of a record of `kind` fixes, when the path is
    /// where [`FIXED_RECORDS`] or [`KEYED_RECORDS`] keep that kind, and an
    /// error otherwise. This is the check that a record's place and its
    /// contents agree, so any path it cannot place is refused.
    pub fn from_state_path(root: &Path, path: &Path, kind: &str) -> Result<Self> {
        let parts: Vec<_> = path
            .strip_prefix(root)
            .map_err(|_| AttentionError::invalid_record("state path is outside its root"))?
            .iter()
            .map(|part| part.to_str())
            .collect();
        let invalid = || AttentionError::invalid_record("state record path has the wrong shape");
        if parts.first() == Some(&Some("v2")) && parts.get(1) == Some(&Some("sessions")) {
            // The index names each entry by what it holds, which the reader
            // checks; the path fixes no field of the record.
            let shaped = match kind {
                "session_index" => parts.len() == 3 && parts[2] == Some("complete.json"),
                "session_binding" => parts.len() == 4,
                _ => false,
            };
            return if shaped {
                Ok(Self::unscoped())
            } else {
                Err(invalid())
            };
        }
        let (file, directories) = parts.split_last().ok_or_else(invalid)?;
        let (depth, identity, collection) = place(directories).ok_or_else(invalid)?;
        if let Some((_, name, parent, field)) = keyed_record(kind) {
            if collection != Some(name)
                || depth != parent
                || path.extension().and_then(|value| value.to_str()) != Some("json")
            {
                return Err(invalid());
            }
            let key = path
                .file_stem()
                .and_then(|value| value.to_str())
                .ok_or_else(invalid)?;
            return Ok(identity.keyed(field, key));
        }
        let (_, name, depths) = fixed_record(kind).ok_or_else(invalid)?;
        if collection.is_some() || !depths.contains(&depth) || *file != Some(name) {
            return Err(invalid());
        }
        Ok(identity)
    }

    /// What the state file at `path` holds, by its name and the directory it
    /// sits in: its kind, and the identity its place fixes, or why its place
    /// is wrong for that kind. `None` when the layout names no kind for it.
    pub fn locate(root: &Path, path: &Path) -> Option<(&'static str, Result<Self>)> {
        let kind = kind_of(path)?;
        Some((kind, Self::from_state_path(root, path, kind)))
    }

    /// Where the record of `kind` with this identity is kept below `root`.
    /// An identity that does not name every field the kind's place needs,
    /// or names more, places nothing.
    pub fn path(&self, root: &Path, kind: &str) -> Result<PathBuf> {
        let unplaced = || {
            AttentionError::invalid_record(format!(
                "a {kind} record has no place for this identity"
            ))
        };
        if let Some((_, name, depth, field)) = keyed_record(kind) {
            let key = self
                .key
                .as_ref()
                .filter(|(named, _)| named == field)
                .map(|(_, key)| key)
                .ok_or_else(unplaced)?;
            if self.depth() != Some(depth) {
                return Err(unplaced());
            }
            return Ok(self
                .directory(root)
                .ok_or_else(unplaced)?
                .join(name)
                .join(format!("{key}.json")));
        }
        let (_, name, depths) = fixed_record(kind).ok_or_else(unplaced)?;
        if self.key.is_some() || !self.depth().is_some_and(|depth| depths.contains(&depth)) {
            return Err(unplaced());
        }
        Ok(self.directory(root).ok_or_else(unplaced)?.join(name))
    }

    /// How deep the directory this identity names is.
    fn depth(&self) -> Option<Depth> {
        match (
            &self.address,
            &self.launch_id,
            &self.binding_id,
            &self.realm_id,
            &self.incarnation_id,
        ) {
            (Some(_), Some(_), Some(_), None, None) => Some(Depth::Binding),
            (Some(_), Some(_), None, None, None) => Some(Depth::Launch),
            (Some(_), None, None, None, None) => Some(Depth::Pane),
            (None, None, None, Some(_), Some(_)) => Some(Depth::Incarnation),
            (None, None, None, Some(_), None) => Some(Depth::Realm),
            _ => None,
        }
    }

    /// The directory this identity names below `root`.
    fn directory(&self, root: &Path) -> Option<PathBuf> {
        Some(match self.depth()? {
            Depth::Realm => realm_dir(root, self.realm_id.as_deref()?),
            Depth::Incarnation => incarnation_dir(
                root,
                self.realm_id.as_deref()?,
                self.incarnation_id.as_deref()?,
            ),
            Depth::Pane => pane_dir(root, self.address.as_ref()?),
            Depth::Launch => launch_dir(root, self.address.as_ref()?, self.launch_id.as_deref()?),
            Depth::Binding => binding_dir(
                root,
                self.address.as_ref()?,
                self.launch_id.as_deref()?,
                self.binding_id.as_deref()?,
            ),
        })
    }

    fn keyed(mut self, field: &str, key: &str) -> Self {
        self.key = Some((field.to_owned(), key.to_owned()));
        self
    }

    /// The pane this identity names, if it names one.
    pub fn address(&self) -> Option<&PaneAddress> {
        self.address.as_ref()
    }

    pub fn validate(&self, record: &Value) -> Result<()> {
        if self.matches(record) {
            Ok(())
        } else {
            Err(AttentionError::invalid_record(
                "state record identity does not match its path",
            ))
        }
    }

    fn matches(&self, record: &Value) -> bool {
        if let Some(expected) = &self.address
            && !record
                .get("address")
                .and_then(Value::as_object)
                .is_some_and(|actual| {
                    actual.len() == 3
                        && actual.get("realm_id").and_then(Value::as_str)
                            == Some(expected.realm_id.as_str())
                        && actual.get("incarnation_id").and_then(Value::as_str)
                            == Some(expected.incarnation_id.as_str())
                        && actual.get("pane_id").and_then(Value::as_str)
                            == Some(expected.pane_id.as_str())
                })
        {
            return false;
        }
        if let Some(expected) = &self.realm_id
            && record.get("realm_id").and_then(Value::as_str) != Some(expected)
        {
            return false;
        }
        if let Some(expected) = &self.incarnation_id
            && record.get("incarnation_id").and_then(Value::as_str) != Some(expected)
        {
            return false;
        }
        if let Some(expected) = &self.launch_id
            && record.get("launch_id").and_then(Value::as_str) != Some(expected)
        {
            return false;
        }
        if let Some(expected) = &self.binding_id {
            let actual = record
                .get("binding_id")
                .and_then(Value::as_str)
                .or_else(|| {
                    record
                        .get("target")
                        .and_then(Value::as_object)
                        .filter(|target| {
                            target.get("kind").and_then(Value::as_str) == Some("binding")
                        })
                        .and_then(|target| target.get("binding_id"))
                        .and_then(Value::as_str)
                });
            if actual != Some(expected) {
                return false;
            }
        } else if self.launch_target
            && record.get("target").is_some()
            && record
                .get("target")
                .and_then(Value::as_object)
                .and_then(|target| target.get("kind"))
                .and_then(Value::as_str)
                != Some("launch")
        {
            return false;
        }
        if let Some((field, expected)) = &self.key
            && record.get(field).and_then(Value::as_str) != Some(expected)
        {
            return false;
        }
        true
    }
}

/// How far down a pane tree a directory is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Depth {
    Realm,
    Incarnation,
    Pane,
    Launch,
    Binding,
}

pub(crate) const BINDING_FILE: &str = "binding.json";
const REVIEWS: &str = "reviews";
pub(crate) const AGENTS: &str = "agents";
const REVIEW_KEY: &str = "owner_key";
const AGENT_KEY: &str = "agent_key";

/// The records kept one to a directory: each kind, the file that holds it,
/// and the depths whose directory may hold one. Activity and its
/// acknowledgement belong to a binding, or to the launch while it has none.
const FIXED_RECORDS: [(&str, &str, &[Depth]); 18] = [
    ("realm", "realm.json", &[Depth::Realm]),
    ("incarnation", "incarnation.json", &[Depth::Incarnation]),
    ("claim", "claim.json", &[Depth::Pane]),
    ("absence_probe", "absence-probe.json", &[Depth::Pane]),
    ("mute", "mute.json", &[Depth::Pane]),
    ("current_binding", "current-binding.json", &[Depth::Launch]),
    (
        "activity",
        "activity.json",
        &[Depth::Launch, Depth::Binding],
    ),
    (
        "acknowledgement",
        "ack.json",
        &[Depth::Launch, Depth::Binding],
    ),
    ("binding", BINDING_FILE, &[Depth::Binding]),
    ("lifecycle_snapshot", "lifecycle.json", &[Depth::Binding]),
    (
        "child_lifecycle_snapshot",
        "children-lifecycle.json",
        &[Depth::Binding],
    ),
    ("lead_prompts", "prompts.json", &[Depth::Binding]),
    ("host", "host.json", &[Depth::Binding]),
    ("activity_clear", "activity-clear.json", &[Depth::Binding]),
    ("binding_end", "end.json", &[Depth::Binding]),
    ("child_presence_set", "children.json", &[Depth::Binding]),
    ("subagent_clear", "agents-clear.json", &[Depth::Binding]),
    (
        "subagent_retention_floor",
        "agents-floor.json",
        &[Depth::Binding],
    ),
];

/// The records kept one per owner: each kind, the directory that holds them,
/// the depth of that directory's parent, and the field whose value names
/// each file `<value>.json`.
const KEYED_RECORDS: [(&str, &str, Depth, &str); 2] = [
    ("review", REVIEWS, Depth::Pane, REVIEW_KEY),
    ("subagent_presence", AGENTS, Depth::Binding, AGENT_KEY),
];

fn fixed_record(kind: &str) -> Option<(&'static str, &'static str, &'static [Depth])> {
    FIXED_RECORDS
        .into_iter()
        .find(|(fixed, _, _)| *fixed == kind)
}

/// The kind of record a binding's directory keeps in the file `name`.
pub(crate) fn binding_record_kind(name: &str) -> Option<&'static str> {
    FIXED_RECORDS
        .into_iter()
        .find(|(_, file, depths)| *file == name && depths.contains(&Depth::Binding))
        .map(|(kind, _, _)| kind)
}

fn keyed_record(kind: &str) -> Option<(&'static str, &'static str, Depth, &'static str)> {
    KEYED_RECORDS
        .into_iter()
        .find(|(keyed, _, _, _)| *keyed == kind)
}

/// The kind of record a state file holds, as its name and the directory it
/// sits in say, or `None` when the layout names no kind for it. A file in a
/// keyed collection's directory is that collection's, whatever its name.
fn kind_of(path: &Path) -> Option<&'static str> {
    let name = |up: usize| {
        path.ancestors()
            .nth(up)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
    };
    if name(2) == Some("sessions") {
        return Some("session_binding");
    }
    if name(1) == Some("sessions") && name(0) == Some("complete.json") {
        return Some("session_index");
    }
    if let Some((kind, _, _, _)) = KEYED_RECORDS
        .into_iter()
        .find(|(_, directory, _, _)| name(1) == Some(directory))
    {
        return Some(kind);
    }
    let file = name(0)?;
    FIXED_RECORDS
        .into_iter()
        .find(|(_, fixed, _)| *fixed == file)
        .map(|(kind, _, _)| kind)
}

/// What the directories of a state path below the root name: the depth of
/// the innermost, the identity that depth fixes, and the keyed collection
/// it is, if it is one. `None` for any other shape.
fn place<'a>(directories: &[Option<&'a str>]) -> Option<(Depth, RecordIdentity, Option<&'a str>)> {
    let [Some("v2"), Some("realms"), Some(realm), rest @ ..] = directories else {
        return None;
    };
    let [Some("incarnations"), Some(incarnation), rest @ ..] = rest else {
        return rest
            .is_empty()
            .then(|| (Depth::Realm, RecordIdentity::realm(realm), None));
    };
    let [Some("panes"), Some(pane), rest @ ..] = rest else {
        return rest.is_empty().then(|| {
            (
                Depth::Incarnation,
                RecordIdentity::incarnation(realm, incarnation),
                None,
            )
        });
    };
    let address = PaneAddress {
        realm_id: (*realm).to_owned(),
        incarnation_id: (*incarnation).to_owned(),
        pane_id: (*pane).to_owned(),
    };
    let pane = RecordIdentity::pane(&address);
    let [Some("launches"), Some(launch), rest @ ..] = rest else {
        return match rest {
            [] => Some((Depth::Pane, pane, None)),
            [Some(REVIEWS)] => Some((Depth::Pane, pane, Some(REVIEWS))),
            _ => None,
        };
    };
    let [Some("bindings"), Some(binding), rest @ ..] = rest else {
        return rest.is_empty().then(|| {
            (
                Depth::Launch,
                RecordIdentity::launch(&address, launch),
                None,
            )
        });
    };
    let binding = RecordIdentity::binding(&address, launch, binding);
    match rest {
        [] => Some((Depth::Binding, binding, None)),
        [Some(AGENTS)] => Some((Depth::Binding, binding, Some(AGENTS))),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct Replacement {
    pub path: PathBuf,
    pub value: Value,
    pub only_if_different: bool,
}

impl Replacement {
    pub fn always(path: PathBuf, value: Value) -> Self {
        Self {
            path,
            value,
            only_if_different: false,
        }
    }

    pub fn if_different(path: PathBuf, value: Value) -> Self {
        Self {
            path,
            value,
            only_if_different: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CommitPlan<T> {
    pub result: T,
    pub replacements: Vec<Replacement>,
    pub removals: Vec<PathBuf>,
    pub private_dirs: Vec<PathBuf>,
}

impl<T> CommitPlan<T> {
    /// A plan that changes nothing and reports `result`.
    pub fn reporting(result: T) -> Self {
        Self {
            result,
            replacements: Vec::new(),
            removals: Vec::new(),
            private_dirs: Vec::new(),
        }
    }
}

/// The variables that can name the state root, in the order they decide it.
pub(crate) const STATE_ROOT_VARIABLES: [&str; 2] = ["WEZTERM_ATTENTION_DIR", "XDG_STATE_HOME"];

/// What [`crate::environment`] gives a state-root variable whose value is not
/// UTF-8 and could decide the root. The environment is handed on as text, and a value it cannot hold
/// still has to decide the root, as it does for the plugin, which reads the
/// raw bytes; no path holds a NUL, so this can stand for nothing else.
pub(crate) const NOT_UTF8: &str = "\0";

/// The plugin and the Pi extension resolve the same root in the same order.
/// An empty WEZTERM_ATTENTION_DIR counts as unset; any other value must be a
/// safe absolute path. XDG_STATE_HOME is used only when it is one, because the
/// XDG spec says a relative or empty value is to be ignored. Either one that
/// is not UTF-8 is refused where it decides the root: this writer cannot name
/// that directory, and another root would hide every record from the plugin.
pub fn state_root(env: &BTreeMap<String, String>) -> Result<PathBuf> {
    state_root_and_variable(env).map(|(root, _)| root)
}

/// The state root and the variable that chose it: `WEZTERM_ATTENTION_DIR`,
/// `XDG_STATE_HOME`, or `HOME` for the default under it.
fn state_root_and_variable(env: &BTreeMap<String, String>) -> Result<(PathBuf, &'static str)> {
    if let Some(name) = STATE_ROOT_VARIABLES
        .into_iter()
        .find(|name| env.get(*name).is_some_and(|value| !value.is_empty()))
        && env[name] == NOT_UTF8
    {
        return Err(AttentionError::invalid_record(format!(
            "{name} is not UTF-8"
        )));
    }
    if let Some(path) = env
        .get("WEZTERM_ATTENTION_DIR")
        .filter(|path| !path.is_empty())
    {
        return Ok((
            absolute_path(path, "WEZTERM_ATTENTION_DIR")?,
            "WEZTERM_ATTENTION_DIR",
        ));
    }
    if let Some(path) = env
        .get("XDG_STATE_HOME")
        .and_then(|path| absolute_path(path, "XDG_STATE_HOME").ok())
    {
        return Ok((path.join("wezterm-attention"), "XDG_STATE_HOME"));
    }
    let home = env
        .get("HOME")
        .ok_or_else(|| AttentionError::invalid_record("HOME is missing"))?;
    Ok((
        absolute_path(home, "HOME")?.join(".local/state/wezterm-attention"),
        "HOME",
    ))
}

/// `root`, when it does not exist, named with the variable in `env` that
/// chose it. A program run outside a pane, without the `WEZTERM_ATTENTION_DIR`
/// the plugin sets in its panes, resolves the default root, and an answer from
/// a root with nothing in it reads as "no agents". A fresh machine has no root
/// either, so this says which root was read and leaves `complete` alone.
pub fn missing_state_root(root: &Path, env: &BTreeMap<String, String>) -> Option<Diagnostic> {
    if root.exists() {
        return None;
    }
    let mut diagnostic = Diagnostic::new(
        DiagnosticCode::StateRootMissing,
        "state directory does not exist",
    )
    .with("state_root", root.to_string_lossy().into_owned());
    if let Ok((_, variable)) = state_root_and_variable(env) {
        diagnostic.set("variable", variable);
    }
    Some(diagnostic)
}

fn absolute_path(value: &str, name: &str) -> Result<PathBuf> {
    if value.is_empty()
        || value.len() > manifest()?.limits.path_max_bytes
        || !free_of_control(value)
        || !Path::new(value).is_absolute()
    {
        return Err(AttentionError::invalid_record(format!(
            "{name} must be an absolute safe path"
        )));
    }
    Ok(PathBuf::from(value))
}

/// The directory that holds every realm's records.
pub fn realms_dir(root: &Path) -> PathBuf {
    root.join("v2/realms")
}

pub fn realm_dir(root: &Path, realm_id: &str) -> PathBuf {
    realms_dir(root).join(realm_id)
}

pub fn incarnation_dir(root: &Path, realm_id: &str, incarnation_id: &str) -> PathBuf {
    realm_dir(root, realm_id)
        .join("incarnations")
        .join(incarnation_id)
}

pub fn pane_dir(root: &Path, address: &PaneAddress) -> PathBuf {
    incarnation_dir(root, &address.realm_id, &address.incarnation_id)
        .join("panes")
        .join(&address.pane_id)
}

pub fn launch_dir(root: &Path, address: &PaneAddress, launch_id: &str) -> PathBuf {
    pane_dir(root, address).join("launches").join(launch_id)
}

/// The lock held while a pane's claim is read or written.
pub fn claim_lock(root: &Path, address: &PaneAddress) -> PathBuf {
    pane_dir(root, address).join(CLAIM_LOCK)
}

/// The lock every writer of one launch's records holds.
pub fn launch_lock(root: &Path, address: &PaneAddress, launch_id: &str) -> PathBuf {
    launch_dir(root, address, launch_id).join(LAUNCH_LOCK)
}

/// The lock a writer of one owner's review holds, beside the reviews. The
/// owner key is the SHA-256 of the review's source in lowercase hex.
pub fn review_lock(root: &Path, address: &PaneAddress, owner_key: &str) -> PathBuf {
    reviews_dir(root, address).join(format!(".{owner_key}.lock"))
}

/// The lock the follower of one binding's turns holds, beside the binding's
/// records. Its bytes name the turn it follows.
pub fn turn_follower_lock(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
) -> PathBuf {
    binding_dir(root, address, launch_id, binding_id).join(TURN_FOLLOWER_LOCK)
}

const CLAIM_LOCK: &str = ".claim.lock";
const LAUNCH_LOCK: &str = ".lock";
const TURN_FOLLOWER_LOCK: &str = ".follower.lock";

/// Whether the file `name` in `directory`, inside the tree of the pane at
/// `pane`, is named as one of the locks above, which a writer leaves in place.
pub(crate) fn is_state_lock(pane: &Path, directory: &Path, name: &str) -> bool {
    matches!(name, CLAIM_LOCK | LAUNCH_LOCK)
        || is_turn_follower_lock(directory, name)
        || (directory == pane.join(REVIEWS)
            && name
                .strip_prefix('.')
                .and_then(|name| name.strip_suffix(".lock"))
                .is_some_and(crate::protocol::hex64_text))
}

/// Whether the file `name` in `directory` is a binding's turn follower lock.
pub(crate) fn is_turn_follower_lock(directory: &Path, name: &str) -> bool {
    name == TURN_FOLLOWER_LOCK
        && directory.parent().and_then(Path::file_name) == Some(OsStr::new("bindings"))
}

/// The directory that holds one binding's records.
pub fn binding_dir(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
) -> PathBuf {
    launch_dir(root, address, launch_id)
        .join("bindings")
        .join(binding_id)
}

/// Where a binding record is kept. Below an empty root it is the path the
/// session index keys the binding's entry by.
pub fn binding_path(
    root: &Path,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
) -> PathBuf {
    binding_dir(root, address, launch_id, binding_id).join(BINDING_FILE)
}

/// The directory that holds a pane's reviews, one per owner.
pub fn reviews_dir(root: &Path, address: &PaneAddress) -> PathBuf {
    pane_dir(root, address).join(REVIEWS)
}

/// The session index: `v2/sessions/<session key>/<entry key>.json` names
/// each binding of one provider session, so finding a session's other
/// bindings reads one directory instead of walking every binding. The keys
/// are the manifest's `session_key_input` and `session_entry_key_input`
/// digests. It is derived state: a binding is written with its entry in the
/// same commit, and never depends on it.
///
/// A reader trusts the index only while `v2/sessions/complete.json` says it
/// holds every binding. A store that had bindings before its writer wrote
/// entries has none until `sweep --apply` has written an entry for each.
pub fn session_dir(root: &Path, provider: &str, provider_session_id: &str) -> PathBuf {
    let mut input = provider.as_bytes().to_vec();
    input.push(0);
    input.extend_from_slice(provider_session_id.as_bytes());
    root.join("v2/sessions")
        .join(crate::protocol::sha256_hex(&input))
}

/// Where the session index names one binding: under its session, by the
/// digest of the binding record's path below the state root, which no other
/// binding shares.
pub fn session_entry_path(
    root: &Path,
    provider: &str,
    provider_session_id: &str,
    address: &PaneAddress,
    launch_id: &str,
    binding_id: &str,
) -> PathBuf {
    let binding = binding_path(Path::new(""), address, launch_id, binding_id);
    let key = crate::protocol::sha256_hex(binding.to_string_lossy().as_bytes());
    session_dir(root, provider, provider_session_id).join(format!("{key}.json"))
}

/// A binding record's session index entry and where it goes.
pub fn binding_session_entry(root: &Path, binding: &Value) -> Result<(PathBuf, Value)> {
    let invalid = || AttentionError::invalid_record("binding record is invalid");
    let text = |field: &str| {
        binding
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(invalid)
    };
    let address: PaneAddress = binding
        .get("address")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or_else(invalid)?;
    let (launch_id, binding_id) = (text("launch_id")?, text("binding_id")?);
    Ok((
        session_entry_path(
            root,
            text("provider")?,
            text("provider_session_id")?,
            &address,
            launch_id,
            binding_id,
        ),
        session_entry(&address, launch_id, binding_id)?,
    ))
}

/// The session index entry for one binding.
pub fn session_entry(address: &PaneAddress, launch_id: &str, binding_id: &str) -> Result<Value> {
    Ok(serde_json::json!({
        "kind": "session_binding",
        "schema": manifest()?.record_schema,
        "address": address,
        "launch_id": launch_id,
        "binding_id": binding_id,
    }))
}

/// The record that says the session index holds every binding.
pub fn session_index_path(root: &Path) -> PathBuf {
    root.join("v2/sessions/complete.json")
}

pub fn session_index_marker() -> Result<Value> {
    Ok(serde_json::json!({"kind": "session_index", "schema": manifest()?.record_schema}))
}

/// Serializes registrations for one provider session across pane addresses.
pub(crate) fn session_registration_lock(root: &Path, provider: &str, session: &str) -> PathBuf {
    session_dir(root, provider, session).join(".registration.lock")
}

/// The binding records of one provider session, from the session index, or
/// None when the index cannot answer and the caller has to walk every
/// binding: it is not marked complete, or a directory or entry of it could
/// not be read. An entry whose binding is gone is still listed, and reads as
/// no record, as a walk would not have found it.
pub(crate) fn session_binding_files(
    root: &Path,
    provider: &str,
    session: &str,
) -> Option<Vec<PathBuf>> {
    if !session_index_complete(root) {
        return None;
    }
    indexed_session_binding_files(root, provider, session)
}

/// Whether the session index is marked complete, so that its entries name
/// every binding of a session.
pub(crate) fn session_index_complete(root: &Path) -> bool {
    read_record(
        &session_index_path(root),
        Some("session_index"),
        &RecordIdentity::unscoped(),
    )
    .is_ok_and(|marker| marker.is_some())
}

/// [`session_binding_files`] once the caller has found the index complete.
pub(crate) fn indexed_session_binding_files(
    root: &Path,
    provider: &str,
    session: &str,
) -> Option<Vec<PathBuf>> {
    let dir = session_dir(root, provider, session);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut files = Vec::new();
    for entry in entries {
        let name = entry.ok()?.file_name();
        let name = name.to_str()?;
        // Registration locks and interrupted temporary writes are not entries.
        if name.starts_with('.') {
            continue;
        }
        let path = dir.join(name);
        let record =
            read_record(&path, Some("session_binding"), &RecordIdentity::unscoped()).ok()??;
        let address = record_address(&record)?;
        let launch_id = record.get("launch_id")?.as_str()?.to_owned();
        let binding_id = record.get("binding_id")?.as_str()?.to_owned();
        // An entry names the binding its file name was made from, and no other.
        if session_entry_path(root, provider, session, &address, &launch_id, &binding_id) != path {
            return None;
        }
        files.push(binding_path(root, &address, &launch_id, &binding_id));
    }
    Some(files)
}

/// Whether an end record ends this binding record, the one rule every reader
/// and writer applies.
///
/// An end ends the binding event it names in `binding_event_id`, whatever the
/// clocks say: the monotonic clock restarts at boot, so an end sweep writes
/// after a reboot carries a smaller stamp than a binding recorded before it.
/// An end observed at or after the binding ends it too, which covers an end
/// that names no event and one whose event raced a resumed start. Any other
/// end belongs to an earlier binding of the same id, which a resume replaced.
pub fn ends_binding(end: &Value, binding: &Value) -> bool {
    let named = end
        .get("binding_event_id")
        .and_then(Value::as_str)
        .is_some_and(|event| binding.get("event_id").and_then(Value::as_str) == Some(event));
    let observed = |record: &Value| {
        record
            .get("observed_mono_ns")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    named
        || observed(end)
            .zip(observed(binding))
            .is_some_and(|(end, binding)| end >= binding)
}

/// Whether the end record of the binding `identity` names ends `binding`,
/// the rule [`BindingState::ended`] applies, for a binding read without its
/// claim and pointer. An end that is absent or could not be read ends
/// nothing.
pub(crate) fn binding_ended(root: &Path, binding: &Value, identity: &RecordIdentity) -> bool {
    read_record_typed_at(root, "binding_end", identity)
        .record()
        .is_some_and(|end| ends_binding(end, binding))
}

pub fn mkdir_private(path: &Path) -> Result<()> {
    // The chmod below would otherwise replace a file's mode with 0700.
    if let Ok(metadata) = fs::metadata(path) {
        if !metadata.is_dir() {
            return Err(AttentionError::state_permissions(
                "state path is not a directory",
            ));
        }
        if metadata.uid() == effective_uid() && (metadata.mode() & 0o7777) == 0o700 {
            return Ok(());
        }
    }
    let mut missing = Vec::new();
    let mut cursor = path;
    while !cursor.exists() {
        missing.push(cursor.to_path_buf());
        cursor = cursor.parent().ok_or_else(|| {
            AttentionError::state_permissions("state path has no existing ancestor")
        })?;
    }
    for directory in missing.iter().rev() {
        // Created private rather than chmod-ed afterwards, so it is never
        // briefly open to the umask. Another writer creating the same
        // directory first, as two claims after a mux restart do, is success.
        match DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && directory.is_dir() => {}
            Err(_) => {
                return Err(AttentionError::state_permissions(
                    "state directory could not be created",
                ));
            }
        }
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|_| {
            AttentionError::state_permissions("state directory permissions could not be set")
        })?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|_| {
        AttentionError::state_permissions("state directory permissions could not be set")
    })
}

fn canonical_json(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).map_err(AttentionError::record_json)?;
    bytes.push(b'\n');
    Ok(bytes)
}

// On Apple platforms Rust maps File::sync_all to F_FULLFSYNC. The Python
// implementation uses POSIX fsync for both files and parent directories, so
// call that syscall directly to retain the same durability boundary.
fn sync_via_fsync(file: &File) -> std::io::Result<()> {
    // SAFETY: `fsync` takes no pointers, and the descriptor stays open while
    // `file` is borrowed.
    let result = unsafe { libc::fsync(file.as_raw_fd()) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn sync_parent_directory_with(
    parent: &Path,
    sync: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<()> {
    let Ok(directory) = File::open(parent) else {
        return Ok(());
    };
    sync(&directory)
        .map_err(|_| AttentionError::state_permissions("state directory could not be made durable"))
}

fn sync_parent_directory(parent: &Path) -> Result<()> {
    sync_parent_directory_with(parent, sync_via_fsync)
}

pub fn read_record(
    path: &Path,
    expected_kind: Option<&str>,
    expected_identity: &RecordIdentity,
) -> Result<Option<Value>> {
    read_record_typed(path, expected_kind, expected_identity).into_result()
}

/// [`read_record`] of the record of `kind` that `identity` names, where the
/// layout keeps it below `root`.
pub fn read_record_at(root: &Path, kind: &str, identity: &RecordIdentity) -> Result<Option<Value>> {
    read_record(&identity.path(root, kind)?, Some(kind), identity)
}

/// The claim of the pane at `address`: the record every reader and writer
/// starts from to learn which launch holds the pane.
pub fn read_claim(root: &Path, address: &PaneAddress) -> Result<Option<Value>> {
    read_record_at(root, "claim", &RecordIdentity::pane(address))
}

/// [`read_record_typed`] of the record of `kind` that `identity` names, where
/// the layout keeps it below `root`.
pub fn read_record_typed_at(root: &Path, kind: &str, identity: &RecordIdentity) -> RecordRead {
    read_with(&FileRecords, root, kind, identity)
}

/// Read evidence without turning an I/O failure into invalid bytes or absence.
#[derive(Clone, Debug)]
pub enum RecordRead {
    Present(Value),
    Missing,
    Unavailable(AttentionError),
    Invalid(AttentionError),
    Unsupported(AttentionError),
}

pub(crate) enum LifecycleRead {
    Present(Box<LifecycleSnapshot>),
    Missing,
    Unavailable(AttentionError),
    Invalid(AttentionError),
    Unsupported(AttentionError),
}

impl LifecycleRead {
    pub(crate) fn into_result(self) -> Result<Option<LifecycleSnapshot>> {
        match self {
            Self::Present(snapshot) => Ok(Some(*snapshot)),
            Self::Missing => Ok(None),
            Self::Unavailable(error) | Self::Invalid(error) | Self::Unsupported(error) => {
                Err(error)
            }
        }
    }
}

impl RecordRead {
    /// The record, when the read found one.
    pub fn record(&self) -> Option<&Value> {
        match self {
            Self::Present(value) => Some(value),
            Self::Missing | Self::Unavailable(_) | Self::Invalid(_) | Self::Unsupported(_) => None,
        }
    }

    /// The read as [`read_record`] gives it: the record, `None` when there
    /// is none, and an error for a read that failed in any way.
    pub fn into_result(self) -> Result<Option<Value>> {
        match self {
            Self::Present(value) => Ok(Some(value)),
            Self::Missing => Ok(None),
            Self::Unavailable(error) | Self::Invalid(error) | Self::Unsupported(error) => {
                Err(error)
            }
        }
    }
}

/// What says whether one binding is its pane's current binding and whether
/// it has ended: the pane's claim, the launch's current-binding pointer and
/// the binding's end record, each as its read turned out. What a failed read
/// means is the caller's to decide: a sweep does not act on that binding, a
/// bindings answer reports it in the row's health, and a record that could
/// not be read selects and ends nothing.
#[derive(Clone, Debug)]
pub struct BindingState {
    pub claim: RecordRead,
    pub pointer: RecordRead,
    pub end: RecordRead,
}

impl BindingState {
    /// Read the three records, in that order.
    pub fn read(
        reader: &dyn RecordReader,
        root: &Path,
        address: &PaneAddress,
        launch_id: &str,
        binding_id: &str,
    ) -> Self {
        let claim = read_with(reader, root, "claim", &RecordIdentity::pane(address));
        Self::beside_claim(claim, reader, root, address, launch_id, binding_id)
    }

    /// The state of a binding whose pane's claim the caller has read.
    pub fn beside_claim(
        claim: RecordRead,
        reader: &dyn RecordReader,
        root: &Path,
        address: &PaneAddress,
        launch_id: &str,
        binding_id: &str,
    ) -> Self {
        Self {
            claim,
            pointer: read_with(
                reader,
                root,
                "current_binding",
                &RecordIdentity::launch(address, launch_id),
            ),
            end: read_with(
                reader,
                root,
                "binding_end",
                &RecordIdentity::binding(address, launch_id, binding_id),
            ),
        }
    }

    /// Whether the claim names the launch `launch_id` and the pointer names
    /// the binding `binding_id`. A record that is absent or could not be
    /// read selects nothing.
    pub fn current(&self, launch_id: &str, binding_id: &str) -> bool {
        self.claim
            .record()
            .and_then(|claim| claim["launch_id"].as_str())
            == Some(launch_id)
            && self
                .pointer
                .record()
                .and_then(|pointer| pointer["binding_id"].as_str())
                == Some(binding_id)
    }

    /// Whether the end record ends `binding`, by [`ends_binding`]. One that
    /// is absent or could not be read ends nothing.
    pub fn ended(&self, binding: &Value) -> bool {
        self.end
            .record()
            .is_some_and(|end| ends_binding(end, binding))
    }
}

/// The record of `kind` that `identity` names below `root`, as `reader`
/// reads it.
fn read_with(
    reader: &dyn RecordReader,
    root: &Path,
    kind: &str,
    identity: &RecordIdentity,
) -> RecordRead {
    match identity.path(root, kind) {
        Ok(path) => reader.read(&path, Some(kind), identity),
        Err(error) => RecordRead::Invalid(error),
    }
}

/// Injectable filesystem boundary for scoped, read-only fact assembly.
pub trait RecordReader {
    fn read(&self, path: &Path, kind: Option<&str>, identity: &RecordIdentity) -> RecordRead;
    fn entries(&self, directory: &Path) -> Result<Vec<PathBuf>>;
}

pub struct FileRecords;

impl RecordReader for FileRecords {
    fn read(&self, path: &Path, kind: Option<&str>, identity: &RecordIdentity) -> RecordRead {
        read_record_typed(path, kind, identity)
    }

    fn entries(&self, directory: &Path) -> Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(_) => {
                return Err(AttentionError::probe_unavailable(
                    "record directory could not be enumerated",
                ));
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|_| {
                AttentionError::probe_unavailable("record directory entry is unavailable")
            })?;
            if entry.path().extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            let kind = entry.file_type().map_err(|_| {
                AttentionError::probe_unavailable("record entry type is unavailable")
            })?;
            if kind.is_symlink() {
                return Err(AttentionError::invalid_record(
                    "record collection contains a symlink",
                ));
            }
            paths.push(entry.path());
        }
        paths.sort();
        Ok(paths)
    }
}

enum RawRecordRead {
    Bytes(Vec<u8>, usize),
    Missing,
    Unavailable(AttentionError),
    Unsupported(AttentionError),
}

fn read_record_bytes(path: &Path, expected_kind: Option<&str>) -> RawRecordRead {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RawRecordRead::Missing;
        }
        Err(_) => {
            return RawRecordRead::Unavailable(AttentionError::probe_unavailable(
                "state record could not be read",
            ));
        }
    };
    let protocol = match manifest() {
        Ok(protocol) => protocol,
        Err(error) => return RawRecordRead::Unsupported(error),
    };
    let maximum = read_bound(protocol, expected_kind);
    match read_bounded(file, maximum) {
        Ok(bytes) => RawRecordRead::Bytes(bytes, maximum),
        Err(_) => RawRecordRead::Unavailable(AttentionError::probe_unavailable(
            "state record could not be read",
        )),
    }
}

pub(crate) fn read_lifecycle_record_typed(
    path: &Path,
    expected_kind: &str,
    expected_identity: &RecordIdentity,
) -> LifecycleRead {
    let (bytes, maximum) = match read_record_bytes(path, Some(expected_kind)) {
        RawRecordRead::Bytes(bytes, maximum) => (bytes, maximum),
        RawRecordRead::Missing => return LifecycleRead::Missing,
        RawRecordRead::Unavailable(error) => return LifecycleRead::Unavailable(error),
        RawRecordRead::Unsupported(error) => return LifecycleRead::Unsupported(error),
    };
    match decode_lifecycle_snapshot(&bytes, maximum, expected_kind, expected_identity) {
        Ok(snapshot) => LifecycleRead::Present(Box::new(snapshot)),
        Err(error) if error.diagnostic.code == DiagnosticCode::FutureSchema => {
            LifecycleRead::Unsupported(error)
        }
        Err(error) => LifecycleRead::Invalid(error),
    }
}

fn parse_bounded_value(bytes: &[u8], maximum: usize, expected_kind: Option<&str>) -> Result<Value> {
    if bytes.len() > maximum {
        return Err(AttentionError::invalid_record(
            "state record exceeds its bound",
        ));
    }
    if expected_kind.is_some_and(crate::protocol::is_lifecycle_snapshot_kind)
        && !crate::protocol::bounded_lifecycle_json(bytes)
    {
        return Err(AttentionError::invalid_record(
            "lifecycle JSON nesting exceeds its bound",
        ));
    }
    serde_json::from_slice(bytes)
        .map_err(|_| AttentionError::invalid_record("state record is invalid"))
}

fn decode_lifecycle_snapshot(
    bytes: &[u8],
    maximum: usize,
    expected_kind: &str,
    expected_identity: &RecordIdentity,
) -> Result<LifecycleSnapshot> {
    let value = parse_bounded_value(bytes, maximum, Some(expected_kind))?;
    validate_lifecycle_shape(&value, expected_kind)?;
    expected_identity.validate(&value)?;
    let snapshot: LifecycleSnapshot = serde_json::from_value(value)
        .map_err(|_| AttentionError::invalid_record("state record is invalid"))?;
    snapshot.validate_semantics()?;
    Ok(snapshot)
}

pub fn read_record_typed(
    path: &Path,
    expected_kind: Option<&str>,
    expected_identity: &RecordIdentity,
) -> RecordRead {
    let (bytes, maximum) = match read_record_bytes(path, expected_kind) {
        RawRecordRead::Bytes(bytes, maximum) => (bytes, maximum),
        RawRecordRead::Missing => return RecordRead::Missing,
        RawRecordRead::Unavailable(error) => return RecordRead::Unavailable(error),
        RawRecordRead::Unsupported(error) => return RecordRead::Unsupported(error),
    };
    match decode_record(&bytes, maximum, expected_kind, expected_identity) {
        Ok(value) => RecordRead::Present(value),
        Err(error) if error.diagnostic.code == DiagnosticCode::FutureSchema => {
            RecordRead::Unsupported(error)
        }
        Err(error) => RecordRead::Invalid(error),
    }
}

/// What `reader` holds, read up to one byte past `maximum`, so a caller
/// can tell a whole input within its bound from one that exceeds it without
/// reading the rest.
pub fn read_bounded(reader: impl Read, maximum: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(maximum as u64 + 1)
        .read_to_end(&mut bytes)
        .map(|_| bytes)
}

fn decode_record(
    bytes: &[u8],
    maximum: usize,
    expected_kind: Option<&str>,
    expected_identity: &RecordIdentity,
) -> Result<Value> {
    let value = parse_bounded_value(bytes, maximum, expected_kind)?;
    if let Some(kind) = expected_kind {
        validate_record(&value, Some(kind))?;
    } else if !value.is_object() {
        return Err(AttentionError::invalid_record(
            "state value is not an object",
        ));
    }
    expected_identity.validate(&value)?;
    Ok(value)
}

/// The most bytes a reader accepts for a record of `kind`.
fn read_bound(protocol: &Manifest, kind: Option<&str>) -> usize {
    if kind.is_some_and(crate::protocol::is_lifecycle_snapshot_kind) {
        protocol.limits.lifecycle_max_json_bytes
    } else {
        protocol.limits.max_json_bytes
    }
}

/// Refuses a record that its readers would reject as too large, for a writer
/// whose record can grow and that must know before it commits whether the
/// record can be written.
pub(crate) fn within_read_bound(value: &Value) -> Result<()> {
    let kind = value.get("kind").and_then(Value::as_str);
    if canonical_json(value)?.len() > read_bound(manifest()?, kind) {
        return Err(AttentionError::invalid_record(
            "state record is larger than its readers accept",
        ));
    }
    Ok(())
}

pub fn atomic_replace(path: &Path, value: &Value) -> Result<()> {
    PreparedRecordWrite::new(path.to_owned(), value)?.apply()
}

/// Validated, immutable bytes prepared before applying other outputs of a mutation.
#[derive(Clone, Debug)]
pub(crate) struct PreparedRecordWrite {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl PreparedRecordWrite {
    pub(crate) fn new(path: PathBuf, value: &Value) -> Result<Self> {
        if value.get("kind").is_some() {
            validate_record(value, value.get("kind").and_then(Value::as_str))?;
        }
        Ok(Self {
            path,
            bytes: canonical_json(value)?,
        })
    }

    pub(crate) fn new_lifecycle_validated(
        path: PathBuf,
        snapshot: &LifecycleSnapshot,
        inserted: &LifecycleObservation,
    ) -> Result<Self> {
        let pool_shell = |floor: Option<&str>| {
            let mut pool = serde_json::json!({"observations": []});
            if let Some(floor) = floor {
                pool["retention_floor_mono_ns"] = serde_json::json!(floor);
            }
            pool
        };
        let shell = serde_json::json!({
            "kind": &snapshot.kind,
            "schema": snapshot.schema,
            "address": &snapshot.address,
            "launch_id": &snapshot.launch_id,
            "binding_id": &snapshot.binding_id,
            "provider": snapshot.provider,
            "snapshot_id": &snapshot.snapshot_id,
            "written_at_unix_ns": &snapshot.written_at_unix_ns,
            "pools": {
                "requests": pool_shell(snapshot.pools.requests.retention_floor_mono_ns.as_deref()),
                "general": pool_shell(snapshot.pools.general.retention_floor_mono_ns.as_deref()),
            }
        });
        validate_lifecycle_shape(&shell, &snapshot.kind)?;
        let inserted_value = serde_json::to_value(inserted).map_err(AttentionError::record_json)?;
        validate_lifecycle_observation(&inserted_value)?;
        let mut bytes = serde_json::to_vec(snapshot).map_err(AttentionError::record_json)?;
        bytes.push(b'\n');
        Ok(Self { path, bytes })
    }

    pub(crate) fn apply(&self) -> Result<()> {
        atomic_replace_bytes(&self.path, &self.bytes)
    }
}

fn atomic_replace_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| AttentionError::state_permissions("state path has no parent"))?;
    mkdir_private(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("record"),
        Uuid::new_v4()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|_| {
                AttentionError::state_permissions("temporary state record could not be created")
            })?;
        file.write_all(bytes)
            .and_then(|()| sync_via_fsync(&file))
            .map_err(|_| {
                AttentionError::state_permissions("state record could not be made durable")
            })?;
        fs::rename(&temporary, path)
            .map_err(|_| AttentionError::state_permissions("state record could not be replaced"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| {
            AttentionError::state_permissions("state record permissions could not be set")
        })?;
        sync_parent_directory(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn atomic_replace_if_different(path: &Path, value: &Value) -> Result<bool> {
    let wanted = canonical_json(value)?;
    if let Ok(existing) = fs::read(path)
        && existing == wanted
    {
        if value.get("kind").is_some() {
            validate_record(value, value.get("kind").and_then(Value::as_str))?;
        }
        return Ok(false);
    }
    if path.exists() && value.get("kind").is_some() {
        let identity = RecordIdentity::from_record(value);
        let _ = read_record(path, value.get("kind").and_then(Value::as_str), &identity)?;
    }
    atomic_replace(path, value)?;
    Ok(true)
}

pub fn remove_file_durable(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                sync_parent_directory(parent)?;
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(AttentionError::state_permissions(
            "state record could not be removed",
        )),
    }
}

/// Whether `directory` and every directory between it and the state root is
/// a directory in its own right, not a symlink, so a removal there cannot
/// reach through a link to somewhere outside the root. The root itself may be
/// reached through a link: where it lives is the user's choice.
pub(crate) fn directory_confined(root: &Path, directory: &Path) -> bool {
    let Ok(relative) = directory.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => return false,
        }
    }
    true
}

/// Whether removing `path` removes something inside the state root: its
/// directory is confined, and it names an entry of that directory.
pub(crate) fn removal_confined(root: &Path, path: &Path) -> bool {
    matches!(
        path.components().next_back(),
        Some(std::path::Component::Normal(_))
    ) && path
        .parent()
        .is_some_and(|parent| directory_confined(root, parent))
}

fn remove_path_durable(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path).map_err(|_| {
                AttentionError::state_permissions("state directory could not be removed")
            })?;
            if let Some(parent) = path.parent() {
                sync_parent_directory(parent)?;
            }
            Ok(true)
        }
        Ok(_) => remove_file_durable(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(AttentionError::state_permissions(
            "state path could not be inspected",
        )),
    }
}

/// How long a writer waits for one state lock before it gives up, except for
/// the plugin's commands, which wait [`PLUGIN_LOCK_TIMEOUT`]. A hook's agent
/// waits on the hook meanwhile.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a write the plugin asks for waits for one state lock. The plugin
/// waits for the answer on the GUI's thread, which draws nothing meanwhile,
/// and a write takes two locks. A hook holds a lock for under a millisecond
/// per write, so this covers a queue of dozens of them; a wait that still
/// runs out is retried by the plugin, or reported for a key press. A child's
/// hook holds it longer the more children are running, since it rewrites the
/// binding's whole child set: about 0.9 ms more at 500 and 9 ms at 5,000 on
/// an M5 Max.
pub const PLUGIN_LOCK_TIMEOUT: Duration = Duration::from_millis(50);

pub fn with_lock<T>(
    path: &Path,
    timeout: Duration,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _held = acquire(path, timeout)?;
    operation()
}

/// A state lock this process holds, released when it is dropped.
struct HeldLock(File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Open the state lock at `path`, creating it, and its directory, private.
pub(crate) fn open_state_lock(path: &Path) -> Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| AttentionError::state_permissions("lock path has no parent"))?;
    mkdir_private(parent)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|_| AttentionError::state_permissions("state lock could not be opened"))
}

fn acquire(path: &Path, timeout: Duration) -> Result<HeldLock> {
    let file = open_state_lock(path)?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(HeldLock(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(AttentionError::probe_unavailable("state lock timed out"));
                }
                // The last sleep ends at the deadline, not past it: the GUI
                // waits on the plugin's commands.
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(std::fs::TryLockError::Error(_)) => {
                return Err(AttentionError::probe_unavailable(
                    "state lock is unavailable",
                ));
            }
        }
    }
}

/// Decide and apply one change to the state below `root`.
///
/// The locks are taken in the order `locks` lists them, each waiting at most
/// [`LOCK_TIMEOUT`], and all are released when the change is done or taking
/// one failed. Under all of them the
/// record of `kind` that `identity` names is read, `decide` plans from it,
/// the plan is applied, and `after_apply` runs on the plan's result before
/// any lock is released.
pub fn commit<T, P>(
    root: &Path,
    locks: &[&Path],
    kind: &str,
    identity: &RecordIdentity,
    decide: impl FnOnce(Option<Value>) -> Result<CommitPlan<T>>,
    after_apply: impl FnOnce(&T) -> Result<P>,
) -> Result<(T, P)> {
    commit_waiting(
        root,
        locks,
        LOCK_TIMEOUT,
        kind,
        identity,
        decide,
        after_apply,
    )
}

/// [`commit`], waiting at most `timeout` for each lock.
pub(crate) fn commit_waiting<T, P>(
    root: &Path,
    locks: &[&Path],
    timeout: Duration,
    kind: &str,
    identity: &RecordIdentity,
    decide: impl FnOnce(Option<Value>) -> Result<CommitPlan<T>>,
    after_apply: impl FnOnce(&T) -> Result<P>,
) -> Result<(T, P)> {
    let _held = locks
        .iter()
        .map(|lock| acquire(lock, timeout))
        .collect::<Result<Vec<_>>>()?;
    let current = read_record_at(root, kind, identity)?;
    let plan = decide(current)?;
    apply_plan(root, &plan)?;
    let post_result = after_apply(&plan.result)?;
    Ok((plan.result, post_result))
}

/// Applies a plan under its locks. A removal below a symlinked directory, or
/// not below the state root at all, is kept, and the rest of the plan still
/// lands: what stands there is not a record this writer made.
fn apply_plan<T>(root: &Path, plan: &CommitPlan<T>) -> Result<()> {
    for directory in &plan.private_dirs {
        mkdir_private(directory)?;
    }
    for replacement in &plan.replacements {
        if replacement.only_if_different {
            atomic_replace_if_different(&replacement.path, &replacement.value)?;
        } else {
            atomic_replace(&replacement.path, &replacement.value)?;
        }
    }
    for path in plan
        .removals
        .iter()
        .filter(|path| removal_confined(root, path))
    {
        remove_path_durable(path)?;
    }
    Ok(())
}

pub(crate) fn collect_binding_files(
    root: &Path,
    output: &mut Vec<PathBuf>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    collect_state_files(
        root,
        &realms_dir(root),
        &|path| path.file_name().and_then(|name| name.to_str()) == Some(BINDING_FILE),
        output,
        diagnostics,
    );
}

/// Every file below `path` that `wanted` accepts, without following a symlink.
///
/// A directory or entry that cannot be read is reported, not skipped: whatever
/// is below it is missing from the answer, and an answer that looks complete
/// hides that. The diagnostic names the path relative to the state root. A
/// starting directory that does not exist is an empty store, and one removed
/// mid-walk was removed by its owner.
pub(crate) fn collect_state_files(
    root: &Path,
    path: &Path,
    wanted: &dyn Fn(&Path) -> bool,
    output: &mut Vec<PathBuf>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            diagnostics.push(unreadable_state(root, path));
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            diagnostics.push(unreadable_state(root, path));
            continue;
        };
        let candidate = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                collect_state_files(root, &candidate, wanted, output, diagnostics)
            }
            Ok(_) if wanted(&candidate) => output.push(candidate),
            Ok(_) => {}
            Err(_) => diagnostics.push(unreadable_state(root, &candidate)),
        }
    }
}

/// The diagnostic for a state path a walk could not read.
pub(crate) fn unreadable_state(root: &Path, path: &Path) -> Diagnostic {
    let mut item = Diagnostic::new(
        DiagnosticCode::StatePermissions,
        "state directory could not be read",
    );
    name_path(&mut item, root, path);
    item
}

/// A state path as the diagnostic context names it: relative to the state
/// root, so a record diagnostic never carries the local home directory.
pub(crate) fn state_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// Put `path` in `item`'s context, relative to the state root, so a reader
/// can find the file or directory it is about.
pub(crate) fn name_path(item: &mut Diagnostic, root: &Path, path: &Path) {
    item.set("path", state_relative(root, path));
}

/// `error` naming the record at `path`; see [`name_path`].
pub(crate) fn naming_record(root: &Path, path: &Path, mut error: AttentionError) -> AttentionError {
    name_path(&mut error.diagnostic, root, path);
    error
}

/// Names the pane each diagnostic is about: its realm, incarnation and id.
pub(crate) fn name_address(items: &mut [Diagnostic], address: &PaneAddress) {
    for item in items {
        for (field, value) in [
            ("realm_id", &address.realm_id),
            ("incarnation_id", &address.incarnation_id),
            ("pane_id", &address.pane_id),
        ] {
            item.set(field, value.as_str());
        }
    }
}

pub(crate) fn record_address(record: &Value) -> Option<PaneAddress> {
    serde_json::from_value(record.get("address")?.clone()).ok()
}

#[cfg(test)]
mod tests {
    use crate::protocol::DiagnosticCode;
    use std::io;
    use std::path::Path;

    use std::collections::BTreeMap;

    use super::{
        PreparedRecordWrite, RecordIdentity, ends_binding, state_root, sync_parent_directory_with,
    };

    /// A record kind and a path below the state root.
    type Placement = (&'static str, String);

    /// Paths below a state root: one of every record kind where the layout
    /// keeps it, and the same names one level up or down, or out of their
    /// collection, where it does not.
    fn placements() -> (Vec<Placement>, Vec<Placement>) {
        let realm = format!("v2/realms/{}", "a".repeat(64));
        let incarnation = format!("{realm}/incarnations/{}", "b".repeat(64));
        let pane = format!("{incarnation}/panes/7");
        let launch = format!("{pane}/launches/00000000-0000-4000-8000-000000000001");
        let binding = format!("{launch}/bindings/{}", "c".repeat(64));
        let key = "d".repeat(64);
        let placed = vec![
            ("realm", format!("{realm}/realm.json")),
            ("incarnation", format!("{incarnation}/incarnation.json")),
            ("claim", format!("{pane}/claim.json")),
            ("absence_probe", format!("{pane}/absence-probe.json")),
            ("mute", format!("{pane}/mute.json")),
            ("review", format!("{pane}/reviews/{key}.json")),
            ("current_binding", format!("{launch}/current-binding.json")),
            ("activity", format!("{launch}/activity.json")),
            ("activity", format!("{binding}/activity.json")),
            ("acknowledgement", format!("{launch}/ack.json")),
            ("acknowledgement", format!("{binding}/ack.json")),
            ("binding", format!("{binding}/binding.json")),
            ("lifecycle_snapshot", format!("{binding}/lifecycle.json")),
            ("activity_clear", format!("{binding}/activity-clear.json")),
            ("binding_end", format!("{binding}/end.json")),
            ("child_presence_set", format!("{binding}/children.json")),
            ("subagent_clear", format!("{binding}/agents-clear.json")),
            (
                "subagent_retention_floor",
                format!("{binding}/agents-floor.json"),
            ),
            ("subagent_presence", format!("{binding}/agents/{key}.json")),
        ];
        let misplaced = vec![
            ("realm", format!("{incarnation}/realm.json")),
            ("incarnation", format!("{pane}/incarnation.json")),
            ("claim", format!("{incarnation}/claim.json")),
            ("claim", format!("{launch}/claim.json")),
            ("absence_probe", format!("{binding}/absence-probe.json")),
            ("mute", format!("{launch}/mute.json")),
            ("mute", format!("{pane}/reviews/mute.json")),
            ("review", format!("{pane}/{key}.json")),
            ("review", format!("{launch}/reviews/{key}.json")),
            ("review", format!("{pane}/reviews/{key}.txt")),
            ("current_binding", format!("{pane}/current-binding.json")),
            ("current_binding", format!("{binding}/current-binding.json")),
            ("activity", format!("{pane}/activity.json")),
            ("activity", format!("{binding}/agents/activity.json")),
            ("acknowledgement", format!("{pane}/ack.json")),
            ("binding", format!("{launch}/binding.json")),
            ("binding", format!("{binding}/end.json")),
            ("binding", format!("{binding}/agents/binding.json")),
            ("binding_end", format!("{launch}/end.json")),
            ("child_presence_set", format!("{launch}/children.json")),
            (
                "child_presence_set",
                format!("{binding}/agents/children.json"),
            ),
            ("subagent_clear", format!("{launch}/agents-clear.json")),
            ("subagent_presence", format!("{binding}/{key}.json")),
            ("subagent_presence", format!("{launch}/agents/{key}.json")),
            ("claim", "v2/sessions/claim.json".to_owned()),
            ("session_index", format!("{pane}/complete.json")),
            ("no_such_kind", format!("{pane}/claim.json")),
        ];
        (placed, misplaced)
    }

    #[test]
    fn a_record_path_is_accepted_only_where_its_kind_is_kept() {
        let root = Path::new("/state");
        let (placed, misplaced) = placements();
        for (kind, path) in placed {
            assert!(
                RecordIdentity::from_state_path(root, &root.join(&path), kind).is_ok(),
                "{kind} at {path}"
            );
        }
        for (kind, path) in misplaced {
            assert!(
                RecordIdentity::from_state_path(root, &root.join(&path), kind).is_err(),
                "{kind} at {path}"
            );
        }
    }

    #[test]
    fn a_record_identity_places_its_record_where_its_path_is_read() {
        let root = Path::new("/state");
        for (kind, path) in placements().0 {
            let path = root.join(path);
            let (located, identity) = RecordIdentity::locate(root, &path).expect("a known kind");
            assert_eq!(located, kind, "{}", path.display());
            let identity = identity.expect("placed where its kind is kept");
            assert_eq!(identity.path(root, kind).expect("a place"), path);
        }
    }

    #[test]
    fn an_end_ends_the_binding_it_names_or_one_it_was_observed_after() {
        let binding = serde_json::json!({
            "event_id": "00000000-0000-4000-8000-000000000001",
            "observed_mono_ns": "00000000000000000500",
        });
        let end = |event: Option<&str>, observed: &str| {
            let mut end = serde_json::json!({"observed_mono_ns": observed});
            if let Some(event) = event {
                end["binding_event_id"] = serde_json::json!(event);
            }
            end
        };
        let named = Some("00000000-0000-4000-8000-000000000001");
        let other = Some("00000000-0000-4000-8000-000000000002");
        // Written after a reboot: a smaller stamp, and the binding's own event.
        assert!(ends_binding(&end(named, "00000000000000000100"), &binding));
        assert!(ends_binding(&end(None, "00000000000000000500"), &binding));
        assert!(ends_binding(&end(other, "00000000000000000600"), &binding));
        // An earlier binding of the same id, which a resume replaced.
        assert!(!ends_binding(&end(other, "00000000000000000100"), &binding));
        assert!(!ends_binding(&end(None, "00000000000000000499"), &binding));
    }

    #[test]
    fn concurrent_writers_creating_one_directory_all_succeed() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Barrier};
        let root = std::env::temp_dir().join(format!("attention-mkdir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        for attempt in 0..40 {
            let target = root.join(format!("{attempt}/panes/42/launches"));
            let barrier = Arc::new(Barrier::new(8));
            let writers: Vec<_> = (0..8)
                .map(|_| {
                    let (target, barrier) = (target.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        super::mkdir_private(&target)
                    })
                })
                .collect();
            for writer in writers {
                writer
                    .join()
                    .unwrap()
                    .expect("a racing writer still succeeds");
            }
            for directory in [root.join(attempt.to_string()), target] {
                let mode = std::fs::metadata(directory).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700);
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn state_root_skips_empty_and_relative_locations_it_may_ignore() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        let home = [("HOME", "/home/a")];
        let fallback = Path::new("/home/a/.local/state/wezterm-attention");
        assert_eq!(state_root(&env(&home)).unwrap(), fallback);
        for ignored in ["", "relative/state"] {
            let mut pairs = home.to_vec();
            pairs.push(("XDG_STATE_HOME", ignored));
            assert_eq!(state_root(&env(&pairs)).unwrap(), fallback, "{ignored:?}");
        }
        let mut pairs = home.to_vec();
        pairs.push(("XDG_STATE_HOME", "/xdg"));
        assert_eq!(
            state_root(&env(&pairs)).unwrap(),
            Path::new("/xdg/wezterm-attention")
        );
        pairs.push(("WEZTERM_ATTENTION_DIR", ""));
        assert_eq!(
            state_root(&env(&pairs)).unwrap(),
            Path::new("/xdg/wezterm-attention")
        );
        pairs.pop();
        pairs.push(("WEZTERM_ATTENTION_DIR", "/explicit"));
        assert_eq!(state_root(&env(&pairs)).unwrap(), Path::new("/explicit"));
        pairs.pop();
        pairs.push(("WEZTERM_ATTENTION_DIR", "relative"));
        assert!(state_root(&env(&pairs)).is_err());
    }

    #[test]
    fn prepared_record_freezes_validated_bytes_before_filesystem_effects() {
        let root =
            std::env::temp_dir().join(format!("attention-prepared-{}", uuid::Uuid::new_v4()));
        let path = root.join("lifecycle.json");
        let mut value = crate::snapshot_fixtures::sample("tool_preflight").clone();
        let prepared = PreparedRecordWrite::new(path.clone(), &value).unwrap();
        assert!(!root.exists(), "preparation must not touch the filesystem");
        value["schema"] = serde_json::json!("invalid");
        assert!(PreparedRecordWrite::new(path.clone(), &value).is_err());
        assert!(!root.exists(), "invalid preparation must not create state");
        prepared.apply().unwrap();
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(&stored, crate::snapshot_fixtures::sample("tool_preflight"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parent_directory_sync_failure_is_reported() {
        let error = sync_parent_directory_with(Path::new("/tmp"), |_| {
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .expect_err("directory fsync failure must propagate");
        assert_eq!(error.diagnostic.code, DiagnosticCode::StatePermissions);
    }
}
