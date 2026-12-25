//! Bounded subprocess runner shared by consumers, pre-write checks, and CLI probes.
use std::ffi::CString;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub(crate) struct ChildSpec<'a> {
    pub(crate) command: Command,
    pub(crate) process_group: bool,
    pub(crate) input: Option<&'a [u8]>,
    pub(crate) stdout_limit: Option<usize>,
    /// When the child is stopped, unless it has already exited and its output
    /// is closed when this process looks, which can be later than this.
    pub(crate) deadline: Instant,
}

pub(crate) enum ChildStop {
    Exited {
        status: ExitStatus,
        stdout: Vec<u8>,
        stdin_incomplete: bool,
    },
    NotStarted,
    StdinFailed {
        exit_code: Option<i32>,
    },
    StdoutFailed {
        exit_code: Option<i32>,
    },
    OutputTooLarge {
        exit_code: Option<i32>,
    },
    TimedOut {
        exit_code: Option<i32>,
    },
    Failed {
        exit_code: Option<i32>,
    },
}

pub(crate) fn direct_command(executable: &str) -> Option<Command> {
    let program = CString::new(executable).ok()?;
    let mut command = Command::new(executable);
    // The contract requires direct execution with no shell fallback on ENOEXEC.
    // SAFETY: after fork we call only execv and read errno; `program` is owned by the closure.
    unsafe {
        command.pre_exec(move || {
            let argv = [program.as_ptr(), std::ptr::null()];
            libc::execv(program.as_ptr(), argv.as_ptr());
            Err(io::Error::last_os_error())
        });
    }
    Some(command)
}

fn nonblocking(pipe: &impl AsRawFd) -> bool {
    let fd = pipe.as_raw_fd();
    // SAFETY: `pipe` stays open across both fcntl calls; neither takes a pointer.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

fn write_input(input: &mut Option<ChildStdin>, bytes: &mut &[u8]) -> io::Result<bool> {
    let Some(writer) = input else {
        return Ok(false);
    };
    match writer.write(bytes) {
        Ok(0) => Err(ErrorKind::WriteZero.into()),
        Ok(count) => {
            *bytes = &bytes[count..];
            if bytes.is_empty() {
                *input = None;
            }
            Ok(true)
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(false),
        Err(e) => Err(e),
    }
}

fn terminate(child: &mut Child, process_group: bool) -> Option<i32> {
    if process_group && let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: this invocation created the process group; killpg takes no pointers.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
    let _ = child.kill();
    child.wait().ok().and_then(|status| status.code())
}

/// Wait for pipe readiness or backoff after a false-ready POLLOUT / child-exit poll.
/// Returns true if `poll(2)` signaled `POLLOUT` on `stdin`.
fn wait_for_pipes(
    input: Option<&ChildStdin>,
    output: Option<&std::process::ChildStdout>,
    deadline: Instant,
    spurious_pollout: bool,
    stall_us: &mut u64,
) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    let mut fds = [libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; 2];
    let mut count = 0;
    let mut stdin_slot = None;
    if let Some(stdin) = input
        && !spurious_pollout
    {
        stdin_slot = Some(count);
        fds[count] = libc::pollfd {
            fd: stdin.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        count += 1;
    }
    if let Some(stdout) = output {
        fds[count] = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        count += 1;
    }
    let backed_off = spurious_pollout || count == 0;
    if backed_off {
        let next_us = if *stall_us == 0 {
            200
        } else {
            (*stall_us).saturating_mul(2).min(4_000)
        };
        *stall_us = next_us;
        let wait = Duration::from_micros(next_us).min(remaining);
        if count == 0 || wait < Duration::from_millis(1) {
            std::thread::sleep(wait);
            return false;
        }
        let timeout_ms = i32::try_from(wait.as_millis()).unwrap_or(1).max(1);
        // SAFETY: `fds` holds `count` valid initialized `pollfd` entries.
        unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms) };
        return false;
    }
    let timeout_ms = i32::try_from(remaining.as_millis().min(20))
        .unwrap_or(1)
        .max(1);
    // SAFETY: `fds` holds `count` valid initialized `pollfd` entries.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms) };
    ready > 0
        && stdin_slot.is_some_and(|slot| {
            (fds[slot].revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP)) != 0
        })
}

