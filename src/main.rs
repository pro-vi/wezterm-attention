// Cargo.toml's lint table says why the tests are not held to this.
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::print_stderr,
        clippy::print_stdout,
        clippy::undocumented_unsafe_blocks,
        clippy::unwrap_used,
    )
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use wezterm_attention::protocol::{AttentionError, Diagnostic, DiagnosticCode, Disposition};
use wezterm_attention::query::read_bindings_timed;
use wezterm_attention::records::read_bounded;
use wezterm_attention::wezterm::{
    Clock, RuntimePorts, SystemClock, SystemProcessInspector, SystemProcessProbe, SystemTtyWriter,
    WeztermPaneLister,
};

#[derive(Debug, Parser)]
#[command(
    name = "attention",
    // The wrapper runs libexec/attention-rs; without this, usage text names that file.
    bin_name = "attention",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("ATTENTION_BUILD_COMMIT"), ")"),
    about = "Publish and maintain mux-native WezTerm attention state.",
    after_help = "Example: attention bindings --socket /absolute/mux.sock\nQueries (bindings, tabs, inspect, observe, doctor, sweep), checks add, checks remove and hooks describe return JSON by default.\nCheck status and complete before using query results.\nRegistration requirements: attention hooks describe --provider claude"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Callback entrypoints.
    Hooks {
        #[command(subcommand)]
        command: Option<HookCommand>,
    },
    /// List validated binding facts.
    Bindings(BindingsArgs),
    /// List the tab order each GUI window's tab bar published.
    Tabs(TabsArgs),
    /// Describe a GUI socket for the tab publisher without querying or changing it.
    #[command(hide = true)]
    TabSource(TabSourceArgs),
    /// The WezTerm plugin's own writes to one pane's records.
    #[command(hide = true)]
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// Read one exact canonical scope from JSON stdin without changing state.
    Inspect(InspectArgs),
    /// Report one binding's lifecycle events since a cursor, or wait for them.
    Observe(ObserveArgs),
    /// Set current activity or a source-owned review.
    Mark(MarkArgs),
    /// Inspect CLI integration health.
    Doctor(DoctorArgs),
    /// Preview or apply conservative retention work.
    Sweep(SweepArgs),
    /// Add or remove one check in checks.json, which hooks event reads.
    Checks {
        #[command(subcommand)]
        command: ChecksCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ChecksCommand {
    /// Register one check; an equal one already there is left as it is.
    Add(CheckArgs),
    /// Remove the entry equal to the one named; with none, nothing changes.
    Remove(CheckArgs),
}

impl ChecksCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Add(_) => "checks add",
            Self::Remove(_) => "checks remove",
        }
    }

    fn args(&self) -> &CheckArgs {
        let (Self::Add(args) | Self::Remove(args)) = self;
        args
    }
}

#[derive(Clone, Debug, Args)]
#[command(
    after_help = "Example: attention checks add --provider codex --event PreToolUse --kind quiet --name wezpup --time-ms 300 --executable /absolute/executable\nThe file is checks.json in the state root, which hooks event reads on every call: run this with the WEZTERM_ATTENTION_DIR, XDG_STATE_HOME and HOME the panes' hooks have, which choose the root in that order.\nThe file carries no owner, so remove takes the whole entry as add was given it, and a different check under the same name is refused by both; keep your own list of what you added. To change an entry, remove it and add the new one.\nA change after which hooks would run none of the file's checks is refused, and so is any command on a file they would not use now.\nAn entry no checks.json could hold is a usage error, before the file is read.\nresult.changed says whether the file was written; attention doctor lists every entry."
)]
struct CheckArgs {
    /// A provider, such as claude or codex.
    #[arg(long, value_parser = supported_provider)]
    provider: String,
    /// One of that provider's events that `attention hooks describe --provider <provider>` lists with registration "register", such as UserPromptSubmit.
    #[arg(long)]
    event: String,
    /// hold or quiet: the check runs as --hold-check or --quiet-check would on the event's line.
    #[arg(long, value_parser = ["hold", "quiet"])]
    kind: String,
    /// Lowercase letters, digits, _ and -, starting with a letter; one check per name for each provider's event.
    #[arg(long)]
    name: String,
    /// The time the check declares, as NAME:300ms=… does on a hook line.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=wezterm_attention::check_chain::MAX_BUDGET_MS))]
    time_ms: Option<u64>,
    /// The check's absolute executable, without arguments.
    #[arg(long)]
    executable: String,
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum HookCommand {
    /// Describe package-owned native callback registrations; does not configure a machine.
    Describe(DescribeArgs),
    /// Persist and publish the current launch claim.
    Claim(OutputArgs),
    /// Republish one pane or one mux realm.
    Publish(PublishArgs),
    /// Accept one provider callback.
    Event(EventArgs),
    /// Follow a lead turn until it ends, and a Codex turn's successors while
    /// its host and binding last; started by a lead hook.
    #[command(hide = true)]
    FollowTurn(FollowTurnArgs),
}

#[derive(Clone, Debug, Args)]
struct FollowTurnArgs {
    /// The follow request, as JSON.
    request: String,
}

#[derive(Clone, Debug, Args)]
struct EventArgs {
    provider: String,
    event: String,
    /// Return nonzero on native or consumer failure; default hooks exit zero.
    #[arg(long)]
    strict: bool,
    /// Write structured diagnostics to stderr; hook stdout stays empty.
    #[arg(long)]
    debug: bool,
    /// Absolute executable receiving one transient envelope on stdin; repeatable.
    #[arg(long)]
    consumer: Vec<String>,
    /// Positive deadline per consumer, covering stdin and exit; required with --consumer.
    #[arg(long)]
    consumer_timeout_ms: Option<u64>,
    /// Include supported native reply text only in transient consumer stdin, never records.
    #[arg(long)]
    include_reply: bool,
    /// Include supported submit text only in transient consumer stdin, never records.
    #[arg(long)]
    include_prompt: bool,
    /// NAME=/absolute/executable returning an optional hold note before a lead Claude Stop; NAME:100ms=… declares its time; repeatable.
    #[arg(long)]
    hold_check: Vec<String>,
    /// NAME=/absolute/executable proving a quiet lead Stop, or a quiet lead turn as it starts, from frozen lifecycle evidence; NAME:100ms=… declares its time; repeatable.
    #[arg(long)]
    quiet_check: Vec<String>,
    /// Milliseconds the hold and quiet checks share, from the start of the chain (1..=86400000).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=wezterm_attention::check_chain::MAX_BUDGET_MS))]
    check_budget_ms: Option<u64>,
}

fn provider_event_help() -> String {
    let mut help =
        "Example: attention hooks event claude Stop --consumer /absolute/reply-sink --consumer-timeout-ms 1000 --include-reply --strict < callback.json\nConsumers run after native locks release. Retrying may repeat consumer effects.\nChecks that checks.json in the state root registers for the event run after the line's checks of the same kind; attention checks add and attention checks remove change them, and attention doctor lists them.\nRegistration details: attention hooks describe --provider <provider> --json".to_owned();
    if let Ok(manifest) = wezterm_attention::protocol::manifest() {
        for (provider, hooks) in &manifest.native_hooks {
            let events = hooks
                .iter()
                .filter(|(_, declaration)| {
                    declaration.registration
                        == wezterm_attention::providers::HookRegistration::Register
                })
                .map(|(event, _)| event.clone())
                .collect::<Vec<_>>()
                .join(", ");
            help.push_str(&format!("\n{provider}: {events}"));
        }
    }
    help
}

#[derive(Clone, Debug, Args)]
struct OutputArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, Args)]
struct DoctorArgs {
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, Args)]
#[command(
    after_help = "Example: attention hooks describe --provider claude\nReturns registration requirements, not proof that hooks are installed.\nFor supported provider names: attention hooks event --help"
)]
struct DescribeArgs {
    #[arg(long)]
    provider: String,
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, Args)]
#[command(
    after_help = "Example: attention inspect --scope - < scope.json\nScope: {\"address\":{\"realm_id\":\"<64 lowercase hex>\",\"incarnation_id\":\"<64 lowercase hex>\",\"pane_id\":\"42\"},\"launch_id\":\"<UUID>\",\"binding_id\":\"<optional 64 lowercase hex>\"}\nObtain address, launch_id and binding_id from a current row in:\n  attention bindings --socket /absolute/mux.sock\ncomplete describes the answer as a set. Read pane_presence, binding_health, reader_confidence and current on the row itself. Omit binding_id for launch selection.\nExit 0: complete response; 1: changed/degraded evidence; 2: invalid input. No GUI cache fallback."
)]
struct InspectArgs {
    /// Read the exact expected scope from JSON stdin; '-' is the only accepted value.
    #[arg(long, value_parser=["-"])]
    scope: String,
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, Args)]
#[command(
    after_help = "Example: attention observe --scope - < scope.json\nScope: as for inspect; binding_id may be omitted, and the baseline pins the binding then selected.\nWithout --since and without --timeout-ms the answer is a baseline: no events, and result.cursor is the position to resume from; with --timeout-ms a first call waits from that baseline. With --since CURSOR the answer is what happened since that position, or gap when retention moved past it, binding_replaced when the scope no longer names the current binding, and unavailable when a record could not be read. --timeout-ms N polls inside the command until the deadline; 0 (the default) reads once. A timed-out answer returns an advanced cursor. Events carry no prompt or reply text.\nExit 0: baseline, events or timeout; 1: gap, binding_replaced or unavailable; 2: invalid input."
)]
struct ObserveArgs {
    /// Read the exact expected scope from JSON stdin; '-' is the only accepted value.
    #[arg(long, value_parser=["-"])]
    scope: String,
    /// Wait only for these lead happenings (repeatable); the default is prompt, answer and turn_end, so request (a permission prompt, question, elicitation or notice) must be named.
    #[arg(long, value_parser = ["prompt", "answer", "turn_end", "request"])]
    r#for: Vec<String>,
    /// With answer: only answers to this native tool call id. It does not narrow request events.
    #[arg(long)]
    call: Option<String>,
    /// Resume from a cursor a previous observe printed; it must belong to this scope and filter set.
    #[arg(long)]
    since: Option<String>,
    /// How long to wait inside this call for a waited-for event, in milliseconds (0..=86400000); 0 reads once.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=86400000))]
    timeout_ms: u64,
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, Args)]
struct PublishArgs {
    /// Existing socket path.
    #[arg(long)]
    socket: Option<String>,
    /// Skip this server pane (repeatable); requires --socket and --incarnation-id.
    #[arg(long, requires_all = ["socket", "incarnation_id"])]
    except_pane: Vec<String>,
    /// Socket incarnation for --except-pane; a different incarnation publishes all panes.
    #[arg(long, requires = "except_pane")]
    incarnation_id: Option<String>,
    #[arg(long, conflicts_with = "quiet")]
    json: bool,
    #[arg(long)]
    quiet: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
#[value(rename_all = "snake_case")]
enum BindingField {
    Address,
    LaunchId,
    BindingId,
    Provider,
    ProviderSessionId,
    BindingPhase,
    PanePresence,
    ReaderConfidence,
    BindingHealth,
    Current,
    TranscriptPath,
    Cwd,
    ConfigDir,
    Model,
    StartSource,
    LastActivity,
    UserReview,
    ResumedBy,
}

impl BindingField {
    #[expect(
        clippy::expect_used,
        reason = "every variant is a clap value; none is skipped"
    )]
    fn name(self) -> String {
        self.to_possible_value()
            .expect("field has a name")
            .get_name()
            .to_owned()
    }
}

