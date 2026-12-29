use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::hook_process::{ChildSpec, ChildStop};
use crate::identity::{
    PaneAddress, effective_uid, monotonic_ns20, tty_fingerprint, tty_fingerprint_from_metadata,
};
use crate::protocol::{
    AttentionError, DiagnosticCode, Result, Verdict, manifest, parse_wire_value,
};

pub trait Clock: Send + Sync {
    fn monotonic_ns20(&self) -> Result<String>;
    fn unix_ns20(&self) -> Result<String>;
}

pub trait TtyWriter: Send + Sync {
    fn current_path(&self) -> Result<String>;
    fn controlling_path(&self) -> Result<String> {
        self.current_path()
    }
    fn fingerprint(&self, path: &str) -> Result<String>;
    fn write(&self, path: &str, data: &[u8], expected_fingerprint: &str) -> Result<()>;
}

pub trait PaneLister: Send + Sync {
    fn list(&self, socket_path: &str) -> Result<Vec<PaneRow>>;

    /// Whether the server says it has no pane `pane_id`; None when it did not
    /// answer in time. A listing names only panes in a tab, so a pane it leaves
    /// out may still run. Only `Some(true)` shows one gone.
    fn lacks(&self, _socket_path: &str, _pane_id: &str) -> Option<bool> {
        None
    }

    /// A failed listing may need independent listener evidence. Invocation
    /// wrappers cache this operation as well as the listing: connecting is
    /// work for a server even when the client closes immediately.
    fn listener_refuses(&self, socket_path: &str) -> bool {
        listener_refuses(socket_path)
    }
}

pub trait GuiWindowLister: Send + Sync {
    fn list_windows(&self, socket_path: &str) -> Result<BTreeSet<u64>>;
}

pub struct ExistingWeztermWindowLister;

impl GuiWindowLister for ExistingWeztermWindowLister {
    fn list_windows(&self, socket_path: &str) -> Result<BTreeSet<u64>> {
        parse_gui_window_ids(&list_wezterm_inventory(socket_path)?)
    }
}

pub fn parse_gui_window_ids(bytes: &[u8]) -> Result<BTreeSet<u64>> {
    #[derive(Deserialize)]
    struct Row {
        #[serde(deserialize_with = "deserialize_pane_id")]
        pane_id: String,
        window_id: u64,
    }
    let invalid = || {
        AttentionError::invalid_record("GUI inventory contains invalid pane or window identities")
    };
    if bytes.len() > manifest()?.limits.max_json_bytes {
        return Err(invalid());
    }
    let rows: Vec<Row> = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let mut panes = BTreeSet::new();
    let mut windows = BTreeSet::new();
    for row in rows {
        crate::identity::canonical_pane_id(&row.pane_id).map_err(|_| invalid())?;
        if !panes.insert(row.pane_id) {
            return Err(invalid());
        }
        windows.insert(row.window_id);
    }
    Ok(windows)
}

pub trait ProcessProbe: Send + Sync {
    fn available(&self) -> bool;
    fn presence(&self, socket_path: &str, pane_id: &str) -> Presence;
    /// Every socket and pane pair one process listing shows, so a caller with
    /// many panes to ask about can take the listing once.
    fn pane_processes(&self) -> ProcessListing {
        ProcessListing::NotOffered
    }
}

/// What a probe answers when asked for its whole listing.
///
/// The two empty-handed answers must stay apart: a probe that never lists is
/// asked one pane at a time, which is the only way it can answer; a probe
/// whose listing failed would answer a per-pane question by running the same
/// listing again, once per pane, so the caller stops asking instead.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessListing {
    /// This probe answers one pane at a time and offers no listing.
    NotOffered,
    /// This probe offers a listing and could not take one; asking it about a
    /// pane now would repeat that failure.
    Failed,
    Listed(PaneProcessSet),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Present,
    /// No process of this user carries the pair, and every one was read.
    Absent,
    /// No process that could be read carries the pair, but some could not be
    /// read -- macOS hides the environment of its own system binaries -- so
    /// one that does may have been missed. This alone never shows a pane
    /// gone.
    Unseen,
    Unavailable,
}

/// The socket and pane pairs that live processes carry in their environment,
/// and the Codex shared servers the same listing shows.
///
/// It is built from a process listing that holds every process's whole
/// environment, which is where API keys live. Only the values this crate
/// looks for are kept, and the listing is dropped when parsing returns.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PaneProcessSet {
    pairs: BTreeSet<(String, String)>,
    /// Each socket spelling a process carries, as [`resolved_path`]
    /// resolves it; `None` when its directory could not be resolved.
    resolved: BTreeMap<String, Option<PathBuf>>,
    /// Some process of this user was listed and its environment could not be
    /// read, so the pairs may be missing one.
    missed: bool,
    codex_servers: Vec<CodexServer>,
}

/// A Codex shared background server, `codex app-server ... --managed-daemon`
/// as of Codex 0.157.1.
/// A Codex session that joins one runs its hooks in it, in no pane and with
/// the environment of the terminal that started it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodexServer {
    /// The `CODEX_HOME` whose hooks it runs: its own `CODEX_HOME`, else
    /// `.codex` under its `HOME`, as Codex 0.157.1 resolves it. `None` when its
    /// environment names neither.
    pub codex_home: Option<PathBuf>,
}

/// Whether a process's arguments are those of a Codex shared server.
fn codex_shared_server<'a>(arguments: impl Iterator<Item = &'a [u8]>) -> bool {
    let (mut app_server, mut managed) = (false, false);
    for argument in arguments {
        app_server |= argument == b"app-server";
        managed |= argument == b"--managed-daemon";
    }
    app_server && managed
}

fn codex_home(codex_home: Option<&[u8]>, home: Option<&[u8]>) -> Option<PathBuf> {
    let text = |value: &[u8]| {
        std::str::from_utf8(value)
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    codex_home
        .and_then(text)
        .or_else(|| home.and_then(text).map(|home| home.join(".codex")))
}

/// A path as two spellings of it can be compared: its directory with every
/// symlink resolved, joined to its file name. The file itself is left as
/// named, because it may be the part that is gone. A realm record keeps a
/// socket path resolved, while a process keeps it as WezTerm was configured to
/// spell it, through `/tmp` on macOS or a symlinked home; as of macOS 26.7.1
/// the kernel names a file a process holds open with every symlink resolved.
pub(crate) fn resolved_path(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    let name = path.file_name()?;
    Some(fs::canonicalize(path.parent()?).ok()?.join(name))
}

impl PaneProcessSet {
    /// One line per process: its command followed by its environment.
    pub fn from_process_listing(listing: &str) -> Self {
        let mut processes = Self::default();
        for line in listing.lines() {
            if codex_shared_server(line.split(' ').map(str::as_bytes)) {
                let first = |name| environment_values(line, name).first().map(|v| v.as_bytes());
                processes.codex_servers.push(CodexServer {
                    codex_home: codex_home(first("CODEX_HOME="), first("HOME=")),
                });
            }
            let panes = environment_values(line, "WEZTERM_PANE=");
            if panes.is_empty() {
                continue;
            }
            for socket in environment_values(line, "WEZTERM_UNIX_SOCKET=") {
                for pane in &panes {
                    processes.insert(socket, pane);
                }
            }
        }
        processes
    }

    fn insert(&mut self, socket: &str, pane: &str) {
        if !self.resolved.contains_key(socket) {
            self.resolved
                .insert(socket.to_owned(), resolved_path(socket));
        }
        self.pairs.insert((socket.to_owned(), pane.to_owned()));
    }

    /// Note that a process was listed whose environment could not be read.
    fn missed_one(&mut self) {
        self.missed = true;
    }

    /// Add the pairs one process's environment holds, given as `NAME=value`
    /// entries.
    fn add_environment<'a>(&mut self, entries: impl Iterator<Item = &'a [u8]>) {
        let mut sockets = Vec::new();
        let mut panes = Vec::new();
        for entry in entries {
            if let Some(value) = entry.strip_prefix(b"WEZTERM_UNIX_SOCKET=") {
                sockets.extend(std::str::from_utf8(value).ok());
            } else if let Some(value) = entry.strip_prefix(b"WEZTERM_PANE=") {
                panes.extend(std::str::from_utf8(value).ok());
            }
        }
        for socket in &sockets {
            for pane in &panes {
                self.insert(socket, pane);
            }
        }
    }

    /// Add a Codex shared server, given its environment's `NAME=value`
    /// entries.
    fn add_codex_server<'a>(&mut self, entries: impl Iterator<Item = &'a [u8]>) {
        let (mut codex, mut home) = (None, None);
        for entry in entries {
            if let Some(value) = entry.strip_prefix(b"CODEX_HOME=") {
                codex = Some(value);
            } else if let Some(value) = entry.strip_prefix(b"HOME=") {
                home = Some(value);
            }
        }
        self.codex_servers.push(CodexServer {
            codex_home: codex_home(codex, home),
        });
    }

    /// The Codex shared servers the listing showed.
    pub fn codex_servers(&self) -> &[CodexServer] {
        &self.codex_servers
    }

    /// Never `Unavailable`: a set that exists came from a listing that was read.
    ///
    /// A pair is seen when a process carries the pane id and the same socket,
    /// spelled the same or resolving to the same path. Not seeing it is
    /// `Absent` only when every process was read and every socket carrying
    /// that pane id could be compared; otherwise it is `Unseen`.
    pub fn presence(&self, socket_path: &str, pane_id: &str) -> Presence {
        let wanted = resolved_path(socket_path).unwrap_or_else(|| PathBuf::from(socket_path));
        let mut undecided = false;
        for (socket, _) in self.pairs.iter().filter(|(_, pane)| pane == pane_id) {
            if socket == socket_path {
                return Presence::Present;
            }
            match self.resolved.get(socket) {
                Some(Some(carried)) if *carried == wanted => return Presence::Present,
                Some(Some(_)) => {}
                _ => undecided = true,
            }
        }
        if undecided || self.missed {
            Presence::Unseen
        } else {
            Presence::Absent
        }
    }
}

pub struct RuntimePorts<'a> {
    pub clock: &'a dyn Clock,
    pub tty: &'a dyn TtyWriter,
    pub panes: &'a dyn PaneLister,
    pub processes: &'a dyn ProcessInspector,
    pub followers: &'a dyn TurnFollowers,
}

/// Starts a turn follower without waiting for it.
pub trait TurnFollowers {
    fn start(
        &self,
        request: &crate::turn_follower::FollowRequest,
        env: &BTreeMap<String, String>,
    ) -> Result<()>;
}

/// Starts this executable as `attention hooks follow-turn`, in a process
/// group of its own, with no standard streams and only the variables that
/// name the state root.
///
/// As of Codex 0.162.0 a hook's output is read until it closes, so a follower
/// that kept the hook's stdout or stderr would hold the hook open; a hook
/// that has completed may leave such a helper running.
pub struct SpawnedFollowers;

impl TurnFollowers for SpawnedFollowers {
    fn start(
        &self,
        request: &crate::turn_follower::FollowRequest,
        env: &BTreeMap<String, String>,
    ) -> Result<()> {
        let request = serde_json::to_string(request).map_err(AttentionError::record_json)?;
        follower_command(&request, env)
            .and_then(|mut command| command.spawn())
            .map(drop)
            .map_err(|_| {
                AttentionError::probe_unavailable("the turn follower could not be started")
            })
    }
}

/// The command [`SpawnedFollowers`] runs for the encoded `request`. A
/// state-root variable held as [`crate::records::NOT_UTF8`] is left out: it
/// cannot have decided the root this hook resolved, and its NUL cannot be put
/// in an environment.
fn follower_command(request: &str, env: &BTreeMap<String, String>) -> std::io::Result<Command> {
    let mut command = Command::new(env::current_exe()?);
    command
        .args(["hooks", "follow-turn", request])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    for name in std::iter::once("HOME").chain(crate::records::STATE_ROOT_VARIABLES) {
        if let Some(value) = env
            .get(name)
            .filter(|value| *value != crate::records::NOT_UTF8)
        {
            command.env(name, value);
        }
    }
    Ok(command)
}

/// Starts nothing: for callers with no turn to follow.
pub struct NoTurnFollowers;

impl TurnFollowers for NoTurnFollowers {
    fn start(
        &self,
        _: &crate::turn_follower::FollowRequest,
        _: &BTreeMap<String, String>,
    ) -> Result<()> {
        Ok(())
    }
}

