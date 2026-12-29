//! Hooks and shells that share a pane's socket, state and user with it but run
//! in other Linux namespaces, as a container's do: none of them may claim the
//! pane, or take its agent for gone because they cannot see it.
//!
//! Making a namespace needs root here, so these tests go through `sudo -n` and
//! say that they are skipped where it is refused.

use super::host_facet::real_processes::Pane;
use super::*;
use std::io::Write;
use std::os::unix::process::CommandExt;

/// Names a terminal to the half of the test that runs in its own mount
/// namespace.
const LISTED_TTY: &str = "ATTENTION_TEST_LISTED_TTY";

/// `me` runs a command as the user the tests run as, and `inside` runs one so
/// in a pid namespace of its own, below a shell that is its first process.
const PRELUDE: &str = r#"
me() { setpriv --reuid="$TEST_UID" --regid="$TEST_GID" --clear-groups "$@"; }
inside() {
  unshare --fork --pid --mount-proc \
    setpriv --reuid="$TEST_UID" --regid="$TEST_GID" --clear-groups sh -c '"$@"; true' sh "$@"
}
"#;

/// The agent: its session start as `$1.*`, then whatever follows it.
const HOOK: &str = r#"
sh -c 'WEZTERM_ATTENTION_HOST_PID=$PPID exec "$ATTENTION" hooks event codex SessionStart --strict --debug' \
  < "$OUT/payload.json" > "$OUT/$1.out" 2> "$OUT/$1.err"
echo $? > "$OUT/$1.status"
"#;

fn can_make_namespaces(test: &str) -> bool {
    let made = Command::new("sudo")
        .args(["-n", "unshare", "--fork", "--pid", "--mount", "true"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success());
    if !made {
        // Not `eprintln!`, whose output cargo keeps from a test that passes.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED {test}: `sudo -n unshare` cannot make a namespace here"
        );
    }
    made
}

/// Run `script` as root in a session whose controlling terminal is the pane's.
fn run_on_terminal(pane: &Pane, script: &str) {
    let dir = pane.dir();
    fs::write(dir.join("hook.sh"), HOOK).unwrap();
    fs::write(dir.join("root.sh"), format!("{PRELUDE}{script}")).unwrap();
    let mut command = Command::new("sudo");
    command.args(["-n", "timeout", "60", "env", "-i"]);
    command.args(pane.env().into_iter().map(|(k, v)| format!("{k}={v}")));
    command.arg(format!("TTY={}", pane.tty_path()));
    // SAFETY: neither call takes an argument or can fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    command.args([format!("TEST_UID={uid}"), format!("TEST_GID={gid}")]);
    command.arg(format!(
        "TEST_BINARY={}",
        std::env::current_exe().unwrap().display()
    ));
    command.args(["setsid", "--ctty", "--wait", "sh"]);
    command.arg(dir.join("root.sh"));
    // SAFETY: the pane keeps `slave` open, and `dup` gives a descriptor that
    // nothing else owns.
    let terminal = unsafe { fs::File::from_raw_fd(libc::dup(pane.slave())) };
    command.stdin(Stdio::from(terminal));
    let log = fs::File::create(dir.join("root.log")).unwrap();
    command.stdout(log.try_clone().unwrap()).stderr(log);
    // Without a terminal of its own `sudo` gives the command none either.
    // SAFETY: `setsid` is async-signal-safe and takes no arguments.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = command.status().expect("run sudo");
    assert!(status.success(), "{status}: {}", read(pane, "root.log"));
}

fn read(pane: &Pane, name: &str) -> String {
    fs::read_to_string(pane.dir().join(name)).unwrap_or_else(|_| format!("({name} absent)"))
}

#[track_caller]
fn assert_refused(pane: &Pane, hook: &str, code: &str, message: &str) {
    let said = read(pane, &format!("{hook}.err"));
    assert_eq!(read(pane, &format!("{hook}.status")).trim(), "1", "{said}");
    assert!(
        said.contains(code) && said.contains(message),
        "{hook}: {said}"
    );
}

/// A container's first terminals have the names and device numbers of the
/// host's first ones.
#[test]
fn a_terminal_of_another_devpts_is_not_the_pane_s_whatever_its_name() {
    const TEST: &str =
        "namespaces::a_terminal_of_another_devpts_is_not_the_pane_s_whatever_its_name";
    if let Ok(listed) = std::env::var(LISTED_TTY) {
        run_agent_on_a_terminal_named(&listed);
        return;
    }
    if !can_make_namespaces(TEST) {
        return;
    }
    let pane = Pane::new();
    run_on_terminal(
        &pane,
        &format!(
            r#"
unshare --mount sh -c 'mount -t devpts -o newinstance,ptmxmode=0666,mode=620 devpts /dev/pts &&
  exec setpriv --reuid="$TEST_UID" --regid="$TEST_GID" --clear-groups \
    env {LISTED_TTY}="$TTY" "$TEST_BINARY" --exact {TEST} --nocapture'
"#
        ),
    );
    assert_refused(&pane, "start", "unsafe_tty", "apart from the server");
    // A shell is refused too, with a `wezterm` to ask and without one.
    let said = read(&pane, "shell.err");
    assert_eq!(said.matches("apart from the server").count(), 2, "{said}");
    assert_eq!(read(&pane, "claims").trim(), "");
}