fn bindings_help() -> String {
    format!(
        "Example: attention bindings --fields address,provider,current\nFields: {}\ncurrent is true for the binding the pane's claim and current-binding record name, also after it ended or its pane is gone; for live agents also require binding_phase=active and pane_presence=present.\nEvery matching row is returned unless --limit caps them.\ncomplete is false when --limit truncated the rows or a state directory could not be read, and with --socket on any diagnostic but state_root_missing: a probe that did not answer, a selected record that could not be read, a binding_conflict. Exit 0 when complete, 1 when not, 2 for a usage error.\nresult.timing_ms says where the call's time went: pane_list (wezterm cli), process_list (the process probe), records (the file walk).\nIf truncated, narrow with --provider, or raise or drop --limit.\n--socket queries prevent WezTerm auto-start; --realm selects a recorded realm ID.\n--pane 3,7 with --socket reads only those panes' records, so once the session index is complete the call costs what those panes hold, not what every pane the server ever had holds; diagnostics and complete then cover their rows, and a binding_conflict with another pane still shows.\n--incarnation takes address.incarnation_id from an earlier row and reads that server's records whether or not it still runs. Its rows alone carry last_activity, user_review and resumed_by; a row without them has a record that could not be read. complete is then false on any diagnostic but binding_conflict and those that say the server may be gone. For what a dead server was running, keep current rows with binding_phase=active, and pass --pane where the open panes are known: a pane closed before sweep ended its binding is still active here.",
        BindingField::value_variants()
            .iter()
            .map(|field| field.name())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// A `--realm` or `--incarnation` value, never a socket path.
fn server_id(value: &str) -> Result<String, String> {
    if wezterm_attention::protocol::hex64_text(value) {
        Ok(value.to_owned())
    } else {
        Err("a realm or incarnation ID is 64 lowercase hex characters".to_owned())
    }
}

/// A `--provider` value: one the manifest declares.
fn supported_provider(value: &str) -> Result<String, String> {
    let providers = &wezterm_attention::protocol::manifest()
        .map_err(|error| error.to_string())?
        .enums
        .providers;
    if providers.contains(value) {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "--provider is not supported; expected one of: {}",
            providers
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

/// A `--pane` value: comma-separated pane IDs as a pane address writes them.
fn pane_ids(value: &str) -> Result<BTreeSet<String>, String> {
    value
        .split(',')
        .map(|id| {
            wezterm_attention::identity::canonical_pane_id(id).map_err(|_| {
                format!(
                    "--pane takes comma-separated pane IDs, decimal with no leading zero; got {id:?}"
                )
            })
        })
        .collect()
}

fn parse_binding_fields(value: &str) -> Result<Vec<String>, AttentionError> {
    let mut fields = Vec::new();
    for name in value
        .split(',')
        .map(|name| name.trim_matches(|c: char| c.is_ascii_whitespace()))
    {
        let field = BindingField::from_str(name, false)
            .map_err(|_| {
                AttentionError::usage(format!(
                    "--fields contains an invalid field: {name:?}; see bindings --help"
                ))
            })?
            .name();
        if !fields.contains(&field) {
            fields.push(field);
        }
    }
    Ok(fields)
}

#[derive(Clone, Debug, Args)]
#[command(
    after_help = bindings_help(),
    group = clap::ArgGroup::new("server").args(["socket", "incarnation"])
)]
struct BindingsArgs {
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
    /// Filter by a 64-character lowercase hex realm ID, not a socket path.
    #[arg(long, value_parser = server_id)]
    realm: Option<String>,
    /// Restrict discovery to this existing socket's exact incarnation.
    #[arg(long, conflicts_with = "realm")]
    socket: Option<String>,
    /// One recorded server's rows, running or gone, with last_activity, user_review and resumed_by.
    #[arg(long, value_parser = server_id)]
    incarnation: Option<String>,
    /// With --socket or --incarnation, read only these comma-separated pane IDs' bindings.
    #[arg(long, requires = "server", value_parser = pane_ids)]
    pane: Option<BTreeSet<String>>,
    /// Filter by a supported provider; see hooks event --help.
    #[arg(long, value_parser = supported_provider)]
    provider: Option<String>,
    /// Maximum returned rows, 1..=1000; truncation sets complete=false.
    #[arg(long, conflicts_with = "all", value_parser = clap::value_parser!(u16).range(1..=1000))]
    limit: Option<u16>,
    /// Return every matching row (also the default).
    #[arg(long)]
    all: bool,
    /// Comma-separated top-level row fields; omitted fields retain their usual absence.
    #[arg(long)]
    fields: Option<String>,
}

#[derive(Clone, Debug, Args)]
#[command(
    after_help = "Example: attention tabs\nReturns each saved tab order and a check against its publishing GUI socket.\nwindow_check.status: present, not_listed, or unavailable (with a reason).\nnot_listed means no panes were listed for that window, not proven closure.\nA window check does not refresh or verify saved tab order: read published_at_ms.\ncomplete describes publication coverage; check window_check on the window you use.\nEvery saved window is returned, including legacy files with no known source. For bound panes only: attention bindings"
)]
struct TabsArgs {
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
}

