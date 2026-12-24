# Instructions for agents working in this repository

[E2E map](docs/e2e-map.md)

## Releasing

Cut a release only when the maintainer asks for one. When you push a change
without a release, say in your readout that it is not released yet, so the
maintainer can ask for one. A Linux job (`.github/workflows/linux-tests.yml`)
runs most of the tests on each push to `main` and each pull request, and lists
what it leaves out. `tests/gate.sh` stays the check a release has to pass, and
nothing runs it for you.

A push to `main` reaches users before any release:
`wezterm.plugin.update_all()` takes the newest commit. So have a change to
`plugin/` read by someone who did not write it before you push it, not after.
On 2026-12-23 a polling change was pushed first; its review then found four
faults, and the fix for those put a worse one on `main` for an hour.

Before picking the version, look for work that already names it:
`git worktree list`, `gh pr list`, and each open branch's `CHANGELOG.md` and
handoff notes. Tell the maintainer about such a branch before releasing. 1.17.0
was cut from `main` on 2026-11-25 while an open branch's notes named 1.17.0 as
its own release; the branch then had to merge the tag and take the next number.
Check also which build `attention --version` reports on the machine before
promising an install: the installed command can come from another worktree.

1. Pick the version from "The product version" in `docs/consumer-guide.md`: a
   release that adds to a public contract raises the minor version, one that
   raises a schema or wire number raises the major version, and fixes only
   raise the patch.
2. Make one release commit. It sets the version in `Cargo.toml`, `package.json`,
   `Cargo.lock` (the `wezterm-attention` entry) and `protocol/v2.json`
   (`writer_version`, which `tests/rust/cli_shell_spec.rs` holds equal to the
   crate version), and dates the heading in `CHANGELOG.md` as
   `## X.Y.Z — YYYY-MM-DD`. The version changes in no other commit, because a
   build between releases reports the last release's version.
3. Run `sh tests/gate.sh` on that exact commit, at normal load: a one-minute
   load average under about 12. From an agent terminal that holds a controlling
   `/dev/tty`, run `sh tests/gate.sh` detached from the tty (for example with
   `stdin=DEVNULL` in a new session), or `tests/shell/zsh_integration_spec.sh`
   can hang waiting on `/dev/tty`. At load 203 two shell timing specs failed in
   the 1.0.0 gate run, and a rerun at normal load passed. Load can also rise
   during a run: the 1.15.1 gate started at 11.8, reached 44, and failed only
   the hook-latency comparison (`sequential_p95_within_2x` from
   `tests/python/measure.py`, a 95th-percentile ratio against a fixed old
   build). Before rerunning after that comparison fails, diff the hook
   writer's code since the last gate that passed: when it is unchanged, the
   failure is the load; a rerun at load 11.9 then passed. Any other test that
   fails in the gate and passes alone is a timing question until measured:
   time what it waits on against the window it allows, since that can be slow
   for reasons of its own, as `lsof` was in the 1.16.0 gate (`16a9ee53`).

   When this machine will not get that quiet, run the gate on another one with
   `sh tests/gate-on.sh <ssh host>`: it copies the commit there, uses the same
   Rust version, and leaves the log in `target/`. That machine may have a
   different WezTerm, so also run `sh tests/shell/run_wezterm_smoke.sh` here on
   the same commit; it takes seconds. Do not name the machine in this
   repository, which is public.
4. Tag that commit `vX.Y.Z` and push the commit and the tag. Tag after the
   heading is dated: the `v1.0.0` tag sits one commit before the one that dated
   its heading, so the tagged `CHANGELOG.md` has no date. In a checkout whose
   plugin is live in WezTerm, then run `scripts/install-cli.sh` and save
   `plugin/init.lua` again, the only file of the plugin that WezTerm watches.
   From the release commit on, the plugin there is newer than the command, so
   at the next reload the tab asks for a rebuild.
5. Publish the GitHub release, with the body taken from the `CHANGELOG.md`
   section for that version.
6. Check the real tag. Run the "stay on a release" steps in `docs/setup.md` against it
   (`git clone --branch vX.Y.Z`, `scripts/install-cli.sh`, load the plugin by
   path), then confirm that `attention --version` and `hooks describe`'s
   `writer_version` both report the new version. In a scratch folder:
   - `git clone --branch vX.Y.Z https://github.com/pro-vi/wezterm-attention <clone>`.
     Git 2.50.1 warns that the annotated tag "is not a commit"; the checkout is
     still the tagged commit.
   - `sh <clone>/scripts/install-cli.sh`, then `<clone>/bin/attention --version`
     and `<clone>/bin/attention hooks describe --provider claude --json`, whose
     `result.writer_version` holds the version.
   - Write a config that loads the plugin as `docs/setup.md` shows,
     `loadfile(clone .. "/plugin/init.lua")("wezterm-attention", clone .. "/plugin/init.lua")`,
     calls `apply_to_config` and then `wezterm.log_info` with a marker, and
     run `wezterm --config-file <that config> show-keys`. Only the marker in
     stderr means the plugin loaded: when the config raises an error,
     WezTerm 20260905-195314-b99b1ca2's `show-keys` still exits 0 and prints
     nothing to stderr.
