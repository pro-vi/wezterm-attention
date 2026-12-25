# ADR 0005: Application hold notes change finish presentation, not native turn ends

- **Status:** Accepted
- **Date:** 2026-10-04
- **Amended:** 2026-10-04 — a child waiting on a permission prompt overrides the held presentation
- **Amended:** 2026-10-05 — no check runs while a child waits on a permission prompt; the default held indicator is `⏾`
- **Amended:** 2026-10-08 — no explicit clear command, since nothing called it; any newer activity, such as the next prompt's, ends a hold
- **Amended:** 2026-10-14 — each program is stopped 500 ms early for every eligible program after it, and its input names that moment
- **Amended:** 2026-10-16 — a registration may declare the time its program needs, which is both that program's limit and what earlier programs leave for it
- **Amended:** 2026-10-16 — the shared deadline is 2500 ms, up from 2000 ms
- **Amended:** 2026-10-20 — the shared deadline is 5000 ms, up from 2500 ms
- **Amended:** 2026-10-20 — `--check-budget-ms` sets the shared deadline for its hook line; 5000 ms without it
- **Amended:** 2026-11-01 — the default held indicator is U+F186, Font Awesome's crescent moon
- **Amended:** 2026-11-24 — a quiet check also runs as a lead turn starts, and its note marks the turn's `thinking`
- **Amended:** 2026-11-25 — a stop the user is called to see stays under an application's turn until they have looked
- **Amended:** 2026-11-25 — a check may also be registered in `checks.json` in the state root, which changes no hook line
- **Amended:** 2026-12-24 — a program that has already finished when Attention sees its deadline passed keeps its result

## Context

A lead Claude `Stop` can carry a non-empty `background_tasks` array. Attention records its `response_finished` observation and `stop` activity. An application can determine from the final message that the agent is waiting on its own work and request that this Stop not receive finish presentation.

The existing `HookDelivery` is built after requested persistence is confirmed. It cannot supply the decision before activity persistence. Attention must retain control of verified identity, native event meaning, ordering and writes while accepting an application-owned interpretation of the message.

Source contact was against `1233695f0a6732e60ba09f8827b97f6c944b57d8`. The implementation is verified with disposable subprocess, record and production Lua tests; live activation is separate.

## Decision

Add repeatable named `--hold-check NAME=/absolute/executable` registrations to `attention hooks event`. Only a lead Claude Stop with a non-empty native task array and available reply, and with no counted child waiting on a permission prompt, runs them. Array presence is independent of the stricter task-id reduction used for child reconciliation. The program's classifier uses the reply only; array presence is only an eligibility gate. Forward the native background_tasks array unchanged to the program's stdin for application-owned logging/evaluation; Attention does not persist it. No transcript is read.

Give each program a separate `HoldCheckInput`: checked scope, native lead Stop facts, original observation order, available reply and unchanged native task array, marked `phase=before_turn_end`, with the program's own `deadline_mono_ns`. It carries no persistence claim. Run outside writer locks, then revalidate the original claim, host, current provider binding, ordering and clear fences before applying the original event. Never follow a replacement occupant.

Accept empty stdout as no note. Accept one strict `{"hold": true, "answer": "waiting_on_own_work"}` object with an optional terminal newline as a hold; JSON whitespace between tokens is accepted; the answer is a bounded application token, not an Attention classifier enum. Attention attaches at most one note under the configured program name. Unknown fields, duplicate keys, multiple objects, incomplete I/O, nonzero exit and timeout attach no note. Raw program output and message text enter no Attention record or diagnostic.