/// The plugin is not a process in the pane, so every write names the pane by
/// its address and the launch it published.
#[derive(Debug, Subcommand)]
enum PluginCommand {
    /// Set the user's review flag.
    SetReview(PluginReviewArgs),
    /// Withdraw the user's review flag; other owners' reviews stay.
    ClearReview(PluginReviewArgs),
    /// Mute the pane: its tab shows its agent only while it waits for the user.
    SetMute(PluginPaneArgs),
    /// Unmute the pane.
    ClearMute(PluginPaneArgs),
    /// Acknowledge the activity the user saw, if it is still the one shown.
    Acknowledge(ActivityEventArgs),
}

#[derive(Clone, Debug, Args)]
struct PluginAddressArgs {
    #[arg(long)]
    realm_id: String,
    #[arg(long)]
    incarnation_id: String,
    #[arg(long)]
    pane_id: String,
}

impl PluginAddressArgs {
    fn address(&self) -> wezterm_attention::identity::PaneAddress {
        wezterm_attention::identity::PaneAddress {
            realm_id: self.realm_id.clone(),
            incarnation_id: self.incarnation_id.clone(),
            pane_id: self.pane_id.clone(),
        }
    }
}

#[derive(Clone, Debug, Args)]
struct PluginReviewArgs {
    #[command(flatten)]
    address: PluginAddressArgs,
    #[arg(long)]
    launch_id: Option<String>,
}

#[derive(Clone, Debug, Args)]
struct PluginPaneArgs {
    #[command(flatten)]
    address: PluginAddressArgs,
    #[arg(long)]
    launch_id: String,
}

#[derive(Clone, Debug, Args)]
struct ActivityEventArgs {
    #[command(flatten)]
    pane: PluginPaneArgs,
    #[arg(long)]
    activity_event_id: String,
}

impl PluginCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::SetReview(_) => "plugin set-review",
            Self::ClearReview(_) => "plugin clear-review",
            Self::SetMute(_) => "plugin set-mute",
            Self::ClearMute(_) => "plugin clear-mute",
            Self::Acknowledge(_) => "plugin acknowledge",
        }
    }
}

impl PluginReviewArgs {
    fn resolve(
        &self,
    ) -> Result<(wezterm_attention::identity::PaneAddress, Option<String>), AttentionError> {
        let launch_id = self
            .launch_id
            .as_deref()
            .unwrap_or("00000000-0000-4000-8000-000000000000");
        let scope = wezterm_attention::query::PaneScope::new(
            self.address.address(),
            launch_id.into(),
            None,
        )?;
        Ok((scope.address().clone(), self.launch_id.clone()))
    }
}

impl PluginPaneArgs {
    fn scope(&self) -> Result<wezterm_attention::query::PaneScope, AttentionError> {
        wezterm_attention::query::PaneScope::new(
            self.address.address(),
            self.launch_id.clone(),
            None,
        )
    }
}

#[derive(Clone, Debug, Args)]
struct TabSourceArgs {
    #[arg(long)]
    socket: String,
}

#[derive(Clone, Debug, Args)]
struct MarkArgs {
    /// thinking, stop or notify sets the pane's activity; review flags the pane for --source; clear withdraws that source's review, and its activity if the tab shows it.
    #[arg(value_parser = ["thinking", "stop", "notify", "review", "clear"])]
    state: String,
    /// Who is marking: the activity's source, or the review's owner. Every state; "user" is refused.
    #[arg(long, default_value = "manual")]
    source: String,
    /// Print the JSON envelope instead of the status word. Every state.
    #[arg(long)]
    json: bool,
    /// Store a frame number (0..=1000000) on the activity; for thinking the tab holds its spinner on that frame, modulo the frame count, instead of animating. thinking, stop and notify only.
    #[arg(long)]
    frame: Option<u64>,
    /// Store a label (1..=256 bytes, no control characters) on the activity; inspect, get_attention_view and a tab formatter's ctx.attention.label return it, the default tab does not draw it. thinking, stop and notify only.
    #[arg(long)]
    label: Option<String>,
    /// The activity expires this many milliseconds after it is written, and the tab stops showing it. thinking, stop and notify only. Sending the same mark again before the limit runs out renews it: the limit starts again, and the event id stays the same.
    #[arg(long)]
    ttl_ms: Option<u64>,
}

#[derive(Clone, Debug, Args)]
#[command(
    after_help = "Preview is the default and removes nothing. Example: attention sweep --json\nEvery detail and diagnostic is listed. complete is false when a probe did not answer or an apply step failed.\nApply: attention sweep --apply --json\nEach apply gets a fresh operation id, reported in result.operation_id."
)]
struct SweepArgs {
    #[arg(long)]
    realm: Option<String>,
    #[arg(long)]
    apply: bool,
    /// Return the JSON envelope (also the default).
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Serialize)]
struct Response<T: Serialize> {
    schema: u8,
    command: String,
    status: String,
    complete: bool,
    result: T,
    diagnostics: Vec<Diagnostic>,
}

impl<T: Serialize> Response<T> {
    fn new(
        command: &str,
        status: &str,
        complete: bool,
        diagnostics: Vec<Diagnostic>,
        result: T,
    ) -> Self {
        Self {
            schema: 1,
            command: command.to_owned(),
            status: status.to_owned(),
            complete,
            result,
            diagnostics,
        }
    }
}