/// A process's controlling terminal as the kernel records it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControllingTerminal {
    /// The terminal's device number.
    Device(u64),
    /// The process has no controlling terminal.
    Absent,
    /// The kernel's answer does not say which: the process is marked as
    /// having a terminal and no device is named, or its session is outside
    /// this process's pid namespace.
    Unknown,
}

/// When a process started, as the kernel records it: since the epoch on macOS,
/// since boot on Linux. Within one boot it tells two processes that held one
/// pid apart; [`ProcessInspector::started_since_epoch`] gives a time to
/// compare with a clock.
///
/// Linux keeps no wall-clock start. One worked out from the boot time moves
/// when the clock is set, and a process that still runs would then read as
/// another one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessStart {
    pub seconds: u64,
    pub microseconds: u32,
}

/// What the kernel says of one live or zombie process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessFacts {
    pub parent_pid: i32,
    pub process_group: i32,
    pub terminal: ControllingTerminal,
    /// The foreground process group of the controlling terminal. It means
    /// nothing unless `terminal` names a device.
    pub terminal_foreground_group: i32,
    /// The effective user id.
    pub uid: u32,
    pub start: ProcessStart,
    pub traced: bool,
    pub zombie: bool,
}

/// The answer to one question about a pid.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessRead {
    Found(ProcessFacts),
    /// No process has this pid.
    Gone,
    /// The question could not be answered: the call failed, was refused, or
    /// returned less or other than one whole record for this pid.
    Unknown,
}

/// A regular file a process holds open, as the kernel names it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenFile {
    /// The name the kernel keeps for it, which is the name it last had once it
    /// was removed or renamed over (macOS 26.7.1, Linux 6.8).
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
}

/// The kernel's process table and terminal devices, as the claim an agent
/// makes from its own hook needs them.
pub trait ProcessInspector: Send + Sync {
    /// Whether this platform lets an agent claim a pane from its own hook:
    /// where its process reads answer. The agent of an event that inherited a
    /// launch id is checked only here too.
    fn self_claim_supported(&self) -> bool;
    fn own_pid(&self) -> i32;
    fn process(&self, pid: i32) -> ProcessRead;
    /// `start`, as [`Self::process`] gave it, in time since the epoch, or
    /// `None` when the clock cannot be read.
    fn started_since_epoch(&self, start: ProcessStart) -> Option<Duration> {
        Some(Duration::new(start.seconds, start.microseconds * 1_000))
    }
    /// The kernel's id for the current boot as a lowercase UUID, or `None`
    /// when it cannot be read or is not a UUID.
    fn boot_session(&self) -> Option<String>;
    /// The device number of the terminal at `path`, or `None` unless it is a
    /// character device this user owns.
    fn terminal_device(&self, path: &str) -> Option<u64>;
    /// The namespace this process's pids are counted in, where the platform
    /// has more than one: a pid says nothing in another.
    fn pid_namespace(&self) -> Option<u64> {
        None
    }
    /// Whether `path` names one terminal here and in the mux server that
    /// listens at `socket_path`, or `None` when either side cannot be
    /// read. A container can have terminals of its own under the server's
    /// names, with the same device numbers.
    fn server_shares_terminal(&self, _socket_path: &str, _path: &str) -> Option<bool> {
        Some(true)
    }
    /// The regular files `pid` holds open, or `None` when they cannot be
    /// listed.
    fn open_files(&self, _pid: i32) -> Option<Vec<OpenFile>> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProcessInspector;

impl ProcessInspector for SystemProcessInspector {
    fn self_claim_supported(&self) -> bool {
        cfg!(any(target_os = "macos", target_os = "linux"))
    }

    fn own_pid(&self) -> i32 {
        i32::try_from(std::process::id()).unwrap_or(0)
    }

    fn process(&self, pid: i32) -> ProcessRead {
        read_process(pid)
    }

    #[cfg(target_os = "linux")]
    fn started_since_epoch(&self, start: ProcessStart) -> Option<Duration> {
        use crate::identity::clock_ns;
        // The start counts from boot through any suspension, as CLOCK_BOOTTIME does.
        let booted =
            clock_ns(libc::CLOCK_REALTIME)?.checked_sub(clock_ns(libc::CLOCK_BOOTTIME)?)? / 1_000;
        let started =
            booted + u128::from(start.seconds) * 1_000_000 + u128::from(start.microseconds);
        u64::try_from(started).ok().map(Duration::from_micros)
    }

    fn boot_session(&self) -> Option<String> {
        read_boot_session()
    }

    fn terminal_device(&self, path: &str) -> Option<u64> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let metadata = fs::metadata(path).ok()?;
        (metadata.file_type().is_char_device() && metadata.uid() == effective_uid())
            .then(|| u64::from(metadata.rdev() as u32))
    }

    #[cfg(target_os = "linux")]
    fn pid_namespace(&self) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        Some(fs::metadata("/proc/self/ns/pid").ok()?.ino())
    }

    #[cfg(target_os = "linux")]
    fn server_shares_terminal(&self, socket_path: &str, path: &str) -> Option<bool> {
        let here = tty_fingerprint(path).ok()?;
        let server = server_pid(socket_path)?;
        if server == 0 {
            return Some(false);
        }
        // Its `root` leads through the mounts the server itself sees.
        match fs::metadata(format!("/proc/{server}/root{path}")) {
            Ok(there) => Some(tty_fingerprint_from_metadata(&there).ok()? == here),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    }

    fn open_files(&self, pid: i32) -> Option<Vec<OpenFile>> {
        read_open_files(pid)
    }
}

/// `sizeof(struct kinfo_proc)` on 64-bit macOS, and the offsets of the fields
/// read from it, from `<sys/sysctl.h>` and `<sys/proc.h>`: `kp_proc` is the
/// 296-byte `struct extern_proc`, `kp_eproc` the 352-byte `struct eproc`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod kinfo {
    pub const SIZE: usize = 648;
    pub const START_SECONDS: usize = 0;
    pub const START_MICROSECONDS: usize = 8;
    pub const FLAG: usize = 32;
    pub const STAT: usize = 36;
    pub const PID: usize = 40;
    pub const EFFECTIVE_UID: usize = 420;
    pub const PARENT_PID: usize = 560;
    pub const PROCESS_GROUP: usize = 564;
    pub const TERMINAL_DEVICE: usize = 572;
    pub const TERMINAL_GROUP: usize = 576;
    /// `P_CONTROLT`: the process has a controlling terminal.
    pub const CONTROLLING_TERMINAL: i32 = 0x2;
    /// `P_TRACED`: a debugger is attached.
    pub const TRACED: i32 = 0x800;
    /// `SZOMB`: exited and not yet reaped.
    pub const ZOMBIE: i8 = 5;
    /// `NODEV`: the device a process without a terminal reports.
    pub const NO_DEVICE: i32 = -1;
}

/// One `kinfo_proc` for `pid`, as `sysctl` returned it in `buffer`.
///
/// No bytes is the kernel's answer for a pid no process has. Anything but one
/// whole record naming `pid` answers nothing.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_kinfo_proc(buffer: &[u8], pid: i32) -> ProcessRead {
    if buffer.is_empty() {
        return ProcessRead::Gone;
    }
    let Ok(record) = <&[u8; kinfo::SIZE]>::try_from(buffer) else {
        return ProcessRead::Unknown;
    };
    let i32_at = |offset: usize| i32::from_ne_bytes(std::array::from_fn(|i| record[offset + i]));
    let seconds = i64::from_ne_bytes(std::array::from_fn(|i| record[kinfo::START_SECONDS + i]));
    let microseconds = i32_at(kinfo::START_MICROSECONDS);
    let (Ok(seconds), Ok(microseconds)) = (u64::try_from(seconds), u32::try_from(microseconds))
    else {
        return ProcessRead::Unknown;
    };
    if i32_at(kinfo::PID) != pid || microseconds >= 1_000_000 {
        return ProcessRead::Unknown;
    }
    let flag = i32_at(kinfo::FLAG);
    let device = i32_at(kinfo::TERMINAL_DEVICE);
    let terminal = if device != kinfo::NO_DEVICE {
        ControllingTerminal::Device(u64::from(device as u32))
    } else if flag & kinfo::CONTROLLING_TERMINAL == 0 {
        ControllingTerminal::Absent
    } else {
        ControllingTerminal::Unknown
    };
    ProcessRead::Found(ProcessFacts {
        parent_pid: i32_at(kinfo::PARENT_PID),
        process_group: i32_at(kinfo::PROCESS_GROUP),
        terminal,
        terminal_foreground_group: i32_at(kinfo::TERMINAL_GROUP),
        uid: i32_at(kinfo::EFFECTIVE_UID) as u32,
        start: ProcessStart {
            seconds,
            microseconds,
        },
        traced: flag & kinfo::TRACED != 0,
        zombie: record[kinfo::STAT] as i8 == kinfo::ZOMBIE,
    })
}

#[cfg(target_os = "macos")]
fn read_process(pid: i32) -> ProcessRead {
    if pid <= 0 {
        return ProcessRead::Unknown;
    }
    with_kinfo_proc(pid, |bytes| parse_kinfo_proc(bytes, pid)).unwrap_or(ProcessRead::Unknown)
}

/// Hand `read` the bytes `sysctl` returns as `pid`'s `kinfo_proc`, or give
/// `None` when the call fails.
#[cfg(target_os = "macos")]
fn with_kinfo_proc<T>(pid: i32, read: impl FnOnce(&[u8]) -> T) -> Option<T> {
    // Aligned for the record's eight-byte fields; one spare word shows a
    // record larger than the one this code reads.
    let mut buffer = [0_u64; kinfo::SIZE / 8 + 1];
    let mut size = std::mem::size_of_val(&buffer);
    let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    // SAFETY: `name` holds the 4 integers the call is told of, `buffer` is
    // writable for the `size` bytes it is told of, and no new value is set.
    if unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            4,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    // SAFETY: the slice starts at `buffer`, which outlives it, covers no more
    // than its bytes, and every byte of a `u64` array is an initialized `u8`.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr().cast::<u8>(),
            size.min(std::mem::size_of_val(&buffer)),
        )
    };
    Some(read(bytes))
}

/// One process from the `stat` and `status` files Linux keeps for `pid` under
/// `/proc`, laid out as proc_pid_stat(5) and proc_pid_status(5) describe.
///
/// `stat` puts the command name in parentheses and escapes nothing in it, so
/// its fields are counted from the last `)`. `/proc` also answers for a
/// thread's id, which names no process. Anything but a whole record for `pid`
/// answers nothing.
///
/// A session, group or parent outside the reader's pid namespace is printed as
/// 0. A process on a terminal whose session is outside cannot be placed there:
/// its group and the terminal's foreground group can both read 0 while being different groups.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_files(stat: &[u8], status: &[u8], pid: i32, ticks_per_second: u64) -> ProcessRead {
    let parsed = || {
        let named = std::str::from_utf8(stat.split(|byte| *byte == b' ').next()?).ok()?;
        let after_name = stat.iter().rposition(|byte| *byte == b')')? + 1;
        let fields: Vec<&str> = std::str::from_utf8(&stat[after_name..])
            .ok()?
            .split_ascii_whitespace()
            .collect();
        // The state is field 3, the first after the name.
        let field = |number: usize| fields.get(number - 3).copied();
        let number = |at: usize| field(at)?.parse::<i32>().ok();
        let status_line = |name: &str| {
            status
                .split(|byte| *byte == b'\n')
                .find_map(|line| line.strip_prefix(name.as_bytes()))
                .and_then(|values| std::str::from_utf8(values).ok())
        };
        if named.parse::<i32>().ok()? != pid {
            return None;
        }
        if status_line("Tgid:")?.trim().parse::<i32>().ok()? != pid {
            return Some(ProcessRead::Gone);
        }
        let ticks = field(22)?.parse::<u64>().ok()?;
        let microseconds = (ticks % ticks_per_second) * 1_000_000 / ticks_per_second;
        Some(ProcessRead::Found(ProcessFacts {
            parent_pid: number(4)?,
            process_group: number(5)?,
            // The kernel prints the device number as a signed integer, and 0
            // for a process without a terminal.
            terminal: match (number(7)?, number(6)?) {
                (0, _) => ControllingTerminal::Absent,
                (_, 0) => ControllingTerminal::Unknown,
                (device, _) => ControllingTerminal::Device(u64::from(device as u32)),
            },
            terminal_foreground_group: number(8)?,
            // The real, effective, saved and filesystem ids, in that order.
            uid: status_line("Uid:")?
                .split_ascii_whitespace()
                .nth(1)?
                .parse()
                .ok()?,
            start: ProcessStart {
                seconds: ticks / ticks_per_second,
                microseconds: u32::try_from(microseconds).ok()?,
            },
            traced: status_line("TracerPid:")?.trim() != "0",
            zombie: matches!(field(3)?, "Z" | "X"),
        }))
    };
    parsed().unwrap_or(ProcessRead::Unknown)
}

