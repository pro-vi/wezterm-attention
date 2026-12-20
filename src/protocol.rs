use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const EMBEDDED_MANIFEST: &str = include_str!("../protocol/v2.json");

/// Declares [`DiagnosticCode`] from one list, so its variants, their published
/// spellings and [`DiagnosticCode::ALL`] cannot disagree. Rust cannot list an
/// enum's variants on its own, and the manifest test needs that list.
macro_rules! diagnostic_codes {
    ($($variant:ident => $spelling:literal),+ $(,)?) => {
        /// Every code a diagnostic can carry. The manifest's
        /// `enums.diagnostic_codes` must declare each one. To consumers the set
        /// is open: the consumer guide's Compatibility section lets a release
        /// add a code.
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
        pub enum DiagnosticCode {
            $($variant),+
        }

        impl DiagnosticCode {
            pub const ALL: &[Self] = &[$(Self::$variant),+];

            /// The published spelling. Serialization goes through this too.
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $spelling),+
                }
            }
        }
    };
}

diagnostic_codes! {
    IdentityUnpublished => "identity_unpublished",
    ClaimStale => "claim_stale",
    UnsafeTty => "unsafe_tty",
    RealmUnavailable => "realm_unavailable",
    IncarnationChanged => "incarnation_changed",
    SocketGone => "socket_gone",
    SocketRefused => "socket_refused",
    RecordInvalid => "record_invalid",
    FutureSchema => "future_schema",
    BindingConflict => "binding_conflict",
    ProbeUnavailable => "probe_unavailable",
    ClockSkew => "clock_skew",
    IntegrationVersionMismatch => "integration_version_mismatch",
    StatePermissions => "state_permissions",
    BadUsage => "bad_usage",
    SelfClaimParentUnverified => "self_claim_parent_unverified",
    SessionDetached => "session_detached",
    ChildActiveAfterParentClear => "child_active_after_parent_clear",
    OutsidePane => "outside_pane",
    StateRootMissing => "state_root_missing",
    TranscriptReplaced => "transcript_replaced",
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for DiagnosticCode {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    pub message: String,
    pub context: BTreeMap<String, Value>,
    /// The command that helps with this diagnostic in particular, when there
    /// is one: a usage error names its command's `--help`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttentionError {
    pub diagnostic: Diagnostic,
    pub exit_code: i32,
}

impl Diagnostic {
    /// A diagnostic with nothing in its context and no help.
    pub fn new(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            context: BTreeMap::new(),
            help: None,
        }
    }

    /// This diagnostic with `value` under `field` in its context.
    pub fn with(mut self, field: &str, value: impl Into<Value>) -> Self {
        self.set(field, value);
        self
    }

    /// Put `value` under `field` in this diagnostic's context.
    pub fn set(&mut self, field: &str, value: impl Into<Value>) {
        self.context.insert(field.to_owned(), value.into());
    }
}

impl AttentionError {
    pub fn new(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self {
            diagnostic: Diagnostic::new(code, message),
            exit_code: 3,
        }
    }

    pub(crate) fn invalid_record(message: impl Into<String>) -> Self {
        Self::new(DiagnosticCode::RecordInvalid, message)
    }

    pub(crate) fn state_permissions(message: impl Into<String>) -> Self {
        Self::new(DiagnosticCode::StatePermissions, message)
    }

    pub(crate) fn probe_unavailable(message: impl Into<String>) -> Self {
        Self::new(DiagnosticCode::ProbeUnavailable, message)
    }

    pub fn usage(message: impl Into<String>) -> Self {
        let mut error = Self::new(DiagnosticCode::BadUsage, message);
        error.exit_code = 2;
        error
    }

    pub fn record_json(error: serde_json::Error) -> Self {
        Self::invalid_record(format!("JSON is invalid: {error}"))
    }
}

impl fmt::Display for AttentionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}: {}",
            self.diagnostic.code, self.diagnostic.message
        )
    }
}

impl std::error::Error for AttentionError {}

pub type Result<T> = std::result::Result<T, AttentionError>;
/// A closed set of values the contract names, serialized in snake_case.
///
/// Lives here rather than beside the observation model because `parse_manifest`
/// validates the manifest against some of these, and a validator that has to
/// reach up into the model it validates is not a foundation.
macro_rules! vocabulary {
    ($name:ident { $($variant:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }
    };
}
pub(crate) use vocabulary;

vocabulary!(ToolClass {
    Generic,
    Question,
    Permission
});
vocabulary!(QuestionMode {
    Blocking,
    Nonblocking
});

/// The agents Attention supports. `parse_manifest` checks this against the
/// manifest's own `enums.providers`, so a manifest cannot declare a provider
/// this binary does not implement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Provider {
    Claude,
    Codex,
    Pi,
    Agy,
}