/// The envelope of a command that failed. An error answers nothing, so it
/// is never complete, and its result is empty. A usage error names its
/// command's `--help`; no other error carries help.
fn error_response(error: &AttentionError, command: &str) -> Response<serde_json::Value> {
    let mut diagnostic = error.diagnostic.clone();
    let status = if error.exit_code == 2 {
        diagnostic.help = Some(format!("attention {command} --help"));
        "usage_error"
    } else {
        "unavailable"
    };
    Response::new(
        command,
        status,
        false,
        vec![diagnostic],
        serde_json::json!({}),
    )
}

fn query_json(command: &str) -> bool {
    matches!(
        command,
        "bindings"
            | "tabs"
            | "tab-source"
            | "inspect"
            | "observe"
            | "doctor"
            | "sweep"
            | "hooks describe"
            | "checks add"
            | "checks remove"
    ) || command == "plugin"
        || command.starts_with("plugin ")
}

/// `value` as one line of JSON that is safe to print to a terminal.
#[expect(
    clippy::expect_used,
    reason = "responses are structs and `Value`s with string-keyed maps"
)]
fn printable_json<T: Serialize>(value: &T) -> String {
    wezterm_attention::protocol::printable_json(value).expect("response serializes")
}

/// Print one line to stdout.
///
/// A reader that closed the pipe early, as `| head` does, already has what it
/// wanted, so a broken pipe is not an error; `println!` would panic there and
/// exit 101. Any other write failure is reported on stderr.
fn print_out(text: &str) {
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = writeln!(stdout, "{text}").and_then(|()| stdout.flush())
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        print_err(&format!("attention: stdout: {error}"));
    }
}

/// Print one line to stderr. A closed stderr leaves nowhere to say so, and a
/// hook must still exit with its own code, so a failure here is dropped.
fn print_err(text: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}

fn print_diagnostic(diagnostic: &Diagnostic) {
    let message = wezterm_attention::protocol::terminal_safe(&diagnostic.message);
    print_err(&format!("attention: {}: {message}", diagnostic.code));
}

fn emit<T: Serialize>(response: &Response<T>, as_json: bool, quiet: bool) {
    if quiet {
        return;
    }
    if as_json || query_json(&response.command) {
        print_out(&printable_json(response));
    } else {
        // The status word alone cannot say what to fix. Its reasons go to
        // stderr, so a script that reads stdout reads only the word.
        print_out(&response.status);
        response.diagnostics.iter().for_each(print_diagnostic);
    }
}

fn emit_result<T: Serialize>(
    name: &str,
    status: &str,
    complete: bool,
    diagnostics: Vec<Diagnostic>,
    result: T,
    as_json: bool,
) -> Result<ExitCode, AttentionError> {
    emit(
        &Response::new(name, status, complete, diagnostics, result),
        as_json,
        false,
    );
    Ok(query_exit(complete))
}

fn emit_ok<T: Serialize>(name: &str, result: T, as_json: bool) -> Result<ExitCode, AttentionError> {
    emit_result(name, "ok", true, Vec::new(), result, as_json)
}

fn emit_complete<T: Serialize>(
    name: &str,
    complete: bool,
    diagnostics: Vec<Diagnostic>,
    result: T,
    as_json: bool,
) -> Result<ExitCode, AttentionError> {
    emit_result(
        name,
        if complete { "ok" } else { "findings" },
        complete,
        diagnostics,
        result,
        as_json,
    )
}

/// The exit code a query answer earns: 0 when it is complete, 1 when it is
/// not. Diagnostics beside a complete answer do not change it; `status` and
/// the diagnostics say what they are.
fn query_exit(complete: bool) -> ExitCode {
    if complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn emit_error(error: &AttentionError, as_json: bool, command: &str) -> ExitCode {
    let response = error_response(error, command);
    if as_json || query_json(command) {
        print_out(&printable_json(&response));
    } else {
        for diagnostic in &response.diagnostics {
            print_diagnostic(diagnostic);
            if let Some(help) = &diagnostic.help {
                print_err(&format!("help: {help}"));
            }
        }
    }
    // 2 is kept for a command line that could not be used; every other
    // failure, whatever the error's own code, is 1. A hook command never
    // exits 2, because Claude Code and Codex read 2 as "block".
    ExitCode::from(if error.exit_code == 2 && !is_hook_command(command) {
        2
    } else {
        1
    })
}

/// `attention hooks ...`, which provider hook registrations, the shell
/// integration and the plugin run.
fn is_hook_command(command: &str) -> bool {
    command == "hooks" || command.starts_with("hooks ")
}

fn emit_hook_error(error: &AttentionError, debug: bool, strict: bool, command: &str) -> ExitCode {
    if debug {
        print_err(&printable_json(&error_response(error, command)));
    } else {
        print_diagnostic(&error.diagnostic);
    }
    if strict {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// The name a command's answer carries, and whether it is printed as JSON:
/// what an error it returns is answered with too.
fn invocation(command: &Option<Command>) -> (&'static str, bool) {
    match command {
        None | Some(Command::Hooks { command: None }) => ("attention", false),
        Some(Command::Hooks {
            command: Some(command),
        }) => match command {
            HookCommand::Describe(args) => ("hooks describe", args.json),
            HookCommand::Claim(args) => ("hooks claim", args.json),
            HookCommand::Publish(args) => ("hooks publish", args.json),
            HookCommand::Event(_) => ("hooks event", false),
            HookCommand::FollowTurn(_) => ("hooks follow-turn", false),
        },
        Some(Command::Bindings(args)) => ("bindings", args.json),
        Some(Command::Tabs(args)) => ("tabs", args.json),
        Some(Command::TabSource(_)) => ("tab-source", true),
        Some(Command::Plugin { command }) => (command.name(), true),
        Some(Command::Inspect(args)) => ("inspect", args.json),
        Some(Command::Observe(args)) => ("observe", args.json),
        Some(Command::Mark(args)) => ("mark", args.json),
        Some(Command::Doctor(args)) => ("doctor", args.json),
        Some(Command::Sweep(args)) => ("sweep", args.json),
        Some(Command::Checks { command }) => (command.name(), command.args().json),
    }
}

/// The real clock, terminal, WezTerm pane lister, process inspector and turn
/// follower.
fn system_ports() -> RuntimePorts<'static> {
    RuntimePorts {
        clock: &SystemClock,
        tty: &SystemTtyWriter,
        panes: &WeztermPaneLister,
        processes: &SystemProcessInspector,
        followers: &wezterm_attention::wezterm::SpawnedFollowers,
    }
}

/// Runs detached from the hook that started it, with no standard streams, so
/// it reports nothing; what it recorded is in the records.
fn run_hooks_follow_turn(
    args: &FollowTurnArgs,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let request = serde_json::from_str(&args.request)
        .map_err(|_| AttentionError::usage("follow-turn request is invalid"))?;
    wezterm_attention::turn_follower::follow_turn(
        &request,
        environment,
        &system_ports(),
        std::time::Duration::from_secs(1),
        &mut || std::ops::ControlFlow::Continue(()),
    )?;
    Ok(ExitCode::SUCCESS)
}

/// Runs the command `cli` names, whose answer carries the name `name`.
fn run(cli: &Cli, name: &'static str) -> Result<ExitCode, AttentionError> {
    let environment = wezterm_attention::environment();
    match &cli.command {
        None => {
            let mut command = Cli::command();
            print_out(&command.render_help().to_string());
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Hooks { command: None }) => {
            let mut command = Cli::command();
            // Building fills in each subcommand's full name; unbuilt, the usage line says `hooks`.
            command.build();
            #[expect(
                clippy::expect_used,
                reason = "the `Hooks` variant of `Command` is the subcommand clap names `hooks`"
            )]
            let hooks = command
                .find_subcommand_mut("hooks")
                .expect("hooks subcommand is declared");
            print_out(&hooks.render_help().to_string());
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Hooks {
            command: Some(HookCommand::Describe(args)),
        }) => run_hooks_describe(args, name),
        Some(Command::Hooks {
            command: Some(HookCommand::Claim(args)),
        }) => run_hooks_claim(args, name, &environment),
        Some(Command::Hooks {
            command: Some(HookCommand::Publish(args)),
        }) => run_hooks_publish(args, name, &environment),
        Some(Command::Hooks {
            command: Some(HookCommand::Event(args)),
        }) => Ok(run_hooks_event(args, name, &environment)
            .unwrap_or_else(|error| emit_hook_error(&error, args.debug, args.strict, name))),
        Some(Command::Hooks {
            command: Some(HookCommand::FollowTurn(args)),
        }) => run_hooks_follow_turn(args, &environment),
        Some(Command::Bindings(args)) => run_bindings(args, name, &environment),
        Some(Command::TabSource(args)) => run_tab_source(args, name),
        Some(Command::Plugin { command }) => run_plugin(command, name, &environment),
        Some(Command::Tabs(args)) => run_tabs(args, name, &environment),
        Some(Command::Inspect(args)) => run_inspect(args, name, &environment),
        Some(Command::Observe(args)) => run_observe(args, name, &environment),
        Some(Command::Mark(args)) => run_mark(args, name, &environment),
        Some(Command::Doctor(args)) => run_doctor(args, name, &environment),
        Some(Command::Sweep(args)) => run_sweep(args, name, &environment),
        Some(Command::Checks { command }) => run_checks(command, name, &environment),
    }
}