#[cfg(target_os = "linux")]
fn read_process(pid: i32) -> ProcessRead {
    if pid <= 0 {
        return ProcessRead::Unknown;
    }
    // A `/proc` mounted with `hidepid`, or not mounted, names no process that
    // may still run, so a missing directory alone does not show one gone.
    let unread = || match pid_state(pid) {
        PidState::Exited => ProcessRead::Gone,
        PidState::Running | PidState::Unknown => ProcessRead::Unknown,
    };
    // SAFETY: `sysconf` takes no pointers and only reads a setting.
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let Some(ticks_per_second) = u64::try_from(ticks_per_second).ok().filter(|t| *t > 0) else {
        return ProcessRead::Unknown;
    };
    // An open directory stays the one process's: once that has gone, reads
    // through it fail, whatever process took the pid. So both files describe
    // one process.
    let Ok(directory) = File::open(format!("/proc/{pid}")) else {
        return unread();
    };
    let read = |name: &str| fs::read(format!("/proc/self/fd/{}/{name}", directory.as_raw_fd()));
    match (read("stat"), read("status")) {
        (Ok(stat), Ok(status)) => parse_proc_files(&stat, &status, pid, ticks_per_second),
        _ => unread(),
    }
}

/// `struct vnode_fdinfowithpath` from `<sys/proc_info.h>`, which `libc`
/// 0.2.189 does not define: the descriptor's 24-byte `struct proc_fileinfo`,
/// not read here, then its vnode and path.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodeDescriptor {
    _file: [u64; 3],
    vnode: libc::vnode_info_path,
}

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<VnodeDescriptor>() == 1200);

/// `PROC_PIDFDVNODEPATHINFO`, the `proc_pidfdinfo` flavor that answers a
/// [`VnodeDescriptor`], which `libc` 0.2.189 does not define either.
#[cfg(target_os = "macos")]
const VNODE_PATH_FLAVOR: libc::c_int = 2;

#[cfg(target_os = "macos")]
fn read_open_files(pid: i32) -> Option<Vec<OpenFile>> {
    use std::mem::size_of;
    use std::os::unix::ffi::OsStrExt;
    if pid <= 0 {
        return None;
    }
    // SAFETY: a null buffer of size 0 asks only for the size the list needs.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let needed = usize::try_from(needed).ok().filter(|bytes| *bytes > 0)?;
    // Room for descriptors opened between the two calls.
    let mut descriptors = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        needed / size_of::<libc::proc_fdinfo>() + 32
    ];
    let capacity =
        libc::c_int::try_from(descriptors.len() * size_of::<libc::proc_fdinfo>()).ok()?;
    // SAFETY: `descriptors` is writable for the `capacity` bytes the call is
    // told of.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            descriptors.as_mut_ptr().cast(),
            capacity,
        )
    };
    let written = usize::try_from(written).ok().filter(|bytes| *bytes > 0)?;
    descriptors.truncate(written / size_of::<libc::proc_fdinfo>());
    let files = descriptors
        .iter()
        .filter(|descriptor| {
            libc::c_int::try_from(descriptor.proc_fdtype) == Ok(libc::PROX_FDTYPE_VNODE)
        })
        .filter_map(|descriptor| {
            let mut info = std::mem::MaybeUninit::<VnodeDescriptor>::zeroed();
            let size = libc::c_int::try_from(size_of::<VnodeDescriptor>()).ok()?;
            // SAFETY: `info` is writable for the `size` bytes the call is told
            // of.
            let read = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    descriptor.proc_fd,
                    VNODE_PATH_FLAVOR,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            if read != size {
                return None;
            }
            // SAFETY: the call filled all of it, and it began zeroed, which is
            // a valid value of every field.
            let info = unsafe { info.assume_init_ref() };
            let stat = &info.vnode.vip_vi.vi_stat;
            if stat.vst_mode & libc::S_IFMT != libc::S_IFREG {
                return None;
            }
            let path: Vec<u8> = info
                .vnode
                .vip_path
                .iter()
                .flatten()
                .map(|byte| *byte as u8)
                .take_while(|byte| *byte != 0)
                .collect();
            Some(OpenFile {
                path: PathBuf::from(OsStr::from_bytes(&path)),
                device: u64::from(stat.vst_dev),
                inode: stat.vst_ino,
            })
        })
        .collect();
    Some(files)
}

#[cfg(target_os = "linux")]
fn read_open_files(pid: i32) -> Option<Vec<OpenFile>> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    if pid <= 0 {
        return None;
    }
    let files = fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            // The process can close this descriptor and give its number to
            // another file at any moment, so both facts are read from one
            // reference held here. The link leads to the open file itself,
            // whatever its path names now, and O_PATH does not open it.
            let held = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(entry.path())
                .ok()?;
            let metadata = held.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            let named = fs::read_link(format!("/proc/self/fd/{}", held.as_raw_fd())).ok()?;
            let same_file = |path: &Path| {
                fs::symlink_metadata(path)
                    .is_ok_and(|at| (at.dev(), at.ino()) == (metadata.dev(), metadata.ino()))
            };
            // The kernel marks a name that was removed or renamed over, and a
            // file's own name can end the same way.
            let path = match named.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
                Some(last) if !same_file(&named) => PathBuf::from(OsStr::from_bytes(last)),
                _ => named,
            };
            Some(OpenFile {
                path,
                device: u64::from(metadata.dev() as u32),
                inode: metadata.ino(),
            })
        })
        .collect();
    Some(files)
}

/// A boot session id as the kernel gives it: a hyphenated UUID, in either
/// case, with or without a C string's terminating NUL.
fn parse_boot_session(bytes: &[u8]) -> Option<String> {
    let bytes = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    let text = std::str::from_utf8(bytes).ok()?;
    let parsed = uuid::Uuid::parse_str(text).ok()?;
    let canonical = parsed.hyphenated().to_string();
    canonical.eq_ignore_ascii_case(text).then_some(canonical)
}

#[cfg(target_os = "macos")]
fn read_boot_session() -> Option<String> {
    let mut buffer = [0_u8; 64];
    let mut size = buffer.len();
    let name = c"kern.bootsessionuuid";
    // SAFETY: `name` is a NUL-terminated C string, `buffer` is writable for
    // the `size` bytes it is told of, and no new value is set.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    parse_boot_session(&buffer[..size.min(buffer.len())])
}

#[cfg(target_os = "linux")]
fn read_boot_session() -> Option<String> {
    let id = fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    parse_boot_session(id.strip_suffix(b"\n")?)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PaneRow {
    #[serde(deserialize_with = "deserialize_pane_id")]
    pub pane_id: String,
    pub tty_name: Option<String>,
}

fn deserialize_pane_id<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum PaneId {
        String(String),
        Number(u64),
    }
    Ok(match PaneId::deserialize(deserializer)? {
        PaneId::String(value) => value,
        PaneId::Number(value) => value.to_string(),
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn monotonic_ns20(&self) -> Result<String> {
        monotonic_ns20()
    }

    fn unix_ns20(&self) -> Result<String> {
        let duration = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| {
                AttentionError::new(DiagnosticCode::ClockSkew, "wall clock precedes Unix epoch")
            })?;
        Ok(format!("{:020}", duration.as_nanos()))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemTtyWriter;

const TTY_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

fn write_tty_with_deadline(file: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    let mut written = 0;
    let result = write_before(file, data, &mut written, Instant::now() + TTY_WRITE_TIMEOUT);
    if result.is_err() {
        let closing = cut_sequence_closing(data, written);
        if !closing.is_empty() {
            // Best effort, under a deadline of its own: a tty still stalled
            // takes nothing, and the sequence stays open as it would have.
            let mut closed = 0;
            let _ = write_before(
                file,
                closing,
                &mut closed,
                Instant::now() + TTY_WRITE_TIMEOUT,
            );
        }
    }
    result
}

/// Write `data[*written..]` until it is all written or `deadline` passes,
/// counting progress in `written` either way.
fn write_before(
    file: &mut impl Write,
    data: &[u8],
    written: &mut usize,
    deadline: Instant,
) -> std::io::Result<()> {
    while *written < data.len() {
        match file.write(&data[*written..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "tty write made no progress",
                ));
            }
            Ok(count) => *written += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "tty write timed out",
                    ));
                }
                thread::sleep((deadline - now).min(Duration::from_millis(5)));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// What to write after the first `written` bytes of a publication so the
/// terminal closes the sequence the cut left open without applying it.
///
/// A terminal applies an OSC when anything ends it -- BEL, ST, and in
/// WezTerm's parser also CAN, SUB or the next ESC, such as the colour codes
/// of the next prompt. Ended as it stands, a cut publication is applied
/// truncated, and a base64 value cut at a four-character boundary decodes to
/// a valid shorter value: pane 1234 would publish as pane 123. So a byte
/// that is not base64 goes first, which makes the whole sequence fail to
/// parse, and then BEL ends it. A cut right after ESC is completed as ST,
/// which does nothing. A cut between sequences needs nothing.
fn cut_sequence_closing(data: &[u8], written: usize) -> &'static [u8] {
    let sent = &data[..written.min(data.len())];
    let Some(start) = sent.iter().rposition(|byte| *byte == 0x1b) else {
        return b"";
    };
    if sent[start..].contains(&0x07) {
        b""
    } else if start + 1 == sent.len() {
        b"\\"
    } else {
        b"!\x07"
    }
}

impl SystemTtyWriter {
    pub fn validate_opened(file: &File, expected_fingerprint: &str) -> Result<()> {
        let metadata = file.metadata().map_err(|_| {
            AttentionError::new(
                DiagnosticCode::UnsafeTty,
                "opened tty could not be inspected",
            )
        })?;
        let actual = tty_fingerprint_from_metadata(&metadata)?;
        if actual != expected_fingerprint {
            return Err(AttentionError::new(
                DiagnosticCode::UnsafeTty,
                "opened tty identity does not match validation",
            ));
        }
        Ok(())
    }

    fn write_with_open(
        &self,
        path: &str,
        data: &[u8],
        expected_fingerprint: &str,
        open: impl FnOnce(&str) -> std::io::Result<File>,
    ) -> Result<()> {
        if tty_fingerprint(path)? != expected_fingerprint {
            return Err(AttentionError::new(
                DiagnosticCode::UnsafeTty,
                "tty identity changed before publication",
            ));
        }
        let mut file = open(path).map_err(|_| {
            AttentionError::new(
                DiagnosticCode::UnsafeTty,
                "tty could not be opened for publication",
            )
        })?;
        Self::validate_opened(&file, expected_fingerprint)?;
        write_tty_with_deadline(&mut file, data).map_err(|_| {
            AttentionError::new(DiagnosticCode::UnsafeTty, "tty publication was incomplete")
        })
    }
}

impl TtyWriter for SystemTtyWriter {
    fn current_path(&self) -> Result<String> {
        tty_name_for_fd(libc::STDIN_FILENO)
    }

    fn controlling_path(&self) -> Result<String> {
        let terminal = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
            .open("/dev/tty")
            .map_err(|_| {
                AttentionError::new(
                    DiagnosticCode::UnsafeTty,
                    "controlling terminal is unavailable",
                )
            })?;
        tty_name_for_fd(terminal.as_raw_fd())
    }

    fn fingerprint(&self, path: &str) -> Result<String> {
        tty_fingerprint(path)
    }

    fn write(&self, path: &str, data: &[u8], expected_fingerprint: &str) -> Result<()> {
        self.write_with_open(path, data, expected_fingerprint, |path| {
            OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(path)
        })
    }
}

fn tty_name_for_fd(fd: libc::c_int) -> Result<String> {
    ttyname(fd)
        .ok_or_else(|| AttentionError::new(DiagnosticCode::UnsafeTty, "stdin is not a terminal"))?
}

