use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::children::{ChildPresenceSet, ChildStatus, EndMark};
use crate::host::{HostCheckPorts, HostFacet, HostRefusal, check_host};
use crate::identity::{PaneAddress, marker_address, socket_identity};
use crate::launch::owner_proven_gone;
use crate::lifecycle::{has_note, uncleared};
use crate::observations::{LeadPrompts, LifecycleAvailability, LifecycleSnapshot, LifecycleView};
use crate::presence::{
    AssemblyListings, PaneEvidence, RecordedServer, ServerState, SocketChange, SpawnSpend,
    kept_history_code, presence_at_socket, reader_presence, recorded_server, server_state,
};
// `presence` owns it, since the absence rule reads it too; re-exported here
// because a row is where a reader looks for it.
pub use crate::presence::PanePresence;
use crate::protocol::{
    AttentionError, Diagnostic, DiagnosticCode, Result, canonical_decimal_text, elapsed_beyond,
    hex64_text, ns20_text,
};
use crate::records::{
    BINDING_FILE, BindingState, FileRecords, RecordIdentity, RecordRead, RecordReader,
    binding_ended, collect_binding_files, ends_binding, incarnation_dir,
    indexed_session_binding_files, name_address, name_path, naming_record, read_record,
    read_record_typed, read_record_typed_at, realms_dir, reviews_dir, session_index_complete,
    unreadable_state,
};
use crate::wezterm::{Clock, GuiWindowLister, PaneLister, ProcessInspector, ProcessProbe};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PaneScope {
    address: PaneAddress,
    launch_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding_id: Option<String>,
}

impl PaneScope {
    pub fn new(
        address: PaneAddress,
        launch_id: String,
        binding_id: Option<String>,
    ) -> Result<Self> {
        let max_digits = crate::protocol::manifest()?.limits.pane_id_max_digits;
        let valid_address = hex64_text(&address.realm_id)
            && hex64_text(&address.incarnation_id)
            && canonical_decimal_text(&address.pane_id, max_digits);
        let valid_launch = crate::protocol::canonical_uuid_text(&launch_id);
        if !valid_address
            || !valid_launch
            || binding_id.as_deref().is_some_and(|id| !hex64_text(id))
        {
            return Err(AttentionError::usage(
                "scope requires a canonical address, launch UUID and optional binding ID",
            ));
        }
        Ok(Self {
            address,
            launch_id,
            binding_id,
        })
    }
    pub fn address(&self) -> &PaneAddress {
        &self.address
    }
    pub fn launch_id(&self) -> &str {
        &self.launch_id
    }
    pub fn binding_id(&self) -> Option<&str> {
        self.binding_id.as_deref()
    }
}