fn run_checks(
    command: &ChecksCommand,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    use wezterm_attention::check_file;
    let args = command.args();
    let root = wezterm_attention::records::state_root(environment)?;
    let entry = check_file::Entry {
        provider: args.provider.clone(),
        event: args.event.clone(),
        kind: if args.kind == "hold" {
            wezterm_attention::check_chain::Purpose::Hold
        } else {
            wezterm_attention::check_chain::Purpose::Quiet
        },
        name: args.name.clone(),
        time_ms: args.time_ms,
        executable: args.executable.clone(),
    };
    let changed = match command {
        ChecksCommand::Add(_) => check_file::add(&root, entry)?,
        ChecksCommand::Remove(_) => check_file::remove(&root, &entry)?,
    };
    emit_ok(name, serde_json::json!({"changed": changed}), args.json)
}

fn run_hooks_describe(args: &DescribeArgs, name: &str) -> Result<ExitCode, AttentionError> {
    let result = wezterm_attention::providers::describe_hooks(&args.provider)?;
    emit_ok(name, result, args.json)
}

fn run_hooks_claim(
    args: &OutputArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let ports = system_ports();
    let result = wezterm_attention::claim_launch(environment, &ports)?;
    let complete = result.publication_diagnostic.is_none();
    let diagnostics = result
        .publication_diagnostic
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    if args.json {
        emit(
            &Response::new(name, "ok", complete, diagnostics, result),
            true,
            false,
        );
    } else {
        print_out(&result.launch_id);
        if let Some(diagnostic) = &result.publication_diagnostic {
            print_err(&format!(
                "attention: publication pending: {}: {}",
                diagnostic.code, diagnostic.message
            ));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_hooks_publish(
    args: &PublishArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let ports = system_ports();
    let selected_socket = args.socket.as_deref();
    let exclusions = args.incarnation_id.as_ref().map(|incarnation_id| {
        wezterm_attention::PublicationExclusions {
            incarnation_id: incarnation_id.clone(),
            pane_ids: args.except_pane.iter().cloned().collect(),
        }
    });
    let mut report = match selected_socket {
        Some(socket) => {
            wezterm_attention::publish_realm(socket, exclusions.as_ref(), environment, &ports)
        }
        None => wezterm_attention::publish_current(environment, &ports),
    }?;
    if selected_socket.is_none() {
        let inherited = environment
            .get("WEZTERM_ATTENTION_LAUNCH_ID")
            .is_some_and(|value| !value.is_empty());
        // Without a launch id the shell started no agent here, but an
        // agent that claimed the pane for itself may have exited.
        match ports.clock.monotonic_ns20().and_then(|observation| {
            if inherited {
                wezterm_attention::lifecycle::prompt_return(environment, &observation).map(Some)
            } else {
                wezterm_attention::lifecycle::prompt_return_after_agent_exit(
                    environment,
                    &observation,
                    &ports,
                )
            }
        }) {
            Ok(result) => {
                if let Some(diagnostic) = result.and_then(|result| result.diagnostic) {
                    report.diagnostics.push(diagnostic);
                }
            }
            Err(error) => report.diagnostics.push(error.diagnostic),
        }
    }
    let skipped = report.skipped;
    let status = if skipped == 0 && report.diagnostics.is_empty() {
        "ok"
    } else {
        "findings"
    };
    // A pane it could not publish to is work left undone, which is also
    // what the exit code says.
    let complete = skipped == 0;
    let result = serde_json::json!({
        "attempted": report.attempted,
        "published": report.published,
        "launches_published": report.launches_published,
        "skipped": report.skipped,
    });
    emit(
        &Response::new(name, status, complete, report.diagnostics, result),
        args.json,
        args.quiet,
    );
    Ok(if complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn run_hooks_event(
    args: &EventArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let ports = system_ports();
    let check_budget = args.check_budget_ms.map_or(
        wezterm_attention::check_chain::DEFAULT_BUDGET,
        std::time::Duration::from_millis,
    );
    let line_checks = wezterm_attention::check_chain::validate_checks(
        &args.hold_check,
        &args.quiet_check,
        check_budget,
    )?;
    // A root that cannot be resolved fails the event below.
    let check_file = wezterm_attention::records::state_root(environment)
        .map_or(wezterm_attention::check_file::Read::Absent, |root| {
            wezterm_attention::check_file::read(&root)
        });
    // Checks the file could not add leave the event to the line's checks and
    // print a diagnostic, which never changes the exit code.
    let (hold_checks, check_file_diagnostic) = wezterm_attention::check_file::with_line_checks(
        line_checks,
        &args.hold_check,
        &args.quiet_check,
        check_budget,
        check_file,
        &args.provider,
        &args.event,
    );
    let consumer_timeout =
        wezterm_attention::consumer::validate_consumers(&args.consumer, args.consumer_timeout_ms)?;
    // The hook was observed before waiting for its payload on stdin.
    let observation = ports.clock.monotonic_ns20()?;
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(AttentionError::usage("hooks event requires JSON on stdin"));
    }
    let maximum = wezterm_attention::protocol::manifest()?
        .limits
        .max_json_bytes;
    let bytes = read_bounded(&mut stdin, maximum)
        .map_err(|_| AttentionError::usage("hooks event could not read stdin"))?;
    if bytes.is_empty() || bytes.len() > maximum {
        return Err(AttentionError::usage(
            "hooks event received empty or oversized stdin",
        ));
    }
    let payload = serde_json::from_slice(&bytes)
        .map_err(|_| AttentionError::usage("hooks event received invalid JSON"))?;
    let event = wezterm_attention::providers::parse_provider_event(
        &args.provider,
        &args.event,
        &payload,
        environment,
    );
    fn finish_hook<T: Serialize>(
        name: &str,
        strict: bool,
        emit_envelope: bool,
        failed: bool,
        diagnostics: Vec<Diagnostic>,
        result: T,
    ) -> ExitCode {
        if emit_envelope {
            print_err(&printable_json(&Response::new(
                name,
                if failed { "findings" } else { "ok" },
                !failed,
                diagnostics,
                result,
            )));
        } else {
            diagnostics.iter().for_each(print_diagnostic);
        }
        if strict && failed {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        }
    }
    let native_failed = |result: &wezterm_attention::lifecycle::LifecycleResult| {
        matches!(
            result.disposition,
            Disposition::Ignored | Disposition::Conflict | Disposition::Partial
        )
    };
    if !args.consumer.is_empty() || !hold_checks.is_empty() {
        use wezterm_attention::consumer::{
            DeliveryStage, delivery_bytes, dispatch, not_dispatched,
        };
        let background_tasks = payload
            .get("background_tasks")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice);
        let check_applies = !hold_checks.is_empty()
            && event.provider == Some(wezterm_attention::protocol::Provider::Claude)
            && event.source_event == "Stop"
            && event.agent_id.is_none()
            && background_tasks.is_some_and(|tasks| !tasks.is_empty());
        let check_reply =
            wezterm_attention::providers::reply_content(&event, &payload, check_applies);
        // A check before a prompt's thinking reads the prompt, whatever
        // --include-prompt asks for consumers.
        let check_prompt = wezterm_attention::providers::prompt_content(
            &event,
            &payload,
            wezterm_attention::check_chain::has_quiet(&hold_checks),
        );
        let request = wezterm_attention::check_chain::Request {
            registrations: &hold_checks,
            reply: &check_reply,
            background_tasks,
            prompt: &check_prompt,
            budget: check_budget,
        };
        let outcome = wezterm_attention::lifecycle::apply_provider_event_with_checks(
            &event,
            environment,
            &observation,
            &ports,
            &request,
        );
        // A check can run without a consumer. Only a consumer needs a
        // delivery envelope or the transcript lookup for a missing reply.
        let consumers = if let Some(timeout) = consumer_timeout
            && !args.consumer.is_empty()
        {
            let reply = wezterm_attention::providers::reply_content_for_outcome(
                &event,
                &payload,
                args.include_reply,
                &outcome,
            );
            let prompt =
                wezterm_attention::providers::prompt_content(&event, &payload, args.include_prompt);
            let delivery = delivery_bytes(&outcome, reply, prompt);
            args.consumer
                .iter()
                .map(|executable| match &delivery {
                    Ok(bytes) => dispatch(executable, bytes, timeout),
                    Err(reason) => not_dispatched(executable, *reason),
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        // An event skipped on purpose admits no scope, so it owes its
        // consumers no delivery.
        let skipped_on_purpose = event.skip_reason.is_some();
        let check_failed = wezterm_attention::check_chain::failed(&outcome.hold_checks);
        let failed = outcome.result.as_ref().map_or(true, native_failed)
            || check_failed
            || (!skipped_on_purpose
                && consumers
                    .iter()
                    .any(|result| result.stage != DeliveryStage::Completed));
        let mut diagnostics: Vec<_> = match &outcome.result {
            Ok(result) => result.diagnostic.iter().cloned().collect(),
            Err(error) => vec![error.diagnostic.clone()],
        };
        diagnostics.extend(check_file_diagnostic);
        // A failed check carries no diagnostic, so only the envelope can say
        // which stage it stopped at.
        let result = serde_json::json!({"native": outcome.result.as_ref().ok(), "admission": outcome.admission, "persistence": outcome.persistence, "consumers": consumers, "hold_checks": outcome.hold_checks, "turn_end": outcome.turn_end});
        return Ok(finish_hook(
            name,
            args.strict,
            args.debug || !args.consumer.is_empty() || check_failed,
            failed,
            diagnostics,
            result,
        ));
    }
    let result = wezterm_attention::lifecycle::apply_provider_event(
        &event,
        environment,
        &observation,
        &ports,
    )?;
    let failed = native_failed(&result);
    let diagnostics: Vec<_> = result
        .diagnostic
        .iter()
        .cloned()
        .chain(check_file_diagnostic)
        .collect();
    Ok(finish_hook(
        name,
        args.strict,
        args.debug,
        failed,
        diagnostics,
        result,
    ))
}

fn run_bindings(
    args: &BindingsArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let fields = args
        .fields
        .as_deref()
        .map(parse_binding_fields)
        .transpose()?;
    if let Some(socket) = &args.socket {
        wezterm_attention::query::validate_socket_selector(socket)?;
    }
    let root = wezterm_attention::records::state_root(environment)?;
    // A socket answer reports what it could not read as a diagnostic, and
    // any diagnostic already makes it incomplete.
    let mut read_everything = true;
    let (scope, mut rows, mut diagnostics, timing) = if let Some(socket) = &args.socket {
        let read = wezterm_attention::query::read_bindings_for_socket_timed(
            &root,
            socket,
            args.pane.as_ref(),
            Some(&WeztermPaneLister),
            Some(&SystemProcessProbe),
            Some(&SystemProcessInspector),
        );
        let (scope, mut rows, diagnostics, timing) = match read {
            Ok(result) => result,
            Err(error) => {
                return Ok(emit_error(&error, args.json, name));
            }
        };
        // After the answer, not in its filter: a row filtered out
        // sends its diagnostics to the ignored ones, which would
        // change what makes this answer incomplete.
        if let Some(provider) = &args.provider {
            rows.retain(|row| &row.provider == provider);
        }
        (Some(scope), rows, diagnostics, timing)
    } else {
        // The filters apply before any socket is asked, so a realm or
        // provider left out costs no pane listing.
        let filter = wezterm_attention::query::BindingFilter {
            realm_id: args.realm.clone(),
            pane_ids: args.pane.clone(),
            provider: args.provider.clone(),
            ..Default::default()
        };
        let (panes, processes) = (&WeztermPaneLister, &SystemProcessProbe);
        let inspector = &SystemProcessInspector;
        let answer = match &args.incarnation {
            Some(server) => wezterm_attention::query::read_server_bindings_timed(
                &root,
                server,
                &filter,
                Some(panes),
                Some(processes),
                Some(inspector),
            ),
            None => read_bindings_timed(
                &root,
                &filter,
                Some(panes),
                Some(processes),
                Some(inspector),
            ),
        }?;
        read_everything = answer.complete;
        (None, answer.rows, answer.diagnostics, answer.timing)
    };
    let scanned = rows.len();
    if let Some(limit) = args.limit {
        rows.truncate(usize::from(limit));
    }
    let returned = rows.len();
    let truncated = returned < scanned;
    // Help is read once and output on every run, so the run says it.
    // stdout stays JSON; the line goes where a consumer's log looks.
    if truncated {
        print_err(&format!(
            "attention bindings: returned {returned} of {scanned}; raise or drop --limit"
        ));
    }
    let mut result = serde_json::json!({
        "rows": rows,
        "scanned": scanned,
        "returned": returned,
        "truncated": truncated,
        "timing_ms": timing.as_millis(),
    });
    if let Some(fields) = fields {
        #[expect(
            clippy::expect_used,
            reason = "`rows` is a `Vec`, which `json!` turns into an array"
        )]
        let rows = result["rows"]
            .as_array_mut()
            .expect("rows serialize as an array");
        for row in rows {
            #[expect(
                clippy::expect_used,
                reason = "`BindingRow` is a struct with named fields"
            )]
            let row = row
                .as_object_mut()
                .expect("binding serializes as an object");
            row.retain(|key, _| fields.contains(key));
        }
    }
    let socket_mode = scope.is_some();
    if let Some(scope) = scope {
        result["scope"] = serde_json::to_value(scope).map_err(AttentionError::record_json)?;
    }
    // `complete` describes the rows. A socket-scoped answer also needs
    // every probe to have answered, since a degraded probe leaves a
    // pane's presence unknown; a realm-wide answer only lists its
    // diagnostics, because on a machine where panes outlive mux
    // incarnations they never run out, and a flag that is always false
    // says nothing about the rows. A directory that could not be read
    // may hold rows, and a row without a fact it was asked for is not whole,
    // so those do.
    let complete = !truncated && read_everything && (!socket_mode || diagnostics.is_empty());
    // After `complete`, which it does not change: a machine where no agent
    // has run yet has no state root either.
    diagnostics.extend(wezterm_attention::records::missing_state_root(
        &root,
        environment,
    ));
    emit_result(
        name,
        if diagnostics.is_empty() {
            "ok"
        } else {
            "findings"
        },
        complete,
        diagnostics,
        result,
        args.json,
    )
}

fn run_tab_source(args: &TabSourceArgs, name: &str) -> Result<ExitCode, AttentionError> {
    let source = wezterm_attention::query::read_tab_source(&args.socket)?;
    emit_ok(name, source, true)
}

fn run_plugin(
    command: &PluginCommand,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let root = wezterm_attention::records::state_root(environment)?;
    let result = match command {
        PluginCommand::SetReview(args) => {
            let (address, launch_id) = args.resolve()?;
            match launch_id.as_deref() {
                Some(launch_id) => {
                    wezterm_attention::lifecycle::set_user_review(&root, &address, launch_id)
                }
                None => wezterm_attention::lifecycle::set_unclaimed_user_review(&root, &address),
            }
        }
        PluginCommand::ClearReview(args) => {
            let (address, _) = args.resolve()?;
            wezterm_attention::lifecycle::clear_user_review(&root, &address)
        }
        PluginCommand::SetMute(pane) => {
            let scope = pane.scope()?;
            wezterm_attention::lifecycle::set_user_mute(&root, scope.address(), scope.launch_id())
        }
        PluginCommand::ClearMute(pane) => {
            let scope = pane.scope()?;
            wezterm_attention::lifecycle::clear_user_mute(&root, scope.address())
        }
        PluginCommand::Acknowledge(args) => {
            let scope = args.pane.scope()?;
            let activity_event_id = wezterm_attention::identity::canonical_uuid(
                Some(&args.activity_event_id),
                "--activity-event-id",
            )
            .map_err(|error| AttentionError::usage(error.diagnostic.message))?;
            wezterm_attention::lifecycle::acknowledge_activity(
                &root,
                scope.address(),
                scope.launch_id(),
                &activity_event_id,
                &SystemClock.unix_ns20()?,
            )
        }
    }?;
    emit_ok(name, result, true)
}

fn run_tabs(
    args: &TabsArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let root = wezterm_attention::records::state_root(environment)?;
    let (windows, diagnostics) = wezterm_attention::query::read_checked_tab_publications(
        &root,
        &wezterm_attention::wezterm::ExistingWeztermWindowLister,
        &SystemClock,
    )?;
    // A window that could not be read is a window missing from the
    // answer, so the answer is not the whole tab bar.
    let complete = diagnostics.is_empty();
    emit_complete(
        name,
        complete,
        diagnostics,
        serde_json::json!({ "windows": windows }),
        args.json,
    )
}

/// The exact scope `inspect` and `observe` read from stdin; `command`
/// names the reader in its first error.
fn read_scope(command: &str) -> Result<wezterm_attention::query::PaneScope, AttentionError> {
    let maximum = wezterm_attention::protocol::manifest()?
        .limits
        .max_json_bytes;
    let bytes = read_bounded(std::io::stdin(), maximum)
        .map_err(|_| AttentionError::usage(format!("{command} could not read scope stdin")))?;
    if bytes.len() > maximum {
        return Err(AttentionError::usage("scope exceeds its byte bound"));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        AttentionError::usage(match error.classify() {
            serde_json::error::Category::Eof if bytes.is_empty() =>
                "scope stdin is empty; pipe a scope JSON object or use < scope.json".to_owned(),
            serde_json::error::Category::Syntax | serde_json::error::Category::Eof =>
                format!("scope JSON syntax is invalid at line {}, column {}", error.line(), error.column()),
            // `bytes` is already in memory, so `Io` (serde_json 1.0.151: a failed
            // stream read or write) cannot arrive here.
            serde_json::error::Category::Io | serde_json::error::Category::Data => "scope requires address (realm_id and incarnation_id: 64 lowercase hex; pane_id: canonical decimal string), launch_id (UUID), and optional binding_id (64 lowercase hex); no extra fields".to_owned(),
        })
    })
}

fn run_inspect(
    args: &InspectArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let scope = read_scope("inspect")?;
    let read = wezterm_attention::records::state_root(environment)
        .and_then(|root| wezterm_attention::query::read_pane_facts(&root, &scope));
    // The scope was read, so what failed is the answer, not the
    // command line.
    let facts = read.map_err(|mut error| {
        error.exit_code = 1;
        error
    })?;
    let complete = facts.complete();
    let diagnostics = facts.diagnostics.clone();
    emit_complete(name, complete, diagnostics, facts, args.json)
}

fn run_observe(
    args: &ObserveArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    if args.call.is_some() && !args.r#for.is_empty() && !args.r#for.iter().any(|f| f == "answer") {
        return Err(AttentionError::usage(
            "--call names a question's call, so it needs answer among --for",
        ));
    }
    let filters = wezterm_attention::observe::ObserveFilters {
        prompt: args.r#for.is_empty() || args.r#for.iter().any(|f| f == "prompt"),
        answer: args.r#for.is_empty() || args.r#for.iter().any(|f| f == "answer"),
        turn_end: args.r#for.is_empty() || args.r#for.iter().any(|f| f == "turn_end"),
        request: args.r#for.iter().any(|f| f == "request"),
        call: args.call.clone(),
    };
    let scope = read_scope("observe")?;
    let since = args
        .since
        .as_deref()
        .map(|text| wezterm_attention::observe::ObserveCursor::parse(text, &scope, &filters))
        .transpose()?;
    let root = wezterm_attention::records::state_root(environment)?;
    let result = wezterm_attention::observe::observe(
        &root,
        &scope,
        &filters,
        since.as_ref(),
        std::time::Duration::from_millis(args.timeout_ms),
    )?;
    let complete = result.outcome.complete();
    let diagnostics = result.diagnostics.clone();
    emit_complete(name, complete, diagnostics, result, args.json)
}

