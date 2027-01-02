# Accepted limitations

What this project knows is imperfect and has decided to ship anyway, with the
reason in each case. It is short on purpose: something leaves this file by being
fixed or by being reclassified as intended behaviour, not by being forgotten.

Most working notes — plans, review write-ups, triage records — stay on the
author's machine and are not in this repository. A few are tracked because
something still points at them: the setup guide and the consumer guide link to
`docs/reviews/lifecycle-contact-results.md`, for one. This
file is the maintained public account, and it is the one to read first.

## `expect` calls that rest on another function

`clippy::expect_used` is denied in shipped code, so every `expect` in `src/` outside
`#[cfg(test)]` sits under an `#[expect(clippy::expect_used, reason = "...")]` that
says why it cannot fail, and the gate fails when one stops firing. Most reasons are
visible on the line. The ones that name another function rest on a guarantee it
gives, so a change there turns the `expect` into a panic:

- the parent of a binding path in `sweep`, which `collect_binding_files` lists below
  the state root;
- the publication ids in `request_evidence`, which exist because snapshots are
  validated before they are assembled and `classify_tool` pairs a nonblocking
  result only with a question.

A panic from an `expect` in a hook is not a clean abort. It interrupts processing
wherever it lands, so the state a consumer then reads can be missing, stale, or
updated in one file and not another. Replacing one with `.unwrap_or(default)` does not
count as handling it: that turns a loud failure into a silent wrong answer. A failure
that nothing handles should return an `AttentionError`.

## One timestamp field carries four roles

`observed_mono_ns` orders activity writes, fences activity clears, supplies the
cutoff for a Codex parent's child clear, and controls how long a child's
permission request holds `notify` against the lead's tool calls.