impl<'de> Deserialize<'de> for PaneScope {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct AddressInput {
            realm_id: String,
            incarnation_id: String,
            pane_id: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            address: AddressInput,
            launch_id: String,
            binding_id: Option<String>,
        }
        let input = Input::deserialize(deserializer)?;
        let address = PaneAddress {
            realm_id: input.address.realm_id,
            incarnation_id: input.address.incarnation_id,
            pane_id: input.address.pane_id,
        };
        Self::new(address, input.launch_id, input.binding_id).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeRelation {
    Matched,
    LaunchChanged,
    BindingChanged,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordAvailability {
    Present,
    Absent,
    Cleared,
    Expired,
    Unavailable,
    Invalid,
    Unsupported,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecordFacet {
    pub availability: RecordAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Value>,
    pub diagnostics: Vec<Diagnostic>,
}

impl RecordFacet {
    fn empty(availability: RecordAvailability) -> Self {
        Self {
            availability,
            record: None,
            diagnostics: vec![],
        }
    }
    /// The record of `kind` that `identity` names below `root`, as `facet`.
    fn at(
        reader: &dyn RecordReader,
        root: &Path,
        kind: &str,
        identity: &RecordIdentity,
        facet: &str,
    ) -> Self {
        match identity.path(root, kind) {
            Ok(path) => Self::read(reader, &path, kind, identity, facet),
            Err(error) => Self::from_read(RecordRead::Invalid(error), facet),
        }
    }
    fn read(
        reader: &dyn RecordReader,
        path: &Path,
        kind: &str,
        identity: &RecordIdentity,
        facet: &str,
    ) -> Self {
        Self::from_read(reader.read(path, Some(kind), identity), facet)
    }
    fn from_read(read: RecordRead, facet: &str) -> Self {
        let (availability, record, error) = match read {
            RecordRead::Present(record) => (RecordAvailability::Present, Some(record), None),
            RecordRead::Missing => (RecordAvailability::Absent, None, None),
            RecordRead::Unavailable(error) => (RecordAvailability::Unavailable, None, Some(error)),
            RecordRead::Invalid(error) => (RecordAvailability::Invalid, None, Some(error)),
            RecordRead::Unsupported(error) => (RecordAvailability::Unsupported, None, Some(error)),
        };
        let diagnostics = error
            .into_iter()
            .map(|error| error.diagnostic.with("facet", facet))
            .collect();
        Self {
            availability,
            record,
            diagnostics,
        }
    }
    pub(crate) fn selected_binding(
        reader: &dyn RecordReader,
        root: &Path,
        identity: &RecordIdentity,
    ) -> Self {
        let mut binding = Self::at(reader, root, "binding", identity, "binding");
        if binding.availability == RecordAvailability::Absent {
            binding.availability = RecordAvailability::Invalid;
            binding.diagnostics.push(
                Diagnostic::new(
                    DiagnosticCode::RecordInvalid,
                    "selected binding record is absent",
                )
                .with("facet", "binding"),
            );
        }
        binding
    }

    fn failed(&self) -> bool {
        matches!(
            self.availability,
            RecordAvailability::Unavailable
                | RecordAvailability::Invalid
                | RecordAvailability::Unsupported
        )
    }
    /// The diagnostic code of a failed read, or None when the read did not fail.
    fn failure_code(&self) -> Option<DiagnosticCode> {
        if !self.failed() {
            return None;
        }
        Some(
            self.diagnostics
                .first()
                .map_or(DiagnosticCode::RecordInvalid, |diagnostic| diagnostic.code),
        )
    }
}

pub(crate) enum ScopeSelectionError {
    Read(RecordFacet),
    NoClaim,
    LaunchChanged,
}

/// The claim and pointer that select a scope's binding. Read these again
/// after reading the binding's files to detect replacements during assembly.
pub(crate) struct ScopeSelection {
    claim: RecordFacet,
    pointer: RecordFacet,
}

impl ScopeSelection {
    fn claim(reader: &dyn RecordReader, root: &Path, scope: &PaneScope) -> RecordFacet {
        RecordFacet::at(
            reader,
            root,
            "claim",
            &RecordIdentity::pane(scope.address()),
            "claim",
        )
    }

    fn pointer(reader: &dyn RecordReader, root: &Path, scope: &PaneScope) -> RecordFacet {
        RecordFacet::at(
            reader,
            root,
            "current_binding",
            &RecordIdentity::launch(scope.address(), scope.launch_id()),
            "binding_selection",
        )
    }

    pub(crate) fn read(
        reader: &dyn RecordReader,
        root: &Path,
        scope: &PaneScope,
    ) -> std::result::Result<Self, ScopeSelectionError> {
        let claim = Self::claim(reader, root, scope);
        if claim.failed() {
            return Err(ScopeSelectionError::Read(claim));
        }
        let Some(record) = claim.record.as_ref() else {
            return Err(ScopeSelectionError::NoClaim);
        };
        if record["launch_id"].as_str() != Some(scope.launch_id()) {
            return Err(ScopeSelectionError::LaunchChanged);
        }
        let pointer = Self::pointer(reader, root, scope);
        if pointer.failed() {
            return Err(ScopeSelectionError::Read(pointer));
        }
        Ok(Self { claim, pointer })
    }

    pub(crate) fn selected(&self) -> Option<&str> {
        self.pointer.record.as_ref()?.get("binding_id")?.as_str()
    }

    pub(crate) fn binding_changed(&self, scope: &PaneScope) -> bool {
        scope
            .binding_id()
            .is_some_and(|expected| Some(expected) != self.selected())
    }

    pub(crate) fn reread(reader: &dyn RecordReader, root: &Path, scope: &PaneScope) -> Self {
        Self {
            claim: Self::claim(reader, root, scope),
            pointer: Self::pointer(reader, root, scope),
        }
    }

    pub(crate) fn failed(&self) -> bool {
        self.claim.failed() || self.pointer.failed()
    }

    pub(crate) fn same_records(&self, other: &Self) -> bool {
        self.claim.record == other.claim.record && self.pointer.record == other.pointer.record
    }
}

pub(crate) fn launch_changed() -> Diagnostic {
    Diagnostic::new(
        DiagnosticCode::ClaimStale,
        "requested launch is no longer current",
    )
    .with("facet", "claim")
}

pub(crate) fn binding_changed() -> Diagnostic {
    Diagnostic::new(
        DiagnosticCode::ClaimStale,
        "requested binding is no longer current",
    )
    .with("facet", "binding_selection")
}

#[derive(Clone, Debug, Serialize)]
pub struct EvidenceCollection {
    pub availability: RecordAvailability,
    pub count: usize,
    pub evidence: Vec<Value>,
    pub diagnostics: Vec<Diagnostic>,
}

/// How a reader could tell which sub-agents are running: from the set it
/// read, or why it could not.
#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ChildCoverage {
    /// The count is the binding's running children; none when the set is absent.
    Known,
    /// The binding has ended, so no child of it is running.
    Ended,
    /// The provider runs no sub-agents that Attention records.
    None,
    Invalid,
    Unsupported,
    Unavailable,
}

/// The binding's running sub-agents as `inspect` reports them.
#[derive(Clone, Debug, Serialize)]
pub struct ChildrenFacet {
    pub availability: RecordAvailability,
    pub count: usize,
    pub waiting: usize,
    pub coverage: ChildCoverage,
    pub diagnostics: Vec<Diagnostic>,
}

impl ChildrenFacet {
    fn uncounted(availability: RecordAvailability, coverage: ChildCoverage) -> Self {
        Self {
            availability,
            count: 0,
            waiting: 0,
            coverage,
            diagnostics: vec![],
        }
    }

    /// The facet for a binding with record `binding`, the read of its end
    /// record `end` whether or not that end still ends the binding, and the
    /// read of its child set `set`.
    fn of(binding: &Value, end: &RecordFacet, mut set: RecordFacet) -> Self {
        use RecordAvailability as A;
        let end_mark = EndMark::of(end.record.as_ref(), binding);
        let ended = end_mark.is_some_and(|end| end.ends_binding);
        let provider = binding["provider"].as_str().unwrap_or("");
        let supports_children = crate::protocol::manifest()
            .is_ok_and(|protocol| protocol.enums.subagent_providers.contains(provider));
        if !supports_children {
            // An ended binding has no running children whoever its provider
            // is, and the plugin answers the same for it.
            let coverage = if ended {
                ChildCoverage::Ended
            } else {
                ChildCoverage::None
            };
            return Self::uncounted(A::Absent, coverage);
        }
        if set
            .record
            .as_ref()
            .is_some_and(|record| record["provider"].as_str() != Some(provider))
        {
            set.record = None;
            set.availability = A::Invalid;
            set.diagnostics.push(
                Diagnostic::new(
                    DiagnosticCode::RecordInvalid,
                    "child presence provider differs from selected binding",
                )
                .with("facet", "children"),
            );
        }
        // Which children count depends on the end, so an end that could not
        // be read leaves the count unknown, however the set read.
        let unread = |availability| match availability {
            A::Present | A::Absent | A::Cleared | A::Expired => None,
            A::Invalid => Some(ChildCoverage::Invalid),
            A::Unsupported => Some(ChildCoverage::Unsupported),
            A::Unavailable => Some(ChildCoverage::Unavailable),
        };
        let coverage = if ended {
            ChildCoverage::Ended
        } else {
            unread(end.availability)
                .or(unread(set.availability))
                .unwrap_or(ChildCoverage::Known)
        };
        let mut facet = Self {
            availability: set.availability,
            count: 0,
            waiting: 0,
            coverage,
            diagnostics: set.diagnostics,
        };
        if coverage == ChildCoverage::Known
            && let Some(record) = &set.record
        {
            match ChildPresenceSet::deserialize(record) {
                Ok(children) => {
                    for child in children.counted(end_mark) {
                        facet.count += 1;
                        if child.status == ChildStatus::Waiting {
                            facet.waiting += 1;
                        }
                    }
                }
                Err(_) => {
                    facet.availability = A::Invalid;
                    facet.coverage = ChildCoverage::Invalid;
                    facet.diagnostics.push(
                        Diagnostic::new(
                            DiagnosticCode::RecordInvalid,
                            "child presence set could not be decoded",
                        )
                        .with("facet", "children"),
                    );
                }
            }
        }
        facet
    }
}

impl EvidenceCollection {
    fn empty(availability: RecordAvailability) -> Self {
        Self {
            availability,
            count: 0,
            evidence: vec![],
            diagnostics: vec![],
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PaneFacts {
    pub scope: PaneScope,
    pub scope_relation: ScopeRelation,
    pub binding: Option<BindingRow>,
    pub pane_presence: PanePresence,
    pub reader_confidence: ReaderConfidence,
    pub binding_health: BindingHealth,
    pub activity: RecordFacet,
    pub binding_end: RecordFacet,
    pub children: ChildrenFacet,
    pub review: EvidenceCollection,
    pub lifecycle: LifecycleView,
    /// The binding's agent process, checked again while answering.
    pub host: HostFacet,
    pub diagnostics: Vec<Diagnostic>,
    /// Where the call spent its time, in the shape a bindings answer uses.
    pub timing_ms: BindingTiming,
}

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReaderConfidence {
    Confirmed,
    Unconfirmed,
}
#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BindingHealth {
    Valid,
    Invalid,
    FutureSchema,
    Conflicted,
}

/// A binding's health, one rule for `bindings` and `inspect` so a row reads
/// the same through both. It rests only on the records that make the row: the
/// binding record, its end record, the pane's claim and the launch's
/// current-binding pointer, the first failed read deciding, and on whether the
/// provider session is live at another pane address, which outranks them. Live
/// there means competing (see [`competes`]) with a recorded agent process not
/// proven gone. An unreadable review, activity or child record is a diagnostic
/// about that record, not about the binding.
fn binding_health(failed_reads: [Option<DiagnosticCode>; 4], conflicted: bool) -> BindingHealth {
    if conflicted {
        return BindingHealth::Conflicted;
    }
    match failed_reads.into_iter().flatten().next() {
        None => BindingHealth::Valid,
        Some(DiagnosticCode::FutureSchema) => BindingHealth::FutureSchema,
        Some(_) => BindingHealth::Invalid,
    }
}

/// A reader can act on a row when it is the pane's current binding and the
/// pane was seen. The same rule for `bindings` and `inspect`, which also read
/// a row unconfirmed when its session is held at another pane address too and
/// its own recorded agent process is proven gone.
fn reader_confidence(current: bool, presence: PanePresence) -> ReaderConfidence {
    if current && presence == PanePresence::Present {
        ReaderConfidence::Confirmed
    } else {
        ReaderConfidence::Unconfirmed
    }
}

/// Whether a row takes part in the provider-session conflict check. Only live
/// claims compete: a binding that has ended, whose pane is verified absent, or
/// whose records are kept history (its socket path no longer serves its
/// incarnation) is history. A session resumed in a new pane, or under a restarted
/// mux, leaves one behind every time, and calling that a conflict hides the
/// pane the session actually runs in. A fourth kind of history, a binding whose
/// recorded agent process is proven gone, needs its host record and the process
/// table, so callers ask [`host_proven_gone`] after this, and only where a
/// conflict would otherwise be declared.
fn competes(ended: bool, kept_history: bool, presence: PanePresence) -> bool {
    !ended && !kept_history && presence != PanePresence::VerifiedAbsent
}

/// Whether the agent process recorded as `binding`'s host is proven gone. An
/// agent that exits without running its session-end hook leaves its binding
/// active in a pane whose shell still runs, so this, not the pane, says the
/// binding no longer holds its session. Without `inspector`, or a host record,
/// it is not proven.
fn host_proven_gone(
    root: &Path,
    binding: &RecordIdentity,
    inspector: Option<&dyn ProcessInspector>,
) -> bool {
    inspector.is_some_and(|inspector| {
        read_record_typed_at(root, "host", binding)
            .record()
            .is_some_and(|host| owner_proven_gone(host, inspector))
    })
}

/// Where else a provider session is held, as the inspected binding sees it:
/// at no other pane address, only by bindings whose recorded agent process is
/// proven gone, or by one that is live.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeldElsewhere {
    Nowhere,
    OnlyStopped,
    Live,
}

impl PaneFacts {
    /// An answer with no row: the scope did not match, or a record that makes
    /// the row could not be read. `failed` is that read's diagnostic code, if
    /// one failed, and decides health by the rule a bindings row follows.
    fn unavailable(
        scope: &PaneScope,
        relation: ScopeRelation,
        diagnostics: Vec<Diagnostic>,
        failed: Option<DiagnosticCode>,
    ) -> Self {
        Self {
            scope: scope.clone(),
            scope_relation: relation,
            binding: None,
            pane_presence: PanePresence::Unavailable,
            reader_confidence: ReaderConfidence::Unconfirmed,
            binding_health: binding_health([failed, None, None, None], false),
            activity: RecordFacet::empty(RecordAvailability::Unavailable),
            binding_end: RecordFacet::empty(RecordAvailability::Unavailable),
            children: ChildrenFacet::uncounted(
                RecordAvailability::Unavailable,
                ChildCoverage::Unavailable,
            ),
            review: EvidenceCollection::empty(RecordAvailability::Unavailable),
            lifecycle: LifecycleView::empty(LifecycleAvailability::Unavailable),
            // A matched scope answered without a row could not read its
            // binding record, so no host can be vouched for.
            host: HostFacet::refused(
                if relation == ScopeRelation::Matched {
                    HostRefusal::ProbeUnavailable
                } else {
                    HostRefusal::ScopeNotMatched
                },
                None,
            ),
            diagnostics,
            timing_ms: BindingTiming::default(),
        }
    }
    /// An answer with no row because the scope's server could not be read
    /// or may be gone, which `diagnostic` says, in the `scope` facet.
    fn scope_unavailable(scope: &PaneScope, diagnostic: Diagnostic) -> Self {
        Self::unavailable(
            scope,
            ScopeRelation::Unavailable,
            vec![diagnostic.with("facet", "scope")],
            None,
        )
    }

    pub fn complete(&self) -> bool {
        self.scope_relation == ScopeRelation::Matched && self.diagnostics.is_empty()
    }
}

pub fn read_pane_facts(root: &Path, scope: &PaneScope) -> Result<PaneFacts> {
    read_pane_facts_checking_host(
        root,
        scope,
        &FileRecords,
        &crate::wezterm::SystemClock,
        Some(&crate::wezterm::WeztermPaneLister),
        Some(&crate::wezterm::SystemProcessProbe),
        Some(&HostCheckPorts {
            processes: &crate::wezterm::SystemProcessInspector,
            tty: &crate::wezterm::SystemTtyWriter,
        }),
    )
}

/// [`read_pane_facts_checking_host`] with no way to check a recorded host: the
/// `host` facet refuses it as `probe_unavailable`, and a binding whose host
/// has exited still conflicts.
pub fn read_pane_facts_with_ports(
    root: &Path,
    scope: &PaneScope,
    reader: &dyn RecordReader,
    clock: &dyn Clock,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
) -> Result<PaneFacts> {
    read_pane_facts_checking_host(root, scope, reader, clock, panes, processes, None)
}

pub fn read_pane_facts_checking_host(
    root: &Path,
    scope: &PaneScope,
    reader: &dyn RecordReader,
    clock: &dyn Clock,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    host: Option<&HostCheckPorts<'_>>,
) -> Result<PaneFacts> {
    let started = Instant::now();
    let listings = AssemblyListings::new(panes, processes);
    let mut facts = read_pane_facts_once(
        root,
        scope,
        reader,
        clock,
        listings.panes(),
        listings.processes(),
        host,
    )?;
    facts.timing_ms = BindingTiming::from_wall(started, listings.spent());
    Ok(facts)
}

/// One inspection, with ports that list each socket and take the process
/// listing at most once, so the rival lookup reuses what presence asked.
fn read_pane_facts_once(
    root: &Path,
    scope: &PaneScope,
    reader: &dyn RecordReader,
    clock: &dyn Clock,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    host_ports: Option<&HostCheckPorts<'_>>,
) -> Result<PaneFacts> {
    use RecordAvailability as A;
    // Scope is constructed/decoded through validation before any record or process I/O.
    let address = &scope.address;
    let realm = RecordFacet::at(
        reader,
        root,
        "realm",
        &RecordIdentity::realm(&address.realm_id),
        "realm",
    );
    let incarnation = RecordFacet::at(
        reader,
        root,
        "incarnation",
        &RecordIdentity::incarnation(&address.realm_id, &address.incarnation_id),
        "incarnation",
    );
    let mut diagnostics = [realm.diagnostics.clone(), incarnation.diagnostics.clone()].concat();
    let socket = realm
        .record
        .as_ref()
        .and_then(|r| r["socket_path"].as_str());
    let Some(socket) = socket.filter(|_| incarnation.record.is_some()) else {
        diagnostics.push(
            Diagnostic::new(
                DiagnosticCode::IdentityUnpublished,
                "requested server identity is not available",
            )
            .with("facet", "scope"),
        );
        return Ok(PaneFacts::unavailable(
            scope,
            ScopeRelation::Unavailable,
            diagnostics,
            None,
        ));
    };
    // Whether the scope's server still owns the socket, by the rule every
    // reader applies. True when it is shown to have exited, so the pane is
    // absent and the records are still the latest word about it.
    let check_socket = || -> std::result::Result<bool, Diagnostic> {
        match server_state(socket, address, processes) {
            ServerState::Current => Ok(false),
            ServerState::Exited => Ok(true),
            ServerState::KeptHistory(diagnostic) => Err(diagnostic),
            ServerState::Unreadable(error) => Err(error.diagnostic),
        }
    };
    let server_exited = match check_socket() {
        Ok(exited) => exited,
        Err(diagnostic) => return Ok(PaneFacts::scope_unavailable(scope, diagnostic)),
    };
    let selection = match ScopeSelection::read(reader, root, scope) {
        Ok(selection) => selection,
        Err(error) => {
            let (relation, diagnostics, failed) = match error {
                ScopeSelectionError::Read(read) => {
                    let code = read.failure_code();
                    (ScopeRelation::Unavailable, read.diagnostics, code)
                }
                ScopeSelectionError::NoClaim => (
                    ScopeRelation::Unavailable,
                    vec![
                        Diagnostic::new(DiagnosticCode::IdentityUnpublished, "claim is absent")
                            .with("facet", "claim"),
                    ],
                    None,
                ),
                ScopeSelectionError::LaunchChanged => {
                    (ScopeRelation::LaunchChanged, vec![launch_changed()], None)
                }
            };
            return Ok(PaneFacts::unavailable(scope, relation, diagnostics, failed));
        }
    };
    if selection.binding_changed(scope) {
        return Ok(PaneFacts::unavailable(
            scope,
            ScopeRelation::BindingChanged,
            vec![binding_changed()],
            None,
        ));
    }
    let selected = selection.selected();
    let identity = selected
        .map(|id| RecordIdentity::binding(address, &scope.launch_id, id))
        .unwrap_or_else(|| RecordIdentity::launch(address, &scope.launch_id));
    let binding = if selected.is_some() {
        RecordFacet::selected_binding(reader, root, &identity)
    } else {
        RecordFacet::empty(A::Absent)
    };
    if let Some(failed) = binding.failure_code() {
        diagnostics.extend(binding.diagnostics);
        return Ok(PaneFacts::unavailable(
            scope,
            ScopeRelation::Matched,
            diagnostics,
            Some(failed),
        ));
    }
    let now = match clock.unix_ns20() {
        Ok(value) if ns20_text(&value) => Some(value),
        _ => {
            diagnostics.push(
                Diagnostic::new(
                    DiagnosticCode::ProbeUnavailable,
                    "inspection UTC is unavailable",
                )
                .with("facet", "clock"),
            );
            None
        }
    };
    let raw_activity = RecordFacet::at(reader, root, "activity", &identity, "activity");
    let target = selected
        .map(|id| serde_json::json!({"kind":"binding","binding_id":id}))
        .unwrap_or_else(|| serde_json::json!({"kind":"launch"}));
    let mut activity = raw_activity.clone();
    if activity
        .record
        .as_ref()
        .is_some_and(|r| r["target"] != target)
    {
        activity = RecordFacet::empty(A::Invalid);
        activity.diagnostics.push(
            Diagnostic::new(
                DiagnosticCode::RecordInvalid,
                "activity target differs from selected scope",
            )
            .with("facet", "activity"),
        );
    }
    let clear = if selected.is_some() {
        RecordFacet::at(reader, root, "activity_clear", &identity, "activity_clear")
    } else {
        RecordFacet::empty(A::Absent)
    };
    if !activity.failed() {
        if clear.failed() {
            activity = clear.clone();
        } else if clear.record.as_ref().is_some_and(|clear| {
            activity.record.as_ref().is_none_or(|record| {
                record["observed_mono_ns"].as_str() <= clear["observed_mono_ns"].as_str()
            })
        }) {
            activity = clear.clone();
            activity.availability = A::Cleared;
        } else if let Some(record) = &activity.record
            && let Some(ttl) = record["ttl_ms"].as_u64()
        {
            let expired = now
                .as_deref()
                .zip(record["written_at_unix_ns"].as_str())
                .and_then(|(now, written)| {
                    elapsed_beyond(now, written, u128::from(ttl) * 1_000_000)
                });
            match expired {
                Some(true) => activity.availability = A::Expired,
                Some(false) => {}
                None => {
                    activity = RecordFacet::empty(A::Unavailable);
                    activity.diagnostics.push(
                        Diagnostic::new(
                            DiagnosticCode::ClockSkew,
                            "activity age is unavailable or negative",
                        )
                        .with("facet", "activity"),
                    );
                }
            }
        }
    }
    let mut end = if selected.is_some() {
        RecordFacet::at(reader, root, "binding_end", &identity, "binding_end")
    } else {
        RecordFacet::empty(A::Absent)
    };
    // The child rules read the end record even after a later start revived
    // the binding: children seen before that end belong to the lifetime it
    // ended.
    let end_read = end.clone();
    if end
        .record
        .as_ref()
        .zip(binding.record.as_ref())
        .is_some_and(|(end, binding)| !ends_binding(end, binding))
    {
        end = RecordFacet::empty(A::Absent);
    }
    let mut lifecycle = if selected.is_some() {
        let provider = binding.record.as_ref().and_then(|r| r["provider"].as_str());
        // Only a provider that runs sub-agents has a children's file, as the
        // plugin also reads it.
        let children = if provider.is_some_and(|provider| {
            crate::protocol::manifest()
                .is_ok_and(|protocol| protocol.enums.subagent_providers.contains(provider))
        }) {
            RecordFacet::at(
                reader,
                root,
                "child_lifecycle_snapshot",
                &identity,
                "lifecycle",
            )
        } else {
            RecordFacet::empty(A::Absent)
        };
        lifecycle_from_reads(
            RecordFacet::at(reader, root, "lifecycle_snapshot", &identity, "lifecycle"),
            children,
            RecordFacet::at(reader, root, "lead_prompts", &identity, "lifecycle"),
            provider,
            now.as_deref(),
        )?
    } else {
        LifecycleView::empty(LifecycleAvailability::Absent)
    };
    let ack = RecordFacet::at(
        reader,
        root,
        "acknowledgement",
        &identity,
        "badge_acknowledgement",
    );
    if let Some(ack_record) = &ack.record
        && let Some(raw) = &raw_activity.record
        && ack_record["target"] == target
        && raw["target"] == target
        && ack_record["activity_event_id"] == raw["event_id"]
    {
        let mut badge = serde_json::json!({"activity_event_id":ack_record["activity_event_id"],"event_id":ack_record["event_id"],"target":ack_record["target"]});
        // An acknowledgement an earlier version wrote has no write time.
        if let Some(written_at) = ack_record.get("written_at_unix_ns") {
            badge["written_at_unix_ns"] = written_at.clone();
        }
        lifecycle.badge_acknowledgement = Some(badge);
    }
    let review = read_reviews(reader, &reviews_dir(root, address), scope);
    let children = match (selected, binding.record.as_ref()) {
        (Some(_), Some(binding_record)) => ChildrenFacet::of(
            binding_record,
            &end_read,
            RecordFacet::at(reader, root, "child_presence_set", &identity, "children"),
        ),
        _ => ChildrenFacet::uncounted(A::Absent, ChildCoverage::Known),
    };
    for items in [
        &activity.diagnostics,
        &clear.diagnostics,
        &end.diagnostics,
        &ack.diagnostics,
        &review.diagnostics,
        &children.diagnostics,
    ] {
        diagnostics.extend(items.clone());
    }
    diagnostics.extend(lifecycle.diagnostics.clone());
    let before_presence = diagnostics.len();
    let presence = if server_exited {
        PanePresence::VerifiedAbsent
    } else {
        match presence_at_socket(socket, address, panes, processes, &mut diagnostics) {
            PaneEvidence::Observed(presence) => presence,
            // A socket that refuses is answered as one that is gone or
            // replaced: the scope's server may no longer be the one there.
            PaneEvidence::KeptHistory { diagnostic } => {
                return Ok(PaneFacts::scope_unavailable(scope, diagnostic));
            }
        }
    };
    for item in &mut diagnostics[before_presence..] {
        item.set("facet", "pane_presence");
    }
    let ended = end.availability == A::Present;
    // Checked inside the reads that bracket the answer: the claim and the
    // pointer are read again after it, and the socket checked again.
    let mut host = if selected.is_none() {
        HostFacet::refused(HostRefusal::NoneRecorded, None)
    } else if ended {
        HostFacet::refused(HostRefusal::BindingEnded, None)
    } else {
        let read = RecordFacet::at(reader, root, "host", &identity, "host");
        let stored = match (&read.record, read.availability) {
            (Some(record), _) => Ok(record),
            (None, A::Absent) => Err(HostRefusal::NoneRecorded),
            (None, A::Unavailable) => Err(HostRefusal::ProbeUnavailable),
            (None, _) => Err(HostRefusal::RecordInvalid),
        };
        check_host(
            stored,
            presence == PanePresence::VerifiedAbsent,
            host_ports,
            now.as_deref(),
        )
    };
    // A scope whose records are kept history was answered above, so the one
    // left here is live or shown exited, as `bindings` would say of this row.
    let kept_history = false;
    let inspector = host_ports.map(|ports| ports.processes);
    let elsewhere = match &binding.record {
        Some(record) if competes(ended, kept_history, presence) => session_held_elsewhere(
            root,
            address,
            &string(record, "provider").unwrap_or_default(),
            &string(record, "provider_session_id").unwrap_or_default(),
            panes,
            processes,
            inspector,
        ),
        _ => HeldElsewhere::Nowhere,
    };
    // A binding whose agent is proven gone while another pane address holds
    // its session holds it no longer: it does not conflict, and reads
    // unconfirmed, as `bindings` says of it.
    let stopped =
        elsewhere != HeldElsewhere::Nowhere && host_proven_gone(root, &identity, inspector);
    let conflicted = elsewhere == HeldElsewhere::Live && !stopped;
    let after = ScopeSelection::reread(reader, root, scope);
    // As at the first check, a server shown to have exited leaves the pane
    // absent. Once the first check has shown that, a later server at the
    // socket can only be a replacement, so there is nothing to recheck.
    let exited_during_read = !server_exited
        && match check_socket() {
            Ok(exited) => exited,
            Err(diagnostic) => return Ok(PaneFacts::scope_unavailable(scope, diagnostic)),
        };
    let presence = if exited_during_read {
        // What the listing reported was about the replacement.
        diagnostics.truncate(before_presence);
        if host.record.is_some() {
            host = HostFacet::refused(HostRefusal::TerminalChanged, host.checked_at_unix_ns);
        }
        PanePresence::VerifiedAbsent
    } else {
        presence
    };
    let still_competes = competes(ended, kept_history, presence);
    let (conflicted, stopped) = (conflicted && still_competes, stopped && still_competes);
    if after.failed() {
        let failed = after
            .claim
            .failure_code()
            .or_else(|| after.pointer.failure_code());
        let mut diagnostics = after.claim.diagnostics;
        diagnostics.extend(after.pointer.diagnostics);
        return Ok(PaneFacts::unavailable(
            scope,
            ScopeRelation::Unavailable,
            diagnostics,
            failed,
        ));
    }
    if !selection.same_records(&after) {
        return Ok(PaneFacts::unavailable(
            scope,
            ScopeRelation::Unavailable,
            vec![
                Diagnostic::new(
                    DiagnosticCode::ClaimStale,
                    "scope changed or became unavailable during inspection",
                )
                .with("facet", "scope"),
            ],
            None,
        ));
    }
    // The claim names this launch and the pointer this binding, or the scope
    // would not have matched, so the row is the pane's current one.
    let confidence = if stopped {
        ReaderConfidence::Unconfirmed
    } else {
        reader_confidence(true, presence)
    };
    let health = binding_health([None, end.failure_code(), None, None], conflicted);
    let row = binding
        .record
        .as_ref()
        .zip(selected)
        // The row carries the answer's confidence, so a binding whose agent is
        // proven gone reads unconfirmed here too.
        .map(|(record, selected)| BindingRow {
            reader_confidence: confidence,
            ..BindingRow::of(
                record,
                address.clone(),
                scope.launch_id.clone(),
                selected.to_owned(),
                RowFacts {
                    ended,
                    current: true,
                    presence,
                    health,
                },
            )
        });
    Ok(PaneFacts {
        scope: scope.clone(),
        scope_relation: ScopeRelation::Matched,
        binding: row,
        pane_presence: presence,
        reader_confidence: confidence,
        binding_health: health,
        activity,
        binding_end: end,
        children,
        review,
        lifecycle,
        host,
        diagnostics,
        timing_ms: BindingTiming::default(),
    })
}

pub(crate) fn check_lifecycle_provider(record: &Value, provider: Option<&str>) -> Result<()> {
    if record["provider"].as_str() == provider {
        Ok(())
    } else {
        Err(AttentionError::invalid_record(
            "lifecycle provider differs from selected binding",
        ))
    }
}

/// One lifecycle file as read for the selected binding: how available it is,
/// its snapshot when there is one, and what reading it reported.
fn lifecycle_source(
    read: RecordFacet,
    provider: Option<&str>,
) -> Result<(
    LifecycleAvailability,
    Option<LifecycleSnapshot>,
    Vec<Diagnostic>,
)> {
    let availability = match read.availability {
        RecordAvailability::Present => LifecycleAvailability::Available,
        RecordAvailability::Absent => LifecycleAvailability::Absent,
        RecordAvailability::Unavailable => LifecycleAvailability::Unavailable,
        RecordAvailability::Unsupported => LifecycleAvailability::Unsupported,
        // Only an activity is ever cleared or expired; a lifecycle file is
        // read as it lies, so neither arrives here.
        RecordAvailability::Invalid | RecordAvailability::Cleared | RecordAvailability::Expired => {
            LifecycleAvailability::Invalid
        }
    };
    let mut diagnostics = read.diagnostics;
    let Some(record) = read.record else {
        return Ok((availability, None, diagnostics));
    };
    if let Err(error) = check_lifecycle_provider(&record, provider) {
        diagnostics.push(error.diagnostic);
        return Ok((LifecycleAvailability::Invalid, None, diagnostics));
    }
    let snapshot = serde_json::from_value(record).map_err(AttentionError::record_json)?;
    Ok((availability, Some(snapshot), diagnostics))
}

/// The lifecycle facet from the lead's snapshot and the children's beside
/// it. The lead's file is read first and decides: while it cannot be read,
/// the facet says so and shows no children's evidence. While it can, a
/// children's file that cannot is reported and left out. Without a lead's
/// file, the children's decides. The lead's prompt record is applied to a
/// facet that shows evidence; one that cannot be used is reported and left
/// out, as a children's file is.
fn lifecycle_from_reads(
    lead: RecordFacet,
    children: RecordFacet,
    prompts: RecordFacet,
    provider: Option<&str>,
    now: Option<&str>,
) -> Result<LifecycleView> {
    use LifecycleAvailability as L;
    let (lead, lead_snapshot, mut problems) = lifecycle_source(lead, provider)?;
    let (children, children_snapshot, children_problems) = lifecycle_source(children, provider)?;
    let mut view = match (lead, children) {
        (L::Available, _) | (L::Absent, L::Available) => {
            problems.extend(children_problems);
            problems.extend(prompts.diagnostics);
            let prompts = prompts
                .record
                .map(serde_json::from_value::<LeadPrompts>)
                .transpose()
                .map_err(AttentionError::record_json)?;
            LifecycleView::assemble(
                lead_snapshot.as_ref(),
                children_snapshot.as_ref(),
                now,
                problems,
            )
            .with_prompts(prompts.as_ref())
        }
        (L::Absent, children) => {
            let mut view = LifecycleView::empty(children);
            view.diagnostics = children_problems;
            view
        }
        (lead, _) => {
            let mut view = LifecycleView::empty(lead);
            view.diagnostics = problems;
            view
        }
    };
    for diagnostic in &mut view.diagnostics {
        diagnostic.set("facet", "lifecycle");
    }
    Ok(view)
}

/// The reviews in `directory`, each read and validated. A review gone since
/// the listing leaves the answer incomplete.
fn read_reviews(
    reader: &dyn RecordReader,
    directory: &Path,
    scope: &PaneScope,
) -> EvidenceCollection {
    use RecordAvailability as A;
    let facet = "review";
    let mut result = EvidenceCollection::empty(A::Present);
    let paths = match reader.entries(directory) {
        Ok(paths) => paths,
        Err(error) => {
            result.availability = if error.diagnostic.code == DiagnosticCode::RecordInvalid {
                A::Invalid
            } else {
                A::Unavailable
            };
            result
                .diagnostics
                .push(error.diagnostic.with("facet", facet));
            return result;
        }
    };
    for path in paths {
        let Some(key) = path.file_stem().and_then(|s| s.to_str()) else {
            result.availability = A::Invalid;
            result.diagnostics.push(
                Diagnostic::new(DiagnosticCode::RecordInvalid, "record filename is invalid")
                    .with("facet", facet),
            );
            continue;
        };
        let identity = RecordIdentity::review(&scope.address, key);
        let record = RecordFacet::read(reader, &path, "review", &identity, facet);
        if record.failed() {
            result.availability = record.availability;
            result.diagnostics.extend(record.diagnostics);
            continue;
        }
        let Some(record) = record.record else {
            result.availability = A::Unavailable;
            result.diagnostics.push(
                Diagnostic::new(
                    DiagnosticCode::ProbeUnavailable,
                    "record disappeared during enumeration",
                )
                .with("facet", facet),
            );
            continue;
        };
        result.evidence.push(record);
    }
    result.count = result.evidence.len();
    result
}

#[derive(Clone, Debug, Serialize)]
pub struct BindingRow {
    pub address: PaneAddress,
    pub launch_id: String,
    pub binding_id: String,
    pub provider: String,
    pub provider_session_id: String,
    pub binding_phase: String,
    pub pane_presence: PanePresence,
    pub reader_confidence: ReaderConfidence,
    pub binding_health: BindingHealth,
    pub current: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_source: Option<String>,
    #[serde(flatten)]
    pub left: Option<LeftBehind>,
}

/// What a binding's records say of the work it held, which only a query for
/// one recorded server adds: `inspect` vouches for a live scope
/// and withholds it once the server is gone. Null means nothing was recorded.
#[derive(Clone, Debug, Serialize)]
pub struct LeftBehind {
    pub last_activity: Option<LastActivity>,
    /// Whether the binding's pane carries the user's own review flag.
    pub user_review: bool,
    /// The newest binding of the same provider session written after this one.
    pub resumed_by: Option<BindingRef>,
}

/// A binding's newest activity, however old, and what became of its mark.
#[derive(Clone, Debug, Serialize)]
pub struct LastActivity {
    #[serde(rename = "type")]
    pub kind: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub written_at_unix_ns: String,
    /// The time limit the mark was written with, whether or not it has passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    pub held: bool,
    pub quiet: bool,
    /// The user acknowledged it.
    pub seen: bool,
    /// A later clear, such as the shell's prompt return, took it off the tab.
    pub cleared: bool,
    /// The user had not seen the turn end that stood when this one began.
    pub unseen_stop: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BindingRef {
    pub address: PaneAddress,
    pub launch_id: String,
    pub binding_id: String,
}

impl LeftBehind {
    fn read(root: &Path, row: &BindingRow, sessions: &SessionBindings) -> Result<Self> {
        let identity = RecordIdentity::binding(&row.address, &row.launch_id, &row.binding_id);
        let read = |kind: &str| -> Result<Option<Value>> {
            let path = identity.path(root, kind)?;
            read_record(&path, Some(kind), &identity)
                .map_err(|error| naming_record(root, &path, error))
        };
        let (clear, ack) = (read("activity_clear")?, read("acknowledgement")?);
        Ok(Self {
            last_activity: read("activity")?
                .map(|activity| LastActivity::of(&activity, clear.as_ref(), ack.as_ref())),
            user_review: crate::lifecycle::user_review(root, &row.address)?,
            resumed_by: sessions.resumed(row, read("binding")?.as_ref()),
        })
    }
}

impl LastActivity {
    fn of(activity: &Value, clear: Option<&Value>, ack: Option<&Value>) -> Self {
        let field = |name: &str| string(activity, name).unwrap_or_default();
        let acknowledged = |event: &Value| {
            ack.is_some_and(|ack| {
                ack["target"] == activity["target"] && &ack["activity_event_id"] == event
            })
        };
        let seen = acknowledged(&activity["event_id"]);
        let earlier = &activity["unseen_stop"];
        Self {
            kind: field("type"),
            source: field("source"),
            label: string(activity, "label"),
            written_at_unix_ns: field("written_at_unix_ns"),
            ttl_ms: activity["ttl_ms"].as_u64(),
            held: has_note(activity, "hold"),
            quiet: has_note(activity, "quiet"),
            seen,
            cleared: !uncleared(activity, clear),
            unseen_stop: earlier.is_object()
                && !seen
                && uncleared(earlier, clear)
                && !acknowledged(&earlier["event_id"]),
        }
    }
}

/// Every binding of some provider sessions, each with its write time.
struct SessionBindings(BTreeMap<(String, String), Vec<(String, BindingRef)>>);

impl SessionBindings {
    /// Read once for all of `sessions`: without a complete session index the
    /// look walks the whole store. A record that cannot be read may belong to
    /// any of them, so it is reported and hides no other.
    fn read(root: &Path, sessions: &Sessions, diagnostics: &mut Vec<Diagnostic>) -> Self {
        let mut found: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for path in session_candidates(root, sessions, diagnostics) {
            let Ok(identity) = RecordIdentity::from_state_path(root, &path, "binding") else {
                continue;
            };
            let binding = match read_record(&path, Some("binding"), &identity) {
                Ok(Some(binding)) => binding,
                Ok(None) => continue,
                Err(error) => {
                    let item = naming_record(root, &path, error).diagnostic;
                    // The walk for the rows may have met the same record.
                    if !diagnostics.contains(&item) {
                        diagnostics.push(item);
                    }
                    continue;
                }
            };
            let session = session_key(&binding);
            if let Some(address) = identity.address()
                && sessions.contains(&session)
            {
                let field = |name: &str| string(&binding, name).unwrap_or_default();
                let named = BindingRef {
                    address: address.clone(),
                    launch_id: field("launch_id"),
                    binding_id: field("binding_id"),
                };
                let written = field("written_at_unix_ns");
                found.entry(session).or_default().push((written, named));
            }
        }
        Self(found)
    }

    /// The newest binding of `row`'s session written after `own`, the row's own
    /// record, which an older writer may have left out of the session index.
    fn resumed(&self, row: &BindingRow, own: Option<&Value>) -> Option<BindingRef> {
        let session = (row.provider.clone(), row.provider_session_id.clone());
        let own = own?["written_at_unix_ns"].as_str()?;
        self.0
            .get(&session)?
            .iter()
            .filter(|(written, _)| written.as_str() > own)
            .max_by(|(left, _), (right, _)| left.cmp(right))
            .map(|(_, named)| named.clone())
    }
}

/// What a reader found about a binding, beside the binding record itself.
#[derive(Clone, Copy)]
struct RowFacts {
    ended: bool,
    /// Whether the binding is its pane's current one.
    current: bool,
    presence: PanePresence,
    health: BindingHealth,
}

impl BindingRow {
    /// The row a reader answers for the binding record `binding`, whose
    /// address, launch and binding are the ones given. Its `reader_confidence`
    /// rests on `facts` alone: a reader that finds the agent proven gone while
    /// another pane address holds the session lowers it to unconfirmed after.
    fn of(
        binding: &Value,
        address: PaneAddress,
        launch_id: String,
        binding_id: String,
        facts: RowFacts,
    ) -> Self {
        let field = |name: &str| string(binding, name);
        Self {
            address,
            launch_id,
            binding_id,
            provider: field("provider").unwrap_or_default(),
            provider_session_id: field("provider_session_id").unwrap_or_default(),
            binding_phase: if facts.ended { "ended" } else { "active" }.to_owned(),
            pane_presence: facts.presence,
            reader_confidence: reader_confidence(facts.current, facts.presence),
            binding_health: facts.health,
            current: facts.current,
            transcript_path: field("transcript_path"),
            cwd: field("cwd"),
            config_dir: field("config_dir"),
            model: field("model"),
            start_source: field("start_source"),
            left: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BindingQueryScope {
    pub realm_id: String,
    pub incarnation_id: String,
}

pub fn validate_socket_selector(socket: &str) -> Result<()> {
    if !Path::new(socket).is_absolute()
        || socket.len() > crate::protocol::manifest()?.limits.path_max_bytes
        || socket.chars().any(char::is_control)
    {
        return Err(AttentionError::usage(
            "--socket must be an absolute path within the path bound",
        ));
    }
    Ok(())
}

/// [`read_bindings_for_socket_timed`] without its timing, and without a process
/// inspector: a binding whose recorded agent process has exited still
/// conflicts.
pub fn read_bindings_for_socket_with_ports(
    root: &Path,
    socket: &str,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
) -> Result<(BindingQueryScope, Vec<BindingRow>, Vec<Diagnostic>)> {
    let (scope, rows, diagnostics, _) =
        read_bindings_for_socket_timed(root, socket, None, panes, processes, None)?;
    Ok((scope, rows, diagnostics))
}

/// The socket-scoped query with where its time went. See [`read_bindings_timed`].
/// With `pane_ids`, the rows are those of these panes of the server only, and
/// so are the diagnostics; their rivals are looked for as before, in the
/// server's other panes too.
pub fn read_bindings_for_socket_timed(
    root: &Path,
    socket: &str,
    pane_ids: Option<&BTreeSet<String>>,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    inspector: Option<&dyn ProcessInspector>,
) -> Result<(
    BindingQueryScope,
    Vec<BindingRow>,
    Vec<Diagnostic>,
    BindingTiming,
)> {
    let started = Instant::now();
    validate_socket_selector(socket)?;
    let (realm_id, incarnation_id, _) = selected_socket_identity(socket)?;
    let scope = BindingQueryScope {
        realm_id,
        incarnation_id,
    };
    let server = incarnation_dir(root, &scope.realm_id, &scope.incarnation_id);
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    collect_server_binding_files(root, &server, pane_ids, &mut files, &mut diagnostics);
    let filter = BindingFilter {
        realm_id: Some(scope.realm_id.clone()),
        incarnation_id: Some(scope.incarnation_id.clone()),
        pane_ids: pane_ids.cloned(),
        provider: None,
    };
    let (rows, mut read_diagnostics, spawns) =
        assemble_bindings(root, files, &filter, panes, processes, inspector, true)?;
    diagnostics.append(&mut read_diagnostics);
    let after = selected_socket_identity(socket)?;
    if after.0 != scope.realm_id || after.1 != scope.incarnation_id {
        let mut error = AttentionError::new(
            DiagnosticCode::IncarnationChanged,
            "selected socket identity changed during discovery",
        );
        error.exit_code = 1;
        return Err(error);
    }
    Ok((
        scope,
        rows,
        diagnostics,
        BindingTiming::from_wall(started, spawns),
    ))
}

/// The identity of the socket a caller named. A path with nothing there is
/// a server whose socket is gone, as readers of a recorded socket say it.
fn selected_socket_identity(
    socket: &str,
) -> Result<(String, String, crate::identity::SocketMetadata)> {
    socket_identity(socket).map_err(|error| {
        if fs::symlink_metadata(socket)
            .is_err_and(|missing| missing.kind() == std::io::ErrorKind::NotFound)
        {
            let mut gone =
                AttentionError::new(DiagnosticCode::SocketGone, "mux socket no longer exists");
            gone.exit_code = error.exit_code;
            gone
        } else {
            error
        }
    })
}

/// A symlink below a selected server that its walk did not follow.
fn untraversed_symlink(root: &Path, path: &Path) -> Diagnostic {
    let mut item = Diagnostic::new(
        DiagnosticCode::RecordInvalid,
        "selected binding directory contains a symlink that was not traversed",
    );
    name_path(&mut item, root, path);
    item
}

/// The binding files below one server's directory, or below the directories of
/// `pane_ids` alone: a server that has run for weeks holds a thousand closed
/// panes, and walking them costs a query most of its time. The whole walk
/// follows no symlink below the server's directory, so neither does the other
/// at `panes` or at a pane's directory.
fn collect_server_binding_files(
    root: &Path,
    server: &Path,
    pane_ids: Option<&BTreeSet<String>>,
    output: &mut Vec<PathBuf>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(ids) = pane_ids else {
        return collect_selected_binding_files(root, server, output, diagnostics, true);
    };
    let panes = server.join("panes");
    if panes.is_symlink() {
        diagnostics.push(untraversed_symlink(root, &panes));
        return;
    }
    for id in ids {
        let pane = panes.join(id);
        if pane.is_symlink() {
            diagnostics.push(untraversed_symlink(root, &pane));
        } else {
            collect_selected_binding_files(root, &pane, output, diagnostics, true);
        }
    }
}

/// The binding records below one server's incarnation. A directory or entry
/// that cannot be read is reported as the realm-wide walk reports it.
fn collect_selected_binding_files(
    root: &Path,
    path: &Path,
    output: &mut Vec<PathBuf>,
    diagnostics: &mut Vec<Diagnostic>,
    missing_ok: bool,
) {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if missing_ok && error.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            diagnostics.push(unreadable_state(root, path));
            return;
        }
    };
    let symlink = |message: &str, path: &Path| {
        let mut item = Diagnostic::new(DiagnosticCode::RecordInvalid, message);
        name_path(&mut item, root, path);
        item
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                diagnostics.push(unreadable_state(root, path));
                continue;
            }
        };
        match entry.file_type() {
            Ok(kind) if entry.file_name() == BINDING_FILE => {
                if kind.is_symlink() {
                    diagnostics.push(symlink(
                        "selected binding record is a symlink",
                        &entry.path(),
                    ));
                } else {
                    output.push(entry.path());
                }
            }
            Ok(kind) if kind.is_dir() => {
                collect_selected_binding_files(root, &entry.path(), output, diagnostics, false)
            }
            Ok(kind) if kind.is_symlink() => {
                diagnostics.push(untraversed_symlink(root, &entry.path()))
            }
            Err(_) => diagnostics.push(unreadable_state(root, &entry.path())),
            _ => {}
        }
    }
}

/// The binding records that may hold one of these provider sessions: the
/// session index's entries for them, or every binding in the store where
/// the index cannot answer for one of them. Whether the index is complete is
/// read once for all of them.
fn session_candidates(
    root: &Path,
    sessions: &Sessions,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<PathBuf> {
    let mut every = || {
        let mut every = Vec::new();
        collect_binding_files(root, &mut every, diagnostics);
        every
    };
    if sessions.is_empty() {
        return Vec::new();
    }
    if !session_index_complete(root) {
        return every();
    }
    let mut files = Vec::new();
    for (provider, session) in sessions {
        match indexed_session_binding_files(root, provider, session) {
            Some(indexed) => files.extend(indexed),
            None => return every(),
        }
    }
    files
}

fn string(record: &Value, field: &str) -> Option<String> {
    record.get(field).and_then(Value::as_str).map(str::to_owned)
}

pub fn read_bindings(root: &Path) -> Result<(Vec<BindingRow>, Vec<Diagnostic>)> {
    read_bindings_with_ports(root, None, None)
}

/// Where a bindings or inspect query spent its wall time.
///
/// A query that took seconds either waited on a subprocess or read a lot of
/// files, and a caller's own clock cannot tell those apart. `pane_list` is the
/// wall time spent waiting on `wezterm cli`: its listings, and its answers about
/// single panes no listing names. Sockets asked together count
/// once, for as long as the slowest took. `process_list`
/// is the time inside the process listing that answers for panes the mux no
/// longer lists. `records` is everything else: finding and reading the binding
/// records, measured as the query's wall time with the two spawns taken out.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BindingTiming {
    pub pane_list: Duration,
    pub process_list: Duration,
    pub records: Duration,
}

impl BindingTiming {
    fn from_wall(started: Instant, spawns: SpawnSpend) -> Self {
        let total = started.elapsed();
        Self {
            pane_list: spawns.pane_list,
            process_list: spawns.process_list,
            records: total
                .saturating_sub(spawns.pane_list)
                .saturating_sub(spawns.process_list),
        }
    }

    /// The three durations in whole milliseconds, the shape the CLI prints.
    pub fn as_millis(&self) -> Value {
        serde_json::json!({
            "pane_list": u64::try_from(self.pane_list.as_millis()).unwrap_or(u64::MAX),
            "process_list": u64::try_from(self.process_list.as_millis()).unwrap_or(u64::MAX),
            "records": u64::try_from(self.records.as_millis()).unwrap_or(u64::MAX),
        })
    }
}

impl Serialize for BindingTiming {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.as_millis().serialize(serializer)
    }
}

/// Whether another pane address holds a binding of this provider session that
/// competes with the inspected one, by the rule `bindings` applies across its
/// rows, and whether one of those is live. Only same-session bindings have
/// their end read and their pane probed, and once the session index is
/// complete it names them, so a store with no rival costs one directory read
/// and no subprocess; before that, a walk of binding records. A rival's host
/// record is read only once it competes.
fn session_held_elsewhere(
    root: &Path,
    address: &PaneAddress,
    provider: &str,
    session: &str,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    inspector: Option<&dyn ProcessInspector>,
) -> HeldElsewhere {
    let mut held = HeldElsewhere::Nowhere;
    let sessions = BTreeSet::from([(provider.to_owned(), session.to_owned())]);
    for path in session_candidates(root, &sessions, &mut Vec::new()) {
        let Ok(identity) = RecordIdentity::from_state_path(root, &path, "binding") else {
            continue;
        };
        let Some(other) = identity.address().filter(|other| *other != address) else {
            continue;
        };
        let Ok(Some(binding)) = read_record(&path, Some("binding"), &identity) else {
            continue;
        };
        if string(&binding, "provider").as_deref() != Some(provider)
            || string(&binding, "provider_session_id").as_deref() != Some(session)
        {
            continue;
        }
        let (presence, kept_history) =
            reader_presence(root, other, panes, processes, &mut Vec::new());
        if !competes(
            binding_ended(root, &binding, &identity),
            kept_history,
            presence,
        ) {
            continue;
        }
        if !host_proven_gone(root, &identity, inspector) {
            return HeldElsewhere::Live;
        }
        held = HeldElsewhere::OnlyStopped;
    }
    held
}

fn session_key(binding: &Value) -> (String, String) {
    (
        string(binding, "provider").unwrap_or_default(),
        string(binding, "provider_session_id").unwrap_or_default(),
    )
}

/// [`read_bindings_timed`] over every binding, without its timing, and without
/// a process inspector: a binding whose recorded agent process has exited
/// still conflicts.
pub fn read_bindings_with_ports(
    root: &Path,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
) -> Result<(Vec<BindingRow>, Vec<Diagnostic>)> {
    let answer = read_bindings_timed(root, &BindingFilter::default(), panes, processes, None)?;
    Ok((answer.rows, answer.diagnostics))
}

/// A realm-wide bindings answer as the CLI reports it.
#[derive(Debug)]
pub struct RealmBindings {
    pub rows: Vec<BindingRow>,
    pub diagnostics: Vec<Diagnostic>,
    pub timing: BindingTiming,
    /// False when something could not be read. For the rows of every server
    /// that is a directory in the state tree, whose rows may be missing: an
    /// unreadable binding record is reported and not counted. For one server's
    /// rows it is any record or probe the answer rests on.
    pub complete: bool,
}

/// The realm-wide query with where its time went, which the CLI prints and
/// `doctor` drops. `inspector` reads the process table, so that a binding
/// whose recorded agent process is proven gone does not conflict; without it,
/// such a binding still does.
pub fn read_bindings_timed(
    root: &Path,
    filter: &BindingFilter,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    inspector: Option<&dyn ProcessInspector>,
) -> Result<RealmBindings> {
    let started = Instant::now();
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    collect_binding_files(root, &mut files, &mut diagnostics);
    let complete = diagnostics.is_empty();
    let (rows, mut read_diagnostics, spawns) =
        assemble_bindings(root, files, filter, panes, processes, inspector, false)?;
    diagnostics.append(&mut read_diagnostics);
    Ok(RealmBindings {
        rows,
        diagnostics,
        timing: BindingTiming::from_wall(started, spawns),
        complete,
    })
}

/// The realm directories in the state tree. An incarnation ID says nothing of
/// the realm that recorded it.
fn recorded_realms(root: &Path, diagnostics: &mut Vec<Diagnostic>) -> Vec<String> {
    let directory = realms_dir(root);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            diagnostics.push(unreadable_state(root, &directory));
            return Vec::new();
        }
    };
    let mut realms = Vec::new();
    for entry in entries {
        match entry.and_then(|entry| Ok((entry.file_type()?, entry.file_name()))) {
            Ok((kind, name)) if kind.is_dir() => realms.extend(name.into_string()),
            Ok((kind, name)) if kind.is_symlink() => {
                diagnostics.push(untraversed_symlink(root, &directory.join(name)));
            }
            Ok(_) => {}
            Err(_) => diagnostics.push(unreadable_state(root, &directory)),
        }
    }
    realms
}