fn run_mark(
    args: &MarkArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    // A review or a clear writes no activity, so these would be dropped.
    if matches!(args.state.as_str(), "review" | "clear")
        && (args.frame.is_some() || args.label.is_some() || args.ttl_ms.is_some())
    {
        return Err(AttentionError::usage(format!(
            "--frame, --label and --ttl-ms describe an activity; mark {} takes none of them",
            args.state
        )));
    }
    let observation = || SystemClock.monotonic_ns20();
    let result = match args.state.as_str() {
        "review" => wezterm_attention::lifecycle::apply_mark_review(environment, &args.source),
        "clear" => wezterm_attention::lifecycle::apply_mark_clear(
            environment,
            &args.source,
            &observation()?,
        ),
        _ => {
            let observation = observation()?;
            let written_at = SystemClock.unix_ns20()?;
            wezterm_attention::lifecycle::apply_mark_activity(
                environment,
                &args.state,
                &args.source,
                args.frame,
                args.label.as_deref(),
                args.ttl_ms,
                &observation,
                &written_at,
            )
        }
    }?;
    emit_ok(name, result, args.json)
}

fn run_doctor(
    args: &DoctorArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let root = wezterm_attention::records::state_root(environment)?;
    let (result, diagnostics) = wezterm_attention::maintenance::doctor_with_environment(
        &root,
        environment,
        Some(&WeztermPaneLister),
        Some(&SystemProcessProbe),
        &SystemProcessInspector,
    )?;
    // A probe that did not answer, or a mux that did not list its
    // panes, which its socket probe reports.
    let unavailable = diagnostics
        .iter()
        .any(|item| item.code == DiagnosticCode::ProbeUnavailable)
        || result["probes"]
            .as_array()
            .is_some_and(|probes| probes.iter().any(|probe| probe["status"] == "unavailable"));
    // A report in which no probe had anything of the user's to look at
    // found nothing wrong, but it did not find anything right either.
    // The versions probe is left out because it never says
    // unobserved: besides the schemas of the state records, it
    // compares this binary's embedded manifest with the one on disk,
    // and there is always an embedded one.
    let nothing_observed = result["probes"].as_array().is_some_and(|probes| {
        probes
            .iter()
            .filter(|probe| probe["name"] != "versions")
            .all(|probe| probe["status"] == "unobserved")
    });
    let status = if unavailable {
        "unavailable"
    } else if diagnostics.is_empty() && nothing_observed {
        "unobserved"
    } else if diagnostics.is_empty() {
        "ok"
    } else {
        "findings"
    };
    // A probe that did not answer leaves part of the report unknown.
    let complete = !unavailable;
    emit_result(name, status, complete, diagnostics, result, args.json)
}