impl Provider {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Agy => "agy",
        }
    }

    pub const fn supports_quiet_notes(self) -> bool {
        matches!(self, Self::Claude | Self::Codex | Self::Agy)
    }
}

/// Serialized through `as_str` and read through `parse`, so the spellings
/// have one definition each way rather than another in a derive attribute.
impl Serialize for Provider {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Provider {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::parse(&name)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown provider {name:?}")))
    }
}

/// Whether a provider's native hook is one Attention asks to be registered.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum HookRegistration {
    Register,
    Ignored,
}

/// One native hook the manifest declares for a provider.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeHookDeclaration {
    pub native_event: String,
    pub registration: HookRegistration,
}

/// What a hook event did to the state it was given.
///
/// Consumers switch on these values. The set is open to them: the consumer
/// guide's Compatibility section lets a release add one. It is an enum
/// because the writer names it at roughly eighty sites, and a misspelling
/// there used to be a silently valid string that no consumer would ever match.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    Applied,
    Confirmed,
    Replaced,
    Skipped,
    /// An identical activity with a time limit, sent again while it is still
    /// shown: the stored event stays, and its write time moves to this write,
    /// which starts the limit again.
    Renewed,
    Ignored,
    Conflict,
    Partial,
}

impl Disposition {
    /// The published spelling. Serialization goes through this too, so the wire
    /// vocabulary has one definition rather than one per derive attribute.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Confirmed => "confirmed",
            Self::Replaced => "replaced",
            Self::Skipped => "skipped",
            Self::Renewed => "renewed",
            Self::Ignored => "ignored",
            Self::Conflict => "conflict",
            Self::Partial => "partial",
        }
    }
}