/// The bindings of the one recorded server `incarnation_id` names, running or
/// gone, each with what it left behind. A row one of whose records could not
/// be read carries none of it. `filter` narrows as in [`read_bindings_timed`].
pub fn read_server_bindings_timed(
    root: &Path,
    incarnation_id: &str,
    filter: &BindingFilter,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    inspector: Option<&dyn ProcessInspector>,
) -> Result<RealmBindings> {
    let started = Instant::now();
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    for realm in recorded_realms(root, &mut diagnostics) {
        let server = incarnation_dir(root, &realm, incarnation_id);
        let panes = filter.pane_ids.as_ref();
        collect_server_binding_files(root, &server, panes, &mut files, &mut diagnostics);
    }
    let filter = BindingFilter {
        incarnation_id: Some(incarnation_id.to_owned()),
        ..filter.clone()
    };
    let (mut rows, mut read_diagnostics, spawns) =
        assemble_bindings(root, files, &filter, panes, processes, inspector, true)?;
    diagnostics.append(&mut read_diagnostics);
    let sessions = rows
        .iter()
        .map(|row| (row.provider.clone(), row.provider_session_id.clone()))
        .collect();
    let sessions = SessionBindings::read(root, &sessions, &mut diagnostics);
    for row in &mut rows {
        match LeftBehind::read(root, row, &sessions) {
            Ok(left) => row.left = Some(left),
            Err(error) => diagnostics.push(error.diagnostic),
        }
    }
    // A server that may be gone, and a session bound in two places, are answers
    // here; anything else reported is a record or a probe this one lacks.
    let complete = diagnostics
        .iter()
        .all(|item| kept_history_code(item.code) || item.code == DiagnosticCode::BindingConflict);
    Ok(RealmBindings {
        rows,
        diagnostics,
        timing: BindingTiming::from_wall(started, spawns),
        complete,
    })
}

