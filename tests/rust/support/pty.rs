/// Allocate a PTY pair whose descriptors are owned by the caller.
#[track_caller]
pub(crate) fn open_pty() -> (libc::c_int, libc::c_int) {
    let (mut master, mut slave) = (0, 0);
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0,
        "open disposable pty: {}",
        std::io::Error::last_os_error()
    );
    (master, slave)
}