impl fmt::Display for Disposition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for Disposition {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Compare against the published spelling, so a test can assert the wire value
/// it actually cares about without naming the Rust variant.
impl PartialEq<&str> for Disposition {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<Disposition> for &str {
    fn eq(&self, other: &Disposition) -> bool {
        *self == other.as_str()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub manifest_schema: u64,
    pub wire_version: u64,
    pub record_schema: u64,
    pub writer_version: String,
    pub tool_classification: BTreeMap<String, BTreeMap<String, ToolClassification>>,
    pub native_hooks: BTreeMap<String, BTreeMap<String, NativeHookDeclaration>>,
    pub digests: DigestRecipes,
    pub limits: Limits,
    pub enums: Enums,
    pub wire: ShapeSpec,
    pub records: BTreeMap<String, ShapeSpec>,
    pub lifecycle_shapes: BTreeMap<String, ShapeSpec>,
    pub lifecycle_variants: BTreeMap<String, ShapeSpec>,
    pub lifecycle_enums: BTreeMap<String, BTreeSet<String>>,
    pub lifecycle_sources: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    pub turn_end_sources: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolClassification {
    pub tool_class: ToolClass,
    pub question_mode: Option<QuestionMode>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DigestRecipes {
    pub algorithm: String,
    pub encoding: String,
    pub agent_key_input: String,
    pub owner_key_input: String,
    pub realm_id_input: String,
    pub incarnation_id_input: String,
    pub tty_fingerprint_input: String,
    pub binding_id_input: String,
    pub session_key_input: String,
    pub session_entry_key_input: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub pane_id_max_digits: usize,
    pub canonical_decimal_max_digits: usize,
    pub safe_label_max_bytes: usize,
    pub path_max_bytes: usize,
    pub model_max_bytes: usize,
    pub writer_version_max_bytes: usize,
    pub ttl_ms_max: u64,
    pub frame_max: u64,
    pub subagent_ttl_ms: u64,
    pub max_json_bytes: usize,
    pub lifecycle_max_json_bytes: usize,
    pub lifecycle_max_depth: usize,
    pub lifecycle_pool_max_count: usize,
    pub lifecycle_pool_max_bytes: usize,
    pub lifecycle_envelope_max_bytes: usize,
    pub lifecycle_observation_max_bytes: usize,
    pub lifecycle_native_observation_max_bytes: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enums {
    pub activity_types: BTreeSet<String>,
    pub binding_health: BTreeSet<String>,
    pub binding_phase: BTreeSet<String>,
    pub child_presence_events: BTreeSet<String>,
    pub child_presence_statuses: BTreeSet<String>,
    pub diagnostic_codes: BTreeSet<String>,
    pub end_reasons: BTreeSet<String>,
    pub pane_presence: BTreeSet<String>,
    pub providers: BTreeSet<String>,
    pub reader_confidence: BTreeSet<String>,
    pub subagent_providers: BTreeSet<String>,
    pub subagent_statuses: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShapeSpec {
    pub required: BTreeSet<String>,
    pub optional: BTreeSet<String>,
    pub types: BTreeMap<String, FieldType>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    HoldNotes,
    HoldNote,
    HoldCheckArray,
    HoldCheckStage,
    HoldCheckBypass,
    TurnEndStatus,
    UnsignedInteger,
    ExitCode,
    TurnEnd,
    LifecyclePools,
    ObservationPool,
    ObservationArray,
    LifecycleActor,
    NativeCorrelation,
    ToolClass,
    QuestionMode,
    ResultSurface,
    AttemptOutcome,
    ElicitationMode,
    SelectionAction,
    NoticeSubtype,
    PolicyScope,
    InputSource,
    ErrorCategory,
    CompactionTrigger,
    RecordKind,
    RecordSchema,
    WireVersion,
    DecimalNs20,
    MonotonicNs20,
    UnixNs20,
    Hex64,
    Uuid,
    CanonicalDecimal,
    PaneAddress,
    ActivityTarget,
    AbsolutePath,
    SafeLabel,
    Model,
    WriterVersion,
    Boolean,
    NonnegativeInteger,
    PositiveInteger,
    SubagentTtlMs,
    Provider,
    SubagentProvider,
    SubagentStatus,
    ActivityType,
    EndReason,
    ChildPresenceEntries,
    ChildParentClear,
    ChildLifetimeEnd,
    ChildAgentIds,
    ChildPresenceEvent,
    ChildPresenceStatus,
    PromptReference,
    PromptAnswers,
    UnseenStop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Valid,
    FutureSchema,
    RecordInvalid,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::FutureSchema => "future_schema",
            Self::RecordInvalid => "record_invalid",
        }
    }
}

static MANIFEST: OnceLock<std::result::Result<Manifest, String>> = OnceLock::new();

pub fn parse_manifest(source: &str) -> Result<Manifest> {
    let parsed: Manifest = serde_json::from_str(source).map_err(|error| {
        AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            format!("manifest is invalid: {error}"),
        )
    })?;
    if parsed.manifest_schema != 2 {
        return Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "manifest schema is unsupported",
        ));
    }
    if parsed.native_hooks.keys().cloned().collect::<BTreeSet<_>>() != parsed.enums.providers
        || parsed.native_hooks.iter().any(|(provider, hooks)| {
            Provider::parse(provider).is_none()
                || hooks.is_empty()
                || hooks.iter().any(|(name, declaration)| {
                    name.is_empty()
                        || name.len() > parsed.limits.safe_label_max_bytes
                        || !free_of_control(name)
                        || declaration.native_event.is_empty()
                        || declaration.native_event.len() > parsed.limits.safe_label_max_bytes
                        || !free_of_control(&declaration.native_event)
                })
        })
    {
        return Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "manifest native hooks are invalid",
        ));
    }
    // A child presence set decodes its provider as a `Provider`, so a
    // sub-agent provider has to be one of the providers checked above.
    if !parsed
        .enums
        .subagent_providers
        .is_subset(&parsed.enums.providers)
    {
        return Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "manifest subagent providers are invalid",
        ));
    }
    if parsed
        .tool_classification
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>()
        != parsed.enums.providers
        || parsed.tool_classification.values().any(|tools| {
            tools.iter().any(|(name, class)| {
                name.is_empty()
                    || name.len() > parsed.limits.safe_label_max_bytes
                    || !free_of_control(name)
                    || (class.tool_class == ToolClass::Question) != class.question_mode.is_some()
            })
        })
    {
        return Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "manifest tool classification is invalid",
        ));
    }
    let declared = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
    if parsed.enums.child_presence_statuses != declared(&crate::children::CHILD_STATUSES)
        || parsed.enums.child_presence_events != declared(&crate::children::CHILD_EVENTS)
    {
        return Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "manifest child presence vocabulary differs from this binary's",
        ));
    }
    // A reader keeps an observation only when its source is listed for its
    // kind, so a turn end from a source no kind lists could never be stored.
    if parsed.turn_end_sources.iter().any(|(provider, kinds)| {
        kinds.iter().any(|(kind, sources)| {
            !parsed
                .lifecycle_sources
                .get(provider)
                .and_then(|listed| listed.get(kind))
                .is_some_and(|listed| sources.is_subset(listed))
        })
    }) {
        return Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "manifest turn-end source is not a lifecycle source",
        ));
    }
    if parsed.digests.algorithm != "sha256" || parsed.digests.encoding != "lowercase_hex" {
        return Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            "manifest digest algorithm is unsupported",
        ));
    }
    for (name, spec) in std::iter::once(("wire", &parsed.wire))
        .chain(parsed.records.iter().map(|(n, s)| (n.as_str(), s)))
        .chain(parsed.lifecycle_shapes.iter().map(|(n, s)| (n.as_str(), s)))
        .chain(
            parsed
                .lifecycle_variants
                .iter()
                .map(|(n, s)| (n.as_str(), s)),
        )
    {
        let declared: BTreeSet<_> = spec.required.union(&spec.optional).cloned().collect();
        let typed: BTreeSet<_> = spec.types.keys().cloned().collect();
        if declared != typed {
            return Err(AttentionError::new(
                DiagnosticCode::IntegrationVersionMismatch,
                format!("manifest shape {name} has inconsistent fields"),
            ));
        }
    }
    Ok(parsed)
}