pub(crate) fn run_child(mut spec: ChildSpec<'_>) -> ChildStop {
    spec.command
        .stdin(if spec.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(if spec.stdout_limit.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null());
    if spec.process_group {
        spec.command.process_group(0);
    }
    let Ok(mut child) = spec.command.spawn() else {
        return ChildStop::NotStarted;
    };
    let pg = spec.process_group;
    let mut bytes = spec.input.unwrap_or(&[]);
    let mut input = match (spec.input.is_some(), child.stdin.take()) {
        (true, Some(stdin)) if nonblocking(&stdin) => (!bytes.is_empty()).then_some(stdin),
        (true, None) => {
            return ChildStop::StdinFailed {
                exit_code: terminate(&mut child, pg),
            };
        }
        (true, Some(_)) => {
            return ChildStop::Failed {
                exit_code: terminate(&mut child, pg),
            };
        }
        (false, _) => None,
    };
    let mut output = match (spec.stdout_limit.is_some(), child.stdout.take()) {
        (true, Some(stdout)) if nonblocking(&stdout) => Some(stdout),
        (true, None) => {
            return ChildStop::StdoutFailed {
                exit_code: terminate(&mut child, pg),
            };
        }
        (true, Some(_)) => {
            return ChildStop::Failed {
                exit_code: terminate(&mut child, pg),
            };
        }
        (false, _) => None,
    };
    let mut captured = Vec::new();
    let mut exit = None;
    // As of macOS 26.7.1, XNU's pipe poll(2) can report POLLOUT with 15 KB free
    // while nonblocking write(2) returns EAGAIN above 512 B under pipe-KVA
    // pressure; back off polling stdin after a false-ready POLLOUT.
    let mut pollout_signaled = false;
    let mut spurious_pollout = false;
    let mut stall_us = 0_u64;
    loop {
        // Seeing the deadline passed does not show that the child overran it:
        // this process may have had no CPU since before then. So a child that
        // has exited still has its output read, without waiting for more.
        let expired = Instant::now() >= spec.deadline;
        if expired && !matches!(child.try_wait(), Ok(Some(_))) {
            return ChildStop::TimedOut {
                exit_code: terminate(&mut child, pg),
            };
        }
        let Ok(wrote) = write_input(&mut input, &mut bytes) else {
            return ChildStop::StdinFailed {
                exit_code: terminate(&mut child, pg),
            };
        };
        if wrote {
            spurious_pollout = false;
            pollout_signaled = false;
            stall_us = 0;
        } else if pollout_signaled && input.is_some() {
            spurious_pollout = true;
            pollout_signaled = false;
        }
        let mut progress = wrote;
        if let (Some(limit), Some(reader)) = (spec.stdout_limit, output.as_mut()) {
            let mut buffer = [0_u8; 4096];
            match reader.read(&mut buffer) {
                Ok(0) => {
                    output = None;
                    progress = true;
                }
                Ok(count) => {
                    progress = true;
                    captured.extend_from_slice(&buffer[..count]);
                    if captured.len() > limit {
                        return ChildStop::OutputTooLarge {
                            exit_code: terminate(&mut child, pg),
                        };
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => {
                    return ChildStop::StdoutFailed {
                        exit_code: terminate(&mut child, pg),
                    };
                }
            }
        }
        if exit.is_none() {
            match child.try_wait() {
                Ok(status) => exit = status,
                Err(_) => {
                    return ChildStop::Failed {
                        exit_code: terminate(&mut child, pg),
                    };
                }
            }
        }
        if let Some(status) = exit {
            let stdin_incomplete = input.is_some();
            if !status.success() || stdin_incomplete {
                if pg {
                    terminate(&mut child, true);
                }
                return ChildStop::Exited {
                    status,
                    stdout: captured,
                    stdin_incomplete,
                };
            }
            if output.is_none() {
                return ChildStop::Exited {
                    status,
                    stdout: captured,
                    stdin_incomplete: false,
                };
            }
        }
        if progress {
            stall_us = 0;
        } else if expired {
            return ChildStop::TimedOut {
                exit_code: terminate(&mut child, pg),
            };
        } else {
            pollout_signaled = wait_for_pipes(
                input.as_ref(),
                output.as_ref(),
                spec.deadline,
                spurious_pollout,
                &mut stall_us,
            );
        }
    }
}