/// Which rows a bindings query returns. Applied before any socket is asked,
/// so a realm ruled out costs no `wezterm cli list`. `incarnation_id` is set
/// by the socket-scoped query, which returns one server's rows, and
/// `pane_ids` by one that asks for some of that server's panes.
#[derive(Clone, Debug, Default)]
pub struct BindingFilter {
    pub realm_id: Option<String>,
    pub incarnation_id: Option<String>,
    pub pane_ids: Option<BTreeSet<String>>,
    pub provider: Option<String>,
}

impl BindingFilter {
    /// Whether a binding at this pane address can be returned, whatever its
    /// provider.
    fn admits_path(&self, realm_id: &str, incarnation_id: &str, pane_id: &str) -> bool {
        self.realm_id
            .as_deref()
            .is_none_or(|realm| realm == realm_id)
            && self
                .incarnation_id
                .as_deref()
                .is_none_or(|incarnation| incarnation == incarnation_id)
            && self
                .pane_ids
                .as_ref()
                .is_none_or(|panes| panes.contains(pane_id))
    }

    fn admits_provider(&self, binding: &Value) -> bool {
        self.provider
            .as_deref()
            .is_none_or(|provider| binding["provider"].as_str() == Some(provider))
    }
}

/// Provider sessions, each as (provider, provider session id).
type Sessions = BTreeSet<(String, String)>;