Run programs in declaration order, with a shared monotonic transport deadline covering launch, stdin, stdout EOF and direct-child exit. Each program is stopped early enough to leave every eligible program after it the time that program declares (`NAME:100ms=…`), or 500 ms for one that declares none, so a slow program cannot spend a later one's time, and its input names that moment as `deadline_mono_ns`, on the clock of `observed_mono_ns`. A program that declares a time is also stopped once it has had that long. The hook line sets the deadline with `--check-budget-ms`, 5000 ms without it; the line that registers an application is where its needs are known. The deadline was 2000 ms until 2026-10-16, when a hold check registered ahead of an undeclared quiet check, and so allowed 1500 ms, ran out of time in 31 of 124 runs (jev's count, 11:27 to 16:01 PDT); at 2500 ms a turn end whose chain runs to the deadline is recorded up to 500 ms later than before. It was 2500 ms until 2026-10-20, when the same hold check, which sends one HTTPS request, failed in 7 of the 140 runs that reached the network that day (jev's count, UTC), in the lookup, the connect or the request, over a link that was losing packets. TCP resends a lost packet after about 1 s, half of the roughly 2 s that check had. Of 24 requests to the same host timed that day, each on a fresh connection, 6 took over 2 s and 4 of those finished within 5 s. At 5000 ms a turn end whose chain runs to the deadline is recorded up to 2500 ms later than at 2500 ms. 500 ms is about 2.7 times the longest retained run of the one quiet check registered on 2026-10-12 (185 ms over 483 runs); a quiet check stopped or skipped after a hold check in live use would show it is too short. Counting 500 ms for every program took 500 ms from the hold check ahead of a quiet check whose median run bootstrap measured at 11 ms (p90 39 ms over 1,327 runs, 2026-10-16), so a program whose time is known declares it. A line that declares a time and cannot give its first program that time, or any time when it declares none, is a usage error; a line that declares none keeps its earlier behavior. Applications fit their internal deadlines inside their own `deadline_mono_ns`; the outer allowance includes process overhead. A later failure cannot cancel an earlier successful hold. Record every configured program's name, invoked path, stage, elapsed time, observed exit code and validated note, including programs not dispatched. No retry queue is added.

Retain native `type=stop` and `kind=response_finished`. Accepted notes become activity `hold_notes`; the corresponding lifecycle observation carries an Attention-written `turn_end` with applicability (`recorded`, `superseded` or `unconfirmed`; unconfirmed has no held claim), held state and execution audit. Confirm native effects before publishing recorded lifecycle metadata. Preserve child reconciliation and exclude the Attention-owned annotation from native replay equality. Native observations displaced by newer activity or clear carry no sound-eligible recorded decision.

Derive held GUI presentation from validated activity notes: raw `activity_type=stop`, effective thinking priority/color, fixed `indicators.held` (default U+F186, a crescent moon, which is no thinking frame, and which the Nerd Font symbols that WezTerm bundles draw from `20230320-124340-559cb7b0` on), and `turn_end_held=true`. Use the same held indicator in published tab text. Automatic acknowledgement refuses held activity even under custom auto-clear settings. Review and multi-pane priority continue to apply. A later applicable unheld Stop restores the ordinary finished mark, and any newer activity, such as the next prompt's, replaces a held one. There is no automatic hold-release timer and no explicit clear command.

A hold assumes the lead's own work will wake it. A child with `status=waiting` in the binding's `children.json` is blocked on a permission prompt and cannot finish without the user, yet Claude Code lists it as `running` in `background_tasks` (observed 2026-10-04 with Claude Code 2.1.289), so the hold check cannot see it. The held Stop also replaces the `notify` the child published. While the child set holds a waiting child, the reader therefore shows any lead `stop`, held or not, as `notify`, with its indicator, color and priority, and `turn_end_held` is false. Focusing the pane acknowledges nothing, because the plugin acknowledges only a shown type equal to the stored one; the writer also refuses held activity. When the wait ends, the stop shows as stored again.

The writer runs no check while the child set already holds a waiting child that the Stop keeps counted (one its `background_tasks` lists, as Claude Code lists a child blocked on a prompt as running, or one with an event after the Stop; every waiting child when the array's task ids cannot be read): each configured program is recorded `not_dispatched` with reason `child_waiting`, no note is attached, and the turn end is recorded unheld, so a sound reader treats it as finished. `--strict` does not count that as a failure.

Expose the exact stored `turn_end` through lifecycle inspection/view and post-persistence delivery. Annotate existing lead turn ends across providers, while hold checks run only for the eligible Claude Stop. A sound reader distinguishes recorded unheld without a quiet note from recorded held, quiet and superseded, and deduplicates by full source scope and stored observation ID. Badge IDs and glyphs do not identify turn-end receipts. Application sound policy and playback remain outside Attention.

Reserve bounded execution metadata before running programs. Preserve the native 2048-byte allowance, add a 16384-byte annotation allowance, and keep snapshot/pool bounds. The specified nested note grammar requires depth 9. Update Rust, Lua and Python validators together; never truncate native fields or drop native evidence to fit optional audit.


Amendment, 2026-10-05: add `--quiet-check` for lead Claude and Codex Stops.
Applications prove completion provenance from a frozen lifecycle view and a
prospective native observation; Attention does not interpret controller
records. Accept an exclusive `quiet=true` note through the existing runner,
audit and activity-note map. Derive a distinct `↪` presentation and quiet
sound policy from that note, without adding pane ownership or a duplicate
stored quiet flag. Human attention in another pane outranks quiet completion.

A quiet decision requires the same lifecycle snapshot at commit. Recheck
child permission state for both note kinds under the final locks. Changed or
unreadable evidence removes the note with `evidence_changed`. Native replay
retains its original decision and cannot overwrite later activity. The
existing hold-only executable contract remains in use; each registration
accepts only its own note kind and both share the same transport budget, each
within its own deadline.

Amendment, 2026-11-24: run quiet checks as a lead Claude or Codex turn starts,
too, so a bar can show a turn an application sent as such while it works,
not only when it ends; the application that sent the turn can prove that when
the turn starts. A second phase, `before_thinking`, runs the quiet checks
registered on a lead `UserPromptSubmit` or `PreToolUse` line before Attention
writes a new `thinking` activity: at every lead prompt, and at a tool call
whose pane does not show `thinking`, which covers a turn that starts without a
prompt. It runs once more at the first lead tool call after a prompt, whose
answer replaces the prompt's note: as of Claude Code 2.1.331 the prompt's row
is not yet in the session's transcript when the prompt's hook runs, and is
there at that call, so an application that tells a person's prompt from
another source by that row can answer only then. Any later tool call on a
shown `thinking` runs no check and keeps the stored note, so the hook cost is
one check per turn on the tool-call line, more when tool calls start at the
same moment as the first, and a read of the lifecycle on each later call to
find it is not the first. The input adds
the prompt's text at a prompt, because an application proves its own prompt
by what it wrote into it. The note keeps its
grammar and lands on the `thinking` activity's `hold_notes` after the same
snapshot recheck. A binding with no lifecycle file yet is no history rather
than unreadable history, since a session's first prompt is its first
observation. Rejected: a declaration on the launch that its turns are an
agent's unless a person submits the prompt, which would keep state on the
launch and still need the prompt check to say which prompts are the person's.

Amendment, 2026-11-25: a stop the user is called to see, one that no hold
note holds and no quiet note marks, stays on its pane through a turn a quiet
check proved an application's, until the user has looked. Before, the next
activity replaced it, so when a turn an application sent started in a pane
whose finished turn nobody had looked at, that turn's working mark and then
its quiet end took the pane, and the finished turn was never shown. The
writer copies such a stop of the same source, while it is still shown, into
the next activity record as `unseen_stop` when that record carries a quiet
note: its event id, source and times, and its frame and label when it has
them. Each later activity with a quiet note carries the copy on until the
user acknowledges it or the activity it sits under, or a clear covers it.
The view shows it as the pane's activity while the activity it sits under
does not outrank a stop, and the plugin acknowledges it by its own event id.
The `thinking` of a prompt the checks were asked about and did not claim
carries it too, because as of Claude Code 2.1.331 a check can tell where a Claude
prompt came from only at the turn's first tool call; that call, left
unclaimed too, removes it. Any other activity drops it, because a turn that
is not an application's is the user moving on, and a pane this GUI never
acknowledges, such as one read from another machine, would otherwise keep it
for good. A held stop is not copied, because the agent's work goes on and
the turn's result comes with a later stop; neither is another publisher's
stop, which only its own clear withdraws, nor a stop with a time limit,
which the copy would outlive. Rejected: memory in the plugin or in a
consumer's bar, which a configuration reload loses, another GUI never sees,
and which no acknowledgement under the writer's locks can clear; and a
record file of its own, which an older reader would ignore but which every
activity writer would have to keep in step with the activity. An older
reader rejects an activity that carries the copy.

Amendment, 2026-11-25: a check may also be registered in `checks.json` in
the state root, for one provider's hook event, and `hooks event` runs it after
the checks of its kind that the hook line names. A check's registration no
longer has to sit on the line, because a provider may tie its approval to the
hook it approved. Codex (as of 0.171.0, read in its source) runs a hook only
while the profile holds an approval of a hash of its event, matcher and
handler, the command included, and a running session rebuilds its hooks against the approvals it
already loaded, so a check added to a line needs a new approval in every
Codex profile, and a session that was running can drop the line without a
word. On 2026-11-25 one of two Codex sessions running while a check was added
to its prompt and tool-call lines recorded no prompt and no tool call for its
next two turns, the second after the lines were put back (wezpup's
observation; wezpup is the application whose check it was). With the file, an
installer adds, changes or removes a check, and no line changes.
`attention checks add` and `attention checks remove` change one entry under
a lock in the state root; the file carries no owner, so both refuse a
different check under the same name for the same provider and event. The file
holds checks only, of both kinds, with what a flag carries: name, declared
time, executable. It sets no environment; a check receives the hook's, as a
line's check does. It lives in the state root, so whatever isolates the state
root, such as a test's `WEZTERM_ATTENTION_DIR`, isolates its checks too. The
whole file is ignored when it cannot be read, is not this user's, is writable
by group or others, has a later schema, or holds an entry this build would
refuse, a row it does not register included; an event's checks from it are
left out when the line would be refused with them on it, by a name the line
gives, times its budget cannot give, or more checks than the turn-end audit
holds. Either way the event is recorded without them and the hook prints a
diagnostic, which leaves the exit code alone as every diagnostic does.
`doctor` lists the file's checks and says whether the file is valid; whether
an event's checks fit beside its line shows only in that hook's diagnostic.
Rejected: the same file for
every option of `hooks event`, consumers and budget included, which nothing
needs yet and which the file's `schema` leaves room for; a flag on the line
that names the file, which would change every line once more; and keeping
checks on the line only, which pays the approval on every change.

Amendment, 2026-12-24: a deadline stops a program that is still running, or
whose stdout is still open, when Attention sees that the deadline has passed. It
no longer discards the result of one that has finished by then. Attention can be
held up itself: on 2026-12-24, on an overloaded machine, a hold check logged its
answer and its exit 0.7 s after the Stop, and Attention recorded it as
`timed_out` after 7.45 s against a limit of 4.4 s, so the held turn end showed a
check mark (jev's log and the stored audit). A program that overran its deadline
but ended before Attention looked is taken too, because Attention does not know
when it ended. `elapsed_ms` can then exceed what the program was allowed.
## Rationale

A pre-write application check keeps message judgment with the application while Attention owns native facts and final state. Post-write consumers are too late. Keeping the preceding activity can keep an earlier checkmark. An internal question-matching heuristic duplicates application policy and gives Attention responsibility for message interpretation.

Lifecycle metadata places the hold and applicability decision on the recorded native observation itself. It avoids treating a standing badge as a per-turn log, joining separate records by timestamps, or sounding a delayed Stop that a newer prompt superseded.

## Consequences and revisit

Check failure leaves ordinary Stop behavior available; it cannot override a newer native fence. A child permission request committed during a check invalidates its note under the final writer locks. A mistaken hold can remain if no later event arrives, so this decision does not promise that every held agent wakes or that a needed call cannot be lost. Polling can miss bounded retained observations. Native persistence can succeed while lifecycle persistence fails; no sound receipt is invented in that case.

The current strict readers reject these annotations. New readers accept existing unannotated state, but annotated state requires matching writers/readers and drained old hook invocations before activation. Amend the current schema in place; add no parallel implementation or state deletion. Downgrading annotated state to old readers requires separate review. Installation and live hook/sound registration are a later action.

Revisit if transport overhead regularly exhausts the outer allowance, native task/wake behavior changes, scheduled wakes receive evidence and become in scope, a sound reader requires durable delivery beyond retained lifecycle history, or mixed-version activation cannot preserve existing state.

## References

- `src/main.rs`: `run_hooks_event`.
- `src/providers.rs`: `parse_provider_event`, `listed_task_ids`, `reply_content`, `parse_run_observation`.
- `src/lifecycle.rs`: `resolve_launch`, `apply_activity`, `plan_activity`, `append_observation`, `apply_observed_outputs`.
- `src/consumer.rs`: `HookDelivery`, `delivery_bytes`, `dispatch`.
- `src/observations.rs`: `LifecycleObservation`, `storage_key_parts`, `same_event`.
- [Consumer guide](../consumer-guide.md): turn-end kinds and transient delivery.
- [Record contract](../record-contract.md): ordering, child presence and trust boundary.
- [ADR 0002](0002-subagent-counted-until-it-ends.md): child reconciliation remains independent.
- [ADR 0004](0004-own-claim-admits-lifecycle-and-delivery.md): existing claim and delivery admission remain required.