/// The terminal path behind `fd`, or `None` when it is not a terminal.
///
/// The buffer is bytes and only its pointer is cast, because `c_char` is `i8`
/// on some targets and `u8` on others (aarch64 Linux among them).
fn ttyname(fd: libc::c_int) -> Option<Result<String>> {
    let mut buffer = vec![0_u8; 4096];
    // SAFETY: `buffer` is writable for the `buffer.len()` bytes the call is
    // told of. A descriptor that is not a terminal only makes it fail.
    let result =
        unsafe { libc::ttyname_r(fd, buffer.as_mut_ptr().cast::<libc::c_char>(), buffer.len()) };
    if result != 0 {
        return None;
    }
    let length = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    buffer.truncate(length);
    Some(
        String::from_utf8(buffer)
            .map_err(|_| AttentionError::new(DiagnosticCode::UnsafeTty, "tty path is not UTF-8")),
    )
}

/// Lists a mux's panes through `wezterm cli list`. It never starts a server.
#[derive(Clone, Copy, Debug, Default)]
pub struct WeztermPaneLister;

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProcessProbe;

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn named_wezterm(path: &Path) -> bool {
    path.file_name() == Some(OsStr::new("wezterm"))
}

/// The id of the named group, when this system has one.
fn group_id(name: &str) -> Option<libc::gid_t> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut size = 4096;
    while size <= 1 << 20 {
        // SAFETY: `libc::group` holds only integers and pointers, and all
        // zero bytes is a valid value for each (null, for the pointers).
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut buffer = vec![0_u8; size];
        let mut found: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `name` is a NUL-terminated C string, `group` and `found` are
        // live locals, and `buffer` is writable for the length the call is
        // told of. Afterwards only `gr_gid`, a plain integer, is read.
        let status = unsafe {
            libc::getgrnam_r(
                name.as_ptr(),
                &mut group,
                buffer.as_mut_ptr().cast::<libc::c_char>(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE {
            size *= 4;
            continue;
        }
        return (status == 0 && !found.is_null()).then_some(group.gr_gid);
    }
    None
}

/// One directory or file on the way from a candidate up to `/`.
#[derive(Clone, Copy, Debug)]
struct Ancestor {
    owner: libc::uid_t,
    group: libc::gid_t,
    mode: u32,
    is_dir: bool,
}

/// Whether a candidate that did not come from PATH may be run.
///
/// Every directory from the file up to `/` must be owned by root or by this
/// user and writable by nobody else, so no other account could have put the
/// file there. The one relaxation is a root-owned directory whose group is
/// `admin` or `wheel`: macOS ships `/Applications` as root:admin 0775, and an
/// administrator can already replace anything on the machine.
fn is_trusted_fallback(path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if !named_wezterm(path) {
        return false;
    }
    let Ok(canonical) = fs::canonicalize(path) else {
        return false;
    };
    if !named_wezterm(&canonical) || !is_executable(&canonical) {
        return false;
    }
    let mut ancestry = Vec::new();
    for component in canonical.ancestors() {
        let Ok(metadata) = fs::metadata(component) else {
            return false;
        };
        ancestry.push(Ancestor {
            owner: metadata.uid(),
            group: metadata.gid(),
            mode: metadata.permissions().mode(),
            is_dir: metadata.is_dir(),
        });
    }
    let administrators = [group_id("admin"), group_id("wheel")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    ancestry_is_trusted(&ancestry, effective_uid(), &administrators)
}

fn ancestry_is_trusted(
    ancestry: &[Ancestor],
    current_uid: libc::uid_t,
    administrators: &[libc::gid_t],
) -> bool {
    ancestry.iter().all(|ancestor| {
        let owned = ancestor.owner == 0 || ancestor.owner == current_uid;
        let administered =
            ancestor.owner == 0 && ancestor.is_dir && administrators.contains(&ancestor.group);
        owned && ancestor.mode & 0o002 == 0 && (ancestor.mode & 0o020 == 0 || administered)
    })
}

/// Find the `wezterm` CLI.
///
/// Candidates, in order: `wezterm` in each absolute PATH entry; `wezterm` in
/// `executable_dir` (WezTerm's `WEZTERM_EXECUTABLE_DIR`); `wezterm` beside
/// `executable` (WezTerm's `WEZTERM_EXECUTABLE`); then `fallbacks`. Every
/// candidate after PATH must pass the ownership check above.
///
/// Only a file named exactly `wezterm` is ever returned. WezTerm sets
/// `WEZTERM_EXECUTABLE` in each pane to the GUI or the mux server, never to
/// the CLI; the GUI rejects `cli ... list`, and the mux server runs it as a
/// program after binding the default socket in place of a live server's, so
/// that variable only says which directory to look in. A relative PATH entry
/// names whatever directory the caller happens to be in, so it is skipped.
pub fn resolve_wezterm_executable(
    path_value: Option<&OsStr>,
    executable_dir: Option<&OsStr>,
    executable: Option<&OsStr>,
    fallbacks: &[PathBuf],
) -> Result<PathBuf> {
    if let Some(paths) = path_value {
        for directory in env::split_paths(&paths) {
            let candidate = directory.join("wezterm");
            if directory.is_absolute() && is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    let beside_running = [
        executable_dir.map(PathBuf::from),
        executable
            .map(Path::new)
            .and_then(Path::parent)
            .map(Path::to_path_buf),
    ];
    let installed = beside_running
        .into_iter()
        .flatten()
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("wezterm"))
        .chain(fallbacks.iter().cloned());
    for candidate in installed {
        if is_trusted_fallback(&candidate) {
            return Ok(candidate);
        }
    }
    Err(AttentionError::new(
        DiagnosticCode::RealmUnavailable,
        "wezterm executable was not found",
    ))
}

pub fn wezterm_executable() -> Result<PathBuf> {
    resolve_wezterm_executable(
        env::var_os("PATH").as_deref(),
        env::var_os("WEZTERM_EXECUTABLE_DIR").as_deref(),
        env::var_os("WEZTERM_EXECUTABLE").as_deref(),
        &[PathBuf::from(
            "/Applications/WezTerm.app/Contents/MacOS/wezterm",
        )],
    )
}

pub fn parse_pane_rows(bytes: &[u8]) -> Result<Vec<PaneRow>> {
    if bytes.len() > manifest()?.limits.max_json_bytes {
        return Err(AttentionError::invalid_record(
            "wezterm cli list exceeded its JSON bound",
        ));
    }
    serde_json::from_slice::<Vec<PaneRow>>(bytes)
        .map_err(|_| AttentionError::invalid_record("wezterm cli list returned malformed rows"))
}

impl PaneLister for WeztermPaneLister {
    fn list(&self, socket_path: &str) -> Result<Vec<PaneRow>> {
        parse_pane_rows(&list_wezterm_inventory(socket_path)?)
    }

    fn lacks(&self, socket_path: &str, pane_id: &str) -> Option<bool> {
        let executable = wezterm_executable().ok()?;
        // The shell drops the pane's text and hands over the error text alone.
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "exec \"$0\" \"$@\" 2>&1 >/dev/null"])
            .arg(executable)
            .args(["--skip-config", "cli", "--prefer-mux", "--no-auto-start"])
            .args(["get-text", "--pane-id", pane_id])
            .env_clear()
            .env("WEZTERM_UNIX_SOCKET", socket_path);
        let ChildStop::Exited { status, stdout, .. } =
            run_child(command, MAX_ERROR_TEXT, CHILD_DEADLINE)
        else {
            return None;
        };
        Some(!status.success() && names_missing_pane(&String::from_utf8_lossy(&stdout), pane_id))
    }
}

/// How much error text `get-text` may write before its answer is not read.
const MAX_ERROR_TEXT: usize = 64 * 1024;

/// Whether WezTerm's error text says the server has no pane `pane_id`, as of
/// WezTerm 20260905-195314-b99b1ca2. A failure to connect says something else.
fn names_missing_pane(error: &str, pane_id: &str) -> bool {
    let sentence = format!("no such pane {pane_id}");
    error
        .split(sentence.as_str())
        .skip(1)
        .any(|rest| !rest.starts_with(|next: char| next.is_ascii_digit()))
}

/// Whether the socket file at `socket_path` refuses a connection now. That
/// never shows its server exited: macOS refuses a connection to a live
/// listener whose accept queue is full, and WezTerm stops accepting on its
/// first accept error while the server and its panes run on. It says only
/// that nothing will answer there. A path this check cannot name does not
/// count, and only `ECONNREFUSED` does. The connect does not block, so a
/// listener with a full backlog cannot stall a read.
pub(crate) fn listener_refuses(socket_path: &str) -> bool {
    connect_now(socket_path).is_err_and(|error| error.raw_os_error() == Some(libc::ECONNREFUSED))
}

/// The process listening at `socket_path`, as this process's pid namespace
/// numbers it: 0 for one outside it.
#[cfg(target_os = "linux")]
fn server_pid(socket_path: &str) -> Option<i32> {
    let socket = connect_now(socket_path).ok()?;
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `peer` is writable for the `size` bytes the call is told of, and
    // `socket` stays open past it.
    let read = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut size,
        )
    };
    (read == 0).then_some(peer.pid)
}

