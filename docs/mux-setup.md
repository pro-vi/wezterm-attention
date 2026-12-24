# Mux setup

This setup keeps attention on the right pane across local and attached WezTerm GUIs. Writing v2 records needs macOS or Linux (glibc) and the `attention` command built by `scripts/install-cli.sh` (see [Install](../README.md#install)). Which of these are tested is in [Setup](setup.md#the-attention-command). Without the command nothing is recorded, and the plugin has nothing to show. Attention reads this machine's state directory, so a pane whose shell runs on another machine (an SSH or TLS domain, or a `proxy_command` that reaches one) shows nothing here, unless its domain is a unix domain named in `remote_domains` (see [Panes on another machine](#panes-on-another-machine)).

## WezTerm configuration

Load the plugin before any other `format-tab-title` handler:

```lua
local wezterm = require("wezterm")
local config = wezterm.config_builder()
local attention = wezterm.plugin.require("https://github.com/pro-vi/wezterm-attention")

attention.apply_to_config(config, {
  -- Only when `attention` was built in a clone of your own rather than in the
  -- copy wezterm.plugin.require loaded.
  -- integration_root = "/absolute/path/to/wezterm-attention",
  show_provider = true,
})
```

The plugin exports `WEZTERM_ATTENTION_DIR` to new panes unless `integration_root` is not an absolute path: then it exports neither variable and logs `v2 integration root is unavailable`. It exports `WEZTERM_ATTENTION_ROOT` only when `libexec/attention-rs` exists under the integration root, which is the plugin's own checkout unless `integration_root` names another; otherwise it logs once that the command is missing.

### The mux server runs the config too

A `wezterm-mux-server` loads your WezTerm config itself, plugin included, and the panes it spawns get `WEZTERM_ATTENTION_DIR` and `WEZTERM_ATTENTION_ROOT` from that run, not from the GUI's (WezTerm source at commit `4fbd6b8e9`). Three things follow:

- Reloading the GUI's config does not reach the server. The server reloads when the config file changes, unless `automatically_reload_config` is `false`. After building the command, save the config file once, or restart the server, before opening new mux panes.
- The GUI's debug overlay does not show the server's log lines, the plugin's "command is missing" line included. A server started with `--daemonize` writes them to `log` beside WezTerm's default socket (`~/.local/share/wezterm/log` on macOS), unless `daemon_options` sets `stdout` or `stderr`; a server in the foreground writes them to its terminal.
- Without the `dir` option, the plugin picks the state directory from the environment of the process running it. A server started from a shell whose `WEZTERM_ATTENTION_DIR` or `XDG_STATE_HOME` differs from the GUI's records into one directory while the GUI reads another. Set `dir` to an absolute path when the two can start from different environments.

After a GUI attaches to an existing mux, it waits for two reads of a window's panes, normally one `status_update_interval` apart, with the same pane count, republishes valid claims, and retries after 2, 5, 10, and 30 seconds while any pane remains unpublished. One schedule is shared per socket. The child PATH includes WezTerm's executable directory. A timer rechecks GUI-window inventory before retrying. If inventory is unavailable, another read of the window's panes must renew the unpublished observation; otherwise that retry is retired. Later reads can restart publication. This retires retry evidence, not pane state.

Republication needs the socket of the mux behind the domain:

- A unix domain with an absolute `socket_path` uses that path.
- A unix domain with no `socket_path`, including WezTerm's implicit `unix` domain, uses WezTerm's default socket: `$XDG_RUNTIME_DIR/wezterm/sock` on Linux when `XDG_RUNTIME_DIR` is set, else `~/.local/share/wezterm/sock`.
- A domain with a `proxy_command` or a relative `socket_path` has no socket on this machine to republish through. The plugin logs once for panes on such a domain; when their shell runs on this machine, they show attention again after its next prompt republishes. A domain named in `remote_domains` republishes on its own machine instead.
- A server whose config lists several `unix_domains` listens on all of them, but gives its panes only the last one's `socket_path` (WezTerm source at commit `4fbd6b8e9`). A GUI attached through another of them finds no claims to republish, and its panes show attention again only after their shell's next prompt.

The domain lists are read when a poll needs them, so `unix_domains` set after `apply_to_config` still counts. The `local` domain, every exec domain, every serial port and every WSL domain are this GUI's own panes and need no republication.

Publication validates the socket, pane ID, tty owner, character-device type, claim, and opened tty fingerprint. It writes terminal output only; it never writes pane input.

## Panes on another machine

A unix domain whose mux runs on another machine, as one that a `proxy_command` reaches over ssh does, has its records in that machine's state directory. Name the domain in `remote_domains`, and the plugin reads them from there:

```lua
attention.apply_to_config(config, {
  remote_domains = {
    ["work-laptop"] = {
      -- The argv that runs one shell command line on that machine, as ssh does:
      -- the plugin adds the command line as the last argument.
      command = { "ssh", "-T", "-C", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8",
        "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3", "work-laptop" },
      -- The socket of the mux the domain attaches to, as a path on that
      -- machine. A path that starts with ~/ is under that machine's home.
      socket = "~/.local/share/wezterm/sock",
      -- Optional: the state directory there. Without it, that machine's own
      -- WEZTERM_ATTENTION_DIR, then $XDG_STATE_HOME/wezterm-attention, then
      -- ~/.local/state/wezterm-attention, as the command's shell sees them.
      dir = nil,
      -- Optional: the attention command there. Without it, `attention` on the
      -- command's PATH.
      attention = nil,
    },
  },
})
```

That machine needs `attention` 1.0.0 or later, `/bin/sh` and `awk`.

- **Reading.** While a window shows the domain, the plugin starts a fetch at most every 3 seconds, in a `wezterm.time.call_after` callback of its own, so no poll and no tab bar draw waits on it. A fetch runs `command` once. On that machine it asks `attention tab-source` which mux runs behind `socket`, and prints the records the plugin reads for each pane this GUI shows from that mux. The plugin keeps them in memory. Each fetch is a new ssh connection unless your ssh configuration shares one, and the records are JSON, so ssh's `-C` shortens a fetch on a slow link.
- **Which panes.** A pane's identity is believed only when it names the realm and incarnation of that mux. Two machines whose users have the same home and socket path have the same realm, so the incarnation is what tells them apart. Before that machine has said which mux runs there, the first fetch reads the panes under the mux that the lowest-numbered pane's identity names, and keeps the records only if that machine says it runs that mux. So states appear with the first fetch, unless that pane names another mux, as one can when an ssh session in it reaches another machine whose agent prints its own identity there; then they appear with the second.
- **What is written.** No record of such a pane is written on this machine: the [drawn tab order](building-on-attention.md#the-drawn-tab-order) this GUI publishes keeps the text of a tab of such panes but names none of them. On that machine, focusing such a pane acknowledges its finished or waiting mark there, as focusing a local pane does here: the plugin runs `attention plugin acknowledge` through `command`, in a `wezterm.time.call_after` callback of its own, so no poll waits on it, and the mark goes once the next fetch reads the acknowledgement. That command writes it only while the activity you were shown is still the pane's, so a slow connection cannot clear a newer turn. A failure is logged once for each kind (`attention plugin acknowledge failed for pane N on the machine behind domain ...`); one that can pass, such as a connection that failed, is tried again later. The review and mute keys do nothing on such a pane and say so once in the log. A view of such a pane carries no lifecycle evidence: its `lifecycle.availability` is `absent`, because a fetch does not read lifecycle snapshots or prompt records.
- **When a fetch fails.** The panes keep what was last read for 30 seconds, then show nothing until a fetch succeeds. Each kind of failure is logged once. A fetch still running after 60 seconds is given up on and a new one starts; ssh's `ServerAliveInterval` and `ServerAliveCountMax` end the old one on a dead link.
- **Identity.** A GUI attached to a mux learns a pane's user variables only when the pane sets them after it attached: a client pane starts with none (`wezterm-client/src/pane/clientpane.rs`, WezTerm source at commit `4fbd6b8e9`). So, with the waits and retries described above for a local socket, one schedule per domain, the plugin runs `attention hooks publish --socket <socket> --quiet` on that machine through `command`, for every pane there, with no `--except-pane`, as that machine's own GUI would. It writes each pane's identity to that pane's terminal there, and briefly holds the claim lock of each pane that has records there, as any publication does.
- **Time.** A mark with a time limit (`attention mark --ttl-ms`) is timed by this machine's clock against the time that machine wrote it.

## Bash launch claims

Source the Bash integration from `~/.bashrc`. The variable is set only inside WezTerm, and only once the command is built, so guard the line:

```bash
[ -n "${WEZTERM_ATTENTION_ROOT:-}" ] && . "$WEZTERM_ATTENTION_ROOT/shell/wezterm-attention.bash"
```

Bash automatically gives each top-level `claude`, `codex`, `pi`, or `agy` command a new launch ID. The
supported command set can be changed before sourcing:

```bash
export WEZTERM_ATTENTION_COMMANDS='claude codex pi agy'
```

Sourcing the file a second time installs nothing new, so `source ~/.bashrc` after an edit is safe; if your rc file assigned `PROMPT_COMMAND` in the meantime, the second source puts the prompt hook back. When [bash-preexec](https://github.com/rcaloras/bash-preexec) is loaded (atuin and some prompt tools load it), the claim runs through its `preexec_functions`, once per command line, so `claude && codex` share one launch ID there; without it, each simple command gets its own. The integration keeps `$?` and `$_` intact for your later prompt commands and commands. After an agent returns to the prompt, the prompt hook records the return and unsets `WEZTERM_ATTENTION_LAUNCH_ID`.

## Zsh launch claims

On macOS, zsh needs no claim step. Start any supported agent as you would anywhere: the agent's
first session start claims the pane for the agent's own process, through the hook command in the
[setup guide](setup.md) or, for Pi, through the extension. Sourcing the zsh
integration is optional there. It republishes the pane's claim at every prompt, and there it clears
the activity an agent left behind once the agent's process has exited; without it, that activity
stays until the next agent claims the pane.

The explicit claim below is still the way to claim on Linux, where an agent does not claim its own
pane in 1.0, and on macOS it gives the agent an inherited launch id, which `attention mark`
needs. Once a shell has claimed a pane, that pane refuses events from an agent
started there without the claim's launch id; open a new pane to go back to agents claiming for
themselves. Zsh exposes compound command lists too late to distinguish every executed agent
command, so its claim is explicit. In `~/.zshrc`:

```zsh
[[ -n "${WEZTERM_ATTENTION_ROOT:-}" ]] && source "$WEZTERM_ATTENTION_ROOT/shell/wezterm-attention.zsh"
(( $+functions[wezterm_attention_claim] )) || wezterm_attention_claim() { return 0 }
```

Then launch agents through the claim:

```zsh
wezterm_attention_claim && <agent>    # e.g. wezterm_attention_claim && claude
```

Call `wezterm_attention_claim` once immediately before each supported agent launch. The zsh prompt
hook still republishes the current claim automatically. Both run only inside a WezTerm pane: outside one, the prompt hook does nothing and the integration file's `wezterm_attention_claim` returns 0, so `wezterm_attention_claim && claude` still starts the agent. Where the guard skipped the file, the second line above defines a `wezterm_attention_claim` that returns 0, so the agent starts there too. Inside a pane whose `WEZTERM_ATTENTION_ROOT` names no built command, the claim returns 1.

### Where a redirect may go

`attention hooks claim` requires a terminal on its standard input: when standard input is not a
terminal it fails with `unsafe_tty: stdin is not a terminal` and the helper leaves
`WEZTERM_ATTENTION_LAUNCH_ID` unset. In the `wezterm_attention_claim && <agent>` form above, the
helper returns that failure and the `&&` stops the agent from starting, which is what the `&&` is
for.

After any command line other than one holding only `wezterm_attention_claim`, the zsh prompt hook
unsets `WEZTERM_ATTENTION_LAUNCH_ID`, so a program started after the agent exits does not inherit
its identity. Claiming on one line and starting the agent on the next still works: the line that
held only the claim keeps the ID for the next one.

The danger is a wrapper that calls the helper and launches the agent regardless of its status. There
the agent runs with no launch id, and nothing in the agent's own output says so. On macOS, in a pane
no shell has claimed, the agent then claims the pane for itself at its first session start, and its
callbacks are recorded as they would be under the claim. With
self-claim switched off, on Linux, or in a pane that already holds a shell claim, every callback
from that run is discarded.

`codex exec` and `claude -p` both commonly take a redirect, so put it on the agent and not on
anything that contains the claim:

```zsh
wezterm_attention_claim && codex exec "…" < /dev/null    # claim holds; the redirect is the agent's
```

The trap is a wrapper. If you write your own helper that calls `wezterm_attention_claim` and then
execs the agent, a redirect written on the wrapper applies to the claim inside it too:

```sh
with_attention_claim codex exec "…" < /dev/null          # claim fails, no launch id (see above)
with_attention_claim sh -c 'codex exec "…" </dev/null'   # claim holds
```

A wrapper that ignores the claim's exit status makes this silent. Check it, or keep the redirect
inside the innermost command.

### When a claim is refused

A claim belongs to the pane's own terminal. A program started inside the pane, such as tmux, screen or an editor's terminal, inherits `WEZTERM_PANE` but runs on a different terminal, and a claim from there would take the pane away from the agent that owns it. So `attention hooks claim` asks the mux for the pane and refuses with `unsafe_tty` when the mux lists the pane on another terminal, or does not list it at all. When the mux cannot be asked, it refuses if `TMUX` or `STY` is set, and otherwise proceeds. Start agents from the pane's own shell, not from a tmux or screen session inside it.

## Provider hooks

Registration is yours; this repository does not edit any agent's settings. The [setup guide](setup.md) has complete, copyable blocks for each hook-based provider. They come from the package's own description:

```sh
attention hooks describe --provider <provider> --json    # e.g. --provider claude
```

For each `registration=register` row, run the `attention` link on your PATH with that row's `arguments` and pass the original callback JSON on stdin, as one command that first sets `WEZTERM_ATTENTION_HOST_PID=$PPID` and then `exec`s it; the [setup guide](setup.md#claude-code-hooks) says why. Ignored rows are not registrations.

`SubagentStart` is a `register` row for Claude Code and Codex: a child is counted from its start,
and in Claude Code 2.1.283 a resumed child from its new start. Codex at source commit `985cf47a4`
sends `SubagentStart` only for a spawned or forked child, so a resumed Codex child is counted from
its first tool call. `SubagentStop` removes that exact child, and a Claude lead's
`Stop` removes each child its `background_tasks` no longer lists. Keep every hook
synchronous, which is how Claude Code 2.1.283 and Codex (source at commit `985cf47a4`) run a
command hook unless it sets `async: true`; an asynchronous hook can deliver one child's events out
of order, and a child can then stay counted after it stopped (see
[accepted limitations](accepted-limitations.md#the-sub-agent-count-depends-on-how-claude-code-and-codex-send-hooks)).

The bundled Pi extension is installed with `pi install` rather than registered here; see [Pi extension](setup.md#pi-extension). Its handlers enqueue without awaiting filesystem work and drain the queue during shutdown.

## How attention finds the wezterm command

`attention` runs `wezterm cli` to list a mux's panes. It looks for that command in this order:

1. `wezterm` in each absolute `PATH` entry. Relative entries such as `.` are skipped.
2. `$WEZTERM_EXECUTABLE_DIR/wezterm`.
3. `wezterm` in the directory of `$WEZTERM_EXECUTABLE`.
4. `/Applications/WezTerm.app/Contents/MacOS/wezterm`.

It never runs `$WEZTERM_EXECUTABLE` itself: inside a pane that variable names `wezterm-gui` or `wezterm-mux-server`, and neither of them is the CLI. A `PATH` entry is trusted as your own choice. A candidate from steps 2 to 4 is used only when it is still named `wezterm` after symlinks are resolved, and every directory above it is owned by root or by you and is not writable by group or others. A root-owned directory whose group is `admin` or `wheel` may be group-writable, which is how macOS installs `/Applications`, but never writable by others.

Every `wezterm cli` call passes `--no-auto-start`, so a query against a stale socket never starts a new mux server. A socket that refuses connections is not read as a server that exited, since a live server whose accept queue is full refuses too: its records are kept and reported as `socket_refused`. A GUI that quit is recognised instead by its `gui-sock-<pid>` process being gone. A call that runs past its deadline is killed together with its whole process group. When a pane listing fails on a socket that does not refuse, the diagnostic names the executable and what went wrong. The code is `realm_unavailable` for `wezterm cli list via <path> timed out after 5000 ms`, `… exited with status N`, `… was killed by signal N`, `… could not be started` and `… output could not be read`, and `record_invalid` for `… output exceeded its bound`. A control character in the path prints as `?`. A `realm_unavailable` listing is a probe that did not answer: `doctor` and `sweep` are then incomplete and exit 1.

## Verify the installation

```bash
attention doctor
attention bindings --json
attention sweep --json
```

`doctor` covers CLI-visible files, sockets, processes, permissions, versions and the environment it runs in. It explicitly does not observe GUI user variables. Run inside a pane, the `environment` probe checks that the pane's socket has a server identity that hooks can find; where an agent can claim its own pane (macOS, unless `WEZTERM_ATTENTION_ENABLE_SELF_CLAIM` switches it off), an identity nothing has published yet is `unobserved`, because the agent's first session start publishes it; outside a pane it says `unobserved`. Any probe that had nothing to check says `unobserved` rather than `healthy`, and `result.unobserved` lists those probes and nothing else; when every probe but `versions` was unobserved and there are no diagnostics, the whole report says `unobserved`. `doctor` prints the JSON envelope, with each probe and its status in `result.probes` and every finding in `diagnostics`.

The `hooks` probe reads the file each agent takes its hooks from: `settings.json` for Claude Code, `hooks.json` and `config.toml` for Codex, `config/hooks.json` for `agy`. It reads the default profile folder, the one `CLAUDE_CONFIG_DIR` or `CODEX_HOME` names where doctor runs, and each one a binding was recorded from. It does not see a profile that only an alias or a launcher names until a session of it is recorded; run doctor with the variable set for that one, as in `CODEX_HOME=/path/to/profile attention doctor`. When it did not check the folder the variable names, because it was not found, cannot be looked into or holds no sign that the agent ran there, the probe's `notes` say so. Pi is not checked: it loads Attention as an extension and has no hook file.

An agent that has run in such a folder and registers only some of the events in [Setup](setup.md) is a `hooks_unregistered` finding. So is one that registers none, unless its sessions were recorded, which shows that its hooks come from elsewhere. Hooks that the file switches off are `hooks_disabled`: with `disableAllHooks` for Claude Code, `hooks = false` under `[features]` for Codex, and `"enabled": false` for `agy`. A file that is not valid JSON is `record_invalid`, and so is a Codex `hooks.json` with a key other than `description` and `hooks`, which Codex refuses whole, unless `config.toml` registers every event. A file that cannot be read, or is not a regular file, is `probe_unavailable` and makes the report incomplete; the probe itself says `unavailable`, or `finding` when it has one of the others too. The probe is `unobserved` when no agent has run, or when all it has to go on is recorded sessions of agents whose files name none of Attention's hooks.

`healthy` means that a profile registers every event, or that sessions of it were recorded and another command in its JSON file stands in for the events it lacks. The probe's `notes` name what doctor assumed or did not check: hooks that come from elsewhere or from another command, hooks with a matcher or an `if`, hooks that record only in a pane a shell claimed because they do not set `WEZTERM_ATTENTION_HOST_PID=$PPID`, and whether Codex runs the hooks it lists. See [accepted limitations](accepted-limitations.md#doctor-judges-hooks-by-the-files-it-reads).

`sweep` previews and removes nothing unless `--apply` is given. `attention sweep --apply` makes up a fresh operation id for that run and reports it in `result.operation_id`. After a run that was interrupted, run `attention sweep --apply` again; the [record contract](record-contract.md#trust-boundary) says what that run does and what it does not find.