/// The rows `files` make under `filter`. A socket-scoped query also looks
/// outside those files for bindings that share an admitted row's session.
fn assemble_bindings(
    root: &Path,
    mut files: Vec<PathBuf>,
    filter: &BindingFilter,
    panes: Option<&dyn PaneLister>,
    processes: Option<&dyn ProcessProbe>,
    inspector: Option<&dyn ProcessInspector>,
    socket_scoped: bool,
) -> Result<(Vec<BindingRow>, Vec<Diagnostic>, SpawnSpend)> {
    let listings = AssemblyListings::new(panes, processes);
    // A read as this answer reports it: named by the file it is about, and
    // in the socket-scoped answer an I/O failure is said to be one.
    let settle = |read: RecordRead, path: &Path| {
        let read = if socket_scoped && let RecordRead::Unavailable(mut error) = read {
            error.diagnostic.message = "selected state record I/O is unavailable".into();
            Err(error)
        } else {
            read.into_result()
        };
        read.map_err(|error| naming_record(root, path, error))
    };
    // The code of a read beside a binding that failed, whose diagnostic
    // goes with the row.
    let failure = |read: &RecordRead, path: &Path, diagnostics: &mut Vec<Diagnostic>| {
        if read.record().is_some() {
            return None;
        }
        settle(read.clone(), path).err().map(|error| {
            let code = error.diagnostic.code;
            diagnostics.push(error.diagnostic);
            code
        })
    };
    let mut rows = Vec::new();
    let mut diagnostics = Vec::new();
    // Every binding record is read first: its realm and provider decide
    // whether the filter admits it, before any socket is asked.
    let mut read = Vec::new();
    struct Candidate {
        path: PathBuf,
        address: PaneAddress,
        binding: Value,
        admitted: bool,
    }
    let read_all = |files: Vec<PathBuf>,
                    candidates: &mut Vec<Candidate>,
                    diagnostics: &mut Vec<Diagnostic>,
                    rivals: bool| {
        for path in files {
            let Ok(identity) = RecordIdentity::from_state_path(root, &path, "binding") else {
                if !rivals {
                    let mut item = Diagnostic::new(
                        DiagnosticCode::RecordInvalid,
                        "binding path has the wrong shape",
                    );
                    name_path(&mut item, root, &path);
                    diagnostics.push(item);
                }
                continue;
            };
            let Some(address) = identity.address() else {
                continue;
            };
            let ruled_out =
                !filter.admits_path(&address.realm_id, &address.incarnation_id, &address.pane_id);
            if rivals && !ruled_out {
                continue;
            }
            match settle(read_record_typed(&path, Some("binding"), &identity), &path) {
                // The read checked that the record's address agrees with its path.
                Ok(Some(binding)) => candidates.push(Candidate {
                    path,
                    address: address.clone(),
                    admitted: !ruled_out && filter.admits_provider(&binding),
                    binding,
                }),
                Ok(None) => {}
                // A realm or server the filter rules out is outside the answer,
                // including records that could not be read there.
                Err(_) if ruled_out => {}
                Err(error) => diagnostics.push(error.diagnostic),
            }
        }
    };
    files.sort();
    read_all(files, &mut read, &mut diagnostics, false);
    // A row outside the filter is still assessed when it shares a provider
    // session with an admitted row. Look for those rivals across servers when
    // the first walk covered only the selected socket or panes.
    let sessions: Sessions = read
        .iter()
        .filter(|candidate| candidate.admitted)
        .map(|candidate| session_key(&candidate.binding))
        .collect();
    if socket_scoped {
        let mut elsewhere = session_candidates(root, &sessions, &mut Vec::new());
        elsewhere.sort();
        elsewhere.dedup();
        // The first walk provided candidates in path order.
        elsewhere.retain(|path| {
            read.binary_search_by(|candidate| candidate.path.cmp(path))
                .is_err()
        });
        read_all(elsewhere, &mut read, &mut diagnostics, true);
    }
    read.retain(|candidate| {
        candidate.admitted || sessions.contains(&session_key(&candidate.binding))
    });
    if socket_scoped {
        read.sort_by(|left, right| left.path.cmp(&right.path));
    }
    listings.list_together(
        root,
        read.iter()
            .map(|candidate| {
                (
                    candidate.address.realm_id.clone(),
                    candidate.address.incarnation_id.clone(),
                )
            })
            .collect(),
    );
    let mut admitted_rows = Vec::new();
    let mut kept_histories = Vec::new();
    let mut ignored = Vec::new();
    let mut presence_cache: BTreeMap<PaneAddress, (PanePresence, bool)> = BTreeMap::new();
    let mut claim_cache: BTreeMap<PaneAddress, RecordRead> = BTreeMap::new();
    for Candidate {
        address,
        binding,
        admitted,
        ..
    } in read
    {
        let diagnostics = if admitted {
            &mut diagnostics
        } else {
            &mut ignored
        };
        let Some(launch_id) = string(&binding, "launch_id") else {
            continue;
        };
        let Some(binding_id) = string(&binding, "binding_id") else {
            continue;
        };
        // Every binding of a pane shares its claim, which is read, and
        // reported, once.
        let claim_identity = RecordIdentity::pane(&address);
        let claim_path = claim_identity.path(root, "claim")?;
        let (claim, first_claim) = match claim_cache.entry(address.clone()) {
            Entry::Vacant(slot) => (
                slot.insert(read_record_typed(
                    &claim_path,
                    Some("claim"),
                    &claim_identity,
                ))
                .clone(),
                true,
            ),
            Entry::Occupied(slot) => (slot.get().clone(), false),
        };
        let state = BindingState::beside_claim(
            claim,
            &FileRecords,
            root,
            &address,
            &launch_id,
            &binding_id,
        );
        let end_failed = failure(
            &state.end,
            &RecordIdentity::binding(&address, &launch_id, &binding_id)
                .path(root, "binding_end")?,
            diagnostics,
        );
        let pointer_failed = failure(
            &state.pointer,
            &RecordIdentity::launch(&address, &launch_id).path(root, "current_binding")?,
            diagnostics,
        );
        let mut reported_before = Vec::new();
        let claim_failed = failure(
            &state.claim,
            &claim_path,
            if first_claim {
                diagnostics
            } else {
                &mut reported_before
            },
        );
        let current = state.current(&launch_id, &binding_id);
        let ended = state.ended(&binding);
        let (presence, kept_history) = if let Some(cached) = presence_cache.get(&address) {
            *cached
        } else {
            let before_presence = diagnostics.len();
            let observed = listings.reader_presence(root, &address, diagnostics);
            if socket_scoped
                && observed.0 == PanePresence::Unavailable
                && diagnostics.len() == before_presence
            {
                diagnostics.push(Diagnostic::new(
                    DiagnosticCode::ProbeUnavailable,
                    "selected binding presence is unavailable",
                ));
            }
            // One socket failure is reported once per pane it leaves unknown;
            // the address says which.
            name_address(&mut diagnostics[before_presence..], &address);
            presence_cache.insert(address.clone(), observed);
            observed
        };
        let health = binding_health([None, end_failed, claim_failed, pointer_failed], false);
        rows.push(BindingRow::of(
            &binding,
            address,
            launch_id,
            binding_id,
            RowFacts {
                ended,
                current,
                presence,
                health,
            },
        ));
        admitted_rows.push(admitted);
        kept_histories.push(kept_history);
    }
    let mut duplicates: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        if !competes(
            row.binding_phase == "ended",
            kept_histories[index],
            row.pane_presence,
        ) {
            continue;
        }
        duplicates
            .entry((row.provider.clone(), row.provider_session_id.clone()))
            .or_default()
            .push(index);
    }
    let addresses_of = |rows: &[BindingRow], indices: &[usize]| -> BTreeSet<PaneAddress> {
        indices
            .iter()
            .map(|index| rows[*index].address.clone())
            .collect()
    };
    for indices in duplicates.values_mut() {
        let mut addresses = addresses_of(&rows, indices);
        // Host records are read only where a conflict would otherwise be
        // declared. A row whose agent is proven gone holds the session no
        // longer: it leaves the group and reads unconfirmed, as `inspect`
        // says of it.
        if addresses.len() > 1 {
            indices.retain(|&index| {
                let row = &rows[index];
                let binding =
                    RecordIdentity::binding(&row.address, &row.launch_id, &row.binding_id);
                let stopped = host_proven_gone(root, &binding, inspector);
                if stopped {
                    rows[index].reader_confidence = ReaderConfidence::Unconfirmed;
                }
                !stopped
            });
            addresses = addresses_of(&rows, indices);
        }
        if addresses.len() > 1 {
            for index in indices.iter() {
                rows[*index].binding_health = BindingHealth::Conflicted;
            }
            // Rows outside the filter that conflict only with each other are
            // not part of this answer.
            if !indices.iter().any(|index| admitted_rows[*index]) {
                continue;
            }
            let first = &rows[indices[0]];
            diagnostics.push(
                Diagnostic::new(
                    DiagnosticCode::BindingConflict,
                    "provider session is bound to multiple pane addresses",
                )
                .with("provider", first.provider.as_str())
                .with("provider_session_id", first.provider_session_id.as_str())
                .with("addresses", serde_json::json!(addresses)),
            );
        }
    }
    let mut admitted_rows = admitted_rows.into_iter();
    rows.retain(|_| admitted_rows.next().unwrap_or(false));
    rows.sort_by(|left, right| {
        (&left.address, &left.launch_id, &left.binding_id).cmp(&(
            &right.address,
            &right.launch_id,
            &right.binding_id,
        ))
    });
    Ok((rows, diagnostics, listings.spent()))
}