/// Connect to the Unix socket at `socket_path` without waiting for a listener
/// whose queue is full.
fn connect_now(socket_path: &str) -> std::io::Result<std::os::fd::OwnedFd> {
    let bytes = socket_path.as_bytes();
    // SAFETY: `sockaddr_un` holds only integers and a byte array, and all zero
    // bytes is a valid value for each.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: `socket` takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `socket` just returned `fd`, so it is open and nothing else owns
    // it. `OwnedFd` closes it on every return.
    let socket = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    // SAFETY: `fcntl` with these commands takes no pointers, and `fd` stays
    // open while `socket` lives.
    let prepared = unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0
            && libc::fcntl(
                fd,
                libc::F_SETFL,
                libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
            ) == 0
    };
    if !prepared {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `address` is a fully initialized `sockaddr_un` that outlives the
    // call, and the length passed is its size.
    let connected = unsafe {
        libc::connect(
            fd,
            (&address as *const libc::sockaddr_un).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if connected == 0 {
        Ok(socket)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Whether `socket_path` names a WezTerm GUI's own socket, `gui-sock-<pid>`,
/// and that process has exited. A GUI's local panes end with the GUI, so
/// none of them can still run. A pid that answers, or one this user may not
/// signal, may be the GUI, or a process that took its number: neither shows
/// the GUI gone.
pub(crate) fn gui_process_exited(socket_path: &str) -> bool {
    let Some(pid) = Path::new(socket_path)
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix("gui-sock-"))
        .filter(|pid| crate::protocol::pid_text(pid))
        .and_then(|pid| pid.parse::<libc::pid_t>().ok())
    else {
        return false;
    };
    pid_state(pid) == PidState::Exited
}

/// What signal 0 says of a pid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PidState {
    /// It answered, or it exists and this user may not signal it.
    Running,
    /// No process has this pid.
    Exited,
    /// The signal failed for another reason, which shows neither.
    Unknown,
}

fn pid_state(pid: libc::pid_t) -> PidState {
    // SAFETY: signal 0 is never delivered. `kill` only checks that `pid`
    // exists and may be signalled, and takes no pointers.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return PidState::Running;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EPERM) => PidState::Running,
        Some(libc::ESRCH) => PidState::Exited,
        _ => PidState::Unknown,
    }
}

/// How long a child this module starts may take, output included, before it is
/// stopped. One found already finished after that keeps its result.
const CHILD_DEADLINE: Duration = Duration::from_secs(5);

fn list_wezterm_inventory(socket_path: &str) -> Result<Vec<u8>> {
    let executable = wezterm_executable()?;
    let maximum = manifest()?.limits.max_json_bytes;
    let mut command = Command::new(&executable);
    // `--no-auto-start` on every call: without it a leftover socket with no
    // server behind it makes the CLI retry for seconds and then start a mux
    // server, so reading state would create a mux.
    command
        .args([
            "--skip-config",
            "cli",
            "--prefer-mux",
            "--no-auto-start",
            "list",
            "--format",
            "json",
        ])
        .env_clear()
        .env("WEZTERM_UNIX_SOCKET", socket_path);
    run_bounded(command, maximum, CHILD_DEADLINE).map_err(|failure| {
        let code = match failure {
            RunFailure::TooLarge => DiagnosticCode::RecordInvalid,
            RunFailure::NotStarted
            | RunFailure::TimedOut(_)
            | RunFailure::Exited(_)
            | RunFailure::Unreadable => DiagnosticCode::RealmUnavailable,
        };
        AttentionError::new(
            code,
            format!(
                "wezterm cli list via {} {}",
                shown_path(&executable),
                failure.describe()
            ),
        )
    })
}

/// A path as a diagnostic prints it.
fn shown_path(path: &Path) -> String {
    crate::protocol::terminal_safe(&path.display().to_string())
}

/// Why a bounded child run returned no output.
#[derive(Clone, Copy, Debug)]
enum RunFailure {
    NotStarted,
    TimedOut(Duration),
    Exited(std::process::ExitStatus),
    Unreadable,
    TooLarge,
}

impl RunFailure {
    fn describe(self) -> String {
        use std::os::unix::process::ExitStatusExt;
        match self {
            Self::NotStarted => "could not be started".to_owned(),
            Self::TimedOut(limit) => format!("timed out after {} ms", limit.as_millis()),
            Self::Exited(status) => match (status.code(), status.signal()) {
                (Some(code), _) => format!("exited with status {code}"),
                (None, Some(signal)) => format!("was killed by signal {signal}"),
                (None, None) => "exited abnormally".to_owned(),
            },
            Self::Unreadable => "output could not be read".to_owned(),
            Self::TooLarge => "output exceeded its bound".to_owned(),
        }
    }
}

/// Run `command` with no stdin and no stderr, and return its stdout if it
/// exits successfully before it is stopped at `limit`, having written at most
/// `maximum` bytes.
///
/// The child leads its own process group, and the whole group is killed when
/// the deadline passes so a descendant holding stdout cannot keep it alive.
fn run_bounded(
    command: Command,
    maximum: usize,
    limit: Duration,
) -> std::result::Result<Vec<u8>, RunFailure> {
    match run_child(command, maximum, limit) {
        ChildStop::Exited { status, stdout, .. } if status.success() => Ok(stdout),
        ChildStop::Exited { status, .. } => Err(RunFailure::Exited(status)),
        ChildStop::NotStarted => Err(RunFailure::NotStarted),
        ChildStop::TimedOut { .. } => Err(RunFailure::TimedOut(limit)),
        ChildStop::OutputTooLarge { .. } => Err(RunFailure::TooLarge),
        ChildStop::StdinFailed { .. }
        | ChildStop::StdoutFailed { .. }
        | ChildStop::Failed { .. } => Err(RunFailure::Unreadable),
    }
}

fn run_child(command: Command, maximum: usize, limit: Duration) -> ChildStop {
    crate::hook_process::run_child(ChildSpec {
        command,
        process_group: true,
        input: None,
        stdout_limit: Some(maximum),
        deadline: Instant::now() + limit,
    })
}

impl ProcessProbe for SystemProcessProbe {
    /// The same listing a presence question takes, so a probe reported
    /// healthy is one whose answers can be read.
    fn available(&self) -> bool {
        !matches!(self.pane_processes(), ProcessListing::Failed)
    }

    fn presence(&self, socket_path: &str, pane_id: &str) -> Presence {
        match self.pane_processes() {
            ProcessListing::Listed(processes) => processes.presence(socket_path, pane_id),
            ProcessListing::Failed | ProcessListing::NotOffered => Presence::Unavailable,
        }
    }

    fn pane_processes(&self) -> ProcessListing {
        match own_pane_processes() {
            Some(processes) => ProcessListing::Listed(processes),
            None => ProcessListing::Failed,
        }
    }
}

/// The pairs in the environments of this user's processes, read from the
/// kernel rather than from `ps`.
///
/// `ps eww` prints each process's arguments and environment as one line, so
/// `WEZTERM_PANE=` text in any process's arguments -- any user's -- read as
/// an environment, and on procps-ng the BSD flags it needs fail outright.
/// The kernel hands over the environment block alone. Reading this process's
/// own block is required: a listing that could not read even that one would
/// report every pane absent for want of permission, not for want of a pane.
#[cfg(target_os = "macos")]
fn own_pane_processes() -> Option<PaneProcessSet> {
    /// `PROC_UID_ONLY` from `<libproc.h>`: processes whose effective uid is
    /// the one given.
    const PROC_UID_ONLY: u32 = 4;
    let uid = effective_uid();
    let pid_size = std::mem::size_of::<libc::pid_t>();
    // SAFETY: a null buffer of size 0 asks only for the size needed, and
    // nothing is written.
    let needed = unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0) };
    let needed = usize::try_from(needed).ok().filter(|bytes| *bytes > 0)?;
    // Room for processes started between the two calls.
    let mut pids = vec![0 as libc::pid_t; needed / pid_size + 256];
    let capacity = libc::c_int::try_from(pids.len() * pid_size).ok()?;
    // SAFETY: `pids` is writable for `capacity` bytes, its length in bytes.
    let filled =
        unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), capacity) };
    pids.truncate(usize::try_from(filled).ok()? / pid_size);
    let mut argument_bytes: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `name` holds the 2 integers the call is told of, the output is
    // `argument_bytes`, whose size is `size`, and no new value is set.
    if unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            (&mut argument_bytes as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut buffer = vec![0_u8; usize::try_from(argument_bytes).ok()?];
    let own = libc::pid_t::try_from(std::process::id()).ok()?;
    let mut read_own = false;
    let mut processes = PaneProcessSet::default();
    for pid in pids.into_iter().filter(|pid| *pid > 0) {
        let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size = buffer.len();
        // A process that exited is not listed. One the kernel will not
        // describe is still running, and whatever it carries is missed.
        //
        // SAFETY: `name` holds the 3 integers the call is told of, `buffer`
        // is writable for the `size` bytes it is told of, and no new value
        // is set.
        if unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            if still_running(pid) {
                processes.missed_one();
            }
            continue;
        }
        read_own |= pid == own;
        let process = &buffer[..size.min(buffer.len())];
        let environment = procargs_environment(process).collect::<Vec<_>>();
        if codex_shared_server(procargs_arguments(process)) {
            processes.add_codex_server(environment.iter().copied());
        }
        // macOS hands over the arguments of its own system binaries, /bin/zsh
        // and /bin/sleep among them, with no environment at all. A process
        // started with an empty environment looks the same, and is counted
        // the same way: nothing can be read from it.
        if environment.is_empty() {
            processes.missed_one();
        }
        processes.add_environment(environment.into_iter());
    }
    read_own.then_some(processes)
}

/// Whether `pid` names a process that has not exited, whoever may signal it.
#[cfg(target_os = "macos")]
fn still_running(pid: libc::pid_t) -> bool {
    pid_state(pid) == PidState::Running
}

#[cfg(target_os = "linux")]
fn own_pane_processes() -> Option<PaneProcessSet> {
    use std::os::unix::fs::MetadataExt;
    let uid = effective_uid();
    let own = std::process::id().to_string();
    let mut read_own = false;
    let mut processes = PaneProcessSet::default();
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|name| name.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        // `/proc/<pid>` belongs to the process's effective uid.
        if entry.metadata().ok().map(|metadata| metadata.uid()) != Some(uid) {
            continue;
        }
        let environment = match fs::read(entry.path().join("environ")) {
            Ok(environment) => environment,
            // The process exited after it was listed.
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue;
            }
            // Still running, and not readable by this user: a process that
            // is not dumpable, for one.
            Err(_) => {
                processes.missed_one();
                continue;
            }
        };
        read_own |= pid == own;
        if let Ok(arguments) = fs::read(entry.path().join("cmdline"))
            && codex_shared_server(arguments.split(|byte| *byte == 0))
        {
            processes.add_codex_server(environment.split(|byte| *byte == 0));
        }
        processes.add_environment(environment.split(|byte| *byte == 0));
    }
    read_own.then_some(processes)
}

// A pane's absence is proven from the environments of this user's
// processes, which only the macOS and Linux kernels are read for here.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!(
    "wezterm-attention builds for macOS and Linux only: it proves a pane gone by reading \
     process environments from the kernel, and knows how on those two alone"
);

/// The environment strings in a `KERN_PROCARGS2` buffer.
///
/// The buffer holds `argc`, the executable path, NUL padding, `argc`
/// argument strings, then the environment strings, ended by an empty string
/// or by the end of the buffer.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn procargs_environment(buffer: &[u8]) -> impl Iterator<Item = &[u8]> {
    let count = procargs_count(buffer);
    let mut strings = buffer.get(4..).unwrap_or_default().split(|byte| *byte == 0);
    let arguments_known = count.is_some() && strings.next().is_some();
    let mut rest = strings.skip_while(|string| string.is_empty());
    for _ in 0..count.unwrap_or(0) {
        rest.next();
    }
    rest.take_while(move |string| arguments_known && !string.is_empty())
}

/// The argument strings in a `KERN_PROCARGS2` buffer, laid out as
/// [`procargs_environment`] describes; none when `argc` cannot be read.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn procargs_arguments(buffer: &[u8]) -> impl Iterator<Item = &[u8]> {
    let count = procargs_count(buffer).unwrap_or(0);
    let mut strings = buffer.get(4..).unwrap_or_default().split(|byte| *byte == 0);
    strings.next();
    strings.skip_while(|string| string.is_empty()).take(count)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn procargs_count(buffer: &[u8]) -> Option<usize> {
    buffer
        .get(..4)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(i32::from_ne_bytes)
        .and_then(|count| usize::try_from(count).ok())
}

/// The values `name` takes on one process line, where `name` ends in `=`.
///
/// A value may contain spaces -- a socket path can -- so it runs to the next
/// ` NAME=` that starts another variable, or to the end of the line.
fn environment_values<'a>(line: &'a str, name: &str) -> Vec<&'a str> {
    let mut values = Vec::new();
    let mut offset = 0;
    while let Some(relative) = line[offset..].find(name) {
        let start = offset + relative;
        let value_start = start + name.len();
        if start == 0 || line.as_bytes()[start - 1] == b' ' {
            let rest = &line[value_start..];
            values.push(&rest[..next_variable_boundary(rest)]);
        }
        offset = value_start;
    }
    values
}

