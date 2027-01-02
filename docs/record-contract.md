# Record contract

This document describes the v2 records the `attention` command writes; "v2" names the record format of `protocol/v2.json`, not a release of this project. It is the only format the plugin reads. `protocol/v2.json` is the machine-readable authority. Writers must call `bin/attention`; examples
and provider hooks must not construct v2 record JSON themselves.

This is an implementation contract, not an activation claim. `bin/attention` selects the Rust writer, but a hook registered before it was installed keeps doing what it did, and a hook registered without `WEZTERM_ATTENTION_HOST_PID=$PPID exec` never claims a pane for its agent.

## Identity and paths

A v2 pane address contains a realm digest, socket-incarnation digest, and canonical server pane ID.
GUI-local pane IDs never name v2 files. Launch IDs, provider bindings, child identities, and review
owners remain separate.

The state root is `WEZTERM_ATTENTION_DIR` when it is set and non-empty, else
`$XDG_STATE_HOME/wezterm-attention` when `XDG_STATE_HOME` is set, non-empty and absolute, else
`$HOME/.local/state/wezterm-attention`. The Rust writer, the plugin and the Pi extension use this
one order. A relative `WEZTERM_ATTENTION_DIR`, or one longer than 4096 bytes, holding a control
character or not UTF-8, is an error to the writer; the plugin, and Pi without a configured writer,
ignore it with a warning and fall through to the next rule, and Pi with a configured writer refuses a
value that is not UTF-8 where it decides the root and does not start the writer. An `XDG_STATE_HOME` that is relative, too long or holds a control character is skipped by all three. An absolute one
that is not UTF-8 is an error to the writer when it decides the root, even when it is also too long or
holds a control character, as such a `WEZTERM_ATTENTION_DIR` is, because the writer cannot name that directory; the plugin skips it with a warning, and Pi
skips it with a warning or, with a configured writer, refuses it, so the failure is reported on
every side.