/// The exact GUI socket incarnation that supplies a publication's window IDs.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabSource {
    socket_path: String,
    realm_id: String,
    incarnation_id: String,
}

pub fn read_tab_source(socket: &str) -> Result<TabSource> {
    validate_socket_selector(socket)?;
    let (realm_id, incarnation_id, metadata) = socket_identity(socket)?;
    Ok(TabSource {
        socket_path: metadata.socket_path,
        realm_id,
        incarnation_id,
    })
}

/// The tab order one GUI window's tab bar drew, as the bar published it.
///
/// This is not a v2 record. It names no pane address, carries no launch fence and no
/// TTL, and nothing acts on it, so it carries its own `schema` rather than the
/// manifest's record schema. `published_at_ms` says when the bar last drew
/// something different; nothing refreshes it while the bar is idle.
#[derive(Clone, Debug, Serialize)]
pub struct TabPublication {
    pub window_id: u64,
    pub published_at_ms: u64,
    pub tabs: Vec<PublishedTab>,
    pub source: Option<TabSource>,
    #[serde(skip)]
    pub(crate) relative_path: PathBuf,
    /// The file as it stood before it was read, so a deletion decided from
    /// these contents can refuse a file that has since been replaced.
    #[serde(skip)]
    pub(crate) stamp: Option<FileStamp>,
}

