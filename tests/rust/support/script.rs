//! The fake programs the command under test runs.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Writes an executable shell script holding `body`.
///
/// macOS checks a new executable the first time it runs: that took 0.3 s on an
/// idle machine and up to 5.1 s on a loaded one (macOS 26.1), and the command
/// gives `wezterm` 5 s. So the script runs once here, where it does nothing, and
/// no time limit under test pays for the check.
pub fn write_script(path: &Path, body: &str) -> PathBuf {
    const FIRST_RUN: &str = "ATTENTION_TEST_SCRIPT_FIRST_RUN";
    let text = format!("#!/bin/sh\n[ -z \"${{{FIRST_RUN}:-}}\" ] || exit 0\n{body}\n");
    fs::write(path, text).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make script executable");
    if cfg!(target_os = "macos") {
        let first = Command::new(path).env(FIRST_RUN, "1").status();
        assert!(first.expect("run script").success(), "{}", path.display());
    }
    path.to_path_buf()
}