fn next_variable_boundary(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut index = 0;
    while let Some(relative) = text[index..].find(' ') {
        let space = index + relative;
        let name = &bytes[space + 1..];
        let length = name
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
            .count();
        if length > 0 && !name[0].is_ascii_digit() && name.get(length) == Some(&b'=') {
            return space;
        }
        index = space + 1;
    }
    text.len()
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = *chunk.get(1).unwrap_or(&0);
        let third = *chunk.get(2).unwrap_or(&0);
        output.push(TABLE[(first >> 2) as usize] as char);
        output.push(TABLE[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(third & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

fn osc(name: &str, value: &str) -> Vec<u8> {
    format!(
        "\x1b]1337;SetUserVar={name}={}\x07",
        base64(value.as_bytes())
    )
    .into_bytes()
}

pub fn publication_bytes(address: &PaneAddress, launch_id: Option<&str>) -> Result<Vec<u8>> {
    let mut bytes = osc("WEZTERM_PANE", &address.pane_id);
    if let Some(launch_id) = launch_id {
        let wire = serde_json::json!({
            "wire": manifest()?.wire_version,
            "address": address,
            "launch_id": launch_id,
        });
        if parse_wire_value(&wire, manifest()?) != Verdict::Valid {
            return Err(AttentionError::invalid_record(
                "outgoing publication does not match the wire manifest",
            ));
        }
        let encoded = serde_json::to_string(&wire).map_err(AttentionError::record_json)?;
        bytes.extend(osc("WEZTERM_ATTENTION", &encoded));
    }
    if bytes.len() > 8192 {
        return Err(AttentionError::invalid_record(
            "OSC publication exceeds its 8192-byte bound",
        ));
    }
    Ok(bytes)
}

pub fn tty_path_from_fd(fd: libc::c_int) -> Result<String> {
    ttyname(fd)
        .ok_or_else(|| AttentionError::new(DiagnosticCode::UnsafeTty, "descriptor is not a tty"))?
}

#[cfg(test)]
#[path = "../tests/rust/support/pty.rs"]
mod pty;

#[cfg(test)]
mod tests {
    use crate::protocol::DiagnosticCode;
    use std::fs::OpenOptions;
    use std::path::PathBuf;

    use super::{
        Ancestor, PaneProcessSet, Presence, SystemTtyWriter, ancestry_is_trusted, tty_path_from_fd,
    };
    use crate::identity::tty_fingerprint;

    const USER: libc::uid_t = 501;
    const ADMIN: libc::gid_t = 80;
    const STAFF: libc::gid_t = 20;

    fn directory(owner: libc::uid_t, group: libc::gid_t, mode: u32) -> Ancestor {
        Ancestor {
            owner,
            group,
            mode: 0o040000 | mode,
            is_dir: true,
        }
    }

    fn file(owner: libc::uid_t, group: libc::gid_t, mode: u32) -> Ancestor {
        Ancestor {
            owner,
            group,
            mode: 0o100000 | mode,
            is_dir: false,
        }
    }

    #[test]
    fn an_application_below_a_root_admin_group_writable_directory_is_trusted() {
        // /Applications/WezTerm.app/Contents/MacOS/wezterm on a stock Mac.
        let ancestry = [
            file(USER, ADMIN, 0o755),
            directory(USER, ADMIN, 0o755),
            directory(USER, ADMIN, 0o755),
            directory(USER, ADMIN, 0o755),
            directory(0, ADMIN, 0o775),
            directory(0, 0, 0o755),
        ];
        assert!(ancestry_is_trusted(&ancestry, USER, &[ADMIN, 0]));
    }

    #[test]
    fn group_write_is_trusted_only_on_a_root_directory_of_an_administrator_group() {
        let root = directory(0, 0, 0o755);
        for (label, ancestor) in [
            ("root directory, ordinary group", directory(0, STAFF, 0o775)),
            ("user directory, admin group", directory(USER, ADMIN, 0o775)),
            ("root file, admin group", file(0, ADMIN, 0o775)),
            (
                "root admin directory writable by other",
                directory(0, ADMIN, 0o777),
            ),
            ("sticky world-writable directory", directory(0, 0, 0o1777)),
            ("another account's directory", directory(502, STAFF, 0o755)),
        ] {
            assert!(
                !ancestry_is_trusted(&[ancestor, root], USER, &[ADMIN, 0]),
                "{label} must not be trusted"
            );
        }
        assert!(ancestry_is_trusted(
            &[directory(USER, STAFF, 0o700), root],
            USER,
            &[ADMIN, 0]
        ));
    }

    /// A terminal that takes `accepted` bytes, then takes nothing until
    /// `stalled_until`, then takes everything.
    struct StallingTerminal {
        accepted: usize,
        stalled_until: std::time::Instant,
        received: Vec<u8>,
    }

    impl std::io::Write for StallingTerminal {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let room = if std::time::Instant::now() >= self.stalled_until {
                data.len()
            } else {
                self.accepted.saturating_sub(self.received.len())
            };
            if room == 0 {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let count = room.min(data.len());
            self.received.extend_from_slice(&data[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_write_cut_short_by_a_stall_closes_its_sequence_once_the_stall_clears() {
        let data = super::osc("WEZTERM_PANE", "1234");
        let started = std::time::Instant::now();
        let mut terminal = StallingTerminal {
            accepted: 34,
            stalled_until: started
                + super::TTY_WRITE_TIMEOUT
                + std::time::Duration::from_millis(100),
            received: Vec::new(),
        };
        let result = super::write_tty_with_deadline(&mut terminal, &data);
        assert!(result.is_err(), "the write stalled past its deadline");
        assert_eq!(terminal.received, [&data[..34], b"!\x07"].concat());
        assert!(
            started.elapsed()
                < super::TTY_WRITE_TIMEOUT * 2 + std::time::Duration::from_millis(100)
        );

        let mut stalled = StallingTerminal {
            accepted: 34,
            stalled_until: started + std::time::Duration::from_secs(60),
            received: Vec::new(),
        };
        assert!(super::write_tty_with_deadline(&mut stalled, &data).is_err());
        assert_eq!(
            stalled.received,
            &data[..34],
            "nothing more lands on a tty still stalled"
        );
    }

    #[test]
    fn a_cut_publication_is_closed_so_that_it_cannot_apply() {
        let data = [
            super::osc("WEZTERM_PANE", "1234"),
            super::osc("WEZTERM_ATTENTION", "{}"),
        ]
        .concat();
        let first_end = data.iter().position(|byte| *byte == 0x07).unwrap() + 1;
        // Cut inside the first value, at a base64 boundary ("MTIz" is "123").
        let value_start = data
            .windows(4)
            .position(|window| window == b"MTIz")
            .unwrap();
        assert_eq!(
            super::cut_sequence_closing(&data, value_start + 4),
            b"!\x07"
        );
        assert_eq!(super::cut_sequence_closing(&data, 1), b"\\");
        assert_eq!(super::cut_sequence_closing(&data, first_end), b"");
        assert_eq!(super::cut_sequence_closing(&data, first_end + 1), b"\\");
        assert_eq!(super::cut_sequence_closing(&data, first_end + 5), b"!\x07");
        assert_eq!(super::cut_sequence_closing(&data, 0), b"");
        assert_eq!(super::cut_sequence_closing(&data, data.len()), b"");
    }

    #[test]
    fn only_the_environment_part_of_a_process_argument_block_is_read() {
        let mut buffer = 2_i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(
            b"/bin/sh\0\0\0\0sh\0WEZTERM_PANE=9 WEZTERM_UNIX_SOCKET=/argv.sock\0\
              HOME=/h\0WEZTERM_UNIX_SOCKET=/env.sock\0WEZTERM_PANE=7\0\0executable_path=/bin/sh\0",
        );
        let environment = super::procargs_environment(&buffer).collect::<Vec<_>>();
        assert_eq!(
            environment,
            [
                &b"HOME=/h"[..],
                b"WEZTERM_UNIX_SOCKET=/env.sock",
                b"WEZTERM_PANE=7"
            ]
        );
        let mut processes = PaneProcessSet::default();
        processes.add_environment(environment.into_iter());
        assert_eq!(processes.presence("/env.sock", "7"), Presence::Present);
        assert_eq!(processes.presence("/argv.sock", "9"), Presence::Absent);
        assert_eq!(super::procargs_environment(&[1, 0]).count(), 0);
    }

    /// A Codex shared server is told by its arguments alone: the same words
    /// in its environment, past `argc`, do not make one.
    #[test]
    fn a_codex_shared_server_is_told_by_its_arguments() {
        let block = |argc: i32, strings: &[u8]| {
            let mut buffer = argc.to_ne_bytes().to_vec();
            buffer.extend_from_slice(b"/opt/codex/bin/codex\0\0\0");
            buffer.extend_from_slice(strings);
            buffer
        };
        let server = block(
            5,
            b"codex\0app-server\0--listen\0unix://\0--managed-daemon\0HOME=/h\0\0",
        );
        assert!(super::codex_shared_server(super::procargs_arguments(
            &server
        )));
        let desktop = block(
            3,
            b"codex\0app-server\0--analytics-default-enabled\0HOME=/h\0",
        );
        assert!(!super::codex_shared_server(super::procargs_arguments(
            &desktop
        )));
        let past_argc = block(2, b"codex\0app-server\0--managed-daemon\0");
        assert!(!super::codex_shared_server(super::procargs_arguments(
            &past_argc
        )));

        let mut processes = PaneProcessSet::default();
        processes.add_codex_server(super::procargs_environment(&server));
        processes.add_codex_server([b"HOME=/h".as_slice(), b"CODEX_HOME=/c"].into_iter());
        processes.add_codex_server(std::iter::empty());
        let homes = processes
            .codex_servers()
            .iter()
            .map(|server| server.codex_home.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            homes,
            [
                Some(PathBuf::from("/h/.codex")),
                Some(PathBuf::from("/c")),
                None
            ]
        );
    }

    #[test]
    fn a_socket_path_with_an_interior_space_is_read_whole() {
        // In the file name, so the directory is one that resolves and a
        // value cut at the space compares as a different socket.
        let processes = PaneProcessSet::from_process_listing(
            "cmd WEZTERM_UNIX_SOCKET=/domain with space.sock WEZTERM_PANE=42 other=1",
        );
        assert_eq!(
            processes.presence("/domain with space.sock", "42"),
            Presence::Present
        );
        assert_eq!(
            processes.presence("/domain with space.sock", "4"),
            Presence::Absent
        );
        assert_eq!(processes.presence("/domain", "42"), Presence::Absent);
    }

    #[test]
    fn a_pane_is_present_only_on_the_socket_its_own_process_names() {
        let processes = PaneProcessSet::from_process_listing(
            "zsh WEZTERM_PANE=7 WEZTERM_UNIX_SOCKET=/a.sock\nzsh WEZTERM_UNIX_SOCKET=/b.sock WEZTERM_PANE=8\n",
        );
        assert_eq!(processes.presence("/a.sock", "7"), Presence::Present);
        assert_eq!(processes.presence("/b.sock", "8"), Presence::Present);
        assert_eq!(processes.presence("/a.sock", "8"), Presence::Absent);
        assert_eq!(processes.presence("/b.sock", "7"), Presence::Absent);
    }

    #[test]
    fn a_listing_that_missed_a_process_never_shows_a_pane_absent() {
        let mut processes =
            PaneProcessSet::from_process_listing("zsh WEZTERM_PANE=7 WEZTERM_UNIX_SOCKET=/a.sock");
        assert_eq!(processes.presence("/a.sock", "8"), Presence::Absent);
        processes.missed_one();
        assert_eq!(processes.presence("/a.sock", "7"), Presence::Present);
        assert_eq!(processes.presence("/a.sock", "8"), Presence::Unseen);
    }

    #[test]
    fn a_socket_is_compared_by_its_resolved_directory_and_file_name() {
        let base = std::env::temp_dir().join(format!("wa-resolve-{}", std::process::id()));
        let real = base.join("real");
        std::fs::create_dir_all(&real).expect("socket directory");
        let link = base.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let resolved = std::fs::canonicalize(&real)
            .expect("resolve")
            .join("gone.sock");
        let processes = PaneProcessSet::from_process_listing(&format!(
            "agent WEZTERM_PANE=7 WEZTERM_UNIX_SOCKET={}",
            link.join("gone.sock").display()
        ));
        assert_eq!(
            processes.presence(resolved.to_str().expect("UTF-8"), "7"),
            Presence::Present,
            "the socket file need not exist"
        );
        assert_eq!(
            processes.presence(
                resolved
                    .with_file_name("other.sock")
                    .to_str()
                    .expect("UTF-8"),
                "7"
            ),
            Presence::Absent
        );
        // A directory that cannot be resolved cannot be compared, so a
        // process with the same pane id there might be the pane's.
        let unresolved = PaneProcessSet::from_process_listing(
            "agent WEZTERM_PANE=7 WEZTERM_UNIX_SOCKET=/does-not-exist-synthetic/mux.sock",
        );
        assert_eq!(
            unresolved.presence(resolved.to_str().expect("UTF-8"), "7"),
            Presence::Unseen
        );
        assert_eq!(
            unresolved.presence(resolved.to_str().expect("UTF-8"), "8"),
            Presence::Absent
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_name_that_only_ends_like_the_variable_is_not_the_variable() {
        let processes = PaneProcessSet::from_process_listing(
            "zsh NOT_WEZTERM_PANE=7 WEZTERM_UNIX_SOCKET=/a.sock",
        );
        assert_eq!(processes.presence("/a.sock", "7"), Presence::Absent);
    }

    #[test]
    fn nothing_else_in_a_process_environment_is_kept() {
        let processes = PaneProcessSet::from_process_listing(
            "zsh API_KEY=hunter2 WEZTERM_UNIX_SOCKET=/a.sock TOKEN=swordfish WEZTERM_PANE=7 LAST=opensesame",
        );
        assert_eq!(processes.presence("/a.sock", "7"), Presence::Present);
        let kept = format!("{processes:?}");
        for leaked in [
            "API_KEY",
            "hunter2",
            "TOKEN",
            "swordfish",
            "LAST",
            "opensesame",
        ] {
            assert!(!kept.contains(leaked), "{leaked} survived parsing: {kept}");
        }
    }

    fn kinfo_record(pid: i32, flag: i32, stat: i8, device: i32) -> Vec<u8> {
        use super::kinfo;
        let mut record = vec![0_u8; kinfo::SIZE];
        let mut put = |offset: usize, bytes: &[u8]| {
            record[offset..offset + bytes.len()].copy_from_slice(bytes);
        };
        put(kinfo::START_SECONDS, &1_700_000_000_i64.to_ne_bytes());
        put(kinfo::START_MICROSECONDS, &123_456_i32.to_ne_bytes());
        put(kinfo::FLAG, &flag.to_ne_bytes());
        put(kinfo::STAT, &[stat as u8]);
        put(kinfo::PID, &pid.to_ne_bytes());
        put(kinfo::EFFECTIVE_UID, &501_u32.to_ne_bytes());
        put(kinfo::PARENT_PID, &77_i32.to_ne_bytes());
        put(kinfo::PROCESS_GROUP, &66_i32.to_ne_bytes());
        put(kinfo::TERMINAL_DEVICE, &device.to_ne_bytes());
        put(kinfo::TERMINAL_GROUP, &66_i32.to_ne_bytes());
        record
    }

    #[test]
    fn a_process_record_answers_only_as_one_whole_record_for_the_pid_asked() {
        use super::{ControllingTerminal, ProcessRead, ProcessStart, parse_kinfo_proc};
        let ProcessRead::Found(facts) = parse_kinfo_proc(&kinfo_record(42, 0, 2, 0x1000003), 42)
        else {
            panic!("a whole record reads");
        };
        assert_eq!(facts.parent_pid, 77);
        assert_eq!(facts.process_group, 66);
        assert_eq!(facts.terminal_foreground_group, 66);
        assert_eq!(facts.uid, 501);
        assert_eq!(facts.terminal, ControllingTerminal::Device(0x1000003));
        assert_eq!(
            facts.start,
            ProcessStart {
                seconds: 1_700_000_000,
                microseconds: 123_456
            }
        );
        assert!(!facts.traced && !facts.zombie);

        assert_eq!(parse_kinfo_proc(&[], 42), ProcessRead::Gone);
        let whole = kinfo_record(42, 0, 2, 0x1000003);
        for (label, bytes) in [
            ("short", &whole[..whole.len() - 1]),
            ("one byte", &whole[..1]),
        ] {
            assert_eq!(parse_kinfo_proc(bytes, 42), ProcessRead::Unknown, "{label}");
        }
        let mut longer = whole.clone();
        longer.push(0);
        assert_eq!(parse_kinfo_proc(&longer, 42), ProcessRead::Unknown);
        assert_eq!(parse_kinfo_proc(&whole, 43), ProcessRead::Unknown);
        let mut negative = whole.clone();
        negative[..8].copy_from_slice(&(-1_i64).to_ne_bytes());
        assert_eq!(parse_kinfo_proc(&negative, 42), ProcessRead::Unknown);
        let mut past_second = whole;
        past_second[8..12].copy_from_slice(&1_000_000_i32.to_ne_bytes());
        assert_eq!(parse_kinfo_proc(&past_second, 42), ProcessRead::Unknown);
    }

    #[test]
    fn a_process_record_says_whether_its_terminal_is_absent_or_unknown() {
        use super::{ControllingTerminal, ProcessRead, parse_kinfo_proc};
        let terminal = |flag, device| match parse_kinfo_proc(&kinfo_record(9, flag, 2, device), 9) {
            ProcessRead::Found(facts) => facts.terminal,
            other @ (ProcessRead::Gone | ProcessRead::Unknown) => panic!("{other:?}"),
        };
        assert_eq!(terminal(0, -1), ControllingTerminal::Absent);
        assert_eq!(terminal(0x2, -1), ControllingTerminal::Unknown);
        assert_eq!(terminal(0x2, 7), ControllingTerminal::Device(7));
        let ProcessRead::Found(traced) = parse_kinfo_proc(&kinfo_record(9, 0x800, 5, -1), 9) else {
            panic!("a whole record reads");
        };
        assert!(traced.traced && traced.zombie);
    }

    #[test]
    fn a_boot_session_id_is_a_hyphenated_uuid_and_nothing_else() {
        use super::parse_boot_session;
        let lower = "0f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b";
        assert_eq!(
            parse_boot_session(b"0F9A7C3E-51B2-4D6E-8A1B-2C3D4E5F6A7B\0").as_deref(),
            Some(lower)
        );
        assert_eq!(parse_boot_session(lower.as_bytes()).as_deref(), Some(lower));
        for malformed in [
            &b""[..],
            b"\0",
            b"0f9a7c3e51b24d6e8a1b2c3d4e5f6a7b",
            b"{0f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b}",
            b"0f9a7c3e-51b2-4d6e-8a1b-2c3d4e5f6a7b\n",
            b"\xff\xfe",
        ] {
            assert_eq!(parse_boot_session(malformed), None, "{malformed:?}");
        }
    }

    /// Compare what the `kinfo_proc` reader says about `pid` with what
    /// `proc_pidinfo` says, field by field, and return the reader's facts.
    #[cfg(target_os = "macos")]
    fn agrees_with_proc_pidinfo(pid: i32) -> super::ProcessFacts {
        use super::{ControllingTerminal, ProcessInspector, ProcessRead, SystemProcessInspector};
        // From <sys/proc_info.h> and <sys/proc.h>; the libc crate does not
        // carry them. Every process on a 64-bit Mac has the LP64 bit, so a
        // flag word read at the wrong offset shows there.
        const PROC_FLAG_TRACED: u32 = 0x2;
        const PROC_FLAG_LP64: u32 = 0x10;
        const PROC_FLAG_CONTROLT: u32 = 0x80;
        const P_LP64: i32 = 0x4;
        let ProcessRead::Found(facts) = SystemProcessInspector.process(pid) else {
            panic!("pid {pid} reads");
        };
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        assert_eq!(filled, size);
        let flag = super::with_kinfo_proc(pid, |bytes| {
            i32::from_ne_bytes(
                bytes[super::kinfo::FLAG..super::kinfo::FLAG + 4]
                    .try_into()
                    .expect("four bytes"),
            )
        })
        .expect("the record reads");
        for (bit, pbi_bit) in [
            (P_LP64, PROC_FLAG_LP64),
            (super::kinfo::CONTROLLING_TERMINAL, PROC_FLAG_CONTROLT),
            (super::kinfo::TRACED, PROC_FLAG_TRACED),
        ] {
            assert_eq!(
                flag & bit != 0,
                info.pbi_flags & pbi_bit != 0,
                "pid {pid}: bit {bit:#x} of {flag:#x} against {pbi_bit:#x} of {:#x}",
                info.pbi_flags
            );
        }
        assert_eq!(facts.parent_pid as u32, info.pbi_ppid);
        assert_eq!(facts.process_group as u32, info.pbi_pgid);
        assert_eq!(facts.uid, info.pbi_uid);
        assert_eq!(facts.start.seconds, info.pbi_start_tvsec);
        assert_eq!(u64::from(facts.start.microseconds), info.pbi_start_tvusec);
        assert_eq!(
            facts.traced,
            info.pbi_flags & PROC_FLAG_TRACED != 0,
            "pid {pid}: flags {:#x}",
            info.pbi_flags
        );
        let controlling = info.pbi_flags & PROC_FLAG_CONTROLT != 0;
        match facts.terminal {
            ControllingTerminal::Device(device) => {
                assert!(controlling, "pid {pid}: flags {:#x}", info.pbi_flags);
                assert_eq!(device, u64::from(info.e_tdev));
                assert_eq!(facts.terminal_foreground_group as u32, info.e_tpgid);
            }
            ControllingTerminal::Absent => {
                assert!(!controlling, "pid {pid}: flags {:#x}", info.pbi_flags);
                assert_eq!(info.e_tdev, u32::MAX);
            }
            ControllingTerminal::Unknown => panic!("pid {pid}: its terminal is known"),
        }
        assert!(!facts.zombie);
        facts
    }

    #[cfg(target_os = "macos")]
    use libc::{PT_KILL as TRACE_KILL, PT_TRACE_ME as TRACE_ME};
    #[cfg(target_os = "linux")]
    use libc::{PTRACE_KILL as TRACE_KILL, PTRACE_TRACEME as TRACE_ME};

    #[cfg(target_os = "macos")]
    unsafe fn ptrace(request: libc::c_int, pid: i32) -> i64 {
        unsafe { libc::ptrace(request, pid, std::ptr::null_mut(), 0) }.into()
    }
    #[cfg(target_os = "linux")]
    unsafe fn ptrace(request: libc::c_uint, pid: i32) -> i64 {
        let none = std::ptr::null_mut::<libc::c_void>();
        unsafe { libc::ptrace(request, pid, none, none) }
    }

    /// Start `/bin/sleep` in a session of its own, with `terminal` as its
    /// standard input and, when given, its controlling terminal, and wait
    /// until the kernel shows it there. A `traced` sleeper asks this process
    /// to trace it before it execs, and stops at the exec; the stop is taken
    /// here, so what the kernel reports is read only once it is traced.
    fn sleeper_in_its_own_session(terminal: Option<i32>, traced: bool) -> std::process::Child {
        use super::{ControllingTerminal, ProcessInspector, ProcessRead, SystemProcessInspector};
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("30");
        if let Some(fd) = terminal {
            let stdin = unsafe { std::fs::File::from_raw_fd(libc::dup(fd)) };
            command.stdin(std::process::Stdio::from(stdin));
        } else {
            command.stdin(std::process::Stdio::null());
        }
        let controlling = terminal.is_some();
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0
                    || (controlling && libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0)
                    || (traced && ptrace(TRACE_ME, 0) < 0)
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("start the sleeper");
        let pid = i32::try_from(child.id()).expect("pid");
        if traced {
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
            assert!(libc::WIFSTOPPED(status), "the sleeper stops at its exec");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !matches!(
            SystemProcessInspector.process(pid),
            ProcessRead::Found(facts) if facts.process_group == pid
                && (!controlling || matches!(facts.terminal, ControllingTerminal::Device(_)))
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "the sleeper never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child
    }

    #[cfg(target_os = "macos")]
    use agrees_with_proc_pidinfo as agrees_with_the_system;
    #[cfg(target_os = "linux")]
    use agrees_with_ps as agrees_with_the_system;

    #[test]
    fn the_process_reader_agrees_with_the_system() {
        use super::{ControllingTerminal, ProcessInspector, SystemProcessInspector};
        let inspector = SystemProcessInspector;
        let own = agrees_with_the_system(inspector.own_pid());
        assert_eq!(own.parent_pid, unsafe { libc::getppid() });
        assert_eq!(own.uid, unsafe { libc::geteuid() });
        assert!(inspector.boot_session().is_some());
        assert!(inspector.self_claim_supported());

        let mut detached = sleeper_in_its_own_session(None, false);
        let facts = agrees_with_the_system(i32::try_from(detached.id()).expect("pid"));
        assert_eq!(facts.terminal, ControllingTerminal::Absent);
        assert!(!facts.traced, "{facts:?}");
        detached.kill().expect("stop the detached sleeper");
        detached.wait().expect("reap the detached sleeper");

        let mut traced = sleeper_in_its_own_session(None, true);
        let pid = i32::try_from(traced.id()).expect("pid");
        let facts = agrees_with_the_system(pid);
        assert!(facts.traced, "{facts:?}");
        // Stopped under this process as its tracer, it is ended by the
        // tracer: a plain kill stays pending until it runs again.
        assert_eq!(unsafe { ptrace(TRACE_KILL, pid) }, 0);
        traced.wait().expect("reap the traced sleeper");

        let (master, slave) = super::pty::open_pty();
        let mut attached = sleeper_in_its_own_session(Some(slave), false);
        let pid = i32::try_from(attached.id()).expect("pid");
        let facts = agrees_with_the_system(pid);
        assert!(
            matches!(facts.terminal, ControllingTerminal::Device(_)),
            "{facts:?}"
        );
        assert_eq!(facts.terminal_foreground_group, pid);
        attached.kill().expect("stop the attached sleeper");
        attached.wait().expect("reap the attached sleeper");
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn an_unreaped_child_reads_as_a_zombie_and_a_reaped_one_as_gone() {
        use super::{ProcessInspector, ProcessRead, SystemProcessInspector};
        let inspector = SystemProcessInspector;
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("start a child");
        let pid = i32::try_from(child.id()).expect("pid");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match inspector.process(pid) {
                ProcessRead::Found(facts) if facts.zombie => break,
                ProcessRead::Found(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                other @ (ProcessRead::Found(_) | ProcessRead::Gone | ProcessRead::Unknown) => {
                    panic!("the child never became a zombie: {other:?}")
                }
            }
        }
        child.wait().expect("reap the child");
        assert_eq!(inspector.process(pid), ProcessRead::Gone);
        assert_eq!(inspector.process(0), ProcessRead::Unknown);
        assert_eq!(inspector.process(-1), ProcessRead::Unknown);
    }

    /// `stat` of a process whose command is named `name`, on terminal device
    /// `terminal`, started 12345 ticks after boot.
    fn proc_stat(pid: i32, name: &str, state: &str, terminal: &str) -> Vec<u8> {
        proc_stat_in_session(pid, name, state, terminal, 55)
    }

    fn proc_stat_in_session(
        pid: i32,
        name: &str,
        state: &str,
        terminal: &str,
        session: i32,
    ) -> Vec<u8> {
        format!(
            "{pid} ({name}) {state} 77 66 {session} {terminal} 65 4194304 1 2 3 4 5 6 7 8 20 0 1 0 12345 9 9\n"
        )
        .into_bytes()
    }

    const PROC_STATUS: &[u8] =
        b"Name:\tagent\nTgid:\t42\nPid:\t42\nTracerPid:\t0\nUid:\t500\t501\t502\t503\n";

    #[test]
    fn a_proc_record_is_counted_from_the_end_of_the_command_name() {
        use super::{ControllingTerminal, ProcessRead, ProcessStart, parse_proc_files};
        for name in ["agent", "a b", "a) R 1 1 1 1 (b", "a\nb"] {
            let stat = proc_stat(42, name, "S", "34817");
            let ProcessRead::Found(facts) = parse_proc_files(&stat, PROC_STATUS, 42, 100) else {
                panic!("{name:?}: a whole record reads");
            };
            assert_eq!(facts.parent_pid, 77, "{name:?}");
            assert_eq!(facts.process_group, 66);
            assert_eq!(facts.terminal, ControllingTerminal::Device(0x8801));
            assert_eq!(facts.terminal_foreground_group, 65);
            assert_eq!(facts.uid, 501, "the effective id");
            let start = ProcessStart {
                seconds: 123,
                microseconds: 450_000,
            };
            assert_eq!(facts.start, start);
            assert!(!facts.traced && !facts.zombie);
        }
    }

    #[test]
    fn a_proc_record_says_its_terminal_tracer_and_exit() {
        use super::{ControllingTerminal, ProcessRead, parse_proc_files};
        let status = String::from_utf8(PROC_STATUS.to_vec()).unwrap();
        let read = |state: &str, terminal: &str, tracer: &str| {
            let status = status.replace("TracerPid:\t0", &format!("TracerPid:\t{tracer}"));
            let stat = proc_stat(42, "agent", state, terminal);
            match parse_proc_files(&stat, status.as_bytes(), 42, 100) {
                ProcessRead::Found(facts) => facts,
                other @ (ProcessRead::Gone | ProcessRead::Unknown) => panic!("{other:?}"),
            }
        };
        assert_eq!(read("S", "0", "0").terminal, ControllingTerminal::Absent);
        // A minor number above 0x7ffff makes the kernel's signed print negative.
        assert_eq!(
            read("S", "-2147448832", "0").terminal,
            ControllingTerminal::Device(0x8000_8800)
        );
        assert!(read("t", "0", "9").traced);
        assert!(read("Z", "0", "0").zombie && read("X", "0", "0").zombie);
    }

    /// In a nested pid namespace the session, the group and the terminal's
    /// foreground group of a job started outside all read 0.
    #[test]
    fn a_proc_record_with_a_session_from_outside_names_no_terminal() {
        use super::{ControllingTerminal, ProcessRead, parse_proc_files};
        for (terminal, expected) in [
            ("34817", ControllingTerminal::Unknown),
            ("0", ControllingTerminal::Absent),
        ] {
            let stat = proc_stat_in_session(42, "agent", "S", terminal, 0);
            let ProcessRead::Found(facts) = parse_proc_files(&stat, PROC_STATUS, 42, 100) else {
                panic!("a whole record reads");
            };
            assert_eq!(facts.terminal, expected);
        }
    }

    #[test]
    fn a_proc_record_answers_only_whole_and_for_the_process_asked() {
        use super::{ProcessRead, parse_proc_files};
        let whole = proc_stat(42, "agent", "S", "34817");
        let read = |stat: &[u8], status: &[u8], pid| parse_proc_files(stat, status, pid, 100);
        assert_eq!(read(&whole, PROC_STATUS, 43), ProcessRead::Unknown);
        assert_eq!(read(b"", b"", 42), ProcessRead::Unknown);
        let before_start = whole.windows(5).position(|w| w == b"12345").unwrap();
        assert_eq!(
            read(&whole[..before_start], PROC_STATUS, 42),
            ProcessRead::Unknown
        );
        let status = std::str::from_utf8(PROC_STATUS).unwrap();
        for missing in ["Tgid:", "Uid:", "TracerPid:"] {
            let cut = status.replace(missing, "Other:");
            assert_eq!(
                read(&whole, cut.as_bytes(), 42),
                ProcessRead::Unknown,
                "{missing}"
            );
        }
        // The id of a thread of process 41.
        let thread = status.replace("Tgid:\t42", "Tgid:\t41");
        assert_eq!(read(&whole, thread.as_bytes(), 42), ProcessRead::Gone);
    }

    /// Compare what the `/proc` reader says about `pid` with what `ps` says,
    /// and return the reader's facts.
    #[cfg(target_os = "linux")]
    fn agrees_with_ps(pid: i32) -> super::ProcessFacts {
        use super::{ControllingTerminal, ProcessInspector, ProcessRead, SystemProcessInspector};
        let ProcessRead::Found(facts) = SystemProcessInspector.process(pid) else {
            panic!("pid {pid} reads");
        };
        let out = std::process::Command::new("/bin/ps")
            .args([
                "-o",
                "ppid=,pgid=,tpgid=,euid=,tty=",
                "-p",
                &pid.to_string(),
            ])
            .output()
            .expect("run ps");
        let shown = String::from_utf8(out.stdout).expect("ps prints text");
        let shown: Vec<&str> = shown.split_whitespace().collect();
        let terminal = match facts.terminal {
            ControllingTerminal::Absent => "?".to_owned(),
            ControllingTerminal::Device(device) => {
                let path = format!("/dev/{}", shown[4]);
                assert_eq!(SystemProcessInspector.terminal_device(&path), Some(device));
                shown[4].to_owned()
            }
            ControllingTerminal::Unknown => panic!("pid {pid}: its terminal is known"),
        };
        assert_eq!(
            shown,
            [
                facts.parent_pid.to_string(),
                facts.process_group.to_string(),
                facts.terminal_foreground_group.to_string(),
                facts.uid.to_string(),
                terminal,
            ]
        );
        assert!(!facts.zombie);
        facts
    }

    /// Doctor compares a process's start with a time its agent wrote down.
    #[test]
    fn a_process_start_is_told_in_time_since_the_epoch() {
        use super::{ProcessInspector, ProcessRead, SystemProcessInspector};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let now = || SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");
        // The kernel's start is a whole tick, at most 10 ms before the fork.
        let before = now() - Duration::from_millis(20);
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("start a child");
        let after = now() + Duration::from_millis(20);
        let read = SystemProcessInspector.process(i32::try_from(child.id()).expect("pid"));
        child.kill().expect("stop the child");
        child.wait().expect("reap the child");
        let ProcessRead::Found(facts) = read else {
            panic!("the child reads: {read:?}");
        };
        let start = SystemProcessInspector
            .started_since_epoch(facts.start)
            .expect("the clock reads");
        assert!(
            before <= start && start <= after,
            "{before:?} {start:?} {after:?}"
        );
    }

    /// The kernel marks an open file whose name is gone by adding to the name,
    /// and a file can really be named that way.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_open_file_keeps_the_name_it_last_had() {
        use super::{ProcessInspector, SystemProcessInspector};
        let directory = std::env::temp_dir()
            .canonicalize()
            .expect("temporary directory")
            .join(format!("attention-open-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).expect("directory");
        let removed = directory.join("rollout");
        let kept = directory.join("notes (deleted)");
        let held = [&removed, &kept].map(|path| std::fs::File::create(path).expect("file"));
        std::fs::remove_file(&removed).expect("remove");
        let own = SystemProcessInspector.own_pid();
        let mut names: Vec<_> = SystemProcessInspector
            .open_files(own)
            .expect("own files list")
            .into_iter()
            .map(|file| file.path)
            .filter(|path| path.starts_with(&directory))
            .collect();
        names.sort();
        assert_eq!(names, [kept, removed]);
        drop(held);
        std::fs::remove_dir_all(&directory).expect("remove the directory");
    }

    /// A descriptor's number can pass to another file while the list is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_open_file_s_name_and_inode_are_those_of_one_file() {
        use super::{ProcessInspector, SystemProcessInspector};
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let directory = std::env::temp_dir()
            .canonicalize()
            .expect("temporary directory")
            .join(format!("attention-open-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).expect("directory");
        let files = ["one", "two"].map(|name| {
            let path = directory.join(name);
            let file = std::fs::File::create(&path).expect("file");
            let inode = file.metadata().expect("metadata").ino();
            (path, file, inode)
        });
        let shared = files[0].1.try_clone().expect("descriptor");
        let stop = AtomicBool::new(false);
        let mismatched = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    for (_, file, _) in &files {
                        // SAFETY: both descriptors are open files owned here,
                        // and `dup2` only replaces what `shared` refers to.
                        unsafe { libc::dup2(file.as_raw_fd(), shared.as_raw_fd()) };
                    }
                }
            });
            let own = SystemProcessInspector.own_pid();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let mut mismatched = None;
            while mismatched.is_none() && std::time::Instant::now() < deadline {
                let open = SystemProcessInspector.open_files(own).expect("own files");
                mismatched = open.into_iter().find(|file| {
                    files
                        .iter()
                        .any(|(path, _, inode)| *path == file.path && *inode != file.inode)
                });
            }
            stop.store(true, Ordering::Relaxed);
            mismatched
        });
        std::fs::remove_dir_all(&directory).expect("remove the directory");
        assert_eq!(mismatched, None);
    }

    #[test]
    fn only_a_character_device_names_a_terminal_device() {
        use super::{ProcessInspector, SystemProcessInspector};
        let (master, slave) = super::pty::open_pty();
        let path = tty_path_from_fd(slave).expect("tty path");
        let device = SystemProcessInspector.terminal_device(&path);
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            device,
            Some(u64::from(
                std::fs::metadata(&path).expect("tty").rdev() as u32
            ))
        );
        assert_eq!(SystemProcessInspector.terminal_device("/etc/hosts"), None);
        assert_eq!(SystemProcessInspector.terminal_device("/no/such/tty"), None);
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn write_revalidates_the_descriptor_returned_by_open() {
        let (first_master, first_slave) = super::pty::open_pty();
        let (second_master, second_slave) = super::pty::open_pty();
        let first_path = tty_path_from_fd(first_slave).expect("first tty path");
        let second_path = tty_path_from_fd(second_slave).expect("second tty path");
        let expected = tty_fingerprint(&first_path).expect("first fingerprint");
        let error = SystemTtyWriter
            .write_with_open(&first_path, b"must-not-write", &expected, |_| {
                OpenOptions::new().write(true).open(&second_path)
            })
            .expect_err("write must reject a substituted descriptor");
        assert_eq!(error.diagnostic.code, DiagnosticCode::UnsafeTty);
        unsafe {
            libc::close(first_master);
            libc::close(first_slave);
            libc::close(second_master);
            libc::close(second_slave);
        }
    }

    #[test]
    fn a_follower_is_not_handed_a_root_variable_that_is_not_utf8() {
        let env = std::collections::BTreeMap::from([
            ("WEZTERM_ATTENTION_DIR".to_owned(), "/state".to_owned()),
            (
                "XDG_STATE_HOME".to_owned(),
                crate::records::NOT_UTF8.to_owned(),
            ),
        ]);
        let command = super::follower_command("{}", &env).expect("command");
        assert_eq!(
            command.get_envs().collect::<Vec<_>>(),
            [(
                std::ffi::OsStr::new("WEZTERM_ATTENTION_DIR"),
                Some(std::ffi::OsStr::new("/state"))
            )]
        );
    }
}
