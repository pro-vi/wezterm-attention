//! Consumers and pre-write checks both run an executable with transient input.
//! Each caller owns its deadline, output policy and child cleanup.
use std::ffi::CString;
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, Command, Stdio};

pub(crate) fn command(executable: &str, stdout: Stdio) -> Option<Command> {
    let program = CString::new(executable).ok()?;
    let mut command = Command::new(executable);
    command
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::null());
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

pub(crate) fn nonblocking(pipe: &impl AsRawFd) -> bool {
    let fd = pipe.as_raw_fd();
    // SAFETY: the pipe stays open for both calls. Neither command takes a pointer.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

/// Write once, closing stdin when done. A successful short write is progress,
/// so the caller can check the deadline and try again without sleeping.
pub(crate) fn write_input(input: &mut Option<ChildStdin>, bytes: &mut &[u8]) -> io::Result<bool> {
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