pub fn manifest() -> Result<&'static Manifest> {
    match MANIFEST.get_or_init(|| {
        serde_json::from_str::<Manifest>(EMBEDDED_MANIFEST)
            .map_err(|error| format!("manifest is invalid: {error}"))
    }) {
        Ok(value) => Ok(value),
        Err(message) => Err(AttentionError::new(
            DiagnosticCode::IntegrationVersionMismatch,
            message.clone(),
        )),
    }
}

/// Whether text holds no control character: C0 (U+0000-U+001F), DEL and C1
/// (U+0080-U+009F). C1 matters as much as C0 because a terminal reads U+009B
/// as CSI and U+009D as OSC, so a stored C1 byte printed raw can retitle a
/// window, clear the screen or write the clipboard. Every text check in the
/// writer, the plugin and the independent checker uses this one rule.
pub fn free_of_control(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

/// `text` as a terminal may print it: every character [`free_of_control`]
/// refuses becomes `?`, so a message cannot restyle the terminal reading it.
pub fn terminal_safe(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect()
}

fn safe_text(value: &Value, maximum: usize) -> bool {
    value
        .as_str()
        .is_some_and(|text| !text.is_empty() && text.len() <= maximum && free_of_control(text))
}

fn hex64(value: &Value) -> bool {
    value.as_str().is_some_and(hex64_text)
}

/// Whether `text` is 64 lowercase hex digits, the form every digest here takes.
pub fn hex64_text(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Whether `text` is a canonical lowercase hyphenated UUID (`8-4-4-4-12`).
pub fn canonical_uuid_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes.iter().enumerate().all(|(i, byte)| {
            matches!(i, 8 | 13 | 18 | 23) || byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)
        })
}

fn decimal_ns20(value: &Value) -> bool {
    value.as_str().is_some_and(ns20_text)
}

/// Whether `text` is a nanosecond stamp as every record writes one: exactly
/// 20 decimal digits, zero-padded.
pub fn ns20_text(text: &str) -> bool {
    text.len() == 20 && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `nanoseconds` written as the stamp `ns20_text` accepts. Any monotonic
/// reading fits: 20 digits of nanoseconds is over 3,000 years.
pub fn format_ns20(nanoseconds: u128) -> String {
    format!("{nanoseconds:020}")
}

fn canonical_decimal(value: &Value, maximum: usize) -> bool {
    value
        .as_str()
        .is_some_and(|text| canonical_decimal_text(text, maximum))
}

/// Whether `text` is a decimal number of at most `maximum` digits with no
/// sign and no leading zero.
pub fn canonical_decimal_text(text: &str, maximum: usize) -> bool {
    !text.is_empty()
        && text.len() <= maximum
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
}

/// Whether `text` names a process: a canonical decimal other than zero.
pub(crate) fn pid_text(text: &str) -> bool {
    text != "0" && canonical_decimal_text(text, usize::MAX)
}

/// Whether more than `interval_ns` nanoseconds passed from the stamp
/// `written` to the stamp `now`. `None` when `now` is earlier than `written`,
/// as a wall clock that was set back leaves it, or either is not a stamp.
pub(crate) fn elapsed_beyond(now: &str, written: &str, interval_ns: u128) -> Option<bool> {
    let (now, written) = (now.parse::<u128>().ok()?, written.parse::<u128>().ok()?);
    (now >= written).then(|| now > written + interval_ns)
}

fn validate_address(value: &Value, protocol: &Manifest) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.len() == 3
        && object.contains_key("realm_id")
        && object.contains_key("incarnation_id")
        && object.contains_key("pane_id")
        && hex64(&object["realm_id"])
        && hex64(&object["incarnation_id"])
        && canonical_decimal(&object["pane_id"], protocol.limits.pane_id_max_digits)
}

fn validate_target(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    match object.get("kind").and_then(Value::as_str) {
        Some("launch") => object.len() == 1,
        Some("binding") => {
            object.len() == 2 && object.contains_key("binding_id") && hex64(&object["binding_id"])
        }
        _ => false,
    }
}

fn fits_lifecycle_shape(name: &str, value: &Value, protocol: &Manifest) -> bool {
    protocol
        .lifecycle_shapes
        .get(name)
        .is_some_and(|spec| validate_shape(value, spec, protocol, None))
}

fn in_lifecycle_enum(name: &str, value: &Value, protocol: &Manifest) -> bool {
    value.as_str().is_some_and(|text| {
        protocol
            .lifecycle_enums
            .get(name)
            .is_some_and(|values| values.contains(text))
    })
}