A text field is safe only when it contains no control character: nothing in U+0000–U+001F, U+007F
or U+0080–U+009F (Rust's `char::is_control`). The Rust writer and `plugin/protocol.lua` apply the
same rule to every record text field, so a record holding a C1 character
is refused on write and invalid on read.

```text
v2/realms/<realm>/
  realm.json
  incarnations/<incarnation>/
    incarnation.json
    panes/<pane>/
      claim.json
      absence-probe.json
      mute.json
      reviews/<owner-key>.json
      launches/<launch>/
        activity.json
        ack.json
        current-binding.json
        bindings/<binding>/
          binding.json
          activity.json
          activity-clear.json
          end.json
          ack.json
          lifecycle.json
          children-lifecycle.json
          prompts.json
          host.json
          children.json
v2/sessions/
  complete.json
  <session-key>/<entry-key>.json
```

`v2/sessions/` is the session index: one `session_binding` record per binding, under the
`session_key_input` digest of its provider and provider session id and named by the
`session_entry_key_input` digest of the binding record's path. It holds the binding's address,
launch id and binding id, so `bindings --socket` and `inspect` find the other bindings of a
session by reading one directory rather than every binding. It is derived state, never the only
copy of anything: a binding is written with its entry in the same commit, and a reader trusts the
index only while the `session_index` record `complete.json` is present. A claim that starts a new
store writes that record; a store with bindings from before the index gets it from the first
`sweep --apply` without `--realm` that reads every binding and gives each one its entry. A binding
written into a store marked complete by an `attention` binary older than the index has no entry,
so it is not found as a rival until the next `sweep --apply` without `--realm`. Without that
record, readers walk every binding as before, except the review carry, which then walks only for
a reported `resume`. Retention removes an entry with the binding or pane
tree it names; the session's directory in the index stays, empty, once its last entry is gone.

State that is not addressed by a pane lives outside that tree and outside this manifest. The tab bar publishes the order it draws at `tabs/<incarnation id>-<window id>.json`, one file per identified GUI source and window; it names no pane address, carries no pane execution fence and no TTL, so it carries its own `schema` (currently 2) and is versioned separately from `record_schema`. That is the rule for any published fact with no address to validate against: a local schema field, not a manifest entry, because a record-tree change must not refuse a file that has nothing to do with it. `attention tabs` reads them. The process that wrote a file withdraws it when its window closes, and only its own files; a file whose writer has exited is collected by `attention sweep` when it names no tab at all, or when it names at least one pane and every pane it names is verified absent. See the [consumer guide](consumer-guide.md) for what the order does and does not promise.

The binding record is durable before its pointer. Every writer of pane records is the Rust command, and each transition takes its lock scopes and replaces files atomically; the plugin writes no pane record itself. Raw child and review IDs never become filenames.


Schema 2 carries `source` with canonical `socket_path`, `realm_id` and `incarnation_id`, derived from the publishing GUI socket. The filename must match its incarnation and window ID. Schema-1 files at `tabs/<window id>.json` remain readable with no known source. Equal window numbers do not associate legacy files with new sources. Cleanup uses the validated file path rather than reconstructing one from a window number.

An application's installer may also write `checks.json` at the state root, which registers hold and quiet checks that `hooks event` runs. It is input, not a published fact, and like the tab-order files it carries its own `schema` (currently 1) rather than a manifest entry. `attention checks add` and `attention checks remove` change one entry, holding `.checks.lock` beside it while they read and replace it. No command removes the file: removing its last entry leaves an empty `checks` list. See [checks registered outside the hook line](consumer-guide.md#pre-write-hold-checks).


Window checks are derived per query and never stored in publication files. Their statuses are `present`, `not_listed` and `unavailable`; source identity failure cannot produce `not_listed`. The recorded source namespace is separate from a pane realm, so realm-filtered sweep still leaves tab publications alone.

## Claims and how an event finds its launch

A pane's `claim.json` names the launch its records currently go to. A claim is one of two kinds,
told apart by its owner fields:

- A **shell claim** has none of them. A shell writes it for the commands it starts, through
  `attention hooks claim`, and those commands inherit its launch id as
  `WEZTERM_ATTENTION_LAUNCH_ID`. Every claim written before owner fields existed is one. Where
  `hooks claim` would keep a self-owned claim, because it is newer or names the same launch, it
  refuses with `claim_stale` and prints no launch id.
- A **self-owned claim** has all four: `owner_pid`, `owner_started_sec` and `owner_started_usec`
  (the process start time, as exact decimal integers: since the epoch on macOS, since boot on
  Linux, where a wall-clock start would move whenever the clock is set) and
  `owner_boot_session_id` (the boot it started in, as a lowercase UUID). On Linux it also has
  `owner_pid_namespace`, the inode of the pid namespace `owner_pid` is counted in. An agent's own hook writes it, for that agent's process, and
  nothing inherits its launch id.

A claim with some but not all of the four is invalid, never a shell claim, and so is one that
names a pid namespace and no owner. The record schema stays
3: the fields are optional and additive, every earlier claim reads as before, and a reader that
does not know them refuses a self-owned claim as invalid rather than misreading it. Every reader
refuses a claim that names some but not all owner fields as `record_invalid`: the writer and the
queries through the Rust record layer and the plugin reader.

Where `WEZTERM_UNIX_SOCKET` or `WEZTERM_PANE` is not set, the process is outside a WezTerm pane, and
`hooks claim`, `hooks publish` without `--socket`, `hooks event` and `mark` refuse it with
`outside_pane`, naming the missing variable. `hooks claim` checks its stdin first, so it reports
`unsafe_tty` when stdin is not a terminal, and `hooks event` reads the pane only for an event it did
not already ignore or skip. `identity_unpublished` is for a pane whose server identity or claim
nothing has published.

A provider event finds its launch in this order, and stops at the first rule that applies:

1. An inherited `WEZTERM_ATTENTION_LAUNCH_ID` decides which launch. It must match the pane's
   shell claim; a malformed one refuses the event (`record_invalid`), and so does a different
   one or one that names a self-owned claim (`claim_stale`), whatever else is true.
   When `WEZTERM_ATTENTION_HOST_PID` is set, the writer then proves its host as in rule 3, with
   the same refusals, `session_detached` among them. The host's terminal must be the device at
   the claim's `tty_path`, with the claim's
   `tty_fingerprint` (`unsafe_tty`), and the socket must still carry the claim's incarnation
   (`incarnation_changed`). The mux is not asked. Without `WEZTERM_ATTENTION_HOST_PID`
   the launch id alone decides. Nothing below is asked of an event that carries one.
   `attention mark` and prompt return hold an inherited launch id to the matching rule alone.
2. Without one, the event is refused when self-claim is switched off
   (`WEZTERM_ATTENTION_ENABLE_SELF_CLAIM` set to anything but `1`)
   (`claim_stale`); when `WEZTERM_ATTENTION_HOST_PID` is missing or is not a positive decimal pid
   (`self_claim_parent_unverified`); when the pane holds a shell claim, for every event
   (`claim_stale`); and, for any event but a session start or an Agy resume start (a lead Agy
   `PreInvocation` carrying a valid `transcriptPath`, because as of `agy` 1.5.16 `agy --resume`
   skips `SessionStart`), when the pane holds no claim (`claim_stale`), before anything is proved
   or the mux is asked.
3. Otherwise the writer proves its host. Its direct parent, as the kernel reports it, must be the
   process `WEZTERM_ATTENTION_HOST_PID` names, alive, this user's and not replaced while it is
   read, and the writer must not be traced (`self_claim_parent_unverified`). The host's terminal
   is the writer's own controlling terminal, or, only when the kernel says it has none, the
   parent's; a terminal the kernel cannot report refuses (`probe_unavailable`), and a writer and
   parent that both have none refuse as `session_detached`: an agent that runs its sessions in
   a background process with no terminal hands that process's environment, taken from whichever
   pane started it, to every session's hooks. A session start — or an Agy resume start when the
   pane does not already hold this host's own claim — asks the mux: the host's terminal must be
   the device of the terminal the mux lists for `WEZTERM_PANE` on the current socket, and the
   listing must succeed and name the pane exactly once (`unsafe_tty` otherwise). On Linux the path
   must also name one file for the hook and for the server listening at the socket, since a
   container can have terminals of its own under the same names (`unsafe_tty`). Any other event
   (including an Agy resume start when the pane already holds this host's own claim) asks the mux
   nothing and proves itself against the pane's self-owned claim instead: the parent must be the
   claim's owner, the same pid started at the same time on the same boot (`claim_stale`
   otherwise); the host's terminal must be the device at the claim's `tty_path`, with the claim's
   `tty_fingerprint` (`unsafe_tty`); and the socket must still be the incarnation the claim was
   made on (`incarnation_changed`). The listing that made the claim proved that terminal is the
   pane's, and while its owner still runs on it, the one thing a listing would add is whether the
   pane is still open: an agent that outlives its closed pane keeps writing to that pane's records
   until its terminal goes away, and nothing displays them.
4. A session start — or an Agy resume start that did not already prove itself against this host's
   existing self-owned claim — then claims, under the pane's claim lock and no other lock, after
   reading the same host again. No claim: a new self-owned claim with a new launch id. The same
   process's own claim: kept as it is, not rewritten. Another process's claim: replaced with a new
   launch id only when that process is proven gone, meaning the boot session differs, or, looked
   up in the pid namespace the claim names, no process has its pid or the process there started
   at another time; a live owner keeps the pane
   (`claim_stale`), and a zombie or an owner that cannot be read keeps it too (`probe_unavailable`).
   Creating or replacing needs the parent to be in the terminal's foreground process group; it need
   not lead that group, as a native agent started by a launcher process does not. Keeping does not
   need it. The claim is published to the proven terminal before the lock is released. On an Agy
   resume start whose session is not yet the launch's current binding, the writer lazily creates or
   replaces the binding (under the same-host rule below) before running checks or writing activity.
5. Any other event resolves against the self-owned claim it proved itself against.

Every writer of a launch's records takes the launch lock, then the pane's claim lock, then a
review owner's lock where it also writes a review; `attention mark review`, which writes only the
review, takes the claim lock and then the owner's. Under them it reads the claim again and writes
only if the claim is exactly the one the event was resolved against and, for an event without a
launch id, the same host still proves itself; otherwise it refuses and writes nothing, in either
launch. A claim writer takes the claim lock alone. Publication to a terminal holds the pane's claim lock
from reading the claim through the whole write. A pane with no state directory has no claim and no
lock: its publication names only the pane, which leaves any launch a claim published in place.

## Ordering and wall age

`observed_mono_ns` orders competing writes and supplies activity-clear, parent-clear,
retention-floor, and absence fences; a running child's order is its `last_mono_ns` in
`children.json`. `written_at_unix_ns` is required on activity, binding, binding-end and child
presence set records. It supplies TTL and 30-day retention age; on the child presence set it says
when the set was last written and decides nothing. An activity written again with the same content
and a `ttl_ms` while it is still shown keeps its `event_id` and `observed_mono_ns` and takes the new
`written_at_unix_ns`, which restarts its TTL. Written again after its TTL ran out, it is a new
activity. An acknowledgement may carry `written_at_unix_ns`, the UTC time `attention plugin
acknowledge` wrote it, which is no earlier than the user's look; it decides nothing. Attention
1.19.0 and earlier, plugin or command, reject an acknowledgement that carries it.

A binding-end record ends the binding event its `binding_event_id` names, and any binding it was
observed at or after. The name is what orders an end across a reboot: the monotonic clock restarts
at boot, so an end sweep writes after one carries a smaller stamp than a binding recorded before
it. Both writers name the event; an end that names none is ordered by its stamp alone. Any other
end belongs to an earlier binding of the same id, which a resume replaced, and ends nothing.

Exact TTL equality remains eligible. The first ineligible instant is one nanosecond later. Missing,
malformed, unavailable, or negative wall age fails closed: TTL-bearing state is omitted, retention
does not prune it, and diagnostics report `record_invalid`, `probe_unavailable`, or `clock_skew`.

A lead `UserPromptSubmit` starts the turn's `thinking` activity for Claude and Codex, as Agy's
lead `PreInvocation` and Pi's `agent_start` do, so the pane is tinted from the prompt rather
than from the turn's first tool call and a turn that calls no tool still shows activity. The first `PreToolUse` of that turn
repeats the same `thinking` and is skipped. A child actor cannot write lead state, so its prompt
stays observation-only. The exception is a child waiting for the user — a Claude or Codex child's
`PermissionRequest`, or an Agy child's `PreToolUse` of `ask_question` — which waits for the user as
the lead would, so it publishes lead `notify` activity and marks the child `waiting` in the
binding's `children.json`; its observation still names the child as the actor. While that child
waits, the lead's next `thinking` does not replace the visible `notify`. The wait has no time limit,
because a child blocked on a prompt sends nothing: it ends at the child's next tool call (for Agy,
child `PreInvocation`, non-blocking `PreToolUse`, or `PostToolUse` of `ask_question`), its
`SubagentStop` or Agy child `Stop` (`fullyIdle != false`), a Codex parent stop, a Claude lead `Stop`
or Agy lead `PostToolUse` of `manage_subagents` / terminal lead `Stop` that removes it, or the
binding's end. A user prompt or any lead activity other than `thinking` replaces the stored `notify`
at once; a lead `stop` still shows as `notify` while a counted child waits. A child set that cannot be read or changed does not stop the `notify`; the event reports
`partial` with that record's diagnostic.