/// In the other mount namespace: an agent in the foreground of a terminal
/// that has the listed name there.
fn run_agent_on_a_terminal_named(listed: &str) {
    let mut held = Vec::new();
    let slave = loop {
        let (master, slave) = crate::pty::open_pty();
        held.push((master, slave));
        if wezterm_attention::wezterm::tty_path_from_fd(slave).expect("tty path") == listed {
            break slave;
        }
        assert!(held.len() < 4096, "no terminal is named {listed}");
    };
    let mut agent = Command::new("sh");
    agent.args([
        "-c",
        "sh \"$OUT/hook.sh\" start; for path in \"$PATH\" /usr/bin:/bin; do PATH=$path \"$ATTENTION\" hooks claim; echo $?; done > \"$OUT/shell.status\" 2> \"$OUT/shell.err\"; find \"$OUT\" -name claim.json > \"$OUT/claims\"",
    ]);
    // SAFETY: `slave` stays open in `held`, and the calls are async-signal-safe.
    unsafe {
        agent.stdin(Stdio::from(fs::File::from_raw_fd(libc::dup(slave))));
        agent.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert!(agent.status().expect("run the agent").success());
}

#[test]
fn a_nested_pid_namespace_never_shows_the_pane_s_agent_gone() {
    if !can_make_namespaces("a_nested_pid_namespace_never_shows_the_pane_s_agent_gone") {
        return;
    }
    let pane = Pane::new();
    let prompt = payload(
        "codex",
        "UserPromptSubmit",
        "real",
        json!({"prompt": "go", "turn_id": "turn-1"}),
    );
    write_json_bytes(&pane.dir().join("prompt.json"), &prompt);
    fs::write(
        pane.dir().join("agent.sh"),
        r#"
. "$OUT/hook.sh"
sh -c 'WEZTERM_ATTENTION_HOST_PID=$PPID exec "$ATTENTION" hooks event codex UserPromptSubmit --strict --debug' \
  < "$OUT/prompt.json" > "$OUT/prompt.out" 2>&1
echo $? > "$OUT/prompt.status"
echo $$ > "$OUT/agent.tmp" && mv "$OUT/agent.tmp" "$OUT/agent.pid"
sleep 60
"#,
    )
    .unwrap();
    run_on_terminal(
        &pane,
        r#"
cleared() { find "$OUT/state" -name activity-clear.json > "$OUT/$1.cleared"; }
me sh "$OUT/agent.sh" start &
until [ -e "$OUT/agent.pid" ]; do sleep 0.05; done
inside "$ATTENTION" hooks publish --json < "$TTY" > "$OUT/inside.published"; cleared inside
inside sh "$OUT/hook.sh" other
me "$ATTENTION" hooks publish --json < "$TTY" > "$OUT/outside.published"; cleared outside
me cp "$(find "$OUT/state" -name claim.json)" "$OUT/claim"
kill "$(cat "$OUT/agent.pid")"
wait
me "$ATTENTION" hooks publish --json < "$TTY" > "$OUT/gone.published"; cleared gone
"#,
    );
    assert_eq!(
        read(&pane, "start.status").trim(),
        "0",
        "{}",
        read(&pane, "start.err")
    );
    assert_eq!(
        read(&pane, "prompt.status").trim(),
        "0",
        "{}",
        read(&pane, "prompt.out")
    );
    for shell in ["inside", "outside", "gone"] {
        let published = read(&pane, &format!("{shell}.published"));
        assert!(
            published.contains("\"status\":\"ok\""),
            "{shell}: {published}"
        );
    }
    assert_eq!(read(&pane, "inside.cleared").trim(), "", "seen from inside");
    assert_eq!(read(&pane, "outside.cleared").trim(), "", "while it runs");
    assert_ne!(read(&pane, "gone.cleared").trim(), "", "once it exited");
    assert_ne!(read(&pane, "other.status").trim(), "0");
    let claim = json_record(&pane.dir().join("claim"));
    assert_eq!(claim["owner_pid"], read(&pane, "agent.pid").trim());
}

/// From inside, a job's group and the terminal's foreground group both read 0
/// when they were made outside, a background job's included.
#[test]
fn a_job_of_an_outer_session_is_not_placed_on_the_terminal_from_inside() {
    if !can_make_namespaces("a_job_of_an_outer_session_is_not_placed_on_the_terminal_from_inside") {
        return;
    }
    let pane = Pane::new();
    run_on_terminal(
        &pane,
        r#"
set -m
inside sh "$OUT/hook.sh" background &
wait
find "$OUT" -name claim.json > "$OUT/claims"
set +m
WEZTERM_ATTENTION_LAUNCH_ID=$(me "$ATTENTION" hooks claim < "$TTY")
export WEZTERM_ATTENTION_LAUNCH_ID
inside sh "$OUT/hook.sh" inherited
find "$OUT" -name host.json > "$OUT/hosts"
me sh "$OUT/hook.sh" outside
"#,
    );
    assert_refused(
        &pane,
        "background",
        "probe_unavailable",
        "controlling terminal",
    );
    assert_eq!(read(&pane, "claims").trim(), "");
    assert_refused(
        &pane,
        "inherited",
        "probe_unavailable",
        "controlling terminal",
    );
    assert_eq!(read(&pane, "hosts").trim(), "");
    let said = read(&pane, "outside.err");
    assert_eq!(read(&pane, "outside.status").trim(), "0", "{said}");
}