fn validate_field(
    field_type: FieldType,
    value: &Value,
    protocol: &Manifest,
    expected_kind: Option<&str>,
) -> bool {
    let limits = &protocol.limits;
    match field_type {
        FieldType::HoldNote => {
            fits_lifecycle_shape("hold_note", value, protocol)
                && crate::hold_check::TurnEndNote::deserialize(value).is_ok_and(|note| note.valid())
        }
        FieldType::HoldNotes => value.as_object().is_some_and(|notes| {
            !notes.is_empty()
                && notes.iter().all(|(name, note)| {
                    name.len() <= limits.safe_label_max_bytes
                        && crate::hold_check::valid_name(name)
                        && validate_field(FieldType::HoldNote, note, protocol, None)
                })
        }),
        FieldType::HoldCheckArray => value.as_array().is_some_and(|checks| {
            checks.iter().all(|check| {
                fits_lifecycle_shape("hold_check_outcome", check, protocol)
                    && crate::hold_check::HoldCheckOutcome::deserialize(check)
                        .is_ok_and(|check| check.valid())
            })
        }),
        FieldType::TurnEnd => {
            fits_lifecycle_shape("turn_end", value, protocol)
                && crate::observations::TurnEnd::deserialize(value).is_ok_and(|end| end.valid())
        }
        FieldType::HoldCheckStage => in_lifecycle_enum("hold_check_stage", value, protocol),
        FieldType::HoldCheckBypass => in_lifecycle_enum("hold_check_bypass", value, protocol),
        FieldType::TurnEndStatus => in_lifecycle_enum("turn_end_status", value, protocol),
        FieldType::UnsignedInteger => value.as_u64().is_some(),
        FieldType::ExitCode => value
            .as_i64()
            .is_some_and(|code| i32::try_from(code).is_ok()),
        FieldType::LifecyclePools => fits_lifecycle_shape("pools", value, protocol),
        FieldType::ObservationPool => fits_lifecycle_shape("pool", value, protocol),
        FieldType::NativeCorrelation => fits_lifecycle_shape("correlation", value, protocol),
        FieldType::LifecycleActor => {
            value
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|kind| {
                    ["lead", "child"].contains(&kind)
                        && protocol
                            .lifecycle_shapes
                            .get(kind)
                            .is_some_and(|spec| validate_shape(value, spec, protocol, Some(kind)))
                })
        }
        FieldType::ObservationArray => value.as_array().is_some_and(|items| {
            items.len() <= protocol.limits.lifecycle_pool_max_count
                && items.iter().all(|item| {
                    item.get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| {
                            protocol.lifecycle_variants.get(kind).is_some_and(|spec| {
                                validate_shape(item, spec, protocol, Some(kind))
                            })
                        })
                })
        }),
        FieldType::ToolClass => in_lifecycle_enum("tool_class", value, protocol),
        FieldType::QuestionMode => in_lifecycle_enum("question_mode", value, protocol),
        FieldType::ResultSurface => in_lifecycle_enum("result_surface", value, protocol),
        FieldType::AttemptOutcome => in_lifecycle_enum("attempt_outcome", value, protocol),
        FieldType::ElicitationMode => in_lifecycle_enum("elicitation_mode", value, protocol),
        FieldType::SelectionAction => in_lifecycle_enum("selection_action", value, protocol),
        FieldType::NoticeSubtype => in_lifecycle_enum("notice_subtype", value, protocol),
        FieldType::PolicyScope => in_lifecycle_enum("policy_scope", value, protocol),
        FieldType::InputSource => in_lifecycle_enum("input_source", value, protocol),
        FieldType::ErrorCategory => in_lifecycle_enum("error_category", value, protocol),
        FieldType::CompactionTrigger => in_lifecycle_enum("compaction_trigger", value, protocol),
        FieldType::RecordKind => value.as_str() == expected_kind,
        FieldType::RecordSchema => value.as_u64() == Some(protocol.record_schema),
        FieldType::WireVersion => value.as_u64() == Some(protocol.wire_version),
        FieldType::DecimalNs20 | FieldType::MonotonicNs20 | FieldType::UnixNs20 => {
            decimal_ns20(value)
        }
        FieldType::Hex64 => hex64(value),
        FieldType::Uuid => value.as_str().is_some_and(canonical_uuid_text),
        FieldType::CanonicalDecimal => {
            canonical_decimal(value, limits.canonical_decimal_max_digits)
        }
        FieldType::PaneAddress => validate_address(value, protocol),
        FieldType::ActivityTarget => validate_target(value),
        FieldType::AbsolutePath => {
            safe_text(value, limits.path_max_bytes)
                && value
                    .as_str()
                    .is_some_and(|text| Path::new(text).is_absolute())
        }
        FieldType::SafeLabel => safe_text(value, limits.safe_label_max_bytes),
        FieldType::Model => safe_text(value, limits.model_max_bytes),
        FieldType::WriterVersion => safe_text(value, limits.writer_version_max_bytes),
        FieldType::Boolean => value.is_boolean(),
        FieldType::NonnegativeInteger => value
            .as_u64()
            .is_some_and(|number| number <= limits.frame_max),
        FieldType::PositiveInteger => value
            .as_u64()
            .is_some_and(|number| number > 0 && number <= limits.ttl_ms_max),
        FieldType::SubagentTtlMs => value.as_u64() == Some(limits.subagent_ttl_ms),
        FieldType::Provider => value
            .as_str()
            .is_some_and(|item| protocol.enums.providers.contains(item)),
        FieldType::SubagentProvider => value
            .as_str()
            .is_some_and(|item| protocol.enums.subagent_providers.contains(item)),
        FieldType::SubagentStatus => value
            .as_str()
            .is_some_and(|item| protocol.enums.subagent_statuses.contains(item)),
        FieldType::ActivityType => value
            .as_str()
            .is_some_and(|item| protocol.enums.activity_types.contains(item)),
        FieldType::EndReason => value
            .as_str()
            .is_some_and(|item| protocol.enums.end_reasons.contains(item)),
        FieldType::ChildPresenceEntries => value.as_array().is_some_and(|items| {
            protocol
                .lifecycle_shapes
                .get("child_presence_entry")
                .is_some_and(|spec| {
                    items
                        .iter()
                        .all(|item| validate_shape(item, spec, protocol, None))
                })
        }),
        FieldType::ChildParentClear => fits_lifecycle_shape("child_parent_clear", value, protocol),
        FieldType::ChildLifetimeEnd => fits_lifecycle_shape("child_lifetime_end", value, protocol),
        FieldType::ChildAgentIds => value.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| safe_text(item, limits.safe_label_max_bytes))
        }),
        FieldType::ChildPresenceEvent => value
            .as_str()
            .is_some_and(|item| protocol.enums.child_presence_events.contains(item)),
        FieldType::ChildPresenceStatus => value
            .as_str()
            .is_some_and(|item| protocol.enums.child_presence_statuses.contains(item)),
        FieldType::PromptReference => fits_lifecycle_shape("prompt_reference", value, protocol),
        FieldType::UnseenStop => fits_lifecycle_shape("unseen_stop", value, protocol),
        FieldType::PromptAnswers => value.as_array().is_some_and(|items| {
            items.len() <= limits.lifecycle_pool_max_count
                && items
                    .iter()
                    .all(|item| fits_lifecycle_shape("prompt_answer", item, protocol))
        }),
    }
}