A hook reports one diagnostic. Where one replaces another, the later one is reported and the one it
replaces is kept at the end of the `replaced` chain in its context: a child set's diagnostic
replaces the activity's own, a restart of an invalid set replaces the transition's, and a failure
to record the event's lifecycle observation replaces any of them. A dropped optional field, and a
claim the event made and could not publish, are reported only when none of these applies. A failed
write of the lifecycle observation, which is written last, is reported with what the hook planned
to report kept under `replaced`; a failed write of any other record is reported alone (see
[accepted limitations](accepted-limitations.md#a-record-write-can-be-reported-failed-after-readers-already-see-it)).

The integration records nothing, on purpose, for five event classes it knows: Claude Code's
`idle_prompt` notification, Pi's `agent_end`, a Pi `session_shutdown` for a reload, a Pi
`message_end` for a message whose role is not `assistant` or for a reply that stopped with `stop`,
`length`, `toolUse`, `pending` or `deferred` (the stop reasons Pi 0.85.1 defines besides `error`
and `aborted`), and an unlinked Agy event whose `lastUserInput` is empty (preventing unlinked
background or sub-agent callbacks from hijacking a lead binding). The bundled Pi
extension forwards `message_end` only for a failed or aborted reply, and sends neither `agent_end`
nor the `session_shutdown` of a reload, so the three Pi cases come only from another caller. Such an
event answers `skipped` with no diagnostic, and the result's `message`, present only then, says why.
Without `--consumer` the hook prints nothing on stderr unless `--debug` is given, and `--strict`
exits 0. With `--consumer` the hook prints its JSON envelope on stderr, as for every event, with the
result under `result.native`; the consumer is not dispatched (`no_admitted_scope`), which is not a
failure for such an event, so `--strict` exits 0 there too. An event this build does not recognise is `ignored` with
`integration_version_mismatch`: an event name the manifest does not declare for that provider, or a
value the event depends on that this build does not know, such as a `SessionStart` source, a
notification type, a Pi `message_end` with no role, or a Pi reply whose stop reason is missing or
not listed above.

A turn that ends without a normal `Stop` still ends the activity when the provider reports the
ending. A lead Claude `StopFailure` (an API error ended the turn) or a lead Agy `Stop` with an
error `terminationReason` (`fullyIdle != false`) publishes `notify` (labelled with the reason on
Agy), because the user must act. A Codex `Interrupt` or a lead Agy `Stop` with `terminationReason`
`USER_CANCELED` (`fullyIdle != false`) writes an activity clear for that session, because the user
stopped the turn and there is nothing to report; neither touches a Pi review. All keep their
lifecycle observation. A child's `StopFailure` stays observation-only. An Agy lead `Stop` with
`fullyIdle: false` keeps the turn open with no turn-end observation. When it belongs to the
current open invocation (checked by the same `executionId` and `executionNum` rules as a terminal
`Stop`, against intact history with no newer prompt, observation or turn end), a normal
`NO_TOOL_CALL` records a pause: `thinking` with `label` `"paused"` (preserving quiet notes and any
`unseen_stop`). While an uncleared `notify` stands, the pause leaves `activity.json` untouched except when a
sub-agent's `ask_question` wrote it (matching the blocking `ToolPreflight` in
`children-lifecycle.json`), no counted sub-agent still waits and the lead's latest observation is
not its own blocking question, or when a counted sub-agent still waits and that `notify` was
already acknowledged or expired (so the plugin keeps showing `notify` from the waiting sub-agent
count); if the child set or child lifecycle cannot be read, the `notify` stays. Real lead activity
(`PreInvocation`, lead `PreToolUse`), a lead `PostToolUse` of `ask_question` or
`manage_subagents`, a sub-agent's `ask_question`, a follower permission prompt, a terminal `Stop`
or a follower interrupt replaces or clears the pause, while an ordinary `PostToolUse` and
non-question child events leave it in place. A non-`NO_TOOL_CALL` `Stop` with `fullyIdle:
false` stays nonterminal without recording a pause, and a delayed or uncertain one leaves
`activity.json` unchanged. The plugin hides only the working mark (`view.type` becomes `nil`, or
`review` when flagged) when an Agy binding holds a paused `thinking` and its sub-agent count is
reliably zero (`children.json` is valid or absent, with no unavailable I/O diagnostic); running
sub-agents stay shown as `thinking`, waiting sub-agents show as `notify`, and corrupt, unreadable
or cached child counts keep showing `thinking`.
A Claude turn the user stops with Esc runs no hook as of Claude Code 2.1.300. Where its prompt hook
proved its host, the turn follower that hook starts reads the host's status file, which Claude Code
keeps in its configuration directory, and once the file goes from a working turn to none it
records a lead `user_interrupt` with `source_event` `session_status`, no `correlation`, and the
Claude Code version the file names as `source_version` when that is a safe label, and writes an
activity clear, as a Codex `Interrupt` does; Esc at an approval prompt clears its `notify` the same
way. It writes only while the prompt it follows is the lead's latest prompt and the lead's last
record after that prompt is not a turn end, so a turn whose `Stop` or `StopFailure` was recorded
first keeps that end and nothing is written; a `Stop` hook that blocks lets Claude Code go on with
the same turn, and its later records leave that turn open. The end and the clear are stamped just after the latest of that
prompt, the lead's observations and the activity, so a prompt whose hook began before the follower
wrote and is recorded after it still shows. The file says only that no turn is working: a turn that
ended normally but whose `Stop` Attention did not record, because the hook failed or timed out, is
recorded as such an interrupt too. See
[Accepted limitations](accepted-limitations.md#a-claude-turn-stopped-with-esc-is-recorded-only-from-its-status-file).

The same follower can replace a lead `PermissionRequest`'s `notify` with `thinking`. It must see
a [permission wait followed by work](accepted-limitations.md#a-claude-permission-wait-can-fall-between-polls)
while the same prompt and notification stand. A matching permission notice or successful tool
result can accompany that request. A different request, denial, failed or interrupted tool,
turn end, activity clear or waiting child prevents the update. The follower orders `thinking`
just after the `notify`, before any later hooks. It writes no answer, acknowledgement or
lifecycle observation.

A later alert that supersedes a lead permission request gets a fresh activity id before the
writer saves its history. A delayed acknowledgement or return to work for the old request
therefore leaves the alert alone, even if the history write fails. This also protects a child's
request when the child set cannot count it. A `permission_prompt` notice or a confirmed
retry of the same observation keeps the visible badge's id and timestamp. A separate
`PermissionRequest` can name the same tool. When unreadable history prevents the writer
from checking a later alert's identity, the writer treats that alert as new.
A child already holding a shared notification keeps its order against the lead's tool calls.
The follower checks the separate child history too, since a shared badge can have a newer
child request even when the set shows no waiting child.

An `agy` turn the user stops with Esc (or `SIGINT` in print mode) runs no `Stop` hook as of `agy`
1.5.16. On macOS, where its lead `PreInvocation(invocationNum: 0)` prompt hook proved its host,
the turn follower polls `agy`'s local SQLite status databases (`conversation_summaries.db` and,
when `initialNumSteps` is present, `conversations/<id>.db`) and records a lead `user_interrupt`
with `source_event` `agy_status` and an activity clear once two consecutive readings show either a
step at or after `initialNumSteps` canceled/interrupted with no active step or active summary row,
or the lead summary row gone from working to idle with no counted sub-agent still running or
waiting in `agy`'s databases (settling any child waiting marks it wrote before exiting). It obeys
the same latest-prompt, open-turn and monotonic stamping rules as Claude's follower, treating a
newer uncleared `agy` `thinking` or `notify` activity after a blocked `Stop` as reopening the turn.
See
[Accepted limitations](accepted-limitations.md#an-agy-turn-stopped-with-esc-is-recorded-only-from-its-status-databases).
The same follower writes the lead's activity, with no observation, while a step of the turn waits on
the user: as of `agy` 1.5.25 a command permission prompt runs no hook, and the step reads
`CORTEX_STEP_STATUS_WAITING` with a `requested_interaction` in its `step_payload`. It writes one
`notify` for each waiting step, stamped at the monotonic time taken before it read the database, so a
hook that ran after the read orders after it; it writes none while a `notify` it did not write stands
uncleared, such as an `ask_question` hook's. When the step no longer waits it writes `thinking`, stamped
just after its own `notify` and only while that `notify` stands and no sub-agent marked waiting
since holds it, so every hook observed after the `notify` keeps its place. It writes only
while the prompt it follows is the lead's latest prompt and no end of the turn was recorded after
its invocation began. See
[Accepted limitations](accepted-limitations.md#an-agy-permission-prompt-is-seen-only-from-its-status-databases).
A Codex turn that ends on a model error runs no hook as of Codex 0.162.0. Where a lead hook that
names a turn proved its host, the turn follower that hook starts reads the session rollout and
records the end: an `attempt_outcome` with `outcome` `failed`, `source_event` `task_complete`, the
turn's `turn_id`, and the code Codex gives the error (`codex_error_info` in its rollout), kept as
`error_code` when it is a safe label. A prompt hook starts a follower, and any other such hook, a
tool hook for one, starts one while none holds the binding's follower lock; the follower goes on
from its turn to each later lead turn the rollout starts, recording each that ends on a model error,
until its host exits, its binding ends, or a later `SessionStart` moves the binding to a different
rollout file (as Codex 0.179.0's `thread/revert` does when it writes
`rollout-<timestamp>-<session_id>_<rollout_id>.jsonl`), since a turn that continues a goal can run
no hook. A turn
start that names the followed turn as its parent before the rollout holds that turn's end is not a
later lead turn: as of Codex 0.163.0 `/review` writes its child session's turn start into the lead's
rollout. While the turn is still the newest one the binding observed the follower also writes
`notify` labelled with that code; otherwise the turn end is `superseded` and no `notify` is written.
It writes under the launch and claim locks, only while the claim, the binding and the host it was
handed still hold. It writes nothing for a turn whose last record is already an end, unless that end
is a hook's, the lead's latest prompt came after it, and no record of another turn did: as of Codex
0.162.0 a `Stop` hook that blocks lets Codex continue the turn, and its later records, or a prompt
typed into it, then follow that end. For a turn with no record it writes only when it carried into
that turn from turns it followed before and the binding recorded one of them; such a turn is the
newest while the binding's newest record that names a turn names one of those. The end's
`observed_mono_ns` is just after the turn's last record, or for a turn with no record the latest
record of the turns the follower carried it from, not when the follower read the end, so a hook that
began after Codex ended the turn orders after it. While the turn is still the newest one the binding
observed, the end is also after the lead's latest prompt, which can be a prompt typed while the turn
ran. A `notify` it writes is stamped after both, and after the activity and the activity clear in
its slot. One follower at a time holds `.follower.lock` in the binding's directory, which names the
turn it follows; a follower kept out of it for ten seconds reads the rollout once, so an end already
written is not lost. See [Accepted
limitations](accepted-limitations.md#a-codex-turn-that-ends-on-a-model-error-is-recorded-only-from-its-rollout).

`SessionStart` with source `fork` binds the forked session for Claude and Codex, replacing the
active binding as `resume` and `clear` do. A Pi `session_start` with source `new`, `resume` or
`fork` replaces it; one with source `startup` or `reload` does not.

While the active binding has not ended, a lead Codex `SessionStart` with source `startup` — or a
lead Agy `SessionStart` (`start_source` `unspecified`, as on `/new` and `/clear`) or lazy lead Agy
`PreInvocation` (`--resume`) — for another session replaces it only when it carries a valid
transcript path (`transcript_path` for Codex, `transcriptPath` for Agy), the hook proved its host,
and the active binding's `host.json` names the same process on the same terminal (`tty_path` and
`tty_fingerprint`) and has no `contested_at_unix_ns`. Any other such start (including an Agy start
lacking either proof) is refused (`binding_conflict`), and a Claude `startup` never replaces an
active binding; a start whose proof no longer holds under the launch and claim locks is ignored with
the proof's diagnostic, as any event is. As of Codex 0.162.0 and `agy` 1.5.16, `/new` (and `/clear`
in `agy`) makes this start and runs no `SessionEnd` for the session before, and an ephemeral Codex
session, such as the memory consolidation worker Codex runs in the same process, names no
transcript. The proof says which process started the session, not which session the pane shows, so
the binding names the newest lead session its host started; what that leaves for the earlier session
is in [Accepted limitations](accepted-limitations.md#after-codex-new-the-earlier-sessions-turns-are-not-shown).

A provider event with a malformed optional field keeps its action and loses only that field. The
fields are `agent_type`, `transcript_path` or `session_file`, `cwd`, `CLAUDE_CONFIG_DIR`,
`CODEX_HOME`, `PI_CODING_AGENT_DIR`, `model`, the Pi bus `label`, and Agy's `transcriptPath`,
`modelName`, and `artifactDirectoryPath`. One `record_invalid` diagnostic names them,
with message `optional fields were dropped: …` and the list in `context.dropped_fields`. An empty
`agent_type` is not malformed: it says the agent has no type, as Claude Code
2.1.283 sends for the agents it runs for itself. For Agy, dropping a malformed `transcriptPath`
fails closed on lead `PreInvocation(invocationNum: 0)` prompt confirmation and lazy-binding
eligibility, and dropping a malformed `artifactDirectoryPath` prevents filesystem sub-agent lineage
lookup (leaving an unlinked empty-`lastUserInput` callback skipped). A malformed `session_id` (or
Agy `conversationId`) still ignores the event, because it is identity, not metadata. A native enum
value this version does
not know keeps the observation: an unknown `error_category` becomes `unknown`, and an unknown
`input_source` or compaction trigger is omitted.

An activity-clear watermark hides activity at or below its monotonic observation. A strictly newer
activity reappears.

Prompt return is `hooks publish` from a bound pane. It republishes the pane identity and writes an activity-clear watermark for the current lead activity only. It never clears child presence and never writes `end.json`. A shell that inherited a launch id clears that launch. A shell without one, in a pane an agent claimed for itself, clears the claim's launch only once the claim's owner is proven gone by the test a replacing claim uses: another boot session, no process at the pid in the namespace the claim names, or a process there with another start time. An owner that still runs, or whose state cannot be read, keeps its activity, and so does a shell claim. The watermark is written under the launch lock and then the claim lock, only while the claim is the one that was read.

## Child presence

A binding's `children.json`, kind `child_presence_set`, holds the sub-agents of that binding that
are running now, and nothing else. Only the providers in `subagent_providers` — Claude, Codex, and
Agy — have one; a Pi binding never does. Besides `kind`, `schema`, `address`, `launch_id`, `binding_id`
and `provider`, it carries a `revision` UUID replaced on every write, `written_at_unix_ns`, and:

- `live`: one entry per running child, `{agent_id, agent_type?, last_event, status,
  last_mono_ns}`. `status` is `running`, or `waiting` once the child has asked for permission
  (or, on Agy, called `ask_question`) and done nothing since. `last_event` names the kind of event
  that last changed the entry: `start` (`SubagentStart`, or Agy child `SessionStart`), `tool` (a
  tool call, or Agy child `PreInvocation`, `ask_question` `PostToolUse`, or `Stop` with
  `fullyIdle: false`, or the Agy turn follower reading that the child's step no longer waits at its
  permission prompt) or
  `permission` (a permission request, Agy child `PreToolUse` of `ask_question`, or the Agy
  turn follower reading a step of the child waiting at its permission prompt). `agent_type` is
  the provider's name for the kind of sub-agent, and nothing decides by its value. `last_mono_ns`
  is the order of the child's latest event.
- `parent_clear`, optional: the latest Codex parent stop, `{observed_mono_ns, event_id, removed}`,
  where `removed` holds the `agent_id` of each child that stop removed.
- `lifetime_end`, optional: the `event_id` and `observed_mono_ns` of the binding's `end.json` that
  this set last applied.

Every reader refuses a set that names one `agent_id` twice in `live`, or twice in
`parent_clear.removed`. The file is read under the general `max_json_bytes` bound, as every record
but the two lifecycle snapshots is; nothing else limits its size, which grows with the children running now. A
change that would make the set larger than that bound is refused (`record_invalid`) and the set
stays as it was, so a writer never leaves a set its readers reject.

Only the `attention` command changes the set, under the launch lock and then the claim lock, and it
writes the file only when the set changed or replaces an invalid one (below). An event whose launch
claim no longer holds, or whose session has no binding in that launch, is refused before the set is
read. The binding's end is
applied first, whatever the event is: when `end.json` exists and is not the end `lifetime_end`
names, the writer empties `live`, drops `parent_clear` and records that end. A child event ordered
at or before the recorded end, or one that arrives while the end still ends the binding, is then
ignored (`binding_conflict`). After that the event itself applies:

- **`SubagentStart`, a child's `PreToolUse` or a child's `PermissionRequest` (Claude/Codex)**
  refreshes the child's entry. `PreToolUse` sets `running`, `PermissionRequest` sets `waiting`, and
  `SubagentStart` keeps the status the child had. A child not in the set is added only by
  `SubagentStart` or by an event whose `agent_type` is not empty: Claude Code 2.1.283 also runs
  agents of its own, and one sent a tool event with an `agent_id` and no type; those are not
  counted. The hook still succeeds for such an event, and prints a `record_invalid` diagnostic
  naming it. A Claude or Codex child's `PostToolUse` and `PostToolUseFailure` change nothing.
- **Agy sub-agent hooks** link a sub-agent (including nested grandchildren) to its root lead
  session through `<artifactDirectoryPath>/.system_generated/messages/*.json`. Child `SessionStart` acts like `SubagentStart`
  (adding the child even without an `agent_type`); child `PreInvocation`, non-blocking `PreToolUse`,
  and `Stop` with `fullyIdle: false` refresh the child as `running`; child `PreToolUse` of
  `ask_question` publishes lead `notify` and marks the child `waiting`; child `PostToolUse` of
  `ask_question` clears the child back to `running` without touching lead `activity.json`, child
  `PostToolUse` of `manage_subagents` (`kill`) also removes the listed target ids atomically, and
  any other child `PostToolUse` stays observation-only; child `Stop` with `fullyIdle: true` (or
  absent) removes the child. On macOS, as of `agy` 1.5.25, the lead's turn follower marks a
  counted child `waiting` at the time it took before reading a step of the child waiting at its
  permission prompt, in the same write as its lead `notify` unless another `notify` stands. Once
  the step no longer waits it sets the child `running`, stamped just after that mark and only
  while the child's entry is still the mark; see [accepted
  limitations](accepted-limitations.md#an-agy-permission-prompt-is-seen-only-from-its-status-databases).
  On the lead, `PostToolUse` of `manage_subagents` removes listed ids
  (`kill`) or reconciles against an empty in-flight list (`kill_all`), and a terminal lead `Stop`
  (`fullyIdle != false`) reconciles against an empty in-flight list.
- **The child's `SubagentStop`** removes it. A stop for a child the set does not hold changes
  nothing.
- **A Codex parent `Stop`** takes the order of the activity it leaves standing as a cutoff,
  removes every child whose `last_mono_ns` is at or before the cutoff, and records the cutoff and
  those children in `parent_clear`. From then on, a start, tool call or permission request of any
  child ordered at or before the cutoff is ignored. When a newer event adds a removed child again,
  or a removed child's `SubagentStop` comes after the cutoff, the hook reports
  `child_active_after_parent_clear`, because that parent stopped before its child did. Only the
  latest parent stop's removals are kept, so a child quiet past the next one is not reported; see
  [accepted limitations](accepted-limitations.md#the-sub-agent-count-depends-on-how-claude-code-and-codex-send-hooks).
  A parent stop ordered before the recorded one is ignored, and one at the same order with another
  `event_id` leaves the set as it is. The stop's activity is written either way; when the set cannot
  be changed (that conflict, or a set refused as below) the hook reports `partial` with the set's
  diagnostic, as reported under the one-diagnostic rule above.
- **A Claude lead `Stop` that carries `background_tasks`** removes each child that no task in the
  array names by `id` and whose `last_mono_ns` is at or before the order of the `Stop` event
  itself. It does not use the activity the `Stop` leaves standing, so a `Stop` that repeats the
  published one still applies. Claude Code 2.1.284 lists every task in flight, sub-agents under
  the `agent_id` their hooks carry, and the array is empty when none is; a child it names stays,
  because Claude's background sub-agents can outlive the lead's turn (Claude Code 2.1.283 sent
  the lead's `Stop` while a sub-agent was still running). Nothing is recorded of the children it
  removes: one that works again is added again by its next `SubagentStart` or typed event, as any
  child the set does not hold. A `Stop` without the field, or whose `background_tasks` is not an
  array of objects that each have a string `id`, removes nothing, and so does one whose activity
  was ignored or conflicted. The `Stop`'s activity is written whatever happens to the set.

An event of a child in the set that is ordered before its entry is ignored; one ordered at the same
stamp is skipped when it would leave the entry as it is, and is a conflict otherwise.

Nothing removes a child for being quiet, and the set keeps no record of children that stopped. Both
rest on each hook running to completion before the agent goes on, which Claude Code 2.1.283 and
Codex at source commit `985cf47a4` do for a command hook unless it is registered with
`async: true`, or in Claude Code `asyncRewake: true`: one child's events then reach the writer in the order they happened, and no older
event of a child arrives after its stop. The [accepted
limitations](accepted-limitations.md#the-sub-agent-count-depends-on-how-claude-code-and-codex-send-hooks)
say how that was checked and what an asynchronous hook costs.

A writer that finds `children.json` invalid renames it to `.children.json.invalid.<uuid>`, a
write-leftover name that sweep and doctor pass over, applies the event to a new, empty set, and
writes the new set even when the event changed nothing else; the hook reports that restart
(`record_invalid`) instead of the transition's diagnostic, keeping that one under `replaced`. The rename moves the file as it stands, a link as a link,
without reading it; sweep keeps a binding that holds a link, as it keeps any. The children the invalid
set held are counted again at their next event. A set that a newer writer wrote (`future_schema`),
one that cannot be read, one that cannot be moved aside (`probe_unavailable`), or a change past the
size bound, leaves the set as it was: a child's event is refused with that diagnostic, while a
child's permission request (or Agy child `PreToolUse` of `ask_question`), a Codex parent `Stop`, a
Claude lead `Stop` that lists tasks, and an Agy lead `PostToolUse` of `manage_subagents`
(`kill`/`kill_all`) or terminal lead `Stop` (including `USER_CANCELED` clear) still write their
activity or activity clear and report `partial`, with `native_state` rejected, so no consumer is
given the event.

Readers, the plugin and `attention inspect`, check the set's structure and count its `live`
entries. They apply none of the rules above but one, the binding's end: no child is counted while
`end.json` ends the binding, or while `end.json` exists and is not the end the set's `lifetime_end`
names. Every write applies the end first, so a set that has not applied it was written before it,
as in a resumed session before its first child event, and what it holds belongs to the lifetime the
end closed. An `end.json` that cannot be read leaves the count unknown, except that the plugin
counts against an `end.json` it read before, as it does for the set. A set whose `provider` is not
its binding's is invalid. The [consumer guide](consumer-guide.md#scoped-headless-inspection) says
what `inspect` reports when the set is absent or cannot be read. Reading a pane reads one
`children.json` and reuses the parse while its bytes are unchanged, and a child's hook replaces it
at most once; neither lists a directory.

## Precedence and the plugin's writes

A valid v2 claim selects v2 records. An invalid or future-schema v2 record is reported and never
read as something else. The public Lua query `get_attention(id)` returns two values, `type, frame`,
and returns unavailable (`nil`) when the scalar ID is observed at multiple full pane addresses.
`get_attention_view(pane)` selects the exact pane instead, and carries its source, sub-agent count,
review flag and the pane's other public facts. Controller ownership is not an Attention fact.

The plugin's writes go through a hidden command, `attention plugin`, which is not a public
interface. Binding registration can also carry the `user` review under the review-carry rule below. The plugin is not a process in the pane, so every
call names the pane by `--realm-id`, `--incarnation-id` and `--pane-id`, and the launch the pane
published by `--launch-id` (optional on `set-review` and `clear-review` for unclaimed panes). When `--launch-id` is supplied on a write other than a withdrawal, the write refuses with `claim_stale` unless the
pane's claim names that launch, whichever kind of claim it is, and none replaces or removes a
record it cannot read. The
answer is the ordinary JSON envelope, with `result.disposition` and `result.event_id`.

- `attention plugin set-review` and `attention plugin clear-review` set and withdraw the review
  owned by `user`, under the pane's claim lock and then that owner's review lock, as every other
  review writer. The review key sets it on the focused pane of a tab that carries no `user`
  review, and clears it from every pane of a tab that does. A review of any other owner is that
  owner's to withdraw and is left alone. Without `--launch-id`, `set-review` writes the `user`
  review for an unclaimed local or local unix-domain pane whose mux identity is known, creating
  `reviews/` (and seeding the session-index completeness marker when creating a fresh `v2/` store)
  without writing a claim; a later claim keeps the review intact. `attention sweep` discovers pane
  trees through their bindings, so an unclaimed-only review directory that never receives a claim
  is not pruned by `sweep`. A withdrawal does not look at the claim: it lights
  nothing, and the key has to be able to take back any flag it finds. `mark --source` refuses the
  `user` owner, so no producer can forge or clear it.
- `attention plugin set-mute` and `attention plugin clear-mute` set and withdraw the pane's
  `mute.json` under the pane's claim lock. No other writer writes the mute, and it has no owner
  field: it is always the user's. The mute key sets it on every claimed pane of a tab that
  carries none, and clears it from every pane of a tab that does. Like the review's withdrawal,
  `clear-mute` does not look at the claim. The mute changes no other record.
- `attention plugin acknowledge --activity-event-id E` writes the acknowledgement for activity
  `E` under the launch lock and then the claim lock, the scope every activity writer takes, and
  only while `E` is still the activity the pane shows: a newer activity, or an activity clear
  that covers `E`, answers `ignored` and writes nothing. The plugin runs it for the focused
  window's active pane, with the event id its own poll read, once per event; for a pane read from
  another machine through `remote_domains`, it runs it on that machine through the domain's
  `command`, from a `call_after` callback rather than the poll. A run that failed in
  a way that can pass (`probe_unavailable`, a command that did not start or did not answer) is
  tried again after a backoff wait of 2, 5, 10, then every 30 seconds; a refusal is not.

The plugin waits for each answer on WezTerm's GUI thread, so these commands wait at most 50 ms for
each lock, where every other writer waits 2 s, and answer `probe_unavailable` when that runs out.
A press of the review key or the mute key that meets a held lock is logged once and does nothing
more.

Rust validates acknowledgements during reads and never creates or removes one on a read. An
acknowledgement is removed only with the directory that holds it, when `attention sweep --apply`
retention prunes its binding or its whole pane tree.

An acknowledged activity is no longer displayed, so it is not treated as visible when the next
activity is committed: repeating the same semantic activity after its acknowledgement publishes a
new `event_id` instead of reporting the acknowledged one unchanged. Without that, a turn whose only
activity is a `stop` the human already dismissed would never light the tab again. An unreadable
acknowledgement counts as none, so it can only leave the earlier behaviour in place.

A stop the user is called to see, one with no hold note that holds and no quiet note, stays under
a turn a quiet check proved an application's until they have looked. When a hook's activity that
carries a quiet note replaces such a stop of its own source while the stop is still shown and has
no `ttl_ms`, the new record keeps a copy of it as `unseen_stop`: its `event_id`, `source`,
`observed_mono_ns` and `written_at_unix_ns`, with `frame` and `label` when it has them. Each later
hook activity with a quiet note carries the copy on while neither the slot's clear nor the
acknowledgement covers the copy or the activity that carries it. The `thinking` of a prompt the quiet
checks were asked about and did not claim carries the copy too, because as of Claude Code 2.1.331
a check can tell where a Claude prompt came from only at the turn's first tool call; when that
call's checks answer and none claims it, the record is written again without the copy, under the
same `event_id`. Any other activity, a prompt no quiet check was asked about included,
keeps none: the user's own turn, or a pane nobody can acknowledge from this GUI, would otherwise
keep the copy for good. Only a binding's `thinking` or an activity with a quiet note carries one.
The view shows the copy as the pane's activity while the activity under it does not outrank a
stop in the configured priority, and `attention plugin acknowledge` accepts its event id while it
is shown so. An acknowledgement of the copy, or of the activity that carries it, ends it. A `mark`
write and a turn end the turn follower records keep none. Attention 1.16.0 and earlier, plugin or
command, reject an activity that carries one.

A held Claude Stop retains native activity `type=stop` and stores validated `hold_notes` under the configured program names. The GUI derives fixed held presentation from these notes. While the binding's child set holds a waiting child, the GUI presents any lead `stop`, held or not, as `notify`. The writer runs no hold check for a Stop that keeps a waiting child counted, and records each configured program as `not_dispatched` with reason `child_waiting` ([ADR 0005](adr/0005-application-hold-notes-on-recorded-turn-ends.md) says which children a Stop keeps). Automatic acknowledgement refuses held activity under the writer locks, including when custom auto_clear includes its displayed type. Any newer activity, such as the next prompt's or a later applicable unheld Stop's, replaces it.

Its native lead lifecycle observation retains the original event/actor/time and gains Attention-owned `turn_end` applicability, held state and per-program execution facts. This is written after native effects, not an application claim. Audit is excluded from native replay equality. The native-only observation allowance remains 2048 bytes; a separate 16384-byte allowance includes the annotation field's encoding overhead, for a total 18432-byte item limit. Exact nested notes require depth 9. Pool count/byte and snapshot limits remain unchanged. Registration reserves worst-case escaped audit bytes before native application so optional audit cannot displace native fields. The transient task array and reply are not stored here.


A registration whose provider session already has a retained binding can move
the user review from the newest validated one to a different pane, whatever
`start_source` it reports, after the old socket is gone or replaced by another
socket object, or its GUI is proven gone. While the session index is not marked
complete, only a registration that reports `resume` walks every binding to find
one; any other carries nothing. A current server's closed pane, a failed
listing, or a ctime-only socket
metadata change does not qualify. The source claim and current-binding
pointer must still select that session. Missing or unsupported records and
ambiguous prior ordering leave the flag unchanged and do not create one.

Registration holds `v2/sessions/<session-key>/.registration.lock` before pane
locks. Multi-pane groups follow full address order; each group retains launch,
claim and owner-review order. Both reviews and source selection are rechecked
under those locks. After writing the destination binding, the writer durably
consumes the source review before replacing the destination review. An
existing destination flag is preserved. A failure between the two review
writes may lose the flag; there is no transfer receipt or retry. A confirmed
binding never repeats carry. Sweep-removed source records cannot restore a
flag. See [ADR 0006](adr/0006-user-review-carries-on-session-resume.md).
## Consumer boundary

`get_attention_view(pane)` exposes copied base fields plus an independent cached `lifecycle` facet. See the [consumer guide](consumer-guide.md) for exact availability, request/publication relations, acknowledgement meaning, and display ownership. No `currently_waiting` or complete pending-count claim is made. A question's `answer_observation_ids` name prompts that answered its call; they do not claim that nothing on the call still waits.

Lifecycle evidence stays outside `activity.json` because adding request IDs to activity would change `semantic_activity` equality and could redisplay an acknowledged badge. `append_observation` and the request/focus/result tests enforce that separation. Revisit it only if badge identity is deliberately redesigned, not to simplify one consumer.

`lifecycle.json` has schema 3 and kind `lifecycle_snapshot`. Its full address, launch, binding and provider scope a closed fourteen-kind observation union. Each of its required request/general pools has a separate 64-entry/122,880-byte budget and optional monotonic retention floor. One observation is at most 18,432 compact UTF-8 bytes, including at most 2,048 native-only bytes and a 16,384-byte annotation allowance; the file read is bounded at 262,144 bytes plus one overflow-detection byte before decoding, with at most nine container levels. Both pools and floors are validated and replaced together. The lifecycle file has no TTL.

`children-lifecycle.json` beside it has kind `child_lifecycle_snapshot` and the same fields, pools, limits and read bounds, and holds the binding's children's observations: a lead observation in it makes the file invalid. The writer reduces a lead observation into `lifecycle.json` and a child's into `children-lifecycle.json`, so children's traffic never evicts the lead's evidence, and children share their file's budgets among themselves. A hook writes at most one of the two; a lead observation never reads the children's file, so one that cannot be read rejects only children's observations. Children's observations written into `lifecycle.json` before children had their own file stay there, and the file stays valid, until lead observations displace them; nothing moves them, and readers leave them out of the lifecycle facet (see the [consumer guide](consumer-guide.md#storage-and-retention)).

`prompts.json` beside them has kind `lead_prompts`, the record schema, the binding's `address`, `launch_id` and `binding_id`, an `answers` array of at most 64 entries (`tool_call_id`, `question_index`, `observation_id`, `observed_mono_ns`), all required, and an optional `latest` prompt reference (`observation_id`, `observed_mono_ns`, `written_at_unix_ns`). Only the lead's writer writes it, under the launch and claim locks of the lifecycle write it goes with, for every lead `prompt_submitted`, whether or not `lifecycle.json` stores it: the general pool keeps one prompt per turn id, and as of Claude Code 2.1.310 and Codex 0.162.0 a prompt typed while a turn runs carries that turn's id. `latest` moves only to a prompt ordered after it, by `observed_mono_ns` and then observation id. An answer comes from a lead Codex prompt that is a `<send_user_message_question_reply>` wrapper, after IDE context when there is any, as the [consumer guide](consumer-guide.md#requests-are-evidence-not-a-pending-state-service) describes. A question, by call id and index, keeps its first answer, and the oldest answers go beyond 64. The prompt's text never enters the record. A record that would not change is not written. An invalid record is moved aside and started again from the prompt being written; a newer-schema or unreadable one is left as it is, and a prompt only the record would store is then rejected. Either way the hook reports it and the lifecycle write goes ahead. The record is written after `lifecycle.json`; a failed write of it is a failed sidecar write, reported with `prompts_write` `unconfirmed`, and it leaves the lifecycle write confirmed, except for a prompt the record alone stores, whose `lifecycle` is then `unconfirmed`. The lifecycle files keep their shape; see [ADR 0008](adr/0008-latest-prompt-and-answers-beside-the-pools.md).

`host.json` beside them has kind `host`, the record schema, the binding's `address`, `launch_id` and `binding_id`; the host process, named as a self-owned claim names its owner (`owner_pid`, `owner_started_sec`, `owner_started_usec` and `owner_boot_session_id`, all required, and `owner_pid_namespace` where the claim has it, under the claim's rule for their values); the terminal it was proved on (`tty_path` and `tty_fingerprint`, as in a claim); the `source_event` and `written_at_unix_ns` of the hook whose proof wrote it; and an optional `contested_at_unix_ns`. Only the writer writes it, for a lead event it accepted whose hook proved its host, which a hook does only when it names its agent in `WEZTERM_ATTENTION_HOST_PID`. It is written under the launch and claim locks, in a commit of its own after the event's, and only while that proof still holds and the event's binding is the launch's current one. A proof of the recorded process on the recorded terminal changes nothing, so `source_event` names the hook that recorded the current host, not the latest one. The same process on another terminal rewrites the record. Another process replaces it only once the recorded one is proven gone: the machine booted since, or its pid, in the pid namespace recorded, names no process or one that started at another time. While the recorded one runs, or whether it runs cannot be read, the record is kept and `contested_at_unix_ns` set, and it stays set until another process's proof replaces the record, a rewrite for the same process on another terminal included. An invalid, newer-schema or unreadable `host.json` is handled as `prompts.json` is, and the hook reports it with `facet` `host`. No reader takes the record as proof that its process runs: `inspect` checks it again, as the [consumer guide](consumer-guide.md#scoped-headless-inspection) describes, and the provider-session conflict check below reads it only to find its process proven gone.

Unknown fields, nulls, object-shaped arrays, invalid nested child digests, wrong pool membership, duplicate identities, below-floor members, and incompatible provider/tool/question-mode tuples are rejected. Native elicitation correlation includes the MCP server namespace. A local receipt UUID cannot stand in for a native request identifier.

A writer adding an observation to a lifecycle file that is invalid, or whose `provider` is not its binding's, renames it to `.<file name>.invalid.<uuid>` as it does an invalid `children.json`, and reduces the observation into a new file whose two pools both carry a retention floor one nanosecond below it, so readers see what the old file held as evicted. An observation at or below that floor, from a hook that stamped it before the restart, is refused. The hook reports the restart (`record_invalid`); a failed write of the new file is reported instead, keeping the restart under `replaced`, while a failed write before it is reported alone. A file a newer writer wrote (`future_schema`), one that cannot be read, or one that cannot be moved aside (`probe_unavailable`) is left as it was, and the observation is refused.

Existing native mutations run before lifecycle replacement. There is no multi-file atomicity promise. An independently valid native effect can survive rich-evidence rejection or a failed sidecar write; partial work is diagnostic and strict hook mode fails. A post-rename failure requires reading actual state before retry.

`attention bindings --json` returns validated facts and four independent axes: binding phase, pane
presence, reader confidence, and binding health. It never returns a resume command. Consumers build
their own argv from the provider (an open identifier under [ADR 0011](adr/0011-provider-is-an-open-identifier.md)) and session ID fields.

`conflicted` health and the `binding_conflict` diagnostic mean two live claims on one provider
session at different pane addresses. A binding that has ended, whose pane is verified absent, or
whose mux server may be gone (its socket path no longer exists, or holds a different socket)
is history and is left out of that comparison: resuming a session in a new pane, or after the mux
restarts, leaves one behind every time, and marking the live row conflicted would hide the pane
the session now runs in. A row of a server that may be gone still reports `pane_presence`
`unavailable`. Among bindings that hold one session at different pane addresses, one whose
recorded agent process (`host.json`) is proven gone, by the test that lets another process replace
that record, holds it no longer: it is left out of the comparison and reads `reader_confidence`
`unconfirmed`, so a reader acts on the session only where it may still run. An agent that exits
without running its session-end hook, as Codex 0.170.0 does on SIGTERM, leaves its binding active in
a pane whose shell still runs. A binding with no recorded host (the `none_recorded` cases in the
[consumer guide](consumer-guide.md#scoped-headless-inspection)), or whose process is a zombie or
cannot be read, still competes.

JSON responses contain `schema`, `command`, `status`, `complete`, `result`, and `diagnostics`.
`bindings` also reports where its time went, in `result.timing_ms`: `pane_list` (inside `wezterm cli`), `process_list` (inside the process probe) and `records` (the rest: finding and reading the records). It is on every answer, without a flag or threshold, so a slow call names its phase.
`bindings` returns every matching row unless `--limit` caps them. Every command lists every diagnostic it raises, and `sweep` every detail; the lifecycle facet of `inspect` alone bounds its own, as the [consumer guide](consumer-guide.md) says.


A `hold_notes` entry may instead contain exactly `quiet=true` and an `answer`
token. This is allowed on Claude, Codex, and Agy binding Stops — where the
corresponding `turn_end.hold_checks` entry retains the same note only on
`response_finished` `Stop` observations (never on `attempt_outcome` or
`user_interrupt` Stops) — and, as the only kind of note there, on a Claude,
Codex, or Agy binding's `thinking`: the note a quiet check gave as the lead's
turn started, which has no `turn_end` entry. `held` is derived only from
hold notes. Quiet presentation is derived from quiet notes and yields to held
presentation and waiting permissions. A failed revalidation removes the
applicable note and records `evidence_changed`; no stored quiet boolean is
added. See the consumer guide's pre-write checks for frozen input and final
revalidation.
## Trust boundary

Trust means schema-valid, internally addressed, correctly fenced cooperative state. It is not
authentication against another process running as the same user. State directories and files are
private, but a same-UID process can still forge cooperative records. The plugin creates the state
root and `tabs/` with mode 0700 and tightens a directory you chose with `dir`.

Terminal output is also on the untrusted side. Any program that prints to a pane, including `cat`
of a file or the far end of an ssh session, can set that pane's `WEZTERM_PANE` and
`WEZTERM_ATTENTION` user variables. In the GUI's own domains (local, exec, serial, WSL) the plugin
therefore trusts the pane's own id over a published one, and a published identity naming another
pane is invalid. `WEZTERM_ATTENTION` values over 4096 bytes, and pane ids wider than 20 digits,
are refused. Until the GUI's tab-source answer arrives, the realm is checked by socket path only;
see [accepted limitations](accepted-limitations.md#before-the-gui-knows-its-own-mux-a-local-panes-realm-is-checked-by-socket-path-only).
On a mux-attached pane the published value is the only identity there is.

A current binding is selected by the pane's current claim and then that launch's pointer. A pointer
inside a historical launch cannot make its binding current or confirmed. Doctor validates v2
records in its file and version scope even when a pane has no binding.

Destructive absence needs two sightings of absence, taken by two `sweep --apply` runs at least 60
monotonic seconds apart. A sighting is a pane-list negative plus either an identity-scoped
process negative for the full socket path and pane ID, or the server saying it has no such pane.
There the mux answered and does not list the pane,
which is what shows it gone; the process probe is asked only whether a process still carries the
pane, so a process it could not read does not stop the sighting. A process that carries it may
run in a pane of no tab, which no listing names, or may have outlived the pane, so then the
server is asked about that one pane with `wezterm cli get-text --pane-id`. Only its answer "no
such pane" (as of WezTerm 20260905-195314-b99b1ca2) shows the pane gone; a pane it has, any other
failure and a timeout read `present`. Every reader decides an unlisted pane by the same rule. Socket paths are compared after
resolving their directory, because the realm record keeps the path resolved and a process keeps
it as WezTerm was configured to spell it, through `/tmp` on macOS or a symlinked home; the socket
file itself need not exist.

Every reader and sweep classify the server behind a recorded incarnation the same way, by
whether the socket at the realm record's path still carries that incarnation (the digest of its
resolved path, device, inode and change time) and what else can be shown:

- **Live.** The socket carries the incarnation before the look at the pane and still does after
  it, and its pane listing answers. Presence is decided per pane as above. A socket that changed
  during the look is read as one that changed before it, and what the look found is not used.
- **Exited.** Either the socket file is named `gui-sock-<pid>`, as a WezTerm GUI names its own,
  and no process with that pid exists, since a GUI's local panes end with it (a GUI that quit
  usually leaves that file behind; when the file still carries the incarnation, this is asked
  only after its pane listing failed); or the process probe read every process of this user and
  none carries the socket and pane id. A pane of an exited server reads `verified_absent`, and
  sweep counts it as one sighting under the rule above. Nothing about it is a diagnostic.
- **Gone, not proven.** The socket file no longer exists, the path holds a different socket (a
  new server bound it, or a `chmod` or `touch` changed its metadata, which the incarnation
  includes), or the socket still carries the incarnation, its pane listing failed and it refuses
  a connection; and neither proof above holds. A refusing socket is read exactly as a missing
  one is, in every command, the process probe included. A refusal is not an exit: macOS refuses a
  connection to a live listener whose accept queue is full, and WezTerm stops accepting on its
  first accept error while the server and its panes run on. The server may still run, so every
  record is kept: sweep neither ends the binding nor removes the pane tree, and lists no detail
  for it. Readers report the pane `unavailable` with a `socket_gone` diagnostic ("mux socket no
  longer exists"), an `incarnation_changed` one ("realm socket identity changed") or a
  `socket_refused` one ("mux socket refuses connections"). This is recorded history, not a probe
  that did not answer, so it never makes `doctor` or `sweep` incomplete; they report it once per
  code for the run, in one diagnostic whose `context.incarnations` lists each such incarnation
  with its `realm_id`, `incarnation_id`, `path` (the incarnation's directory relative to the
  state root) and `pane_count`, however many panes it holds.
- **Did not answer.** The socket still carries the incarnation, does not refuse, and its pane
  listing fails or times out. That is an unavailable probe in `doctor` and `sweep` alike: the
  diagnostic is `realm_unavailable` with the listing's own message, and the report is incomplete.
  A tab-order file naming such a pane is kept, and leaves sweep incomplete the same way. So does
  one naming any pane whose absence sweep could not decide for its binding: a pane listing that
  failed another way, or an unlisted pane the process probe did not answer for. A tab-order file
  naming a pane whose realm or incarnation is not recorded is kept too, with the reason
  `not_recorded`; there is no socket to ask, so it leaves sweep complete.

A probe recorded at a monotonic time later than the current clock, as after a reboot, restarts
the count; that can only delay an end. Every other diagnostic of sweep's absence and retention
steps carries the `realm_id`, `incarnation_id`, `pane_id` and `binding_id` it is about, and
appears once per pane per run. Process-probe failure is unavailable evidence, not absence. One failed process listing answers
every pane of that query as unavailable; it is not retried pane by pane, so a query waits on at
most one pane listing per mux socket, one process listing, and one question for each unlisted
pane that a process still carries. A server that does not answer one such question in time is asked
no other. A realm-wide `bindings` asks its
sockets in parallel, so it waits about as long as the slowest one, bounded by the per-listing
deadline. A sweep preview and `doctor` do the same. A sweep apply looks again for each pane it
decides on, and probes it before taking that pane's locks, so hooks are not held up behind a slow
mux. A pane listing that failed during an apply is not asked again: every later pane of that
socket in the same run reads the same failure, so a mux that never answers costs one listing
deadline, not one per pane.

On macOS and Linux the process probe reads environments, never command-line arguments. On macOS it reads each of
this user's processes' environment with `KERN_PROCARGS2`; on Linux it reads `/proc/<pid>/environ`
for processes this user owns. The crate builds for macOS and Linux only. If it cannot read its own process's environment, the whole
listing counts as failed, so a permission problem never reads as every pane absent. A process
it lists and cannot read makes the listing incomplete: macOS hides the environment of its own
system binaries, such as `/bin/zsh` and `/bin/bash`, from `sysctl`, `KERN_PROCARGS2`
can refuse a running process, and Linux can refuse `/proc/<pid>/environ`. An incomplete listing
still shows a pane present by a process it read; it never shows a pane absent where it is the
only evidence. On macOS a listing is in practice always incomplete, so there it never shows the
panes of a mux server whose socket is gone absent; see
[accepted limitations](accepted-limitations.md). The `ps` listing used elsewhere cannot tell
which processes it did not read, and counts as complete. Process environments are never printed
or persisted.

Each `sweep --apply` makes up a fresh operation id, writes it into the absence probes and binding
ends it records, and reports it in `result.operation_id`. After a run that was interrupted, run
`sweep --apply` again: it counts an absence probe the interrupted run wrote as the first of the two
sightings, and ends the binding only if 60 seconds have passed since it. A binding directory that a
stopped removal left without its `binding.json` is not found; see
[What sweep leaves behind](accepted-limitations.md#what-sweep-leaves-behind).

Once a pane's current binding ended more than 30 days ago, `sweep --apply` removes the pane's
whole tree, but only after two new sightings of absence, taken by two runs at least 60 seconds
apart; sightings from before that binding ended do not count. A tree holding any file sweep does not recognise is kept. Each step appears as a `pane_retention` detail, with action
`first_absence`, `too_soon`, `clear_absence`, `present`, `unavailable`, `prune` or
`keep`; the preview says `keep` wherever apply would keep. Temporary files left by an interrupted
write, a review that an earlier plugin build had moved aside to `<review>.json.<session>.<ms>.clear`
while clearing it and never finished with, the lock `reviews/.<owner key>.lock` that every
review writer leaves beside the reviews, and the lock `.follower.lock` a turn follower leaves
in its binding's directory, do not hold a binding or pane tree back from retention; a lock-like
file of any other name or place does. Nothing reads a moved-aside review. Every removal sweep makes stays inside the state
root: a target reached through a symlinked directory below the root is kept, with a
`record_invalid` diagnostic. An absence
probe kept that way shows as action `keep` in its `absence` or `pane_retention` detail. Every
other removal a writer makes follows the same rule without a diagnostic: a new claim's removal of
the pane's absence probe, and a clear's removal of a review or activity record, keep the target
below a symlinked directory, and the claim or the clear is still written.

Binding history is every ended binding that is no longer its pane's current one. `sweep` selects
each one that ended more than 30 days ago. Where one realm holds more than 500, it also selects the
earliest-ended ones over 500, however recently they ended. Only `sweep --apply` removes anything.
A binding directory with a file `sweep` does not recognise is kept, and still counts toward the 500.
A binding whose records or end time `sweep` cannot read is neither counted nor removed.