fn run_sweep(
    args: &SweepArgs,
    name: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ExitCode, AttentionError> {
    let root = wezterm_attention::records::state_root(environment)?;
    let (result, diagnostics) = wezterm_attention::maintenance::sweep(
        &root,
        args.realm.as_deref(),
        args.apply,
        &SystemClock,
        &WeztermPaneLister,
        Some(&SystemProcessProbe),
    )?;
    let unavailable = diagnostics
        .iter()
        .any(|item| item.code == DiagnosticCode::ProbeUnavailable);
    let status = if unavailable {
        "unavailable"
    } else if diagnostics.is_empty() {
        "ok"
    } else {
        "findings"
    };
    // A probe that did not answer leaves some pane's fate undecided,
    // and an apply step that failed left its work undone.
    let complete = !unavailable && result.failed_steps == 0;
    emit_result(name, status, complete, diagnostics, result, args.json)
}

fn cli_command(with_event_help: bool) -> clap::Command {
    let mut command = Cli::command();
    if with_event_help {
        command = command.mut_subcommand("hooks", |hooks| {
            hooks.mut_subcommand("event", |event| event.after_help(provider_event_help()))
        });
    }
    command
}

fn main() -> ExitCode {
    let arguments = std::env::args_os().collect::<Vec<_>>();
    let asks_help = arguments
        .iter()
        .skip(1)
        .any(|arg| arg == "-h" || arg == "--help" || arg == "help");
    let cli = match cli_command(asks_help)
        .try_get_matches_from(&arguments)
        .and_then(|matches| <Cli as clap::FromArgMatches>::from_arg_matches(&matches))
    {
        Ok(cli) => cli,
        Err(error) => {
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                let _ = error.print();
                return ExitCode::SUCCESS;
            }
            let first = arguments.get(1).and_then(|arg| arg.to_str());
            let second = arguments.get(2).and_then(|arg| arg.to_str());
            let command = match (first, second) {
                (
                    Some(group @ "hooks"),
                    Some(sub @ ("describe" | "claim" | "publish" | "event")),
                )
                | (Some(group @ "checks"), Some(sub @ ("add" | "remove"))) => {
                    format!("{group} {sub}")
                }
                (Some(command), _) => command.to_owned(),
                _ => "attention".to_owned(),
            };
            // A provider runs `hooks event` (and would run a misspelling of
            // it), and reads exit 2 as "block": a prompt is dropped, a tool is
            // denied, a Stop hook loops on the error text. So a command line
            // it cannot parse exits like any other hook failure: 1 under
            // --strict, 0 otherwise, with the reason on stderr.
            if first == Some("hooks") && !matches!(second, Some("describe" | "claim" | "publish")) {
                let _ = error.print();
                let strict = arguments.iter().any(|argument| argument == "--strict");
                return ExitCode::from(u8::from(strict || second != Some("event")));
            }
            if query_json(&command)
                || arguments
                    .iter()
                    .skip(1)
                    .any(|argument| argument == "--json")
            {
                return emit_error(&AttentionError::usage(error.to_string()), true, &command);
            }
            let exit_code = if is_hook_command(&command) {
                1
            } else {
                error.exit_code()
            };
            let _ = error.print();
            return ExitCode::from(exit_code as u8);
        }
    };
    let (command, as_json) = invocation(&cli.command);
    match run(&cli, command) {
        Ok(code) => code,
        Err(error) => emit_error(&error, as_json, command),
    }
}