fn validate_shape(
    value: &Value,
    spec: &ShapeSpec,
    protocol: &Manifest,
    expected_kind: Option<&str>,
) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if !spec.required.iter().all(|field| object.contains_key(field)) {
        return false;
    }
    object.iter().all(|(field, value)| {
        spec.types
            .get(field)
            .is_some_and(|field_type| validate_field(*field_type, value, protocol, expected_kind))
    })
}

pub fn parse_wire_value(value: &Value, protocol: &Manifest) -> Verdict {
    if value
        .get("wire")
        .and_then(Value::as_u64)
        .is_some_and(|version| version > protocol.wire_version)
    {
        return Verdict::FutureSchema;
    }
    if validate_shape(value, &protocol.wire, protocol, None) {
        Verdict::Valid
    } else {
        Verdict::RecordInvalid
    }
}

pub fn parse_record_value(value: &Value, protocol: &Manifest) -> Verdict {
    if value
        .get("schema")
        .and_then(Value::as_u64)
        .is_some_and(|schema| schema > protocol.record_schema)
    {
        return Verdict::FutureSchema;
    }
    let Some(kind) = value.get("kind").and_then(Value::as_str) else {
        return Verdict::RecordInvalid;
    };
    let Some(spec) = protocol.records.get(kind) else {
        return Verdict::RecordInvalid;
    };
    if !validate_shape(value, spec, protocol, Some(kind)) {
        return Verdict::RecordInvalid;
    }
    let digest_matches = match kind {
        // A binding's stop the user has not seen is kept under a turn a
        // quiet check proved an application's, or a prompt's thinking.
        "activity"
            if value.get("unseen_stop").is_some()
                && (value["target"]["kind"] != "binding"
                    || (value["type"] != "thinking"
                        && !value["hold_notes"].as_object().is_some_and(|notes| {
                            notes.values().any(|note| note["quiet"] == true)
                        }))) =>
        {
            false
        }
        "activity" if value.get("hold_notes").is_some() => {
            let quiet = value["hold_notes"]
                .as_object()
                .is_some_and(|notes| notes.values().all(|note| note["quiet"] == true));
            let source = value["source"].as_str().and_then(Provider::parse);
            // Only a Claude turn end takes hold notes; a quiet note goes on a
            // Claude, Codex or Agy turn end, or the thinking of a turn as it started.
            value["target"]["kind"] == "binding"
                && (value["type"] == "stop" || value["type"] == "thinking")
                && source.is_some_and(Provider::supports_quiet_notes)
                && (quiet || (value["type"] == "stop" && source == Some(Provider::Claude)))
        }
        kind if is_lifecycle_snapshot_kind(kind) => {
            crate::observations::LifecycleSnapshot::deserialize(value)
                .is_ok_and(|snapshot| snapshot.validate_semantics().is_ok())
        }
        "child_presence_set" => crate::children::ChildPresenceSet::deserialize(value)
            .is_ok_and(|set| set.validate_semantics().is_ok()),
        "subagent_presence" => value
            .get("agent_id")
            .and_then(Value::as_str)
            .zip(value.get("agent_key").and_then(Value::as_str))
            .is_some_and(|(id, key)| sha256_hex(id.as_bytes()) == key),
        "review" => value
            .get("owner_id")
            .and_then(Value::as_str)
            .zip(value.get("owner_key").and_then(Value::as_str))
            .is_some_and(|(id, key)| sha256_hex(id.as_bytes()) == key),
        // A host record names its process with the same four fields, all
        // required by its shape.
        "claim" | "host" => claim_owner(value).is_ok(),
        _ => true,
    };
    if digest_matches {
        Verdict::Valid
    } else {
        Verdict::RecordInvalid
    }
}