/// Enough of a regular file's metadata to tell that it was replaced or
/// rewritten: a rename changes the inode, an in-place write the size or mtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileStamp {
    dev: u64,
    ino: u64,
    nlink: u64,
    size: u64,
    mtime: i128,
}

impl FileStamp {
    pub(crate) fn of(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            nlink: metadata.nlink(),
            size: metadata.size(),
            mtime: i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
        }
    }

    /// The stamp of the regular file at `path`, or None when nothing, or
    /// something other than a regular file, is there now.
    pub(crate) fn regular_file(path: &Path) -> std::io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => Ok(Some(Self::of(&metadata))),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CheckedTabPublication {
    #[serde(flatten)]
    pub publication: TabPublication,
    pub window_check: WindowCheck,
}

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WindowCheck {
    Present {
        checked_at_ms: u64,
    },
    NotListed {
        checked_at_ms: u64,
    },
    Unavailable {
        checked_at_ms: u64,
        reason: WindowCheckReason,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WindowCheckReason {
    SourceUnrecorded,
    SourceChanged,
    SocketGone,
    ProbeUnavailable,
    InventoryInvalid,
}

fn observe_tab_source(
    source: &TabSource,
    lister: &dyn GuiWindowLister,
) -> std::result::Result<BTreeSet<u64>, WindowCheckReason> {
    // The same reading of the socket as a pane's reader makes of its realm's.
    let matches = || match read_tab_source(&source.socket_path) {
        Ok(current) if current == *source => Ok(()),
        Ok(_) => Err(WindowCheckReason::SourceChanged),
        Err(_) => match recorded_server(
            &source.socket_path,
            &source.realm_id,
            &source.incarnation_id,
        ) {
            RecordedServer::Replaced(SocketChange::Gone) => Err(WindowCheckReason::SocketGone),
            RecordedServer::Replaced(SocketChange::IdentityChanged) => {
                Err(WindowCheckReason::SourceChanged)
            }
            RecordedServer::Current | RecordedServer::Unreadable(_) => {
                Err(WindowCheckReason::ProbeUnavailable)
            }
        },
    };
    matches()?;
    let inventory = lister.list_windows(&source.socket_path);
    matches()?;
    // A GUI whose own process is gone has exited, as a pane's reader finds
    // it, whether or not it left its socket file behind. A refusal alone
    // shows nothing gone, and is an inventory that did not answer.
    if inventory.is_err() && crate::wezterm::gui_process_exited(&source.socket_path) {
        return Err(WindowCheckReason::SocketGone);
    }
    inventory.map_err(|error| {
        if error.diagnostic.code == DiagnosticCode::RecordInvalid {
            WindowCheckReason::InventoryInvalid
        } else {
            WindowCheckReason::ProbeUnavailable
        }
    })
}

/// Check each publication in the namespace that produced its window ID.
/// A complete read can include unavailable checks; those are facts about one source.
pub fn read_checked_tab_publications(
    root: &Path,
    lister: &dyn GuiWindowLister,
    clock: &dyn Clock,
) -> Result<(Vec<CheckedTabPublication>, Vec<Diagnostic>)> {
    let (publications, diagnostics) = read_tab_publications(root)?;
    let mut inventories = BTreeMap::new();
    let mut checked = Vec::new();
    for publication in publications {
        let key = publication.source.clone();
        if !inventories.contains_key(&key) {
            let inventory = key
                .as_ref()
                .map_or(Err(WindowCheckReason::SourceUnrecorded), |source| {
                    observe_tab_source(source, lister)
                });
            let checked_at_ms = clock
                .unix_ns20()?
                .parse::<u128>()
                .ok()
                .and_then(|ns| u64::try_from(ns / 1_000_000).ok())
                .ok_or_else(|| {
                    AttentionError::new(DiagnosticCode::ClockSkew, "window check time is invalid")
                })?;
            inventories.insert(key.clone(), (inventory, checked_at_ms));
        }
        let (inventory, checked_at_ms) = &inventories[&key];
        let checked_at_ms = *checked_at_ms;
        let window_check = match inventory {
            Ok(windows) if windows.contains(&publication.window_id) => {
                WindowCheck::Present { checked_at_ms }
            }
            Ok(_) => WindowCheck::NotListed { checked_at_ms },
            Err(reason) => WindowCheck::Unavailable {
                checked_at_ms,
                reason: *reason,
            },
        };
        checked.push(CheckedTabPublication {
            publication,
            window_check,
        });
    }
    Ok((checked, diagnostics))
}

/// One drawn tab: the number the bar printed, the text it drew, and the ids the
/// plugin already uses for the tab's panes, including panes a zoom hides. An
/// unclaimed pane is its canonical decimal pane id; a claimed pane is
/// `v2:<realm_id>:<incarnation_id>:<pane_id>`. Both are already translated out
/// of the window's local numbering.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedTab {
    pub number: u64,
    pub text: String,
    pub marker_ids: Vec<String>,
}

const TAB_PUBLICATION_SCHEMA: u64 = 2;

/// Read every tab order published under `<root>/tabs`.
///
/// A file that cannot be read or does not hold a tab publication is diagnosed
/// and skipped. The other windows drew independently of it, and withholding
/// them would answer a different question than the one asked.
pub fn read_tab_publications(root: &Path) -> Result<(Vec<TabPublication>, Vec<Diagnostic>)> {
    let limits = &crate::protocol::manifest()?.limits;
    let mut windows: Vec<TabPublication> = Vec::new();
    let mut diagnostics = Vec::new();
    let directory = root.join("tabs");
    // `read_dir` follows a symlink, and sweep deletes by the paths read here,
    // so a linked directory would aim the collection outside the state root.
    if fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(AttentionError::invalid_record(
            "tab publication directory is a symlink",
        ));
    }
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((windows, diagnostics));
        }
        Err(_) => {
            return Err(AttentionError::probe_unavailable(
                "tab publication directory could not be enumerated",
            ));
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::ProbeUnavailable,
                "tab publication entry is unavailable",
            ));
            continue;
        };
        let path = entry.path();
        let before = diagnostics.len();
        read_tab_publication(&path, &entry, limits, &mut windows, &mut diagnostics);
        for item in &mut diagnostics[before..] {
            name_path(item, root, &path);
        }
    }
    windows.sort_by(|a, b| {
        a.window_id
            .cmp(&b.window_id)
            .then_with(|| a.source.cmp(&b.source))
    });
    Ok((windows, diagnostics))
}