A semantically repeated activity that is still shown keeps its earlier
timestamp. Advancing it would let a repeated Codex Stop clear children that
started after the original Stop. Repeated activity also keeps its event ID, and
its write time unless it carries a time limit: a repeated mark with `--ttl-ms`
takes the new write time, which restarts the limit (see the [record
contract](record-contract.md#ordering-and-wall-age)). A repeat of an activity
that expired, was cleared or was acknowledged is a new event.

A lead turn end also checks the lead's recorded lifecycle events and the prompt
record's latest prompt under the writer locks. A newer prompt therefore
supersedes an older Stop even when both prompts produced the same `thinking`
activity, and even when only the prompt record holds it, as it holds a prompt
typed while its turn runs. The tests
`a_recorded_prompt_fences_stop_even_when_activity_is_deduplicated` and
`duplicate_codex_stop_keeps_a_child_newer_than_the_surviving_activity` in
`tests/rust/lifecycle_spec.rs`, and
`a_stop_older_than_a_prompt_typed_in_its_turn_leaves_the_turn_running` in
`tests/rust/lifecycle_spec/turn_endings.rs`, pin these requirements.

This check reads the lifecycle file and the prompt record apart and
uses whichever it can read. If neither is readable, native activity retains its
existing timestamp-based ordering.
Ordinary non-terminal activity writes still use that ordering alone. Splitting
all four roles remains a record-contract change.

## A Stop delivered again after its turn went on is a new end

A hook payload carries no delivery id, so Attention tells a `Stop` delivered
again from a new one by what the binding recorded, under the replay rule in the
consumer guide's [Public consumer contracts](consumer-guide.md#public-consumer-contracts):
once the turn went on after the stored end, a later `Stop` of it is its new
end. One delivered again then is written as a new end too: the tab shows the
turn finished, and the end can stop sub-agents that started after the original
`Stop` (see [One timestamp field carries four roles](#one-timestamp-field-carries-four-roles)).
`stop_hook_active` does not decide it. As of Claude Code 2.1.310 only a turn's
first `Stop` carries false, but Codex 0.163.0 runs a turn again under the same
id for input queued while it ran, and each run starts the flag false
(`codex-rs/core/src/tasks/regular.rs`), so two genuine ends of one Codex turn
can both carry false; a rule on the flag would drop the second one, and a
Claude Code that set it the same way would make it drop Claude's too. No source
of such deliveries is known while the hooks run synchronously, as
[Claude Code hooks](setup.md#claude-code-hooks) in the setup guide requires
(see [The sub-agent count depends on how Claude Code and Codex send hooks](#the-sub-agent-count-depends-on-how-claude-code-and-codex-send-hooks)).

The same rule takes a genuine second end for a repeat when nothing was recorded
between the two, as when a `Stop` hook blocks twice and the continuation
between them only writes text: the stored end is delivered again and no new end
is recorded, though the tab still shows the turn finished.

The prompt record makes the same rule miss a turn that went on. A turn end
that cannot read the record, or reads one a failed write left behind, does not
see a prompt typed into a blocked `Stop`'s continuation, which only the record
holds, so a `Stop` after it that equals the stored end, with no tool call
between, is taken for a repeat and the tab stays thinking.

## A prompt hook delivered twice in one turn reaches consumers twice

A prompt typed while its turn runs is stored by the prompt record alone. The
same prompt hook delivered again is later, so it moves that record's `latest`
and is confirmed under an observation id of its own: a consumer cannot tell it
from a second prompt. No source of such deliveries is known.

## Consumer options belong to the hook invocation, not to each consumer

`--consumer` repeats, so one hook can deliver to several executables. The options
beside it do not repeat. `--consumer-timeout-ms` is one value applied to each
consumer in turn, and `--include-reply` and `--include-prompt` select content for
the single envelope every consumer receives.

Three things follow, and a consumer author should know all three before
registering a second executable:

- Consumers run in the order given, one after another, so the deadline multiplied
  by the number of consumers bounds the dispatch loop. It does not bound the hook:
  before the first consumer starts, the hook has already read its payload, applied
  the provider event and taken the record locks. That product is a floor for the
  hook's worst case, not the whole of it. All of it is spent inside a synchronous
  hook, with the agent waiting.
- A fast consumer and a slow one cannot be given different deadlines.
- Adding a consumer to a hook that already passes `--include-reply` or
  `--include-prompt` hands that text to the new executable as well. Content
  cannot be selected per consumer.

A failing consumer never stops the ones after it, and that part is genuinely per
consumer. `--strict` is not. It is one decision about the hook's exit code,
testing a single flag that any consumer which did not complete will raise, except
one not dispatched for an event skipped on purpose -- and
that a native outcome of ignored, conflict or partial raises just the same. One
consumer cannot be marked as allowed to fail while another is not.

## The two validators disagree on how a version may be spelled

`schema` on an ordinary record and `wire` on a published identity carry the same
number in both implementations, but not the same rule about its encoding.
`src/protocol.rs` requires an unsigned integer: `value.as_u64() == Some(...)`.
`plugin/protocol.lua` compares the decoded number. So `"schema": 3.0` is rejected by
Rust and accepted by Lua, and the disagreement is lexical -- it exists
only in the JSON text, and disappears once the value is decoded.

The project already draws this distinction where it decided it mattered: the Lua
side scans lifecycle snapshots for canonical integers before decoding. Ordinary
records and wire identity did not get the same treatment.

The Rust writer serialises through serde, which writes an integer, so it never
emits the disputed spelling.

The plugin writes no records. The one file it writes, a tab order, spells its
integers with `string.format("%d")` and its schema as a literal, and encodes the
`source` object with `wezterm.json_encode`, so it never emits `3.0`.

That leaves the divergence real but harmless: the Lua reader accepts a spelling
Rust rejects, and nothing this project ships produces it.

Tightening the Lua reader to match Rust is a reasonable change
rather than a risky one, and it is deferred for sequencing rather than danger:
it wants the canonical rule stated and raw-JSON fixtures for the integral-float
and exponent spellings, since a decoded fixture cannot express the difference.

## What sweep leaves behind

`attention sweep --apply` removes only ended bindings and closed panes' whole
trees under the retention rules in the
[record contract](record-contract.md#trust-boundary), with their session index
entries; and exited GUIs' tab-order files the record contract lists as collected.
Those rules keep sweep from removing state it cannot prove abandoned, and they
mean six kinds of leftover stay on disk:

- **An exited GUI's tab-order files that name mux panes, or no pane.** A file
  is removed only when it names no tab, or when it names at least one pane and
  every pane it names is verified absent. The GUI's own local panes are, once
  it has exited (see the next section), so a file naming only claimed local
  panes goes. A pane no launch has claimed is named by a bare decimal id,
  which names no realm to ask, so a window with one plain shell pane keeps its
  file. So does a window holding only panes of a domain named in `remote_domains`: its file names none of them.
  A window attached to a mux server names that server's panes, which are
  usually still running, or gone together with their socket with nothing to
  show the server gone, which a reader reports as unavailable rather than
  absent. So that file stays until you remove it. So
  does a file naming a pane whose realm or incarnation records are gone, as
  after you remove a server's records by hand; with no socket to ask, it
  leaves sweep complete. It is safe to delete
  `tabs/<incarnation id>-<window id>.json` by hand once no GUI with that
  window is running.
- **Temporary files from an interrupted write, outside a tree being removed.**
  So is a review that an earlier plugin build had moved aside to
  `<review>.json.<session>.<ms>.clear` while clearing it, and never finished with. They do not stop a binding or pane tree from being
  pruned, and they go with that tree when it is, but sweep collects none on its
  own.
- **A half-removed binding directory.** A crash while a binding directory was
  being removed can leave part of it behind. While the pane is live, retention
  does not touch its tree, so the remainder stays. Sweep finds a binding by its
  `binding.json`, so a directory left without one also stays after the pane
  closes: no command lists it, and `sweep --apply` reports a complete run.
- **Panes with no binding, and server folders.** Sweep finds its work through
  bindings. A pane folder holding only a claim or a mark, with no binding, is
  never visited, and nothing removes a realm or incarnation folder, empty or
  not. A GUI's realm comes from its `gui-sock-<pid>` path, so each GUI launch
  adds one.
- **Bindings and panes that hold the per-child files of builds before 1.0.0.**
  Development builds wrote `agents/`, `agents-clear.json` and
  `agents-floor.json` in a binding's directory before `children.json` replaced
  them. Sweep no longer knows them, so it keeps such a binding or closed pane
  as it keeps any with a file it does not know, and `doctor` reports the files.
  Remove those three by hand and the next sweeps collect the rest.
- **A binding a new claim replaced before it ended.** Sweep ends only a pane's
  current binding. A binding whose pane was claimed again while it was still
  active is no longer current, so it never ends, and `attention bindings` lists
  it as `active` with `current: false` for good.

Collecting any of these would be a new deletion, and would need the same
evidence rule the others have.

## The sub-agent count depends on how Claude Code and Codex send hooks

Attention counts a sub-agent from the hooks Claude Code and Codex run, and stops
counting it only on a hook that says it ended (see the
[record contract](record-contract.md#child-presence)). The count is exact only
while the behaviours below hold. Each belongs to another
program, so each names what it was checked against and what the tab shows if it
stops holding.

- **Each hook finishes before the agent goes on.** One sub-agent's events then
  reach the writer in the order they happened, which is why `children.json`
  keeps no record of sub-agents that stopped. Checked in Claude Code's hooks
  documentation, read on 2026-09-27 with Claude Code 2.1.283 installed ("By
  default, hooks block Claude's execution until they complete"), and in Codex
  source at commit `985cf47a4`, which awaits each hook it runs; not run live on
  Codex. Both let a command hook opt out with `async: true`, and Claude Code
  also with `asyncRewake: true`, which its hooks reference, read on
  2026-10-01 with Claude Code 2.1.287 installed, says "runs in the
  background"; the blocks in [Setup](setup.md#claude-code-hooks) set neither. Under an asynchronous hook, a sub-agent's older tool
  call can arrive after its `SubagentStop` and add it again, and it then stays
  counted until its session ends.
- **A Codex parent stops only after its sub-agents have.** A Codex parent
  `Stop` removes every sub-agent whose last event came before it, because Codex
  sends no stop for an interrupted sub-agent (next item). The Codex runtime
  does not enforce the order: in its source at `985cf47a4` no step of a turn
  waits for running sub-agents, and the model waits by calling `wait_agent`. In
  the sessions recorded with Codex CLI 0.157.1, none of the 11 with sub-agent
  events showed sub-agent work after the parent's `Stop`. If a parent does stop
  first, its sub-agent is not counted from that `Stop` until its next event,
  which counts it again, and that event's hook prints
  `attention: child_active_after_parent_clear: …` on stderr; its `SubagentStop`
  after the parent's `Stop` prints the same. A sub-agent that sends nothing more
  before it ends is not counted again at all, and one that stays quiet past its
  parent's next `Stop` is counted again without the report, since the set keeps
  only the latest parent stop's removals.
- **Codex reports no interrupted sub-agent.** In Codex source at `985cf47a4`,
  an interrupt runs no hook for a sub-agent's session, and a parent's `Stop`
  carries no list of running sub-agents. An interrupted Codex sub-agent
  therefore stays counted until a later parent `Stop` is published after its
  last event, or its session ends; a `Stop` that repeats the stop the tab
  already shows is skipped and keeps the earlier cutoff (see
  [One timestamp field carries four roles](#one-timestamp-field-carries-four-roles)). If Codex starts sending either report, it can
  replace the parent-stop rule above.
- **Codex sends `SubagentStart` for the sub-agents it spawns.** Codex source at
  `985cf47a4` dispatches it, with the sub-agent's `agent_id` and `agent_type`,
  for a spawned sub-agent whether it starts fresh or forks its parent's
  history, and skips it for internal and system sub-agents. No live Codex
  session has shown it yet. Without it, a Codex sub-agent is counted from its
  first tool call, which carries its `agent_type` in the same source.
- **Claude Code starts a resumed sub-agent again under the same id.** Claude
  Code 2.1.283 sent `SubagentStart` with the same `agent_id` when a stopped
  sub-agent was woken by its own finished background shell, then its tool
  calls and a second `SubagentStop`. Claude Code's sub-agents documentation,
  read on 2026-09-27, says "Resuming starts a new run of the agent under the
  same ID". If a resume stops sending
  `SubagentStart`, a resumed sub-agent is counted from its first tool call
  instead.
- **Claude Code lists the tasks it still runs when the lead stops.** In two
  headless sessions of Claude Code 2.1.284 on 2026-09-29, all 7 lead `Stop`s
  and all 4 `SubagentStop`s carried `background_tasks`, and its changelog
  adds the field in 2.1.145. A lead `Stop` named each running
  sub-agent under the id its `SubagentStart` carried, and named none once they
  had ended. The list on a `SubagentStop` still names the sub-agent that is
  stopping, so only the lead's `Stop` is read. A sub-agent given a model id that
  does not exist sent `StopFailure` with its own `agent_id` and no
  `SubagentStop`, and neither of the lead's next two `Stop`s listed it. Attention
  ends a counted sub-agent that a lead `Stop` no longer lists, unless it had an
  event after the `Stop` began. One that starts in the few milliseconds between
  Claude taking the list and the `Stop` hook starting is ended too, and counted
  again at its next typed event. An end-to-end run on 2026-09-29, with a real
  Claude Code 2.1.284 session and the README's hooks in a pane of a disposable
  mux server and a temporary state directory, counted a sub-agent that failed
  at its start when it started and ended it at the lead's next `Stop` after the
  failure; the build before this rule (`a199dfb`) left it counted. A sub-agent
  running one quiet `sleep 20` stayed counted through a lead `Stop` that listed
  it, and left at its own `SubagentStop`. Not observed: a sub-agent the API ended mid-run, as
  the two behind the `+2` below were. If Claude Code keeps listing such a
  sub-agent, it stays counted. If the field goes, or `Stop` stops carrying it,
  the count is too high after an unreported end again. If the field stays but
  its ids stop matching, each lead `Stop` ends every counted sub-agent and its
  next typed event counts it again, so the tab reads low in between.
  `tests/python/claude_contact_check.py` repeats the observations above against
  the installed Claude Code; the gate runs it when `ATTENTION_CLAUDE_CONTACT` is set.
- **Claude Code's own agents carry no type.** The agents Claude Code runs for
  itself are told apart only by an empty or
  missing `agent_type`, so a tool call is counted only when it names a type. In
  one session of Claude Code 2.1.283, four such agents sent only a
  `SubagentStop` with `agent_type: ""`, and one sent a single Bash `PreToolUse`
  with no `agent_type` and nothing else, which would otherwise have been
  counted until its session ended. Every tool call of a sub-agent launched
  through the Agent tool carried its `agent_type` in that session. The session
  ran with transcript saving turned off, which may change what these agents
  send.
  Claude Code's hooks reference, read on 2026-10-01 with Claude Code 2.1.287
  installed, says an internal agent's `SubagentStop` carries as `agent_type`
  the agent name the session runs as, set with `--agent` or the `agent`
  setting, and an empty one without it. No such session was captured. If an
  internal agent's tool call carries that name too, one that sends a tool call
  and no stop is counted until its session ends.

## A sub-agent whose end is never reported stays counted until its session ends

Nothing removes a sub-agent for being quiet, so one whose end never reaches the
writer stays counted, as `+1` on its tab, until its session's `SessionEnd`, or
until the pane moves on to another session. A Codex sub-agent also goes at a
later parent `Stop` that is published after its last event; a repeated `Stop`
the writer skips keeps the earlier cutoff. A Claude sub-agent also goes at the
next lead `Stop` whose `background_tasks` no longer lists it, so what stays
counted to the session's end is one that Claude Code still lists, or one in a
Claude Code session that sends no list. An Agy sub-agent also goes on a lead or
child `PostToolUse` of `manage_subagents` (`kill` / lead `kill_all`) or a
terminal lead `Stop` (`fullyIdle != false`).
The end goes missing when:

- the `SubagentStop` hook failed, timed out, or was not registered;
- the user pressed Esc on a foreground sub-agent, if Claude Code sends no
  `SubagentStop` then. This is untested: Claude Code 2.1.283 launched every
  sub-agent in the background (2 of 2, also when asked for the foreground), and
  its changelog for 2.1.198 says "Subagents now run in the background by
  default". Esc on the lead while a background
  sub-agent ran fired no hook, and the sub-agent sent its `SubagentStop` when it
  finished its command;
- the API ended the sub-agent. In Claude Code 2.1.283, two sub-agents stopped
  by an API error mid-run sent no `SubagentStop`, while every sub-agent that
  finished in the same session sent one. In Claude Code 2.1.284, one whose
  model id does not exist failed at its start the same way, with a
  `StopFailure` for its `agent_id`, and no lead `Stop` listed it afterwards;
- a Codex sub-agent was interrupted, or a hook ran asynchronously, as the
  previous section describes.

Earlier builds hid a sub-agent ten minutes after its last event, which also hid
sub-agents still running one long command. A count that can stay too high was
chosen over one that drops a sub-agent that is still working. There is no
command to remove such a sub-agent by hand.

## An invalid child set, lifecycle file, prompt record or host record is started again, and loses what it held

A hook that finds `children.json`, `lifecycle.json`, `children-lifecycle.json`,
`prompts.json` or `host.json` invalid, or naming another provider than its binding, renames it to
`.<file name>.invalid.<uuid>`, applies its event to a new file, and reports
`record_invalid`. The rename moves the file as it stands: a link to a file that
is not valid is moved aside as a link, and sweep then keeps that binding, as it
keeps any that holds a link; a link to a valid file, or to nothing, is replaced
by a regular file at the next write. The renamed files are write leftovers:
they go with their binding, and sweep collects none on its own (see
[What sweep leaves behind](#what-sweep-leaves-behind)).

What starting again loses differs by file:

- **The child set.** The new set is written even when the event changes
  nothing else. While the set is invalid, until the next event that writes it
  (a child's start, stop, tool call, permission request or Agy `ask_question`, a
  Codex parent's `Stop`, a Claude lead's `Stop` that lists tasks, or an Agy
  lead `manage_subagents` `kill`/`kill_all` or terminal `Stop`), the tab shows
  `+?`. The
  sub-agents the
  invalid set held are counted again only at their next event, so one in
  the middle of a long command stays uncounted until it calls another tool or
  stops.
- **A lifecycle file.** The new file holds only the observation the hook was
  adding, and both its pools carry a retention floor just below that
  observation, so readers see the earlier evidence as evicted rather than as
  never recorded. A hook that was already running when the file started
  again, and stamped its observation earlier, falls at or below that floor:
  its observation is refused, as one below an eviction floor is, and its
  consumer is not run. A hook only reads a lifecycle file when it has an
  observation to add, so an invalid one stays in place, and readers show it
  as invalid, until the next such hook.

The rename happens while the hook plans its writes, so if a write in the same
hook fails before the new file is in place, or the lifecycle observation is
itself refused, no file is left. Without a `children.json` the tab shows no
count, not `+?`, until the next event that writes the set. Without a lifecycle
file readers show no evidence from it, and the next observation starts a file
with no floor. A failure after the new file is in place, such as a failed sync
of its directory, leaves the new file, as
[A record write can be reported failed after readers already see it](#a-record-write-can-be-reported-failed-after-readers-already-see-it)
describes.

Counting what an invalid set held, or showing what an invalid lifecycle file
held, would mean trusting a file that failed validation. The moved-aside file
keeps that evidence on disk until its binding goes.

## A child set or lifecycle file you cannot read, or a newer version wrote, refuses every change

A hook never overwrites `children.json`, `lifecycle.json` or
`children-lifecycle.json` when this user cannot read it or a newer version
wrote it. The hook refuses its change to that file with a diagnostic, and the
consumer the hook would have run is not run. Every later change to the file is
refused the same way until you delete it: sweep keeps a binding that holds
such a file, and resuming the same session in the same launch reuses its
directory.

Overwriting a file a newer version wrote would lose what that version
recorded, and a file that cannot be read cannot be shown to be invalid.

A `prompts.json` or `host.json` that cannot be read or that a newer version
wrote is left as it is too, but nothing is refused for it: the hook writes its
lifecycle observation, runs its consumer, and reports the prompt or host record.
A prompt typed while its turn runs is the exception, since only the prompt
record stores it: it is rejected and reaches no consumer. A turn end whose
prompt record cannot be read decides from the lifecycle file alone and reports
nothing for the record, so it can miss a prompt only the record holds (see
[A Stop delivered again after its turn went on is a new end](#a-stop-delivered-again-after-its-turn-went-on-is-a-new-end)).

## A plugin and a command from either side of the child set show no sub-agents

The plugin reads `children.json`; builds of the command before it wrote one file
per sub-agent under `agents/` instead. A plugin that reads `children.json`
beside a command that does not write it, or an older plugin beside a command
that writes only `children.json`, shows no sub-agents: each finds none of the
files it reads, and the tab shows neither a count nor `+?`.
Updating the plugin does not rebuild the command, so run
`scripts/install-cli.sh` after `wezterm.plugin.update_all()`, as
[Install](../README.md#install) says.

## A plugin older than the command reads a lifecycle file holding a follower's turn end as invalid

A command that records a Codex turn's errored end writes an `attempt_outcome`
with `source_event` `task_complete`, which a plugin from 1.1.0 or earlier does
not list. One that records a Claude turn stopped with Esc writes a
`user_interrupt` with `source_event` `session_status`, which a plugin from 1.3.0
or earlier does not list. Such a plugin reads the binding's `lifecycle.json` as
invalid and shows its pane with no lifecycle until the end leaves the pool. A
command recording Agy events writes `provider: "agy"` (including
`user_interrupt` with `source_event` `agy_status`), which a plugin from 1.17.0
or earlier does not list in `enums.providers`; such a plugin rejects the
binding's `binding.json` (and `children.json`/`lifecycle.json`) and returns an
empty view for that pane until the plugin is updated and reloaded. A plugin
reads the manifest once, when WezTerm loads its configuration, so one updated
on disk still reads that way until the configuration is reloaded. Update the
plugin with the command, as [Install](../README.md#install) says.

## A record write can be reported failed after readers already see it

Every record is written the same way, by `atomic_replace_bytes` in
`src/records.rs`: the bytes go to a temporary file, which is synced and renamed
over the record, and then the directory is synced so that the rename survives a
crash. If that last sync fails, the write is reported failed
(`state_permissions`, "state directory could not be made durable") although the
new record is already in place and every reader sees it. The hook then reports
its event as failed, and the records its plan would have written after that one
are not written. A failed write of any record written before the lifecycle
observation is reported alone: what the plan itself would have reported, such as
the restart of an invalid child set or lifecycle file, is not in the report. Only the lifecycle
observation, which is written last, keeps the plan's diagnostic under `replaced`
in its write error. A directory that cannot be opened for the sync is not synced,
and the write is reported as made, though a crash can still undo it.

This holds for every record kind, `children.json` included: a `SubagentStop`
can be reported failed after the sub-agent has left the set, and the lifecycle
observation that event would have written after it is then missing. Later
writes are not misled, because every writer reads the records as they stand,
under its locks, before it decides, never what an earlier hook reported; the
[record contract](record-contract.md#consumer-boundary) says a failure after the
rename requires reading the actual state before a retry. Telling a visible write
from a durable one would need a state that every reader understands, and no
record kind has one.

## A mux server whose socket was removed, replaced or refuses keeps its records

Sweep reclaims the panes of a server it can show has exited. A GUI that quit is
one: its socket is its own `gui-sock-<pid>`, and no process with that pid exists,
whether its socket file was left behind or not. So the records of GUI-local
panes are reclaimed by the two-observation rule, and after the retention age
their pane trees go too.

A server whose socket file no longer exists, whose path now holds a different
socket, or whose socket refuses connections, is another matter. It may still
run with its socket file deleted, or with another server bound over the same
path (WezTerm removes a socket file in its way before binding), and a `chmod`
or `touch` on a live socket changes its identity too. A refusal does not show
it gone either: macOS refuses a connection to a live listener whose accept
queue is full, which a server that stopped accepting fills with each listing
that timed out, and WezTerm stops accepting after its first accept error while
the server and its panes run on. Only one thing outside the server tells a
stopped one from a running one: the process listing, when it read every process
of this user and none carries that socket and pane id. When it cannot say that,
the records are kept: sweep neither ends those bindings nor removes those pane
trees, readers report the panes `unavailable` with a `socket_gone`,
`incarnation_changed` or `socket_refused` diagnostic, and `doctor` and `sweep`
report the whole kept history once per code, listing each incarnation with its
`path` and `pane_count`. That is a finding, not an unanswered probe, so `sweep`
and `doctor` still give a complete answer and exit 0 however much of it there
is.

The listing rarely says it. macOS hides the environment of its own system
binaries, Apple's `/bin/zsh` and `/bin/bash` among them, and every Mac runs some
of them as the user, so there the listing never reads every process. On Linux,
one process of the user that has made itself non-dumpable is enough to leave
the listing incomplete, and ssh-agent does that by default, so Linux usually
behaves the same.

Once you know such a server is gone, remove its records yourself: the `path`
each incarnation carries in that diagnostic is relative to the state root, as
in `<state root>/v2/realms/<realm id>/incarnations/<incarnation id>`.

## Empty session directories stay in the index

The session index keeps one directory per provider session, `v2/sessions/<session key>/`.
Retention removes a binding's entry but never the directory, even once it is empty: a bind of
the same session in another pane may be creating its entry there at that moment, and removing
the directory under it would refuse that bind. So one empty directory stays for every provider
session ever bound. Each is an empty directory; remove the empty ones by hand if their number
matters to you.

An entry whose binding is gone stays too. Retention finds an entry only through the binding it
names, so the entry left by a bind that stopped after writing it and before writing its binding,
or by removing an incarnation's records by hand, is never removed. Readers skip such an entry, as
a walk would find no binding there. `doctor` walks every directory the index keeps, so its cost
grows with the number of provider sessions ever started, not with the live store.

## After a reboot, pane retention can wait without bound

Absence sightings are ordered by the monotonic clock, which restarts at boot. A
sighting recorded before a reboot reads as later than now and restarts the
count, which costs a minute. An end sweep writes after a reboot names the
binding event it ends, so it ends that binding whatever its stamp, and the
pane's retention counts from it as usual. A binding end recorded before a reboot
is worse: no sighting from the new boot can be shown to follow it until the new
uptime passes the uptime at which the end was recorded, so retention of that
pane's tree waits until then. A machine rebooted more often than that never
removes the tree. This errs toward keeping records: nothing is removed early.

## The session index trusts every writer to keep it

Once `v2/sessions/complete.json` exists, `bindings --socket` and `inspect` look
for the other bindings of a session only where the session index names them.
Every binding this version writes gets its entry in the same commit. A binding
written without one -- by an older `attention` still running hooks after the
store was marked, or by hand -- is not found as a rival, so a conflict with it
is not reported, until an entry is written for it. The carry of your review flag
to a resumed session's new pane also finds the earlier binding through the
index, so a flag on such a binding stays behind. `attention sweep --apply`
without `--realm` writes a missing entry for every binding it reads; with
`--realm` it writes none. Realm-wide `bindings` walks
every binding and is not affected. Nothing is removed on the index's word.

## Removing a pane tree removes the lock files it holds

Pane retention removes the pane's whole directory while it holds the pane's
claim lock and the launch lock, and those lock files, with a turn
follower's `.follower.lock`, are inside that directory. A
writer that opened the old lock file and is waiting on it takes the lock on the
removed file once sweep lets go, and a later writer creates a new lock file at
the same path and takes that one, so both can hold "the" lock at once. This can
only happen on a pane whose binding ended more than 30 days ago and that sweep
has since seen absent twice, where no writer is expected.

## Before the GUI knows its own mux, a local pane's realm is checked by socket path only

Any program that prints to a pane can set that pane's `WEZTERM_ATTENTION` user
variable. On a pane in the GUI's own domains, the plugin refuses an identity
whose pane id differs from the pane's own, and once the `attention tab-source`
answer has arrived it also refuses an identity whose realm or incarnation is not
the GUI's own mux. Until that answer arrives, the realm is compared with a digest
of the GUI's `WEZTERM_UNIX_SOCKET` as the plugin sees it: the incarnation cannot
be checked, and the digest equals the writer's realm only when that path is
already canonical. While the plugin is still asking, through the first run and
its retries 2, 5, 10 and 30 seconds apart, a mismatch is held back. Once it has
stopped waiting, a mismatch is refused and the comparison stays the socket-path
digest. It stops waiting when it cannot ask at all, as when no writer is
installed, and then runs no retry; or when none of those runs answered, and then
later retries every thirty seconds can still bring the answer. A GUI whose
`tab-source` never answers checks a local pane's realm by socket path, and never
its incarnation, for as long as it runs.

## bash-preexec loaded after the first prompt

The bash integration decides at the first prompt whether bash-preexec is
present. When bash-preexec is loaded later in the same shell, the integration's
DEBUG trap is wrapped by bash-preexec's own and no command in that shell is
claimed again. Load bash-preexec before this file, or start a new shell after
loading it.

## Ctrl-C during a claim under bash-preexec on bash 3.2

When bash-preexec is loaded, the claim runs inside its DEBUG trap. On bash 3.2,
the macOS `/bin/bash`, a Ctrl-C there leaves the interrupted functions' names
behind, and current bash-preexec checks that list to decide whether a command
line was typed at the top level. From then on it runs no preexec function in
that shell: not the claim, and not any other tool's hook. Without bash-preexec,
and in zsh, the integration recovers. Start a new shell after interrupting a
claim there. Catching the interrupt instead would let the interrupted command
line run, unclaimed, which is not what Ctrl-C asks for.

## Two GUIs without a writer closing same-numbered windows

A GUI with no working `attention` writer, or whose `tab-source` did not answer
through its whole retry backoff, publishes tab orders under the shared name
`tabs/<window id>.json`, and window ids restart with every mux. When a window
closes, the plugin removes that file only if it still holds the bytes this GUI
wrote, but the check and the removal are two steps. If another such GUI writes
the same name between them, its file is removed, and it is written again only
when that GUI's bar changes. Only GUIs without a source answer share a name.

## A second agent in one launch after the first died without ending

A launch claim can cover more than one agent: in zsh, `claude; claude` on the
line after `wezterm_attention_claim`; in bash with bash-preexec, a line such as
`claude -c; claude`, claimed once from its first word; or a wrapper that
restarts the agent. Bash without bash-preexec claims each agent command
separately.
When the first agent dies without its session-end hook running (killed, or
crashed), its binding is never ended. The second agent's fresh session start is
then refused (`binding_conflict`, "provider start cannot replace the active
binding"), and its later events are ignored (`claim_stale`), so its tab shows no
indicator for that session. The writer cannot tell a dead first agent from one
still running beside the second, as in `claude & claude`, and replacing a live
agent's binding would take over its tab. Nothing is lost: the next command line
gets a fresh claim and binds normally. As of Codex 0.162.0, a new session the
same agent process starts with `/new` is told apart from a second agent by the
binding's host record; see
[After Codex `/new`, the earlier session's turns are not shown](#after-codex-new-the-earlier-sessions-turns-are-not-shown).

## After Codex `/new`, the earlier session's turns are not shown

As of Codex 0.162.0, `/new` starts a new session inside the same process and
does not end the earlier one. Input queued to the earlier session by its thread
id still runs there, out of view, even while a turn of the new session runs.
Every hook of both sessions comes from the same process on the same terminal,
and no hook says which session the pane shows.

As of Codex 0.162.0 the new session runs no hook until its first prompt, so
until then the binding names the earlier session and its host stays
`available`. The first prompt's `SessionStart` replaces the binding with the new
session's. After that, the earlier session's lead activity is ignored
(`claim_stale`): its turns do not show on the tab, a turn it began before the
replacement keeps its last activity in the earlier binding, and input sent to
the earlier session gets no receipt. Only a resume, clear or fork of the earlier
session binds it again.

The replacement needs the host the binding recorded, and a start that carries
its transcript; an ephemeral session, such as the memory consolidation worker
Codex 0.162.0 runs in the same process, carries none and is refused. A pane
whose binding has no host record keeps the earlier session after `/new`, and the
tab stops following the pane: a Codex pane opened before host records were written, until its next
prompt records one; a hook that does not name its agent in
`WEZTERM_ATTENTION_HOST_PID`; and a session run by the shared background server
of Codex 0.157 and later. A record another process contests refuses the
replacement too.

## An agent in a container cannot claim a pane outside it

A container can share a pane's environment, mux socket and Attention's state
and still have its own process ids and terminals: its `/dev/pts/0` has the name
and the device number of the host's, and an agent running outside looks exited
from inside. So on Linux an agent claims a pane only where it can see the mux
server and the pane's terminal is the file the server means. An agent in a
container without the server records nothing for the pane (`unsafe_tty` or
`probe_unavailable`); a server and its agents that run in one container work.
Neither the agent nor a shell in there ends or replaces a claim made outside.

One case stays open. An owner is looked up only in the pid namespace it was
recorded in. When that namespace has ended without a reboot,
as when a container is started again over the same state, an agent left there
without a session end is not proven gone: a session resumed elsewhere can read
as conflicting until the old binding ends.

## An agent's claim belongs to its process, not to one run of it

A self-owned claim names a process: its pid, its start time and the boot it
started in. Everything that process does is one launch. Several sessions in one
agent process, as after `/clear` or a resume, are successive bindings of that
launch, and a process that `exec`s another program keeps its pid and start time,
so the claim goes with it. A claim passes to a new agent only when its owner is
proven gone. Telling one invocation from the next inside a process would need
evidence the kernel does not keep, and a guess would let one run take over
another's pane.

## A session whose start did not claim its pane records nothing until its next start

For Claude Code, Codex and Pi, an agent that claims its own pane claims it only
at a session start. When that
hook does not finish, because the agent stopped it at its timeout (on a heavily
loaded machine Claude Code 2.1.301 cancelled one after 53 s against a 5 s
timeout), or the start was refused, the pane keeps the claim it had: none, or
the claim of the agent that ran there before. Every later event of the session
is then refused (`claim_stale`): its tab shows nothing, and no finish sound,
reply record, hold or quiet check runs for it. The refusal goes to the hook's
stderr, which Claude Code 2.1.301 keeps in the session's transcript; its hooks
documentation (read 2026-10-16) says the stderr of a hook that exits 0, as this
one does, is not shown.

The session's next start claims the pane once the earlier agent has exited,
whatever its source: `/clear`, `/compact`, `/resume`, or the agent started
again. A tool or turn event does not claim it (the one exception is a lead Agy
`PreInvocation` carrying a valid `transcriptPath`, because as of `agy` 1.5.16
`agy --resume` skips `SessionStart`; see the
[record contract](record-contract.md#claims-and-how-an-event-finds-its-launch)).
A binding is made from a
session start: `start_source` is a required field of the binding record, and a
tool event has no start source to give it, nor the start's model. A claim taken
from a tool event would need a binding without one, which the record contract
does not have. `attention doctor`'s `claude_sessions` probe names each running
interactive Claude Code session in a listed pane that has no current binding.

## Doctor judges hooks by the files it reads

`attention doctor`'s `hooks` probe reads one user-level place per agent and
runs nothing, so some of its answers are weaker than they look:

- An agent counts as having run in a profile folder once the folder holds an
  entry the agent makes itself: `sessions` or `projects` for Claude Code
  (2.1.357), `installation_id` or `sessions` for Codex (0.179.0),
  `antigravity-cli/installation_id` for `agy` (1.6.3). An agent you no longer
  use is still reported until that entry is gone.
- A profile that only an alias or a launcher names is not seen until a session
  of it is recorded, unless doctor runs with the agent's variable set to it.
- A binding recorded from a profile counts as proof that its hooks work. When
  its file names none of them, doctor assumes they come from a wrapper script,
  a plugin or another settings file, for the agent's other profiles too, and
  says so only in the probe's `notes`. Losing only some hooks is reported at
  once, except for an event that keeps a command that could be a wrapper, which
  is named in the `notes`. A line that runs `attention hooks event` for another
  event or agent is not one.
- So an agent that lost all its hooks is not a finding until `attention sweep
  --apply` removes its bindings: 30 days after they ended, or sooner when more
  than 500 ended ones share their mux socket. It never removes those of a mux
  server that is gone but [not proven to have
  exited](#a-mux-server-whose-socket-was-removed-replaced-or-refuses-keeps-its-records),
  the usual case on a Mac, and there the assumption lasts until you remove its
  records yourself.
- Hooks that come from somewhere else are reported as missing where doctor has
  no such proof: all of them before the agent's first binding, and, in a file
  that names some of the hooks, those for events the file has no such command for.
- A line counts when it runs `attention hooks event` for its event, whether or
  not the event is then accepted. One that ends in `; true` or runs through a
  relay looks registered and
  [is refused](#a-hook-run-through-a-relay-or-a-compound-command-is-refused).
  So does a hook Codex skips because it is not approved or was switched off in
  `/hooks`.
- The program a line names is not looked for. A path to a deleted `attention`,
  another program given the same words, and a command that starts with `#` or
  `echo` all look registered.
- Whether the agent accepts the rest of a file is not checked. Claude Code
  2.1.357 skips a hook whose `timeout` is a string and the whole file when
  `disableAllHooks` is one, and Codex (its source at `26ad281f`) skips all of
  `hooks.json` for one hook without a `type` or an event listed twice.
- Codex's `config.toml` is read by its lines, not as TOML. A hook that is not
  in a `[[hooks.<Event>.hooks]]` table, or is in another event's, looks
  registered, its matcher is not seen, and neither is a switch written as
  `features = { hooks = false }`. A wrapper command in it is not seen, so its
  event is reported as missing where the profile names others of Attention's
  hooks.
- For `agy` a line counts inside a matcher group and outside one, on every
  event. `agy plugin validate` (1.6.3) says of a plugin's hook written the wrong
  way round that it never runs; whether that holds for
  `~/.gemini/config/hooks.json` is not known.

## An agent that claimed its own pane can leave its last activity behind

In a pane an agent claimed for itself, the shell integration's prompt hook
clears the agent's standing activity once the agent's process is proven gone.
Without the shell integration nothing runs at the prompt, so an agent that ends
without a hook of its own ending that activity, because it was killed, crashed
or cut its turn short, leaves its last activity on the tab until the next agent
claims the pane or the pane closes.

## A Claude turn stopped with Esc is recorded only from its status file

Claude Code runs no hook when the user presses Esc to stop a turn: `Stop` does
not run, it has no interrupt event, and the `idle_prompt` notification that
follows a finished turn after a minute without input is not sent either.
Checked against Claude Code 2.1.283: in one session, an Esc before any output
and an Esc after a tool call had run each ran no hook within 90 seconds, while
a normal turn ran `Stop` and then `idle_prompt` 63 seconds later. Rechecked
against Claude Code 2.1.300 on 2026-10-14, once each: an Esc during a command,
before any output, and at an approval prompt ran no hook within 10 seconds.
Codex sends `Interrupt`, and is not affected.

Claude Code keeps a status file for each process it runs,
`sessions/<pid>.json` in its configuration directory (`CLAUDE_CONFIG_DIR`, or
`~/.claude`). It is private and undocumented. As of Claude Code 2.1.300 its
`status` reads `busy` while a turn works and `waiting` while Claude Code waits
on the user, at an approval or in a dialog such as the one `/exit` opens, and
within 0.1 s of an Esc it reads `idle`, or `shell` when a background command
still runs. A turn that ends normally reads `idle` only
after every `Stop` hook has finished. Measured on 2026-10-14, each case once.
Checked end to end against Claude Code 2.1.301 on 2026-10-15, once each: an
Esc during a command, before any output, at an approval prompt and while a
background command ran each cleared the tab within 1.1 s of the key and
recorded one `user_interrupt` from `session_status`. An Esc while a foreground
sub-agent worked left the file reading `busy` for at least 30 s and the tab
showing `stop`, and recorded no interrupt.

So the Claude prompt hook starts a follower for the prompt, `attention hooks
follow-turn`, which reads that file once a second. When the file goes from a
working turn to none, it records the end as a `user_interrupt` and clears the
activity, which also clears the `notify` of an Esc at an approval prompt. A
turn whose last record is its `Stop` or `StopFailure` keeps that end; a turn
that went on after a `Stop` hook blocked its stop is still open. What it
cannot do:

- It starts only from a prompt hook that proved its host: one that names its
  agent in `WEZTERM_ATTENTION_HOST_PID`, since the file is named by that
  process. Without one the `thinking` the prompt wrote stays on the tab
  until the next turn ends with `Stop`, or until Claude Code quits and the
  shell integration's prompt return clears it. Focusing the pane does not clear
  it, since acknowledgement covers only `stop` and `notify`, and a hook's
  `thinking` carries no TTL.
- It records an end only after it has read the turn working. An Esc that lands
  before its first read, just after the prompt hook, leaves the `thinking` as
  above. In every case measured the file read `busy` before the prompt hook
  wrote.
- Esc while a background sub-agent still runs was not measured. The file is
  expected to read `busy` until that sub-agent's work ends, and the `thinking`
  to stay until then.
- The file says only that no turn is working. A turn that ended normally but
  whose `Stop` Attention did not record, because the hook failed or timed out,
  is recorded as stopped with Esc; before, it showed `thinking` until the next
  turn ended. So would a prompt that another `UserPromptSubmit` hook blocked,
  if the file reads `busy` for it; that case was not seen.
- A file it does not understand yields no record: a Claude Code that moves the
  file, or changes its fields or their values, brings back the behaviour
  above. A file that names another session or process, or is a link, is not
  read. `attention doctor`'s `claude_status` probe reads the file of each
  running Claude session with a recorded host and reports one it does not
  understand, with the Claude Code version the file names.
- No hook-delivered finish sound, reply capture, hold or quiet check runs for
  this end; a finish-sound reader of the records still accepts it.
- It is seen within about a second of the Esc, not at once.
- A follower that stops without recording, because its host could not be read
  or its write failed, leaves no record that it stopped.

## A Claude permission wait can fall between polls

The same follower can show `thinking` again while the tool runs.
In Claude Code 2.1.300 the status file read `waiting` with `waitingFor` set to
`permission prompt`, then `busy` within 0.03 s of approval in one measurement.
The follower looks once a second. It must see the wait while the lead's own
`PermissionRequest` is current, then see `busy` with a newer `statusUpdatedAt`.
A dialog, a permission notice alone or focusing the pane cannot establish
that transition. A move to `idle` or `shell` follows the turn-end rules above.
If a `StopFailure` alert was saved but its turn end was not, a return to
`busy` leaves the alert alone. A later `idle` can still look like an interrupt
and clear it.

A short wait can start and finish between reads. The follower leaves the
activity alone if it first saw the wait before the notification. It also
needs lead history that retains a prompt and rules out a newer prompt.

If two requests arrive without a new lead prompt or tool call between
them, the status file cannot say which request ended. A gap in request
history could hide the first request. The follower keeps the notification
unless it can see a lead prompt or tool call after the gap and before the
current request.

This applies only to the lead when its prompt hook proved the host. A
[sub-agent's request](#a-sub-agent-whose-permission-was-granted-reads-as-waiting-until-its-next-tool-call)
survives the lead's return to work even if the sub-agent was never counted.
Only a counted child can hold the notification against later tool calls.
Returning to work says nothing about the user's choice or the tool's result.

## An `agy` turn stopped with Esc is recorded only from its status databases

As of `agy` 1.5.16, pressing Esc in the interactive TUI or sending `SIGINT` in
print mode runs no `Stop` hook and writes no cancellation entry to
`transcript_full.jsonl`. On macOS, a lead `agy` prompt hook (`PreInvocation`
with `invocationNum: 0`) that proved its host (`WEZTERM_ATTENTION_HOST_PID`)
starts a turn follower (`attention hooks follow-turn`) that polls `agy`'s
private SQLite databases (`conversation_summaries.db` and
`conversations/<id>.db`, linked against the macOS SDK `libsqlite3`) once a
second. It records a lead `user_interrupt` with `source_event` `agy_status` and
writes an activity clear once two readings in a row, a second apart, show
either a step at or after `initialNumSteps` that carries
`CORTEX_STEP_STATUS_CANCELED` (`6`) or `CORTEX_STEP_STATUS_INTERRUPTED` (`12`)
with no active step running and no active summary row, or
`conversation_summaries.db` gone from working (`RUNNING`/`BUSY`/`CANCELING` or
`not_fully_idle != 0`) to idle (`CASCADE_RUN_STATUS_IDLE`, `not_fully_idle = 0`)
with no counted sub-agent still running or waiting in `agy`'s databases.
One reading alone ends nothing: in live runs of `agy` 1.5.25 and 1.5.27 a
running turn's tab was once cleared early, and which reading did it was not
logged. So the tab clears about a second later after Esc than one reading would
clear it. Before recording a turn end, the follower clears any sub-agent
`waiting` mark it wrote whose step no longer waits.

What it cannot do, and what else rests on `agy` 1.5.16's private on-disk files:

- **macOS only for the Esc follower.** Elsewhere, an Esc-interrupted `agy` turn
  stays `thinking` until the next turn ends or `agy` exits.
- **Private schema dependence and replay attribution.** Final replies for
  `--include-reply` (when `Stop.finalModelOutput` is unset), prompt-vs-wakeup
  disambiguation at `PreInvocation(invocationNum: 0)` (`transcript_full.jsonl`),
  subagent parent/root linkage
  (`<artifactDirectoryPath>/.system_generated/messages/*.json`), and Esc
  detection (`conversation_summaries.db`, `conversations/<id>.db`) all read
  `agy` 1.5.16's private on-disk files, and the permission-prompt reading
  (`conversations/<id>.db` `steps.step_payload`) reads `agy` 1.5.25's. Every
  reader is bounded, refuses symlinks and foreign ownership, and fails closed
  if `agy` changes its private layout or SQLite schema; the permission-prompt
  reading falls back to plain working instead. Because `transcript_full.jsonl` carries no
  `executionId`, `--include-reply` falls back to `transcript_full.jsonl` only
  when `Stop` freshly writes a non-superseded end whose ownership is current
  (matching `executionId`) or anonymous (no `executionId` on either the prompt
  or the `Stop`, with intact `lifecycle.json` and no conflicting identified
  observation — since `agy` 1.5.16 and 1.5.25 omit both `executionId` and
  `finalModelOutput`, assuming synchronous `Stop` hook delivery before `agy`
  appends the next turn). Replayed, superseded, stale, mismatched-ID, or
  history-lost `Stop` callbacks without `finalModelOutput` report `reply` as
  `absent` rather than reading a newer turn's tail; if an anonymous `Stop` were
  invoked after a newer anonymous turn's `PreInvocation` started (receiving a
  newer monotonic stamp), Attention cannot distinguish it from the newer turn's
  `Stop`.
- **No hook consumer or check on `agy_status`.** As with Claude's
  `session_status`, no hook consumer, reply capture, or quiet check runs for a
  follower-recorded `agy_status` interrupt; `attention observe` and
  `attention inspect` still see it.
- **`PostToolUse.error` is empty for skipped `ask_question` and non-zero commands.**
  As of `agy` 1.5.16, answered `ask_question`, Esc-skipped `ask_question`, and
  failing `run_command` exits all send `PostToolUse` with `error: ""` and no
  `result`. `attention observe --for answer` therefore reports that `ask_question`
  returned, not that the user submitted an answer, and `tool_result.is_error`
  is set only when `error` is non-empty.
- **Failed or timed-out `Stop` hooks.** A turn whose `Stop` hook failed or timed
  out is cleared as `agy_status` when the conversation returns to idle.

## An `agy` permission prompt is seen only from its status databases

As of `agy` 1.5.25, a command that stops at its permission prompt (`1. Yes,
run command` … `4. No, cancel`) runs no hook: `agy` has no permission hook,
and `PreToolUse` runs before the prompt opens. The lead's step then reads
`CORTEX_STEP_STATUS_WAITING` (`9`) in `conversations/<id>.db`, and its
`step_payload` carries a `requested_interaction` (protobuf field 56). Approving
the prompt sets the step running (`2`) and drops the field; Esc cancels it
(`6`); `4. No, cancel` ends it in error (`7`). Neither refusal runs `Stop`.

The macOS turn follower that records Esc (the section above) reads this as
well, and takes any `requested_interaction` as a wait on the user; only the
`permission` member was observed. Within about a second of a prompt opening it
marks the lead `notify`,
once for each waiting step, unless a `notify` it did not write already
stands, such as one an `ask_question` hook wrote. Within about a second of an
approval it marks `thinking` again, if its own `notify` still stands and no
sub-agent marked waiting since holds it. A refusal ends the turn and, once
counted sub-agents are also idle, the follower clears the tab as it does after
Esc (settling any waiting mark it wrote for a denied sub-agent before exiting).

A sub-agent's prompt is the same step in the sub-agent's own
`conversations/<agent_id>.db`; the lead's database shows nothing of it, and
the lead reads idle with `not_fully_idle = 1` (`agy` 1.5.25, 2026-12-07;
confirmed in live `agy` 1.5.27 runs on 2026-12-09 and 2026-12-10: approving
with `Ctrl+K` moves the sub-agent's step from `9` to `2` and drops field 56;
denying via `Alt+J` → `2. No, deny` moves the step to `7`, drops field 56, and
settles both summaries to `IDLE` / `not_fully_idle = 0` with no child `Stop`
hook; pressing Esc on the lead cancels only the lead's generating step while
`agy` keeps `not_fully_idle = 1` and the sub-agent running or waiting). While
the lead's turn runs, the follower also reads the database of each sub-agent
the binding's child set counts, every step of it, since it does not know where
the sub-agent's turn began. A waiting step marks that child `waiting` in
`children.json` (`last_event` `permission`) and the lead `notify`, as a Claude
or Codex child's permission request does, so the lead's tool calls leave the
notify standing. When the step no longer waits, the follower sets the child
`running` again (`last_event` `tool`), unless a hook changed the child's entry
since, and takes back its own `notify` once nothing it read waits.

What it cannot do:

- **Only where the follower runs:** on macOS, for a turn whose
  `PreInvocation` hook proved its host. Elsewhere the tab stays `thinking`
  through the prompt.
- **Only sub-agents the child set counts, while the lead's turn is
  followed.** A sub-agent whose hooks were never admitted is not read. A
  sub-agent still waiting when the follower ends stays `waiting` until its own
  next hook or the next lead turn's follower. That follower reads the same
  prompt waiting, marks the child again and writes a new `notify`, so a person
  who typed a new prompt to the lead while a sub-agent's prompt stayed open is
  called again for it.
- **A counted sub-agent whose summary row stays `RUNNING` keeps an idle lead
  open.** When the lead reads idle, the follower checks each counted sub-agent
  via its open waiting steps and `conversation_summaries.db` (falling back to
  steps only when the summary row is absent, and never holding the turn open on
  an unreadable child database or invalid `children.json`). If `agy` ever left
  a counted sub-agent's summary row `RUNNING` permanently with no steps, the
  tab would stay `thinking` until the next prompt or until `agy` exited.
- **A child's own hook can race the follower's mark.** The follower stamps a
  mark at the time it took before reading the sub-agent's database, so a hook
  of that sub-agent stamped earlier but written later is ignored as older: a
  `Stop` or a kill that removes the child then leaves it counted until the
  lead's next `Stop` that ends the turn.
- **No request event.** The prompt is shown as activity and recorded as no
  observation: `attention observe --for request` and `inspect`'s `requests`
  do not report it.
- **`agy` 1.5.25's private schema.** A waiting step whose payload does not
  parse, carries no field 56, or sits in a table without `step_payload` reads
  as plain working, so the tab stays `thinking`; the Esc reading does not
  depend on that column.

## An `agy` background pause hides the working mark only from new pause records and counted sub-agents

When an `agy` lead finishes answering while a background command still runs,
its `Stop` callback arrives with `fullyIdle: false`. Attention records a pause
(`thinking` labelled `paused`) without ending the turn, and the plugin hides
only the working mark when the binding's sub-agent count is reliably zero.

What it cannot do:

- **A tab that paused before this version was installed keeps showing
  `thinking`.** Earlier builds left plain `thinking` on disk for `fullyIdle:
  false`, so an already-paused tab hides its working mark only after a new
  `Stop` (`fullyIdle: false`), a new invocation, or a turn end writes a fresh
  record.
- **A sub-agent that no hook counted does not keep the working mark visible.**
  The zero-child check reads `children.json`. Missing child records count as
  zero, so an uncounted sub-agent running beside a paused lead leaves the tab
  without its working mark. Corrupt, unreadable, or cached child counts fail
  safe and keep showing `thinking`.
- **A false `Stop` that arrives late or twice after a wake-up hides the
  working mark until the lead acts again.** A continuation `PreInvocation` over
  plain `thinking` keeps the earlier activity timestamp, and a repeated `Stop`
  (`fullyIdle: false`) or an anonymous one from an earlier turn that starts
  after a newer prompt carries no delivery id, so it writes a pause until the
  lead's next `PreInvocation` or `PreToolUse`.
- **A turn that goes on after an error or cancel without a new prompt records
  no pause.** Once a turn records a non-normal ending (`AttemptOutcome` or
  `UserInterrupt`), `Stop` (`fullyIdle: false`) is refused until the next
  prompt, leaving the tab showing `thinking`.
- **Some questions that overlap leave the wrong mark until the lead's next
  event.** A `notify` can stay although nothing waits any more: when a
  sub-agent's permission and another one's `ask_question` were open together
  and both are settled, when a later question was answered and an earlier one,
  already seen, was still open at the `Stop`, when the follower ended while its
  prompt was open, or when `children.json` is damaged. Looking at the tab hides
  it. In two orders the tab can show no mark although it should show one: when
  the user looked while such a permission and question were both open and the
  sub-agents then work on, and when a sub-agent's `ask_question` opened before
  the lead's own permission prompt and was settled first, so that the follower
  wrote no `notify` of its own for the prompt.

## A sub-agent whose permission was granted reads as waiting until its next tool call

A sub-agent is marked waiting when it asks for permission, running again at
its next tool call (`PreToolUse`), and removed when it stops. No event
Attention records marks the moment the user grants the permission, and
`PostToolUse` does not change the mark. So
while the granted tool runs, a long build for example, the sub-agent still
reads as waiting, and a lead `Stop` in that time is recorded unheld, so a
sound reader plays it as finished although the lead will wake itself. This errs
toward a call the user did not need, never toward a missed one. Claude Code
2.1.289 lists the sub-agent as running in `background_tasks` either way, so
the Stop cannot tell the two apart.

## A Codex turn that ends on a model error is recorded only from its rollout

The follower below was checked once against a live Codex 0.162.0 turn whose
model server answered HTTP 503 `server_is_overloaded`, before a follower went
on to later turns: one follower ran during the turn and none after it, and the
end was recorded with `error_code` `server_overloaded` and a `notify` labelled
with it. Going on to later turns, going on after a failure, and starting from a
tool hook were not seen on a live turn; they are checked against rollouts in
the shape Codex 0.163.0 writes.

As of Codex 0.162.0 a turn that ends on a model error runs no hook. Its turn
loop runs `Stop`, and the legacy `notify`, only when the model finished without
needing a follow-up, and `Interrupt` only when the user interrupted the turn; an
error from the model request leaves the loop. It writes the end to the session
rollout, the file the hook's `transcript_path` names, as a `task_complete`
that carries an `error`. Read in the Codex source at tag
`rust-v0.162.0`: `run_turn_stop_hooks` in `core/src/hook_runtime.rs`, called
from the turn loop in `core/src/session/turn.rs`, whose `Err` arms `break`
without calling it.
[openai/codex#22774](https://github.com/openai/codex/issues/22774) asks for a
hook on this case.

So a lead Codex prompt hook starts a follower, `attention hooks follow-turn`,
and any other lead Codex hook that names its turn, a tool hook for one, starts
one while no follower holds the binding's follower lock. The follower reads that
rollout from turn to turn, and records each lead turn that ends on a model
error. What it cannot do:

- It starts only from a hook that proved its host: one that names its agent in
  `WEZTERM_ATTENTION_HOST_PID`. Without one the `thinking` the hook
  wrote stays on the tab until the next turn ends, or until Codex quits and
  prompt return clears it.
- It starts only from a hook that names a rollout file that exists. A hook with
  no `transcript_path`, or one naming a missing file, starts none; as of Codex
  0.162.0 a thread with no local rollout gives the hook no path
  (`hook_transcript_path` in `core/src/session/mod.rs`).
- A turn Codex starts by itself to continue a goal (`turn_trigger` `goal` in the
  rollout's `task_started`) runs no prompt hook. Read in the Codex source at tag
  `rust-v0.163.0`: the goal runtime (`continue_if_idle` in
  `ext/goal/src/runtime.rs`) starts the turn from a model input item, and
  `inspect_pending_input` in `core/src/hook_runtime.rs` runs `UserPromptSubmit`
  only for a user message. One that fails before its first tool call runs no
  hook at all, and its end is recorded only when a follower went on into it from
  an earlier turn the binding recorded. The first turn of a session that Codex
  starts or resumes straight into a goal, before any hook of that session names
  a turn, is not recorded.
- A turn start that names the followed turn as its parent
  (`turn_attribution.parent_turn_id`) is taken as a later lead turn only when it
  comes after the followed turn's end in the rollout. As of Codex 0.163.0 a goal
  the model created with its `create_goal` tool starts each goal turn after the
  one before it ended, naming that turn as the parent (`on_tool_finish` and
  `on_turn_stop` in `ext/goal/src/extension.rs`), while `/review` writes its
  child session's turn start into the lead's rollout during the lead's turn,
  naming that turn as the parent (`run_codex_thread_one_shot` in
  `core/src/codex_delegate.rs`; `process_review_events` in
  `core/src/tasks/review.rs` forwards the start). Both name the turn that began
  the chain as their `root_turn_id`, so that field cannot tell them apart. A
  follower that never reads its turn's end, as when that line is longer than 4
  MiB and so skipped unread, would take the next turn that names it as the
  parent for a child's and miss that turn, whose tool hooks start no follower
  while the holder keeps the lock. In the 106 lead rollouts Codex wrote in the
  two weeks before 2026-10-27, 2,726 of 2,727 turn starts came after the end of
  the turn before it; the other came after its Codex process had died.
- A turn whose `Stop` hook ran and that then ends on an error gets that end
  recorded only when something of the turn was recorded after the `Stop`: a
  record of it, or a prompt typed into it before any record of a later turn.
  Otherwise the `Stop` stands as its end. As of Codex 0.163.0 two cases leave
  the same records: a `Stop` that blocks lets the turn go on and its next model
  request fails, and a post-turn compaction after a `Stop` that did not block
  hits the usage limit (`run_turn` in `core/src/session/turn.rs`).
- A follower runs for as long as its Codex session and the binding it follows
  do, reading the rollout once a second, and goes on after each failure it
  records: as of Codex 0.163.0 a turn's error, other than a usage limit, blocks
  its goal, and `/goal resume` runs no hook and starts a goal turn that can fail
  again before its first tool call. It leaves earlier only when it stops without
  recording (see the item on that below); the turns after it are then unfollowed
  until the next lead hook that names a turn starts one, so a goal turn that
  fails before its first tool call in that time is not recorded. A prompt starts
  a follower even while one holds the lock, because a holder can leave without
  reading the next turn's start: one that Attention 1.10.0 or earlier started
  leaves at its turn's end, and one whose write failed leaves at once. Several
  followers can start at once when a session's hooks run before the first has
  taken the lock; the others leave. After Attention is updated, a running
  session keeps its old follower until that follower leaves.
- No hook-delivered finish sound, reply capture, hold or quiet check runs for
  this end; a finish-sound reader of the records still accepts it.
- It is seen within a second of Codex writing it, not at once.
- It keeps Codex's name for the error, never the message.
- A rollout record it does not recognise yields no record, so a Codex that
  changes the shape of `task_complete`, `turn_aborted`, a turn start's
  `turn_attribution`, or rollout filenames (ordinary `...-<session_id>.jsonl`
  and `thread/revert`'s `...-<session_id>_<rollout_id>.jsonl` as of Codex
  0.179.0) brings this limitation back.
- A follower that stops without recording, because its host could not be read,
  the rollout was refused, its lock could not be rewritten to name the next
  turn or its write failed, leaves no record that it stopped.
- A follower reads the file at the rollout's path. A writer that renames a new
  file over a running session's rollout, as `sed -i`, an editor's safe save or
  Python's `os.replace` do, leaves Codex appending to the file it opened, which
  then has no name. A follower that had that file open leaves at its next read,
  as above, and one that the next hook starts reads the copy at the path, which
  no turn end reaches: it waits until the session or its binding ends, and no
  turn of the session that ends on a model error is recorded. Seen once, with
  Codex 0.163.0 on 2026-10-27, after a script rewrote a running session's
  rollout with `os.replace`. `attention doctor`'s `codex_rollout`
  probe reports such a session as `transcript_replaced`: it compares the file
  the session's process holds open under the rollout path with the file the
  path names (checked on macOS 26.7.1 and Linux 6.8, whose kernels keep a
  removed file's last path). What Codex wrote after the rename is only in the file it holds,
  and is gone when it exits. Resuming the session makes Codex write the file at
  the path again, continuing from what that file holds (read in the Codex
  source at tag `rust-v0.163.0`: `RolloutRecorderParams::Resume` in
  `rollout/src/recorder.rs`; not tried). To rewrite a running session's
  rollout, write the file in place.

## A pane a shell has claimed refuses agents started without its launch id

Once a shell has claimed a pane, whether the bash integration for a listed
command or zsh's `wezterm_attention_claim`, an agent started in that pane
without the claim's launch id is refused on every event (`claim_stale`) and
shows nothing. The shell claim belongs to the commands its shell starts; letting
an agent it did not start write into it is how one agent's work was reported as
another's. Such an agent does not claim the pane for itself either, since that
would take the pane from the shell's commands. Open a new pane to go back to
agents claiming for themselves, or start the agent through the shell's claim.

## A hook run through a relay or a compound command is refused

The writer accepts an agent's own claim only when its direct parent is the
process `WEZTERM_ATTENTION_HOST_PID` names, which the registered hook command
sets from `$PPID` and then replaces itself with `attention` through `exec`. A
hook command that keeps its shell, such as `...; true`, `a && b`, or a wrapper
script that runs `attention` without `exec`, leaves that shell as the parent. A
relay that receives the callback and starts `attention` itself, forwarding the
value or not, leaves itself as the parent or drops the value. Each of these is
refused with `self_claim_parent_unverified` and records nothing, where accepting
it would record the relay or the shell as the agent. This holds against
programs that cooperate with the hook entry; a same-user program that sets the
value to its own pid can still claim a pane for itself, as it can already
forge any record (see the [record contract](record-contract.md#trust-boundary)).

## An inherited launch id is checked only where the hook names its agent

An event that inherited a shell claim's launch id is written only when the
process `WEZTERM_ATTENTION_HOST_PID` names runs on the terminal that shell
claimed from. A hook registered without the variable is not checked, because
nothing else names the process that runs the session. The hook's parent can be
a shell that stayed behind, which has no terminal even under an agent that does
run in the pane; the first ancestor that has a terminal can be the agent that
started a background server from another pane, on that pane's terminal. So
such a hook's events go to whichever pane its inherited environment names, as
the events of a session Codex runs in its shared server do.

## A mark stamped before an unbound clear

`attention mark clear --source NAME` in a claimed launch that no provider
session has bound yet removes the launch's activity, but leaves no record of
when it did. `attention mark` reads its clock before taking the launch lock, so
a mark stamped just before the clear and written just after it shows the
activity again. A bound pane keeps a clear record and ignores such a mark.

## The library is public, and none of it is supported

`src/lib.rs` says the supported interface is the `attention` command and the
plugin's Lua API, and that no Rust item the crate exports is supported for use
outside this repository. This section explains why that is a declaration rather
than an enforced boundary.

Twelve of its fourteen modules are public, because the `attention` binary and
the integration tests under `tests/rust` link the library, and those tests
drive storage mechanics -- locking, atomic replacement, path construction,
durable deletion -- in `records` directly. Several test files mix such white-box storage tests with
CLI subprocess tests in one module, so they cannot simply move inward.

Documenting the boundary does not prevent an external program from compiling
against the crate; only privacy does that. `publish = false` in `Cargo.toml`
keeps the crate off crates.io, so such a program has to build from a checkout,
and it takes whatever the next commit changes. Once modules start moving to
`pub(crate)`, rustc's `unreachable_pub` lint becomes a useful one to turn on.

## Validated record fields are read as if they could be missing

`src/protocol.rs` proves a record's required fields are present and well formed,
then hands callers a `serde_json::Value` that remembers none of it. Later reads
re-derive each field with a fallback, most often
`record["observed_mono_ns"].as_str().unwrap_or("")`. `src/lifecycle.rs` and
`src/maintenance.rs` hold about a dozen of these each.

The fallback is unreachable today. `protocol/v2.json` declares `observed_mono_ns`
required on `activity` and `activity_clear`, `validate_shape` rejects a missing
required field and any undeclared field, the `monotonic_ns20` type requires
exactly 20 ASCII digits, and every read of an ordering record passes its declared
kind. The one read that passes no kind is the tab-order publication in
`src/query.rs`, which is not a record and carries no fence.

It is still a gap because the guarantee lives only in the validator. A future
read that skips validation would compile, and the fallback is asymmetric: `""`
loses as the left operand of the comparison and wins as the right, so a malformed
clear timestamp would not suppress an activity. It would silently stop the clear
from working.

The fix is a borrowed view over the retained `Value`, built after validation,
whose required accessors are total: `observed_at()` returns a fence, not an
`Option<&str>`. Optional fields return `Result<Option<T>>` so absent and
malformed stay distinguishable. The document itself stays whole, because the
record contract is a published surface and lossy typed parsing would break it.
Start with the three reads that carry ordering: activity, activity-clear, and the
binding end whose order fences a binding's sub-agents (`EndMark::of` in
`src/children.rs`). Do not rewrite every site mechanically; some read fields
that really are optional.

A fix is done when a record with a missing or mistyped `observed_mono_ns` is
rejected before any visibility decision runs.