/// The fields of a claim or a host record that name the process owning it. A claim holds all of
/// them or none: one with none is a shell claim, made by a shell for the
/// commands it starts; one with all is self-owned, made by an agent's own hook.
pub const CLAIM_OWNER_FIELDS: [&str; 4] = [
    "owner_pid",
    "owner_started_sec",
    "owner_started_usec",
    "owner_boot_session_id",
];

/// A claim's owner as its owner fields name it: the pid, the start time's
/// seconds and microseconds, and the boot session id.
pub(crate) type ClaimOwnerFields<'a> = (i32, u64, u32, &'a str);

/// The owner a claim's owner fields name: `None` when all are absent, and an
/// error unless all are present with values a process can have, a positive
/// pid and a start time whose microseconds are less than a second.
pub(crate) fn claim_owner(value: &Value) -> std::result::Result<Option<ClaimOwnerFields<'_>>, ()> {
    let [pid, seconds, microseconds, boot] =
        CLAIM_OWNER_FIELDS.map(|field| value.get(field).map(Value::as_str));
    match (pid, seconds, microseconds, boot) {
        (None, None, None, None) => Ok(None),
        (Some(Some(pid)), Some(Some(seconds)), Some(Some(microseconds)), Some(Some(boot))) => {
            let pid = pid.parse::<i32>().ok().filter(|pid| *pid > 0).ok_or(())?;
            let seconds = seconds.parse::<u64>().map_err(|_| ())?;
            let microseconds = microseconds
                .parse::<u32>()
                .ok()
                .filter(|microseconds| *microseconds < 1_000_000)
                .ok_or(())?;
            Ok(Some((pid, seconds, microseconds, boot)))
        }
        _ => Err(()),
    }
}

pub(crate) fn validate_lifecycle_observation(value: &Value) -> Result<()> {
    let protocol = manifest()?;
    let valid = value
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            protocol
                .lifecycle_variants
                .get(kind)
                .is_some_and(|spec| validate_shape(value, spec, protocol, Some(kind)))
        });
    if valid {
        Ok(())
    } else {
        Err(AttentionError::invalid_record("state record is invalid"))
    }
}

pub(crate) fn validate_lifecycle_shape(value: &Value, expected_kind: &str) -> Result<()> {
    let protocol = manifest()?;
    if value
        .get("schema")
        .and_then(Value::as_u64)
        .is_some_and(|schema| schema > protocol.record_schema)
    {
        return Err(AttentionError::new(
            DiagnosticCode::FutureSchema,
            "record schema is unsupported",
        ));
    }
    if value.get("kind").and_then(Value::as_str) != Some(expected_kind)
        || !protocol
            .records
            .get(expected_kind)
            .is_some_and(|spec| validate_shape(value, spec, protocol, Some(expected_kind)))
    {
        return Err(AttentionError::invalid_record("state record is invalid"));
    }
    Ok(())
}

pub fn validate_record(value: &Value, expected_kind: Option<&str>) -> Result<()> {
    let protocol = manifest()?;
    match parse_record_value(value, protocol) {
        Verdict::Valid
            if expected_kind
                .is_none_or(|kind| value.get("kind").and_then(Value::as_str) == Some(kind)) =>
        {
            Ok(())
        }
        Verdict::FutureSchema => Err(AttentionError::new(
            DiagnosticCode::FutureSchema,
            "record schema is unsupported",
        )),
        // A valid record of another kind than the caller asked for is invalid
        // to that caller.
        Verdict::Valid | Verdict::RecordInvalid => {
            Err(AttentionError::invalid_record("state record is invalid"))
        }
    }
}