#[cfg(test)]
mod binding_field_tests {
    use super::*;
    use std::collections::BTreeSet;
    use wezterm_attention::identity::PaneAddress;
    use wezterm_attention::query::{
        BindingHealth, BindingRow, LeftBehind, PanePresence, ReaderConfidence,
    };

    #[test]
    fn binding_fields_match_serialized_row_keys() {
        let row = BindingRow {
            address: PaneAddress {
                realm_id: "a".repeat(64),
                incarnation_id: "b".repeat(64),
                pane_id: "1".into(),
            },
            launch_id: "00000000-0000-4000-8000-000000000001".into(),
            binding_id: "c".repeat(64),
            provider: "claude".into(),
            provider_session_id: "session".into(),
            binding_phase: "active".into(),
            pane_presence: PanePresence::Present,
            reader_confidence: ReaderConfidence::Confirmed,
            binding_health: BindingHealth::Valid,
            current: true,
            transcript_path: Some("/test/transcript".into()),
            cwd: Some("/test".into()),
            config_dir: Some("/test/config".into()),
            model: Some("model".into()),
            start_source: Some("startup".into()),
            left: Some(LeftBehind {
                last_activity: None,
                user_review: false,
                resumed_by: None,
            }),
        };
        let value = serde_json::to_value(row).unwrap();
        let keys: BTreeSet<_> = value.as_object().unwrap().keys().cloned().collect();
        let selectable: BTreeSet<_> = BindingField::value_variants()
            .iter()
            .map(|field| field.name())
            .collect();
        assert_eq!(keys, selectable);
        let help = bindings_help();
        for name in keys {
            assert!(help.contains(&name));
        }
    }
}