/// One entry of `tabs/`: a publication, a diagnostic, or nothing for a file
/// that is not a tab order.
fn read_tab_publication(
    path: &Path,
    entry: &fs::DirEntry,
    limits: &crate::protocol::Limits,
    windows: &mut Vec<TabPublication>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if path.extension().and_then(|value| value.to_str()) != Some("json") {
        return;
    }
    match entry.file_type() {
        Ok(kind) if kind.is_symlink() => {
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::RecordInvalid,
                "tab publication is a symlink",
            ));
            return;
        }
        Ok(kind) if !kind.is_file() => return,
        Ok(_) => {}
        Err(_) => {
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::ProbeUnavailable,
                "tab publication entry type is unavailable",
            ));
            return;
        }
    }
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let (incarnation, id) = match stem.split_once('-') {
        Some((incarnation, id)) if hex64_text(incarnation) => (Some(incarnation), id),
        None => (None, stem),
        _ => (None, ""),
    };
    let window_id = canonical_decimal_text(id, limits.canonical_decimal_max_digits)
        .then(|| id.parse::<u64>().ok())
        .flatten();
    let Some(window_id) = window_id else {
        diagnostics.push(Diagnostic::new(
            DiagnosticCode::RecordInvalid,
            "tab publication is not named by a window ID",
        ));
        return;
    };
    let stamp = FileStamp::regular_file(path).ok().flatten();
    match read_record_typed(path, None, &RecordIdentity::unscoped()) {
        RecordRead::Present(value) => {
            match tab_publication(&value, window_id, incarnation, limits) {
                Ok(mut window) => {
                    window.relative_path = Path::new("tabs").join(format!("{stem}.json"));
                    window.stamp = stamp;
                    windows.push(window);
                }
                Err(error) => diagnostics.push(error.diagnostic),
            }
        }
        // Published and removed between the listing and the read. The window
        // it described is gone or is about to publish again.
        RecordRead::Missing => {}
        RecordRead::Unavailable(error)
        | RecordRead::Invalid(error)
        | RecordRead::Unsupported(error) => diagnostics.push(error.diagnostic),
    }
}

/// A `marker_ids` entry as the tab bar publishes it: an unclaimed pane's decimal id, or the
/// v2 cache key `address_cache_key` builds after a poll has identified the pane.
fn published_marker_id(text: &str, pane_id_max_digits: usize) -> bool {
    canonical_decimal_text(text, pane_id_max_digits) || marker_address(text).is_some()
}

/// A tab publication as the bar writes it, before its values are checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationFile {
    schema: u64,
    window_id: u64,
    published_at_ms: u64,
    tabs: Vec<PublishedTab>,
    source: Option<TabSource>,
}

fn tab_publication(
    value: &Value,
    window_id: u64,
    incarnation: Option<&str>,
    limits: &crate::protocol::Limits,
) -> Result<TabPublication> {
    let invalid = || AttentionError::invalid_record("tab publication is invalid");
    // Any later schema is refused as one, whatever else it holds.
    let schema = value
        .get("schema")
        .and_then(Value::as_u64)
        .ok_or_else(invalid)?;
    if schema > TAB_PUBLICATION_SCHEMA {
        return Err(AttentionError::new(
            DiagnosticCode::FutureSchema,
            "tab publication schema is unsupported",
        ));
    }
    let file: PublicationFile = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    // A file that names a window other than the one it is filed under
    // describes neither of them.
    if !matches!(file.schema, 1 | 2) || file.window_id != window_id {
        return Err(invalid());
    }
    let source = match (file.schema, file.source) {
        (2, Some(source))
            if Path::new(&source.socket_path).is_absolute()
                && !source.socket_path.contains('\0')
                && hex64_text(&source.realm_id)
                && hex64_text(&source.incarnation_id)
                && crate::protocol::sha256_hex(source.socket_path.as_bytes())
                    == source.realm_id
                && incarnation == Some(source.incarnation_id.as_str()) =>
        {
            Some(source)
        }
        // A schema 1 file names no source, not even a null one.
        (1, None) if incarnation.is_none() && value.get("source").is_none() => None,
        _ => return Err(invalid()),
    };
    // C1 controls count too: U+009B alone starts an escape sequence in a
    // terminal that draws this text back.
    let drawable = |text: &str| {
        text.len() <= limits.safe_label_max_bytes && !text.chars().any(char::is_control)
    };
    if !file.tabs.iter().all(|tab| {
        tab.number > 0
            && drawable(&tab.text)
            && tab
                .marker_ids
                .iter()
                .all(|id| published_marker_id(id, limits.pane_id_max_digits))
    }) {
        return Err(invalid());
    }
    Ok(TabPublication {
        window_id,
        published_at_ms: file.published_at_ms,
        tabs: file.tabs,
        source,
        relative_path: PathBuf::new(),
        stamp: None,
    })
}

#[cfg(test)]
mod published_marker_id_tests {
    use super::published_marker_id;

    const V2: &str = concat!(
        "v2:",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ":",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ":16"
    );

    #[test]
    fn accepts_the_two_forms_the_plugin_writes() {
        assert!(published_marker_id("0", 20));
        assert!(published_marker_id("16", 20));
        assert!(published_marker_id(V2, 20));
    }

    #[test]
    fn refuses_a_key_the_plugin_would_not_write() {
        assert!(!published_marker_id("", 20));
        assert!(!published_marker_id("016", 20));
        assert!(!published_marker_id("not-an-id", 20));
        assert!(!published_marker_id("v2:short:short:16", 20));
        assert!(!published_marker_id(
            "V2:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:16",
            20
        ));
        assert!(!published_marker_id(
            "v2:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:16",
            20
        ));
        assert!(!published_marker_id(&format!("{V2}x"), 20));
        assert!(!published_marker_id(
            "v2:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:016",
            20
        ));
    }
}

#[cfg(test)]
mod socket_selector_tests {
    use super::validate_socket_selector;

    /// A socket path is echoed back in answers and diagnostics, so a C1
    /// control in it is refused like any C0 one.
    #[test]
    fn refuses_a_socket_path_with_any_control_character() {
        assert!(validate_socket_selector("/tmp/mux.sock").is_ok());
        for socket in [
            "/tmp/a\u{1b}b",
            "/tmp/a\u{7f}b",
            "/tmp/a\u{85}b",
            "/tmp/a\u{9b}b",
        ] {
            assert!(validate_socket_selector(socket).is_err(), "{socket:?}");
        }
    }
}