/// Whether records of `kind` hold lifecycle observations: the lead's snapshot
/// or the one its children write beside it. Both are read under the lifecycle
/// bounds and checked by the same rules, and the children's also holds no lead
/// observation.
pub fn is_lifecycle_snapshot_kind(kind: &str) -> bool {
    matches!(kind, "lifecycle_snapshot" | "child_lifecycle_snapshot")
}

/// Scan containers before recursive JSON decoding. Syntax remains serde's job.
pub fn bounded_lifecycle_json(bytes: &[u8]) -> bool {
    let Ok(protocol) = manifest() else {
        return false;
    };
    if bytes.len() > protocol.limits.lifecycle_max_json_bytes {
        return false;
    }
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for byte in bytes {
        if quoted {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > protocol.limits.lifecycle_max_depth {
                        return false;
                    }
                }
                b'}' | b']' => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
    }
    depth == 0 && !quoted
}

/// Serialize a document for a terminal to show. serde_json escapes C0 and
/// leaves C1 raw, so a C1 character that entered a record through another
/// writer would reach the terminal as a control sequence. JSON structure is
/// ASCII, so every C1 character in the text sits inside a string and its
/// `\u00XX` escape decodes to the same value.
pub fn printable_json<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<String> {
    let text = serde_json::to_string(value)?;
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if ('\u{80}'..='\u{9f}').contains(&character) {
            escaped.push_str(&format!("\\u{:04x}", u32::from(character)));
        } else {
            escaped.push(character);
        }
    }
    Ok(escaped)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod consumer_manifest_tests {
    use super::*;
    use crate::observations::classify_tool;

    #[test]
    fn classifications_keep_exact_names_and_reject_mixed_manifests() {
        assert!(parse_manifest(EMBEDDED_MANIFEST).is_ok());
        assert_eq!(
            classify_tool("claude", "AskUserQuestion"),
            (ToolClass::Question, Some(QuestionMode::Blocking))
        );
        assert_eq!(
            classify_tool("codex", "request_user_input_async"),
            (ToolClass::Question, Some(QuestionMode::Nonblocking))
        );
        assert_eq!(
            classify_tool("codex", "request_permissions"),
            (ToolClass::Permission, None)
        );
        assert_eq!(
            classify_tool("agy", "ask_question"),
            (ToolClass::Question, Some(QuestionMode::Blocking))
        );
        for (provider, name) in [
            ("pi", "AskUserQuestion"),
            ("codex", "request_user_input_async_extra"),
            ("unknown", "request_permissions"),
        ] {
            assert_eq!(classify_tool(provider, name), (ToolClass::Generic, None));
        }
        let baseline: Value = serde_json::from_str(EMBEDDED_MANIFEST).unwrap();
        let mut old = baseline.clone();
        old["manifest_schema"] = Value::from(1);
        assert!(parse_manifest(&old.to_string()).is_err());
        let mut invalid = baseline;
        invalid["tool_classification"]["codex"]["request_permissions"]["question_mode"] =
            Value::from("blocking");
        assert!(parse_manifest(&invalid.to_string()).is_err());
    }

    #[test]
    fn manifest_subagent_providers_must_be_providers() {
        let mut manifest: Value = serde_json::from_str(EMBEDDED_MANIFEST).unwrap();
        manifest["enums"]["subagent_providers"]
            .as_array_mut()
            .unwrap()
            .push(Value::from("gemini"));
        assert!(parse_manifest(&manifest.to_string()).is_err());
    }

    #[test]
    fn manifest_names_refuse_c1_controls() {
        let baseline: Value = serde_json::from_str(EMBEDDED_MANIFEST).unwrap();
        let mut hook = baseline.clone();
        hook["native_hooks"]["claude"]["Stop"]["native_event"] = Value::from("Stop\u{9b}");
        assert!(parse_manifest(&hook.to_string()).is_err());
        let mut tool = baseline;
        let class = tool["tool_classification"]["codex"]["request_permissions"].clone();
        tool["tool_classification"]["codex"]["request\u{85}permissions"] = class;
        assert!(parse_manifest(&tool.to_string()).is_err());
        assert!(free_of_control("caf\u{e9}\u{a0}"));
    }

    #[test]
    fn printable_json_escapes_c1_and_keeps_the_value() {
        let value = serde_json::json!({"cwd": "/tmp/a\u{9b}2J\u{85}b\u{a0}c", "n": 1});
        let text = printable_json(&value).unwrap();
        assert!(!text.chars().any(char::is_control));
        assert!(text.contains("\\u009b2J\\u0085b"));
        assert!(text.contains('\u{a0}'));
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
        let plain = serde_json::json!({"cwd": "/tmp/plain"});
        assert_eq!(printable_json(&plain).unwrap(), plain.to_string());
    }
}
