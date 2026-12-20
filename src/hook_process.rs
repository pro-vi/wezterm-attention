//! Bounded subprocess runner shared by consumers, pre-write checks, and CLI probes.
use std::ffi::CString;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::Instant;

pub(crate) struct ChildSpec<'a> {
    pub(crate) command: Command,
    pub(crate) process_group: bool,
    pub(crate) input: Option<&'a [u8]>,
    pub(crate) stdout_limit: Option<usize>,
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
    // SAFETY: after fork we call only execv and read errno. The closure owns
    // the program string and argv is a null-terminated array on the stack.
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
    // SAFETY: the pipe stays open for both calls. Neither command takes a pointer.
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
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    child.wait().ok().and_then(|status| status.code())
}

fn wait_for_pipes(
    input: Option<&ChildStdin>,
    output: Option<&std::process::ChildStdout>,
    deadline: Instant,
) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return;
    }
    let mut fds = [
        libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        },
        libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        },
    ];
    let mut count = 0;
    if let Some(stdin) = input {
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
    let cap_ms = if count == 0 { 2 } else { 20 };
    let timeout_ms = i32::try_from(remaining.as_millis().min(cap_ms))
        .unwrap_or(1)
        .max(1);
    if count == 0 {
        std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
    } else {
        // SAFETY: `fds` holds `count` valid initialized `pollfd` entries.
        unsafe {
            libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms);
        }
    }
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
    let mut bytes = spec.input.unwrap_or(&[]);
    let mut input = if spec.input.is_some() {
        let Some(stdin) = child.stdin.take() else {
            return ChildStop::StdinFailed {
                exit_code: terminate(&mut child, spec.process_group),
            };
        };
        if !nonblocking(&stdin) {
            return ChildStop::Failed {
                exit_code: terminate(&mut child, spec.process_group),
            };
        }
        (!bytes.is_empty()).then_some(stdin)
    } else {
        None
    };
    let mut output = if spec.stdout_limit.is_some() {
        let Some(stdout) = child.stdout.take() else {
            return ChildStop::StdoutFailed {
                exit_code: terminate(&mut child, spec.process_group),
            };
        };
        if !nonblocking(&stdout) {
            return ChildStop::Failed {
                exit_code: terminate(&mut child, spec.process_group),
            };
        }
        Some(stdout)
    } else {
        None
    };
    let mut captured = Vec::new();
    let mut exit = None;
    loop {
        if Instant::now() >= spec.deadline {
            return ChildStop::TimedOut {
                exit_code: terminate(&mut child, spec.process_group),
            };
        }
        let Ok(mut progress) = write_input(&mut input, &mut bytes) else {
            return ChildStop::StdinFailed {
                exit_code: terminate(&mut child, spec.process_group),
            };
        };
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
                            exit_code: terminate(&mut child, spec.process_group),
                        };
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => {
                    return ChildStop::StdoutFailed {
                        exit_code: terminate(&mut child, spec.process_group),
                    };
                }
            }
        }
        if exit.is_none() {
            match child.try_wait() {
                Ok(status) => exit = status,
                Err(_) => {
                    return ChildStop::Failed {
                        exit_code: terminate(&mut child, spec.process_group),
                    };
                }
            }
        }
        if let Some(status) = exit {
            let stdin_incomplete = input.is_some();
            if !status.success() || stdin_incomplete {
                if spec.process_group {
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
        if !progress {
            wait_for_pipes(input.as_ref(), output.as_ref(), spec.deadline);
        }
    }
}
