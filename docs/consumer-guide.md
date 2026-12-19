# Consuming Attention facts

Attention observes native agent callbacks. It does not control the provider, answer questions, or decide how another application should display them. Rust writes validated records; WezTerm's normal poll reads them; consumers copy the cached view.

This document describes the lifecycle implementation. It does not claim live hook registration. See [contact evidence and held paths](reviews/lifecycle-contact-results.md) before relying on a provider callback being active on a machine.

## Read one pane

```lua
local view = attention.get_attention_view(pane)
```

The getter performs no file reads, process launches, clock reads, or relation rebuilding. Nested tables are detached: changing the return value does not change Attention's cache. Read it after Attention's poll on your own refresh cadence; a new lifecycle fact need not change the badge's event ID or trigger a bundled redraw.

Use the full pane object. A server pane ID alone is not globally unique across mux realms.

| Fields | Meaning |
|---|---|
| `type` | Existing display winner after activity/review priority |
| `frame` | The frame of the pane's activity, which `get_attention` returns second: the one its writer stored, as `attention mark --frame` does, or, for a `thinking` pane whose writer stored none, one from the clock, a new one each second. `nil` when the pane shows another state than the activity's own: a review that outranks it, a hold, or a waiting child's `notify` |
| `activity_type`, `event_id`, `source` | Eligible lead activity, independently of review. While the pane shows a stop the user has not seen under later activity (`unseen_stop` in the [record contract](record-contract.md#precedence-and-the-plugins-writes)), they are that stop's |
| `label` | The shown activity's label, such as the Codex error code on an errored turn's `notify`; `nil` when the activity has none, or when the pane shows another state than the activity's own: a review that outranks it, a hold, or a waiting child's `notify` |
| `turn_end_held`, `turn_end_quiet` | Whether the shown turn end is held by a [hold check](#pre-write-hold-checks), or carries a quiet note; both false when neither applies |
| `thinking_quiet` | Whether the pane shows a lead's `thinking` whose turn a [quiet check](#pre-write-hold-checks) proved an application's when it started; false on a held turn end and when a review outranks the thinking. Attention 1.15.1 and earlier never set it |
| `review` | Owner-scoped review presence |
| `muted` | Whether the user muted the pane with the mute key (`Alt+M`). It changes no other field: `type` and the rest still say what the pane's agent is doing, and the tab bar decides what a muted pane shows |
| `subagents`, `subagents_uncertain` | How many of the pane's sub-agents are running, and whether that count could not be read; `subagents` is 0 when it could not |
| `provider`, `binding_id`, `binding_phase` | Validated provider binding; a quiet binding can still identify its provider |
| `provider_session_id`, `transcript_path` | The binding's provider session id and session file ([what that is](#discover-bindings-for-an-existing-socket)), also after the binding ended; nil when the plugin has no binding record for the pane |
| `config_dir` | The profile folder the binding's agent ran under, from its `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `PI_CODING_AGENT_DIR`; `""` when it ran under none, so under its default profile. It names the account where the session file cannot: Codex accounts can share one sessions folder, and a session resumed under another account keeps writing the file it began in. Also after the binding ended; nil when the plugin has no binding record for the pane. Attention 1.20.0 and earlier omit it |
| `address`, `launch_id`, `marker_id` | Full realm/incarnation/pane address, launch, and the scalar pane id `pane_marker_id` returns; for a pane read from another machine through `remote_domains`, the pane id there |
| `pane_presence`, `reader_confidence`, `binding_health` | Read assessment; preserve uncertainty instead of treating it as absence |
| `lifecycle` | Optional bounded observations, derived request evidence and the lead's latest prompt |

Nil remains nil and false remains false. Internal records, cache keys, formatter state, deadlines, and root diagnostics are private. The scalar `get_attention` returns `type` and `frame` alone; read the other fields from the view.

The view's `binding_health` comes from the plugin's own read of the pane's records, not from the rule `bindings` and `inspect` share, and it can differ from theirs for the same binding. It never says `conflicted`, since the plugin does not look for the session at other pane addresses. Any diagnostic from its read, an unreadable review file included, makes it `invalid`, or `future_schema` when one of them is.

Controller ownership and permissions belong to consumers. Key application-owned policy by the full address, launch and binding identity from `get_attention_view` or `PaneFacts`; use `on_view_change` to refresh custom presentation. Attention records and views contain no controller-ownership flag, and the bundled renderer does not filter activity by controller ownership.

## Lifecycle availability

| `lifecycle.availability` | Interpretation |
|---|---|
| `available` | A current lifecycle file of the selected scope was read and validated |
| `cached` | An unavailable read reused the same scoped, previously validated file |
| `absent` | Neither lifecycle file exists at the selected scope, or the pane is read from another machine, whose lifecycle files the plugin does not fetch |
| `unavailable` | The read failed and there is no matching usable cache |
| `invalid` | A successful read returned malformed or contradictory data |
| `unsupported` | The record declares a future schema |

Missing, invalid, unsupported, and unavailable data are not an empty pending-request list. A successfully read invalid/future file never falls back to older cached facts. Optional lifecycle failure does not invalidate an otherwise valid activity badge. The next hook that adds an observation moves an invalid file aside and starts a new one, whose retention floors sit just below that observation: what the old file held then reads as evicted.

The facet contains `snapshot_id`, a flat `observations` array, `requests`, `latest_prompt` when a lead prompt is known, `retention_floors`, at most eight diagnostics, and an exact `badge_acknowledgement` when one matches the stored activity. Its observations are the lead's that the pools of `lifecycle.json` still hold and the children's that the pools of `children-lifecycle.json` still hold, not the binding's whole history. Each observation names its pool: `requests` or `general` for a lead observation from `lifecycle.json`, `child_requests` or `child_general` for one from `children-lifecycle.json`.

`retention_floors` has one key per file and pool: `lead_requests` and `lead_general` for `lifecycle.json`, `child_requests` and `child_general` for the children's file. A key is present once that file's pool has evicted evidence, and no key covers both files: check both keys of a pool to ask whether either file evicted some of it. In a `lifecycle.json` that still holds children's observations from before children had their own file, a lead floor may mark the eviction of children's observations, whether it was set before that change or by a later lead observation. `snapshot_id` identifies `lifecycle.json` only: a change to the children's file keeps it, so it is not a revision of the whole facet.

The facet's evidence is built from both lifecycle files, and `lifecycle.json` decides first. While it is `unavailable`, `invalid` or `unsupported`, `availability` says so and no children's evidence is shown. Otherwise `availability` is its status, and a children's file that cannot be used is left out and reported in the diagnostics. Without a `lifecycle.json`, the children's file's status is the facet's, so a binding whose only lifecycle evidence is its children's is `available`. The plugin shows a file it could not read again as the copy it read last, with a diagnostic, which makes `availability` `cached` when that file is `lifecycle.json`; `attention inspect` reads once and has no such copy.

## Which observations end a turn

No one kind marks the end of a turn. Read it per provider, from observations whose `actor.kind` is `lead`; a sub-agent's observations do not end the lead's turn.

| Provider | Kind | Native event |
|---|---|---|
| Claude | `response_finished` | `Stop` |
| Claude | `attempt_outcome` | `StopFailure`, which Claude Code 2.1.284 sends instead of `Stop` when an API error ended the turn |
| Claude | `user_interrupt` | none: `session_status`, from the status file Claude Code 2.1.300 keeps for its process, when the user stopped the turn with Esc; no hook consumer runs for it (see [accepted limitations](accepted-limitations.md#a-claude-turn-stopped-with-esc-is-recorded-only-from-its-status-file)) |
| Codex | `response_finished` | `Stop` |
| Codex | `user_interrupt` | `Interrupt`; Codex (source at commit `985cf47a4`) runs no `Stop` after one |
| Codex | `attempt_outcome` | none: `task_complete` from the session rollout, with `error_code`; no hook consumer runs for it (see [accepted limitations](accepted-limitations.md#a-codex-turn-that-ends-on-a-model-error-is-recorded-only-from-its-rollout)) |
| Pi | `run_settled` | `agent_settled`, which Pi 0.85.1 sends once no automatic retry, compaction or queued message will continue the run |
| Agy | `response_finished` | `Stop` (as of `agy` 1.5.16) when `fullyIdle` is not false and `terminationReason` is `NO_TOOL_CALL`, `TERMINAL_STEP_TYPE` or `INJECTED_RESPONSE`, or, as of `agy` 1.6.0, `TERMINAL_CUSTOM_HOOK` when the transcript's last step is not an `ERROR_MESSAGE` (carrying `execution_num` when the callback supplies `executionNum`) |
| Agy | `attempt_outcome` | `Stop` (as of `agy` 1.5.16) when `fullyIdle` is not false and `terminationReason` is `ERROR`, `MAX_INVOCATIONS`, `MAX_FORCED_INVOCATIONS` or `MAX_TOKEN_BUDGET_EXCEEDED`, or `TERMINAL_CUSTOM_HOOK` when the transcript's last step is an `ERROR_MESSAGE`, with `error_code` set to that reason |
| Agy | `user_interrupt` | `Stop` (as of `agy` 1.5.16) when `fullyIdle` is not false and `terminationReason` is `USER_CANCELED`, or `agy_status`, from `agy` 1.5.16's local status databases when the user stopped the turn with Esc or, as of `agy` 1.5.25, refused a command at its permission prompt (no hook consumer runs for `agy_status`; see [accepted limitations](accepted-limitations.md#an-agy-turn-stopped-with-esc-is-recorded-only-from-its-status-databases)) |

Pi's `attempt_outcome` is not a turn end. It comes from a `message_end` whose assistant message errored or was aborted. Pi still sends `agent_settled` when the run ends, and after an error it can retry first; the turn ends at that `run_settled`. The four `attempt_outcome` producers differ in `source_event`: `StopFailure`, `task_complete`, `message_end` or Agy's `Stop` (which carries `error_code` and `observation_kind: "attempt_outcome"` on `HookDelivery`).

A `Stop` hook can block the stop, and the agent then keeps working in the same turn without a new prompt; its next `response_finished` carries `stop_hook_active: true`. Take the latest turn-end observation, not the first.

A lead Claude `prompt_submitted`, `response_finished` and `attempt_outcome` carry `correlation.turn_id`, which is Claude Code's `prompt_id`; Claude's other observations, and a sub-agent's, carry none. As of Claude Code 2.1.310 a prompt typed while a turn runs and every `Stop` of that turn, a blocked one's included, carry that turn's id. As of the same version, a typed prompt, a background task's result, a message from another session and a `/loop` wakeup each start a turn with a new id, and the prompt after an Esc gets a new one too. To pair a turn end with its prompts, take the prompts before it whose `turn_id` equals the end's: a hook consumer receives each prompt with its `turn_id`, while the pools and `inspect` hold only the turn's first; `latest_prompt` names the lead's latest prompt but carries no `turn_id`, so take that from the prompt's hook delivery. Two ends pair by order only: one whose id no prompt carries, which answers a prompt typed while the previous turn's `Stop` hooks ran (as of the same version that prompt carries the previous turn's id, and when no `Stop` hook blocks, Claude Code answers it in a turn with a new one), and a turn the user stopped with Esc, which has no `correlation`.

Some turns end with no observation. As of Claude Code 2.1.300 a turn the user stops with Esc runs no hook; its end has no observation unless its prompt hook proved its host, where the turn follower records it from the status file Claude Code keeps for its process (see [accepted limitations](accepted-limitations.md#a-claude-turn-stopped-with-esc-is-recorded-only-from-its-status-file)). As of Codex 0.162.0 a turn that ends on a model error runs neither `Stop` nor `Interrupt`; its end has no observation unless a turn follower read it (see [accepted limitations](accepted-limitations.md#a-codex-turn-that-ends-on-a-model-error-is-recorded-only-from-its-rollout)). As of `agy` 1.5.16 a turn the user stops with Esc (or `SIGINT` in print mode), and as of `agy` 1.5.25 one whose command the user refuses at its permission prompt, runs no `Stop` hook; its end has no observation unless its prompt hook proved its host on macOS, where the turn follower records it from `agy`'s local status databases (see [accepted limitations](accepted-limitations.md#an-agy-turn-stopped-with-esc-is-recorded-only-from-its-status-databases)). Attention cannot tell such a turn from one still running. The later of the newest lead observation's `written_at_unix_ns` and `latest_prompt.written_at_unix_ns` is the last time Attention recorded the lead, with the limits [Storage and retention](#storage-and-retention) gives. A consumer that must act on a turn that never recorded its end decides from that time and its own look at the pane.

## Requests are evidence, not a pending-state service

`requests` groups only supported exact native identities under the same binding and actor. Tool names, question modes and supplied turn scopes must match. Elicitation IDs also require their native `mcp_server_name` namespace. Two servers or sibling children cannot merge merely because they supplied the same ID. Local observation UUIDs are not native tool IDs.

Each group exposes request, result, selection and denial observation IDs, with narrowly named relations: `tool_result_observed`, `automatic_denial_observed`, or `elicitation_action_selected`. ID-less observations stay separate. Result-before-request arrival can still match; receipt order is not native causal order.

Question groups additionally expose:

- `question_mode="blocking"`: Claude `AskUserQuestion`, Codex `request_user_input`, or Agy `ask_question`. A matched result means the tool returned, not necessarily that a human answered.
- `question_mode="nonblocking"`: Codex `request_user_input_async`. Its admitted successful PostToolUse means the provider accepted the question for publication. `publication_observation_ids` records that event separately from blocking tool-return relations.

Every question group carries `answer_observation_ids`, the prompts that answered its call (below), empty when nothing did; only a nonblocking question can be answered this way. A blocking question's answer is its own tool result, which the group lists in `result_observation_ids` along with any result that failed, was interrupted or names no call; for the lead, [`observe`](#wait-on-one-bindings-events) reports the rest as `answer` events. A publication can stand alone when PreToolUse is missing, delayed, evicted, or lacks correlation. Preflight alone is only an attempt. A call may contain several questions; publication IDs are not an unanswered-question count. Codex's free-form async message tool and Pi addon names are not automatically questions.

The verified Codex 0.154.0 hook receipt is a JSON string containing `{"accepted":true}`. Attention validates that receipt and discards the output. Stop, focus, ordinary input, and elapsed time do not turn publication into answered.

How an answer arrives depends on the Codex version. Codex 0.154.0 supplied no original call ID to the native submission hook. Codex 0.162.0 submits each answered question as its own prompt: a `<send_user_message_question_reply>` wrapper whose `questionItemId` is `["request_user_input_async", <call ID>, <question index>]`, after IDE context when there is any. For a lead Codex prompt that is that wrapper, Attention keeps the call ID and question index, never the text, in [the binding's prompt record](#storage-and-retention), and every question group whose `correlation.tool_call_id` equals that call ID lists the prompt's observation ID in `answer_observation_ids`, whatever turn the answer came in. That holds for an answer typed while the turn runs too, although the pools never hold that prompt: Codex gives every prompt of a turn the turn's `turn_id`, and the general pool keeps one prompt per `turn_id`. So an answer's observation ID can name a prompt that no pool shows. A question keeps its first answer; the same answer delivered again adds nothing. A `questionItemId` that holds only the call ID, as older Codex desktop builds send, answers nothing.

An answer ID in `answer_observation_ids` says a person submitted an answer to that call. It does not say no question is waiting: a call with several questions can be partly answered, and Attention does not record how many a call asked. A typed prompt that is a copy of the wrapper is read the same way. Attention does not parse quoted titles, terminal headings, or conversation order to guess an answer.

A question that no prompt answered may still have been passed over. The facet's `latest_prompt` names the lead's latest prompt, whether or not a pool holds it; like an answer, it can be a prompt typed while a Claude Code or Codex turn ran, which no pool shows. A publication ordered before it, by `observed_mono_ns` and then observation ID, was followed by a later prompt. In Codex 0.162.0's terminal UI, a typed prompt removes queued questions from the screen without answering them, so followed is not answered; `examples/follow-up.lua` treats an answered or followed question as needing no follow-up. The skip key and the end of the turn remove them from the screen too, and nothing records a skip, so a question that still waits here may no longer be on screen.

`badge_acknowledgement` identifies one activity event and target that was dismissed. It does not mark every request seen, read, answered, or resolved. Facts remain available after badge acknowledgement, activity clear/expiry, and lead Stop. It also gives `written_at_unix_ns`, the UTC time the acknowledgement was written, which can trail the user's look by a poll, a retried attempt, or for a pane on another machine the command's round trip. An acknowledgement an earlier version wrote has none, and the field is left out.

## Choose presentation independently

The runnable [consumer example](../examples/follow-up.lua) chooses a symbolic appearance:

- `follow_up`: an available nonblocking publication that no prompt answered, published after the latest prompt, has not been dismissed by this consumer.
- `base`: no retained publication calls for a new appearance under this policy; this is not a verified all-clear.
- `unknown`: missing/uncertain data, an inactive binding, or lost evidence prevents that decision.

```lua
local consumer = dofile("/your/checkout/examples/follow-up.lua").new()
local appearance = consumer.appearance(attention.get_attention_view(pane))
-- Your UI maps appearance to its own color or notification.
-- When the user dismisses what this consumer displayed:
consumer.dismiss()
```

One consumer from `new()` follows one pane scope: a view from another address, launch or binding resets it. For more than one pane, use `for_windows()`, which keeps one consumer per window and scope; pass its `on_view_change` to `apply_to_config` and read `appearance(window_id, scope)`.

Dismissal uses only the last displayed publication IDs in the full address/launch/binding scope. A Q2 that arrives later is not dismissed by a click rendered for Q1. No shared record, acknowledgement, or other consumer is changed. This is bounded private memory, not durable cross-GUI acknowledgement. Binding changes reset the scope; ended bindings do not retain a visible follow-up tint.

You can choose a different policy for approval, review, or outcome facts. Keep activity, review and child count independent; do not reuse `type` as if it were all three. Rank panes using your own purpose, but retain read confidence and full identity with the selected result.

## A marker records an event, not a session

Attention writes a pane's activity when a provider callback arrives: a prompt submitted, a tool about to run, a turn stopped, a notification raised. The one other writer is a turn follower reading a provider's own file, such as an Agy lead's step waiting at a command permission prompt. Nothing writes one because an agent is running. `SessionStart` for Claude, Codex and Agy, and `session_start` for Pi, write a binding record and no activity at all.

So a pane can run an agent and have no activity record: its turn ended and prompt return cleared the watermark, the human looked at the tab and acknowledged it, the record aged past its TTL, or the agent has produced nothing since it started. The absence of a marker means "no standing event here". It never means "no agent here", and a consumer that reads it as an inventory will undercount.

Bindings answer a different question and are the closest thing here to a session list, but they are not a process list either. A session whose provider hooks were registered after it started never sent `SessionStart`, so it has no binding and Attention holds no record of it whatsoever. One consumer measured this on 2026-09-19 across 42 live panes: process inspection found 27 panes running an agent, marker files 17, bindings 14. No pane had a marker that process inspection missed, and the provider never disagreed where both could see it.

A consumer that needs to know which panes are running an agent must inspect processes itself, and can use Attention to say what those agents are doing. Attention reports what was announced to it; it cannot report what was not.

## Storage and retention

A binding keeps the lead's observations in `lifecycle.json` and its children's in `children-lifecycle.json`, each with separate request/general pools. Each pool has at most 64 observations, 122,880 compact UTF-8 bytes, and its own monotonic retention floor. One observation's native fields are at most 2,048 bytes, and the whole observation, with the `turn_end` that Attention adds to a turn end, at most 18,432 bytes; each raw file is capped at 262,144 bytes and nine container levels.

Children's traffic cannot evict the lead's evidence, however much there is: the lead's observations leave only when later lead observations displace them. That is isolation, not freshness. The newest lead observation shown can still be older than the lead's last hook, because the writer refuses, for example, an observation that repeats one it holds, one at or below its pool's floor, one older than everything its full pool keeps, or one it cannot write before the lock times out. Children share their file's pools, so a busy child can evict another child's evidence.

A third file, `prompts.json`, keeps what the general pool can lose to generic tool traffic about the lead's prompts: the latest prompt, and for Codex up to 64 answers, oldest dropped first. It holds no prompt text. The facet's `latest_prompt` is the later of the record's and the newest lead prompt the pools still hold, so a binding from before the record existed, or a plugin newer than its command, still has one. A prompt record that cannot be used adds one diagnostic to the facet and nothing else; the facet's `availability` does not change.

Children's observations that a writer put in `lifecycle.json` before children had their own file stay there, and the file stays valid, until lead observations displace them. Readers leave them out of the facet with no diagnostic, so until then such a file shows fewer lead observations than its pool holds. An observation id is unique within its file; readers do not compare ids across the two files.

An observation that its own insertion would evict is reported `rejected`, not `confirmed`, and a pool already holding 64 observations at one timestamp refuses another at that timestamp. Generic tool traffic cannot evict request evidence. Request traffic can still evict older requests or their outcomes. Whole equal-timestamp groups are removed with that pool's floor in one atomic snapshot replacement. The pools themselves promise no replay, complete history, lifecycle TTL, or universal `pending_count`; [`attention observe`](#wait-on-one-bindings-events) builds a caller-held cursor over them that says, as a gap, when retention has taken what the cursor could not account for.

Activity, the two lifecycle files, the prompt record and the host record are separate files, not a multi-file transaction. A crash may leave newer activity with older facts, and a poll can read the lifecycle files and the prompt record at different moments. Failures report incomplete work; retries re-read actual records. Do not join files by timestamp or assume a shared snapshot ID.

The v2 records are the only format the plugin reads. 0.6 read one small JSON file per pane id at the top of the state directory, `<id>`, with an `<id>.ack` beside it, and untagged builds also wrote `<id>.agents` and `<id>.review`; nothing reads or collects those files now. Use matching current Attention writers and readers; intermediate development builds are not supported compatibility targets.

## Polling, rendering, and process queries

`renderer="manual"` gives your formatter ownership of rendering; it does not disable polling. Use `auto_poll=false` only when your integration calls `attention.poll(window, ...)` itself. Getters and formatters do not launch a CLI to refresh data. The plugin runs the `attention` command in six places: a poll of the focused window runs it once for each new `stop` or `notify` activity it acknowledges, and for a pane of a domain named in `remote_domains` schedules that run in a `call_after` callback, on that machine through the domain's `command`; a review-key press runs it once for each pane it flags or clears; a mute-key press runs it once for each pane it mutes or unmutes; the GUI runs `attention tab-source` to learn its own mux identity, until it has an answer or its retries run out; a poll that finds panes of a mux domain that have not published their identity runs `attention hooks publish --socket` in the background, with retries; and for a domain named in `remote_domains`, a poll starts a fetch through that domain's `command` at most every 3 seconds, which runs `attention tab-source` on that machine and reads its records there, and its republication runs `attention hooks publish` there ([Panes on another machine](mux-setup.md#panes-on-another-machine)).

`attention bindings --json` is the CLI boundary for validated binding identity and liveness assessment. It is not a lifecycle replay or full-facts API, and it does not return a ready-made resume command. Build provider argv from its provider (an open identifier under [ADR 0011](adr/0011-provider-is-an-open-identifier.md)) and session fields, and do not treat an uncertain record as proof of a live process. Queries (`bindings`, `tabs`, `inspect`, `observe`, `doctor`, `sweep`), `checks add`, `checks remove` and `hooks describe` return the JSON envelope by default on both terminals and pipes; `--json` remains accepted. Check both `status` and `complete`; `bindings` returns every matching row unless `--limit` caps them, and one that `--limit` truncated sets `complete=false` and also says so on stderr (`returned N of M; raise or drop --limit`) while stdout stays JSON. Exit codes are listed under [Exit codes and envelopes](#exit-codes-and-envelopes). On `bindings`, `complete` is about the rows: it is false when rows were dropped, when a state directory could not be read (a `state_permissions` diagnostic, "state directory could not be read", with a `path` context), and in `--socket` mode also on any diagnostic but `state_root_missing`: a probe that did not answer, a selected record or directory that could not be read, or a `binding_conflict`. Other diagnostics do not make a realm-wide answer incomplete. Every diagnostic is listed, however many there are. A record diagnostic carries a `path` relative to the state root, and a presence diagnostic carries `realm_id`, `incarnation_id` and `pane_id`. A `binding_conflict` diagnostic carries `provider`, `provider_session_id` and `addresses`, the pane addresses that hold that session. Every command reads the server behind a recorded incarnation by one rule, set out in the [record contract](record-contract.md#trust-boundary). A pane whose server is shown to have exited (its `gui-sock-<pid>` GUI process is gone, or no process carries the pane) reads `verified_absent`, with no diagnostic. A pane whose socket file no longer exists, with nothing to show the server gone, reads `unavailable` with a `socket_gone` diagnostic ("mux socket no longer exists"); one whose socket path now holds a different socket reads `unavailable` with `incarnation_changed`; one whose socket still carries the incarnation but fails its listing and refuses a connection reads `unavailable` with `socket_refused` ("mux socket refuses connections"). A refusal is not an exit: a live server whose accept queue is full, or which stopped accepting, refuses too. Neither is `probe_unavailable`: no probe failed. `bindings` gives one such diagnostic per pane, with `realm_id`, `incarnation_id` and `pane_id`; `inspect` answers such a scope with `scope_relation` `unavailable` and the same code in its `scope` facet, and `bindings --socket` on a path with no socket there fails with `socket_gone`. A pane listing that fails or times out on a socket that still carries the incarnation and does not refuse is `realm_unavailable`, with the listing's own message. The socket is read again after the look at the pane: when another server took it meanwhile, what the look found is not used, and the pane reads as it would had the change come first.

A realm-wide `bindings` applies `--realm` and `--provider` before it asks any socket, and asks the remaining sockets in parallel. A row outside the filter that shares a provider session with a returned row is still assessed, so a conflict across realms still shows. `result.timing_ms` says where the call's wall time went, in whole milliseconds: `pane_list` inside `wezterm cli list` (for a realm-wide call, the wall time of the parallel batch), `process_list` inside the process probe, `records` in finding and reading the records. It is on every `bindings` and `inspect` answer that carries a `result`; log it next to a slow call and the phase is named. An envelope printed for an error has an empty `result` object, so it has no timing.

Live Claude/Codex/Agy registration, shell setup, activation of any application that consumes these facts, and provider-paid contact remain separate operator work. Rich admission (lifecycle observations and consumer delivery) needs a claimed launch: a shell's claim the agent inherited, or on macOS the agent's own claim, which its process proves again under the writer's locks at every event. A terminal match alone admits nothing.

## Discover bindings for an existing socket

```sh
attention bindings --socket /absolute/path/to/mux.sock --json
attention bindings --socket /absolute/path/to/mux.sock --pane 3,7 --json
attention hooks publish --socket /absolute/path/to/mux.sock --json
```

Socket-selected discovery resolves the socket before enumerating its exact realm and incarnation, then checks the original path again after reading. Stable responses add `result.scope` with exactly `realm_id` and `incarnation_id`, including when `rows` is empty. Existing `rows`, `scanned`, `returned`, `truncated`, `--provider`, `--limit` and `--all` retain their meanings. `--socket` conflicts with `--realm`. The rows are that server's, but a rival binding of the same provider session is looked for across the whole store, as `inspect` does, so a row's `binding_health` reads the same in both; records outside the selected server that cannot be read are not reported. Both find those rivals through the session index described in the [record contract](record-contract.md#identity-and-paths), so their cost does not grow with the bindings of other sessions once the index is complete.

`--pane`, new after 1.18.0 and only with `--socket`, takes comma-separated pane IDs and reads the bindings of those panes of the server, walking no other pane's records. A whole-server read walks every pane the server has had, so its cost grows for as long as the server runs; once the session index is complete, a `--pane` read costs what the named panes hold. The rows are the ones the whole-server read returns for those panes, `binding_health` included, since a rival binding of the same session is still looked for in every other pane and server. A pane with no records answers no rows. `diagnostics`, and so `complete`, then cover the selected panes' rows only: a record in another pane that cannot be read is not reported, while a `binding_conflict` between a selected row and another pane still is. A symlink at `panes` or at a named pane's directory is reported and not followed, as the whole-server walk does. A pane ID is decimal with no leading zero, as in a pane address; anything else, or `--pane` without `--socket`, is a usage error.

Selected-record or directory failures, detected identity rotation, socket resolution or required mux/process probe failures, and a `binding_conflict` on a returned row make the answer incomplete; see [Exit codes and envelopes](#exit-codes-and-envelopes). Identity failure or rotation supplies no usable scope or rows. Empty bindings do not prove that no agents exist.

The socket query creates no state directories, takes no writer locks, and performs no publication, acknowledgement or maintenance. Its WezTerm pane query explicitly supplies `--no-auto-start`. Queries without `--socket` retain the existing response shape.

For publication, `hooks publish --socket <PATH>` takes an existing socket path and is the only selector. Publication without it retains pane publication and prompt-return behavior. `bindings --realm <ID>` and `sweep --realm <ID>` are a different option that takes a 64-character realm identifier, not a path.

Use `attention bindings --fields address,provider,current` to select top-level
row fields. Field selection does not change query
work, row limits, scope, diagnostics, completeness or exit codes. `address` stays a
whole object. Optional fields that were absent stay absent, so a selected row can
be `{}`. Without `--fields`, rows are unchanged.
See `bindings --help` for accepted names. Unknown names, empty comma components,
nested paths and wildcards are usage errors.

A row's `transcript_path` is the provider's own session file, as the session start
that wrote the binding record named it. It is absent when that start named none or a
malformed one, and Attention does not check that the file exists. It is not a path
under the state root.

## Read the drawn tab order

```sh
attention tabs
```

A GUI window attached to a mux server mirrors the server's tabs under its own numbers, and those are the numbers the tab bar prints. They are not the order of `wezterm cli list`, and no derivation from it recovers them. The tab bar therefore publishes what it drew, one file per identified GUI source and window at `<state root>/tabs/<incarnation id>-<window id>.json`, and `attention tabs` returns them in the ordinary envelope: `result.windows` holds one entry per window with `window_id`, `source`, `published_at_ms` and `tabs`, and each tab carries `number`, the whole `text` the bar drew, and `marker_ids` — the IDs the plugin already uses for the tab's panes (including panes a zoom hides), already translated out of the window's local numbering. The `text` leaves out three things the bar draws: a spinner is published at its first frame, so the file is not rewritten every second; the plugin's `⚠ rebuild attention` warning, which names no tab, is left out; and so is WezTerm's progress gauge, which would rewrite the file at every step of a build. A pane a launch has claimed is `v2:<realm_id>:<incarnation_id>:<pane_id>`; a pane no launch has claimed is its canonical decimal pane id. A pane appears once a poll has identified it.

The window entries are sorted by window ID and then source identity (legacy first on a tie); the tabs inside one are in the order the bar draws them, which is the point of the file. Every tab is listed, including tabs holding no agent, which is why this is a separate command from `bindings`.

**There is no freshness contract.** The file is written when a window's composed list changes, so `published_at_ms` is when the bar last drew something different, not when anything checked. Nothing refreshes it while the bar is idle. When a window closes, the next poll of another window in the same WezTerm process removes its file. A window whose whole WezTerm process has exited leaves its last file behind. `attention sweep` removes a tab-order file only when it names no tab, or when it names at least one pane and every pane it names is verified absent. The GUI's own local panes read verified absent once its `gui-sock-<pid>` process is gone, so a file naming only claimed local panes is collected. Panes of a mux server the GUI was attached to are usually still running, and a file naming them stays. A pane no launch has claimed is named by a bare decimal id, and a file naming one is kept, because such an id names no realm to ask; one plain shell pane keeps its window's file. A file whose tabs name no pane, as in a window holding only panes of a domain named in `remote_domains` or only panes that publish no id, is kept too (reason `no_pane_named`). A file that changed while sweep was deciding is kept too (reason `changed`). See [accepted limitations](accepted-limitations.md#what-sweep-leaves-behind). Use this to describe tabs and to resolve an ordinal — "the second `api` tab" — where a wrong answer is visible to the person who asked. To act on a tab, ask the GUI: inside WezTerm, `mux_window:tabs_with_info()` returns the same order live.

What publishes is the `format-tab-title` handler the plugin registers, which exists in the default `renderer="tab"` mode and not in `renderer="manual"`. A manual renderer draws its own tabs and publishes none of them, so a consumer of a manually rendered window sees the same absence as one whose publisher is not running.

Every setup publishes, including a plain local WezTerm where the drawn number equals the derived one. A consumer cannot tell a simple setup from a publisher that is not running, because the file is absent in both, and deriving the number is right in one case and wrong in the other.

A file that cannot be read, declares a later schema, is filed under a window it does not name, or carries a field this schema does not have is reported as a diagnostic and left out; the windows that did read are still returned, and `complete` is false. A symlinked `tabs/` directory is refused as a whole (`record_invalid`, "tab publication directory is a symlink"), and sweep never deletes through it.


The plugin captures its own GUI socket identity outside the renderer. Schema 2 records that `source` as a canonical socket path plus realm and incarnation IDs. Schema-1 decimal filenames remain readable with `source: null`; the plugin keeps publishing that legacy form if its identity helper is unavailable. Existing legacy files are not guessed into the new namespace or removed on upgrade; a window's own legacy file is removed once the same process writes a sourced file for that window. Source incarnation plus window ID identifies a new publication; the window number alone does not. `wezterm.plugin.update_all()` updates the plugin before you can rebuild the command, so rerun `scripts/install-cli.sh` right after it; until then the plugin keeps publishing whatever its identity helper allows, which can be the legacy form.

Every `attention tabs` invocation also returns `window_check` on each window. It
checks the recorded GUI socket incarnation before and after one no-auto-start
inventory query per source. It never substitutes the caller's socket or a remote
pane's mux, and it never changes publication files.

| `window_check.status` | Meaning |
|---|---|
| `present` | At least one pane was listed for this window in the publishing GUI's mux. |
| `not_listed` | That inventory listed no panes for this window. An empty or transitional window is not ruled out. |
| `unavailable` | The source is unrecorded, changed, gone, unavailable, or returned an invalid inventory; `reason` distinguishes these cases (`source_unrecorded`, `source_changed`, `socket_gone`, `probe_unavailable`, `inventory_invalid`). `socket_gone` is returned in two cases: the recorded socket file no longer exists, whether or not the GUI process still runs, or the inventory failed and the socket's `gui-sock-<pid>` process no longer exists, as `bindings` reads that GUI's panes absent. Only the second shows the GUI exited. Any other inventory that failed is `probe_unavailable`, even when the socket refuses: a refusal does not show the GUI gone. |

`checked_at_ms` is the completion time of that check, not a freshness promise.
The saved `published_at_ms`, text and order are unchanged. A successful check
proves neither current tab order nor visibility in the current workspace; validate
any action against the GUI when acting. Legacy files return
`unavailable/source_unrecorded`. Failed checks stay on their individual windows:
`complete` and the top-level diagnostics still describe publication-read coverage.
Check `window_check.status` on the window you intend to use. All parsed windows
remain in the response, including not-listed and unavailable ones.

## Public consumer contracts

Attention records use schema **3**. CLI envelopes and `HookDelivery` use schema **1**; source-identified tab publications use their independent schema **2** (legacy schema **1** remains readable), package metadata uses manifest schema **2**, and pane identity uses wire version **2**. These identify separate data formats, not supported product editions. A published fact that is not a v2 record — one with no pane address to be validated against and no ordering fence — carries its own schema field and is versioned on its own, rather than entering `protocol/v2.json`: the manifest's `record_schema` governs the addressed record tree, and coupling anything else to it would make an unrelated record change refuse a valid file. Use a fresh Attention state root and fresh supported launches for activation; existing state is not automatically migrated or deleted. `attention sweep --json` previews retention and `attention sweep --apply` applies it, making up a fresh operation id and reporting it in `result.operation_id`; the [record contract](record-contract.md#trust-boundary) says what a run after an interrupted one does. Ship the manifest with its matching Rust/Lua readers. Source capabilities do not establish live registration or activation.

### Exit codes and envelopes

Every JSON envelope has `schema`, `command`, `status`, `complete`, `result` and `diagnostics`. Each diagnostic has `code`, `message` and `context`, and a usage error's also has `help`, which names the command's `--help`. An envelope printed for an error has `complete=false`, `status` `usage_error` or `unavailable`, and an empty `result` object, `{}`; to tell an error from an answer, read `status`, not whether `result` is there. Every JSON document the CLI prints escapes U+0080–U+009F as `\u0080`-style escapes, which decode to the same value, so a C1 control character never reaches a terminal raw.

The query commands (`bindings`, `tabs`, `inspect`, `observe`, `doctor`, `sweep`) and `checks add` and `checks remove` exit:

| Exit | Meaning |
|---|---|
| 0 | `complete=true` |
| 1 | The answer is incomplete (`complete=false`), or the command failed |
| 2 | The command line of a non-hook command is wrong: an unknown flag, a bad value, a conflicting option |

No command exits 3. Diagnostics alone never change the exit code: a complete answer that carries diagnostics exits 0, so `attention bindings && …` takes the success branch whenever the rows are complete. A `bindings` answer that `--limit` truncated is incomplete and exits 1. For `tabs`, every diagnostic is a window left out of the answer, so any diagnostic there makes it incomplete. `doctor` and `sweep` list every finding and detail, and exit 0 with findings beside a complete report; an unavailable probe makes the report incomplete and exits 1. So does a `sweep --apply` step that failed: a removal or write that did not happen, or a record it could not read to decide on. A pane whose socket is gone, replaced or refusing, with nothing to show its server gone, is kept history: a finding, not an unavailable probe, so it leaves `doctor` and `sweep` complete. They report it once per code for the run, as one `socket_gone`, `incarnation_changed` or `socket_refused` diagnostic whose `context.incarnations` lists each incarnation it holds with `realm_id`, `incarnation_id`, `path` (its directory, relative to the state root) and `pane_count`, so a long history adds one diagnostic per code, not one per pane. A mux whose socket still carries the incarnation, does not refuse, and whose pane listing fails or times out (`realm_unavailable`) is an unavailable probe in both, also when the only pane asked is one a tab-order file names: the report is incomplete and exits 1. `inspect` is the exception to the rule on diagnostics: its answer is complete only when the scope matched and its diagnostics list is empty, so one unreadable review file makes a matched answer incomplete and exit 1, while the row's `binding_health` stays `valid`. `hooks publish` says `complete=false` and exits 1 when it skipped a publication, and says `complete=true` and exits 0 otherwise. The envelope `hooks event` writes to stderr, with `--debug` or `--consumer` or after a failed hold or quiet check, says `complete=false` when the event was ignored, conflicted or only partly applied, a consumer did not complete (an event skipped on purpose dispatches none), or a check failed: exactly when `--strict` makes it exit 1. One hook command prints `complete` without following this rule: `hooks claim --json` says `complete=false` while its publication is pending and still exits 0, because the claim was made. Every error other than a usage error exits 1, including `mark`, `hooks claim` and `hooks publish`. The launcher `bin/attention`, when the Rust binary has not been built, exits 1 for every command except `hooks`.

Without `--json`, `mark` and `hooks publish` (unless `--quiet`) print only the status word on stdout, and each diagnostic on stderr as `attention: <code>: <message>`, so a script reading the word reads what it always did. A closed stdout, as in `attention bindings | head -1`, is ignored and the command keeps its own exit code. So is a stderr nobody can write to.

Hook commands never exit 2, because Claude Code and Codex read exit 2 as "block": a prompt is dropped, a tool is denied, or a Stop hook makes the agent loop on the error text.

- `hooks event` exits 0 with the reason on stderr, or 1 under `--strict`. That includes a command line it cannot parse, such as a misspelled or removed flag, and a malformed `--consumer`, `--consumer-timeout-ms` or `--check-budget-ms`.
- An event the integration knows and records nothing for on purpose, such as Claude Code's `idle_prompt` notification, is `skipped`, not a failure. Without `--consumer` it prints nothing unless `--debug` is given, and exits 0 under `--strict`; with `--consumer` its consumers are not dispatched (`no_admitted_scope`), and `--strict` exits 0 there too. The [record contract](record-contract.md#ordering-and-wall-age) lists these events.
- A usage error of `hooks describe`, `hooks claim` or `hooks publish`, or an unknown `hooks` subcommand, exits 1. With `--json`, the envelope's `command` names the subcommand.
- `bin/attention` without the binary exits 0 for any `hooks …` command, or 1 with `--strict`.

### Compatibility

**What changes a schema number.** Within CLI envelope schema 1, a release may add a field to any object, and a value to any set except these closed ones: `status`, `scope_relation`, `pane_presence`, `binding_phase`, `binding_health`, `reader_confidence`, `actor.kind`, and a record's, the lifecycle's or the host's `availability`. A consumer ignores a field it does not know and treats an unknown value in any other set, such as `provider` ([ADR 0011](adr/0011-provider-is-an-open-identifier.md), whose additions keep every schema and wire version unchanged), a diagnostic's `code` or an observation's `kind`, as unrecognized. A new value in a closed set raises the schema number. So does a removed or renamed field, or a field whose meaning changes.

**The product version.** `attention --version` and `hooks describe`'s `writer_version` follow semantic versioning from 1.0.0. A release that adds to a public contract raises the minor version, and one that raises any schema number or wire version raises the major version. A release with only fixes raises the patch. The version changes only in a release commit, so a build between releases reports the last release's version. `attention --version` also names the build's commit; `writer_version` does not. A consumer that needs an unreleased change pins the commit.

**What is public.** Removing or renaming a command, a flag, an exit code's meaning, a documented environment variable, a Lua API function or a plugin option raises the major version. Anything the docs do not describe is private and can change in any release: the hidden `attention plugin` command, plugin members whose names start with `_`, the shell integration's functions other than `wezterm_attention_claim`, and undocumented environment variables such as `PI_WEZTERM_ATTENTION_DRAIN_TIMEOUT_MS`.

**Socket identity.** The `realm_id` and `incarnation_id` in every pane address, and in the `result.scope` of a `bindings --socket` answer, can be computed without a subprocess. Both are lowercase hexadecimal SHA-256 digests. `realm_id` is the digest of the socket's canonical path (symlinks resolved) as UTF-8. `incarnation_id` is the digest of four parts, in order: the `realm_id` text, and the socket file's device number, inode number and change time in nanoseconds (`st_ctime` × 10⁹ + `st_ctime_nsec`), those three written in decimal. Each part is fed as its byte length, an 8-byte big-endian integer, followed by its UTF-8 bytes. Attention refuses a socket path that is not absolute or not UTF-8, a file that is not a socket or is not owned by the effective user, and a negative change time. A change to this recipe raises the wire version.

**Observation kinds.** As of 1.0.0, Attention writes these `kind` values: `prompt_submitted`, `tool_preflight`, `tool_result`, `approval_requested`, `automatic_denial`, `response_finished`, `run_settled`, `attempt_outcome`, `user_interrupt`, `elicitation_requested`, `elicitation_action_selected`, `notice`, `compaction_attempted` and `compaction_succeeded`. The set is open; a release that adds one lists it in the changelog.

**Diagnostic codes.** As of 1.11.0, Attention emits these `code` values: `bad_usage`, `binding_conflict`, `child_active_after_parent_clear`, `claim_stale`, `clock_skew`, `future_schema`, `identity_unpublished`, `incarnation_changed`, `integration_version_mismatch`, `outside_pane`, `probe_unavailable`, `realm_unavailable`, `record_invalid`, `self_claim_parent_unverified`, `session_detached`, `socket_gone`, `socket_refused`, `state_permissions`, `state_root_missing`, `transcript_replaced` and `unsafe_tty`. The set is open, like the observation kinds. A build lists the codes it knows in `attention doctor`'s `result.diagnostic_codes`; they are the `enums.diagnostic_codes` of the `protocol/v2.json` it was built from. `bindings` reports `state_root_missing`, new in 1.9.0, when the state directory it resolved does not exist, with `state_root`, the absolute path, and `variable`, the variable that chose it: `WEZTERM_ATTENTION_DIR`, `XDG_STATE_HOME`, or `HOME` for the default under it. It changes neither `complete` nor the exit code, because a machine where no agent has run yet has no state directory either. On macOS `doctor` reports `transcript_replaced`, new in 1.11.0, for a running Codex session that writes to a rollout which is no longer the file at its rollout path, with `provider_session_id` and `pane_id`; a turn of that session that ends on a model error is not recorded.

### Registration description

```sh
attention hooks describe --provider claude --json
attention hooks describe --provider codex --json
attention hooks describe --provider pi --json
attention hooks describe --provider agy --json
```

`result` contains `manifest_schema`, `wire_version`, `record_schema`, `writer_version`, `provider` and `native_hooks`. Each hook has `native_event`, `arguments` and `registration` (`register` or `ignored`). Register a Claude Code, Codex, or Antigravity CLI (`agy`) row as one shell command that sets `WEZTERM_ATTENTION_HOST_PID=$PPID` and then `exec`s the resolved executable with the row's `arguments`, as the blocks in [Setup](setup.md#claude-code-hooks) do: a Stop row supplies `["hooks","event","claude","Stop"]`, registered as `WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event claude Stop`. A hook registered as the executable and its arguments alone carries no host pid, so on macOS every session start of an agent that no shell claimed for is refused (`self_claim_parent_unverified`) and the agent never claims its pane. Forward original callback JSON unchanged.

Ignored rows are not installation registrations. Pi additionally supplies `extension_entrypoint="pi/index.ts"`; its custom native bus name is `wezterm-attention:mark`, forwarded as the `bus` writer argument. Non-Pi results omit `extension_entrypoint`. A row says what to register, not that it is registered or active on this machine.

### Transient hook delivery

```sh
export ATTENTION_REPLY_FILE=/absolute/application-data/reply.json
WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event claude Stop \
  --consumer /absolute/checkout/examples/reply-sink.mjs \
  --consumer-timeout-ms 1000 --include-reply
```

Repeat `--consumer` for multiple executables. Each gets the explicit positive, representable deadline, covering stdin writing and process completion. Total hook time includes each consumer's budget. Paths are absolute executable paths, with no shell command syntax or executable arguments. Normal process environment inheritance remains available to application-owned executables; the delivery JSON contains no environment dump. The sample sink uses Node through its shebang, so Node must be on the configured PATH.

`HookDelivery` contains `schema`, a fresh `delivery_id`, `scope`, `action`, `provider`, `provider_session_id`, optional `transcript_path`, `source_event`, `actor`, optional `correlation`, `observation_id`, `observation_kind` and `turn_end`, `persistence`, `muted`, `reply`, and `prompt`. `observation_kind` appears whenever `observation_id` does and names that confirmed observation's `kind` (for example distinguishing `response_finished`, `attempt_outcome` and `user_interrupt` on Agy's single `Stop` hook); Attention 1.17.0 and earlier omit it. `muted` is true when the user had muted the admitted pane once the hook's writes were done, so a consumer that plays a sound can stay quiet; it is false when no mute could be read. Attention 1.5.0 and earlier omit it. `transcript_path` is the session file this callback named: its `transcript_path`, Agy's `transcriptPath`, or Pi's `session_file`. It is the absolute path the provider sent, and Attention has not checked that the file exists. It is omitted when the callback names none or a malformed one: not an absolute path, longer than 4096 bytes, or holding a control character. Attention 1.4.0 and earlier omit it. Scope contains the admitted `address`, `launch_id`, and a binding `target` (`kind="binding"`, `binding_id`). `action` uses the existing provider-action vocabulary and distinguishes binding, activity, parent Stop, child presence, end, review, clear and observation-only operations. It is not a controller command or permission.

Identity is captured inside the same native application path. Delivery requires a claimed launch, as for lifecycle observations above, and a matching current provider binding. A consumer run for an event admitted through the agent's own pane claim inherits no `WEZTERM_ATTENTION_LAUNCH_ID`, so `attention mark` called from it is refused. The label remains that admitted source even if a newer occupant appears before a consumer acts. No executable runs inside an Attention writer lock.

Persistence reports three independent fields:

| Field | What is covered |
|---|---|
| `native_state` | All native record effects selected by `action`, excluding lifecycle output: binding/current pointer, activity, the child presence set, binding end, review or clear/removal as applicable |
| `activity` | The lead activity or activity-clear subset, when selected |
| `lifecycle` | This callback's requested lifecycle observation |

A failed write of the binding's prompt record is reported only in the diagnostic, as `prompts_write: unconfirmed`; `lifecycle` stays `confirmed` unless the record alone stores the prompt (below). A failed write of its host record is reported only in the diagnostic too, with `facet` `host`, and changes no persistence field. Each field is `not_requested`, `confirmed`, `rejected` or `unconfirmed`. Confirmed does not require new bytes when the required state already matches. Unconfirmed does not establish that no writes happened. A rejected or unconfirmed requested effect suppresses delivery. Lifecycle preparation/write failure can coexist with confirmed native effects. `observation_id` appears only when the native application confirms writing that observation; it is never a provider request ID or controller token. A lead prompt typed while its turn runs is the exception the pools make: they keep one prompt per `turn_id`, so the binding's prompt record alone stores it. Its `lifecycle` is `confirmed` once that record is written, `unconfirmed` when the write fails, and `rejected` when the record cannot be prepared or would not change (the prompt is neither newer than its `latest` nor the first answer to a question). Its `observation_id` is its own, which the record names as `latest`, or among its answers, but no pool holds. Optional correlation is omitted when absent.

`reply` and `prompt` always appear. Both use `HookContent`: `availability` is `not_requested`, `available`, `absent`, `unsupported`, `invalid` or `too_large`. **Only available has `text`.** Each flag is independent: omitting `--include-prompt` yields `prompt={"availability":"not_requested"}`, even when `--include-reply` is set. A missing native field means absent. A Codex `last_assistant_message` of `null` also means absent: Codex sends null when a turn has no final text. On Agy `Stop`, a `null` or empty `finalModelOutput` falls back to `transcriptPath` instead of reading as `invalid` or an empty reply; a non-string `finalModelOutput` still means `invalid`. Any other null, including a null `prompt`, or another JSON type means invalid. For Claude/Codex `last_assistant_message` and `--include-prompt`, an empty string is available, and Unicode/newlines are preserved exactly.

- `--include-reply`: admitted lead Claude/Codex `Stop`, from `last_assistant_message`; and admitted lead Agy `Stop` that ends normally (`response_finished`), from `finalModelOutput` when populated or else — only when the `Stop` freshly writes a non-superseded end whose ownership is current (matching `executionId`) or anonymous (no `executionId` on either the prompt or the `Stop`, with intact `lifecycle.json` and no conflicting identified observation, as `agy` 1.5.16 and 1.5.25 emit) — from the trailing `PLANNER_RESPONSE` step of `transcriptPath` (stopping at `USER_INPUT` or `ERROR_MESSAGE`). Replayed, superseded, stale, mismatched-ID, or history-lost Agy `Stop` callbacks without `finalModelOutput` report `absent`; non-normal Agy `Stop` callbacks (`attempt_outcome`, `user_interrupt`, or `fullyIdle: false`) return `unsupported`.
- `--include-prompt`: admitted lead Claude/Codex `UserPromptSubmit`, from `prompt`; and admitted lead Agy `PreInvocation` that starts a user prompt (`prompt_submitted`), from `lastUserInput`. Background wakeups and tool-loop invocations (`invocationNum > 0`) return `unsupported`.
- Other events, child actors and Pi return unsupported for requested content. Pi's bundled extension does not register executable consumers or forward input text.

For a submit callback carrying `"prompt":"Check 中文\n"`, these are the exact content fields when both flags are set:

```json
{"prompt":{"availability":"available","text":"Check 中文\n"},"reply":{"availability":"unsupported"}}
```

Register a consumer for submit callbacks using:

```sh
WEZTERM_ATTENTION_HOST_PID=$PPID exec attention hooks event claude UserPromptSubmit \
  --consumer /absolute/application/prompt-consumer \
  --consumer-timeout-ms 1000 --include-prompt
```

The provider supplies callback JSON on stdin; the executable receives the full scoped delivery. Use `codex UserPromptSubmit` or `agy PreInvocation` for their equivalent callbacks. A lead prompt submit starts the turn's `thinking` activity, so `native_state`, `activity` and `lifecycle` are all confirmed (for `agy`, non-prompt lead continuations or wakeups leave `lifecycle` as `not_requested`). A Claude or Codex child actor's `UserPromptSubmit` stays observation-only (`lifecycle` is confirmed while the other two are `not_requested`), whereas an `agy` child's `PreInvocation` updates child presence without a lifecycle observation (`native_state` is confirmed while `activity` and `lifecycle` are `not_requested`). Exact means the decoded provider callback string, not original keystrokes, complete multimodal input, or proof that the model processed it. Consumers own markers, correlation, receipts and acceptance decisions. A missed delivery leaves content unavailable for recovery from Attention records.

The whole delivery must fit Attention's hook JSON byte limit. On overflow, available content becomes too_large with text omitted, never truncated; all other availability values stay intact. If metadata alone still exceeds the bound, delivery is not_dispatched. Prompt/reply bodies enter no Attention record, diagnostic or GUI cache. Oversized native stdin is rejected before application; delivery too_large describes admitted content whose serialized envelope exceeds the bound.

| Consumer stage | Precise meaning |
|---|---|
| `not_dispatched` | No child attempted; `reason` names missing admission, rejected/unconfirmed requested persistence, or an oversized envelope |
| `not_started` | Kernel startup failed; no consumer program executed and no child exit code is invented |
| `completed` | All stdin bytes were written and the direct child exited zero; application effects are still not known |
| `failed` | Started child failed or its wait failed; an exit code is included only when actually observed |
| `stdin_failed` | Input delivery failed or the child exited before input completed; effects can have occurred |
| `timed_out` | The stdin/completion deadline expired; Attention terminated/reaped its direct child |

`effect` is `none` for not-dispatched/not-started and `possible` for every started child, including completed. `reason` is omitted outside not-dispatched; `exit_code` is omitted when unavailable. Descendants are not supervised. Delivery is attempted once per configured executable, in order; later consumers still run after failure. Repeated invocations can produce distinct delivery IDs. There is no durable queue, automatic retry or exactly-once promise.

Consumer outcomes and native persistence are reported on structured stderr; child stdout/stderr are discarded. Hook stdout stays reserved for the provider. Strict mode fails on consumer failure, except that an event skipped on purpose owes its consumers nothing; non-strict mode remains provider-friendly. Malformed consumer arguments fail before native application. Without consumers, existing stdout/exit/debug behavior remains unchanged.

A consumer that exits zero after deciding to do nothing has no channel to say why, and that is deliberate rather than an oversight. Its stderr is not passed through under `--debug`, because the hook's stderr there is a single JSON document a reader parses, and interleaved child output would stop it parsing. Its stderr is not captured into the `consumers[]` entry either, because the delivery envelope carries prompt and reply content, and a consumer that echoes any of it would return that content to a channel the provider may log. Write reasons to a log file the consumer owns, or to a path passed in its own configuration; do not assume anyone sees stderr.

#### Pre-write hold checks

`attention hooks event claude Stop --hold-check jev=/absolute/application/stop-hold` declares an application program that may attach one hold note before native persistence. Repeat either check flag for multiple unique lowercase names. Hold checks run first, then quiet checks, preserving order within each flag. It accepts an absolute executable, without arguments or shell syntax. A registration may declare the time its program needs after the name, in whole milliseconds from 1 to the budget, such as `wezpup:100ms=/absolute/executable`; the budget below says what a declared time does. A line that declares a time is a usage error when, counting 500 ms for each later program that declares none, it leaves its first program less than that program declares, or nothing when the first declares nothing: the hook prints `bad_usage` and records nothing for the event. Attention 1.3.0 and earlier reject every declared time this way. Consumers still run after persistence and receive the final decision.

**Checks registered outside the hook line.** `hooks event` also runs the checks that `checks.json` in the state root registers for its provider and event, after the line's own checks of the same kind. A check added there changes no hook line. That matters where a provider ties what it runs to the hook it approved: as of Codex 0.171.0, Codex runs an edited hook only after a new approval, and a session that is already running can stop running it (see [Codex hooks](setup.md#codex-hooks)). The file looks like this, with one entry per check and event:

```json
{"schema": 1, "checks": [
  {"provider": "codex", "event": "PreToolUse", "kind": "quiet", "name": "wezpup",
   "time_ms": 300, "executable": "/absolute/executable"}
]}
```

`kind` is `hold` or `quiet`. `name` follows the flag's rule: lowercase letters, digits, `_` and `-`, starting with a letter. `time_ms` is optional, and is the time `NAME:300ms=…` declares. `provider` and `event` name a row that this build's `hooks describe` lists with `registration` `register`. An entry runs as the flag would on that event's line, with the hook's environment; the file sets no environment. The file must be owned by this user and not be writable by group or others. An installer that writes it itself writes a temporary file in the same directory and renames that over `checks.json`, so a hook never reads half a file. It also holds an exclusive `flock` on `.checks.lock` in the state root from its read through its rename, as the commands below do; without that lock, its write and a command's can each drop an entry the other made meanwhile.

**Adding and removing one check.** `attention checks add --provider codex --event PreToolUse --kind quiet --name wezpup --time-ms 300 --executable /absolute/executable` registers one check, creating the file and the state root when they are missing, and `attention checks remove` with the same options removes it, keeping every other entry in its order. The file is the one in the state root the command resolves, so run it with the `WEZTERM_ATTENTION_DIR`, `XDG_STATE_HOME` and `HOME` the panes' hooks have, which choose the root in that order. Each command holds the same lock while it reads and replaces the file, so commands run at once keep each other's entries. It prints the JSON envelope, whose `result.changed` says whether it wrote the file. An equal entry already there, or no entry to remove, changes nothing and is not an error, so running the same command again is safe. The file carries no owner, so both commands refuse a different check under the same name for the same provider and event. That is why `remove` takes the whole entry, as `add` was given it, and why an installer keeps its own list of the entries it added. Two installers that add an equal entry share it, and the first `remove` takes it out for both. To change an entry, remove it and add the new one; a hook that runs between the two runs without it. An entry no file could hold, for a provider or event this build does not register or with a name, executable or time a hook line would refuse, is a usage error for both commands, exit 2 with `bad_usage`, before the file is read; so a mistyped event is not reported as already removed. A change after which hooks would ignore the whole file is refused: checks for one event whose declared times the largest budget cannot give, or more of them than the turn-end audit holds. So is any command on a file hooks would not use now, even one that would change nothing, and on a `checks.json` that is a link, which a rename would replace. A refusal exits 1 with a `record_invalid`, `future_schema` or `state_permissions` diagnostic, or `probe_unavailable` when the lock is not free within 2 seconds, and leaves the file as it was. Neither command can tell whether an event's checks fit beside that event's hook line. Attention 1.17.0 and earlier have no `checks` command: there `attention checks add --help` exits 2, and on a build that has it, 0.

When the file cannot be read, is not this user's, is writable by group or others, has a later `schema`, or holds any entry this build would refuse, including a row this build does not register, no check from the file runs, the event is recorded without them, and the hook prints why as a `record_invalid`, `future_schema` or `state_permissions` diagnostic. When an event's checks from the file would make the line refused, because the line already gives one of their names, its budget cannot give their declared times, or they make more checks than the turn-end audit holds, none of them runs for that event, the hook prints a `record_invalid` diagnostic, and the line's checks run as they would alone. Checks left out either way are not in the event's `hold_checks` audit. Neither case changes the exit code, also with `--strict`, because a diagnostic alone never does. `attention doctor` lists the file's checks in `result.checks`. Its `checks` probe says `unobserved` when there is no file, `healthy` when the file is valid, and `finding`, with a diagnostic whose `path` is `checks.json`, when it is not; whether an event's checks fit beside that event's line shows only in the hook's own diagnostic. With no file, the read costs each hook call one failed open. Attention 1.16.0 and earlier do not read the file, and say nothing about it, so an installer that moves a check from a line to the file first checks that `hooks describe`'s `writer_version` is one that reads it.

A hold check runs only for a lead Claude Stop with a non-empty native `background_tasks` array, available reply and a verified current scope. A non-empty array remains eligible even if child reconciliation cannot read its task ids. Other events, child actors, missing/unreadable/empty arrays and unavailable reply launch no hold check. Nor does a Stop that keeps a sub-agent counted while it waits on a permission prompt (`child_waiting`). The reply is requested for this point independently of `--include-reply` for consumers.

Stdin is one JSON object, newline and EOF:

```json
{
  "schema": 1,
  "phase": "before_turn_end",
  "check_id": "11111111-1111-4111-8111-111111111111",
  "check_name": "jev",
  "scope": {
    "address": {
      "realm_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "incarnation_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "pane_id": "42"
    },
    "launch_id": "22222222-2222-4222-8222-222222222222",
    "target": {"kind": "binding", "binding_id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"}
  },
  "provider": "claude",
  "provider_session_id": "synthetic-session",
  "transcript_path": "/tmp/synthetic-session.jsonl",
  "source_event": "Stop",
  "actor": {"kind": "lead"},
  "observed_mono_ns": "00000000000100000000",
  "deadline_mono_ns": "00000000005150000000",
  "reply": {"availability": "available", "text": "The build is running."},
  "background_tasks": [{"id": "job-1", "type": "shell", "status": "running", "description": "Run the build"}]
}
```

`deadline_mono_ns` is when Attention stops this program, as a 20-digit count of `CLOCK_MONOTONIC_RAW` nanoseconds: the clock and encoding of `observed_mono_ns`. Read the same clock to compare: `clock_gettime(CLOCK_MONOTONIC_RAW)`, or `time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW)` in Python, whose `time.monotonic()` is a different clock on macOS. A reading below `observed_mono_ns` means the program reads the wrong clock. The deadline already leaves time for later programs (below), so a program subtracts only the time it needs to finish, such as writing its own record. Attention never stops a program before this moment; if the machine sleeps during the chain it can stop it later. Attention 1.2.0 and earlier omit the field. A program that finds it missing, unparsable or already past has no time it can count on.

`transcript_path` is the session file this Stop's callback named, by the same rule as in `HookDelivery`, and is omitted when the callback names none or a malformed one. Attention 1.4.0 and earlier omit it.

The array's JSON elements and fields are forwarded unchanged. There is no persistence claim: the scope was checked before execution and is checked again before writing. Input must fit the existing hook byte bound; oversized input supplies no hold. Replies and task arrays remain transient in Attention. Applications own any logging they perform.

An unheld program prints nothing (whitespace-only output is also accepted) and exits zero. A held program prints one JSON object and exits zero:

```json
{"hold": true, "answer": "waiting_on_own_work"}
```

Spaces between JSON tokens and a terminal newline are accepted. Only `hold=true` and an `answer` token matching `[a-z][a-z0-9_]*`, within the safe-label byte limit, are accepted. The token is application-owned. Unknown or duplicate keys, extra documents, false hold, wrong types, malformed/oversized output, incomplete input/output, nonzero exit or timeout supply no note. A line printed before a hang or failed exit does not count. Raw stdout/stderr are never recorded or included in diagnostics.

Programs share a budget from the start of the chain, covering input serialization, launch, stdin, stdout EOF and direct-child exit: what the hook line's `--check-budget-ms N` sets, in whole milliseconds from 1 to 86400000, or 5000 ms without it. Attention 1.7.0 and earlier fix it: 5000 ms in 1.7.0, 2500 ms in 1.4.0 to 1.6.0, 2000 ms before. They reject `--check-budget-ms` as an unknown flag and record nothing for the event, so update Attention before setting it. Attention records the turn end only after the chain, so a chain that runs its whole budget delays the turn end, and every consumer that waits for it, such as a finish sound, by up to the budget. A quiet check on a `UserPromptSubmit`, `PreInvocation` or `PreToolUse` line delays that hook, and the `thinking` it writes, the same way. Each program is stopped early enough to leave every eligible program after it the time that program declares, or 500 ms for one that declares none, so a slow program leaves later ones their time. A program that declares a time is also stopped once it has had that long, counted from when Attention starts building its input, even while budget remains; the last eligible program, if it declares no time, may run to the end of the budget. With `--hold-check jev=… --quiet-check wezpup:100ms=…` and the default budget, jev is stopped 4900 ms into the chain; with an undeclared wezpup, at 4500 ms. A program whose deadline passes before it is launched is not dispatched, with reason `total_deadline`, even while time remains for later programs; so is every program when Attention cannot read the clock, since it has no deadline to give. Attention terminates its invocation-owned process group and reaps its direct child on failure/timeout. Descendants that escape that group are not contained. Later failures cannot cancel an earlier accepted note; later programs still run while budget remains. No retry or queue is provided.

The budget does not bound the entire hook. Preparation and final application each take launch and claim locks with up to 2 s per lock; ordinary filesystem/process work and cleanup have no whole-hook deadline. Each configured consumer adds its own deadline. With the default 5000 ms check budget and one 1000 ms consumer, up to 6000 ms is reserved for executable work, before Attention's work. A provider hook timeout of 5 s can therefore expire before the checks and that consumer finish, and a longer one before the complete hook finishes under lock contention.

Each lead native turn-end observation carries an Attention-written `turn_end`:

```json
{
  "status": "recorded",
  "held": true,
  "hold_checks": [{
    "name": "jev",
    "executable": "/absolute/application/stop-hold",
    "check_id": "11111111-1111-4111-8111-111111111111",
    "stage": "completed",
    "elapsed_ms": 240,
    "exit_code": 0,
    "note": {"hold": true, "answer": "waiting_on_own_work"}
  }]
}
```

`recorded` confirms the scoped lead activity/clear effects before the lifecycle write. `superseded` means newer native state displaced that turn end and has `held=false`; a program's unapplied note remains only in its audit entry. `unconfirmed` carries no `held` claim. Child reconciliation is independent. Binding/claim loss writes nothing for a new occupant and leaves outcomes in the hook report.

Stages are `evidence_changed`, `not_dispatched`, `not_started`, `completed`, `failed`, `stdin_failed`, `stdout_failed`, `timed_out`, `invalid_output` and `output_too_large`. Only completed can have a note. `reason` appears only for not_dispatched: `not_applicable`, `no_current_scope`, `reply_unavailable`, `input_too_large`, `total_deadline`, `child_waiting` or `history_unavailable`. Under `--strict`, any entry other than `completed`, `evidence_changed`, or `not_dispatched` with `not_applicable`, `no_current_scope`, `child_waiting` or `history_unavailable`, exits 1. Bypassed entries have zero elapsed time and no check_id. Attempted entries retain the input's check_id. Exit codes appear only when observed. Paths identify the invoked path, not executable bytes/version. Every configured entry appears in order; no configured checks gives an empty array. The hook prints these entries on stderr in its envelope with `--debug` or `--consumer`, or when an entry would make `--strict` exit 1.

Public inspection and the GUI lifecycle view retain this observation. `HookDelivery.turn_end`, when present, is copied from the exact stored observation named by its observation_id. It is absent for non-turn-end callbacks. Native correlated replay retains the stored observation ID and decision, and can repeat delivery. A turn end is a replay when the pools hold an end under the same native identity and either that end has a turn id and a prompt of another turn was recorded after it and before the new end was observed, or the new end equals it and, for an end with a turn id, the lead recorded nothing after it and before the new end was observed (the prompt record's latest prompt counts). A later `Stop` of the same turn, once the agent went on and before another turn's prompt, is a new turn end that replaces the stored one, a `Stop` delivered again then included (see [accepted limitations](accepted-limitations.md#a-stop-delivered-again-after-its-turn-went-on-is-a-new-end)).

A finish-sound reader accepts a lead turn-end observation with `turn_end.status=recorded`, `held=false`, no validated quiet note, and `muted` not true, then deduplicates full address/launch/binding scope plus observation_id. A held observation is also marked seen. Do not use activity.event_id, which can repeat across distinct Stops, or the glyph, which review/other panes can mask. The application chooses whether failed/interrupted turn ends deserve its sound. Old unannotated observations establish a baseline rather than new playback. Retention floors indicate missing coverage; no exactly-once playback or durable sound queue is promised.

Held activity retains raw `type=stop` and accepted `hold_notes`. The GUI exposes `activity_type=stop`, effective `type=thinking`, and `turn_end_held=true`; its fixed `indicators.held` defaults to U+F186, Font Awesome's crescent moon, with thinking color and priority. Published tab text uses the same indicator. Automatic acknowledgement excludes held activity even under custom auto_clear. While a child of the pane's agent waits for permission, the GUI shows the lead's `stop`, held or not, as `type` `notify` with `turn_end_held` false, and focusing the pane acknowledges nothing; the held or finished presentation returns when the wait ends. A later applicable unheld Stop restores ordinary finished presentation, and any newer activity, such as the next prompt's, replaces a held one.

These optional fields require matching updated Rust/Lua readers and writers. Existing unannotated records remain readable by the new readers. Old strict readers reject annotated records; an old writer can move an annotated snapshot aside. Drain old hooks and update matching readers/writers before activation. Downgrading annotated state needs separate review; do not delete user state as an upgrade step.

`--quiet-check NAME=/absolute/executable` uses the same runner for lead Claude,
Codex, and Agy `Stop` events that end normally (`response_finished`), and as a turn starts (below). It does not require a reply or background task. Its
input adds `lifecycle`, the public lead lifecycle view frozen under the writer
locks, and `prospective_observation`, the native observation about to be
recorded. The prospective observation has its ID and observation time, but no
write time or `turn_end`: neither fact exists yet. The scope and provider
session identify the window. At a `Stop`, missing or unreadable history, a native replay,
or an event at or after this Stop's observation time, the prompt record's latest prompt included, supplies no check input
(`history_unavailable`).

A quiet-check executable may return exactly
`{"quiet":true,"answer":"controller_submitted"}` or empty output. A hold-check
executable may return only a hold note; the two outputs cannot be combined in
one note. Quiet means the application has proved that this completion should
not call the human. It is not pane ownership, acceptance proof, or proof that
a controller has read the reply. The application supplies its own evidence.

Before applying a quiet note, Attention rechecks the same lifecycle snapshot
ID under the writer locks; the prompt record is not part of that ID. A changed or unreadable snapshot discards the note
and records `stage=evidence_changed`. Before applying either note, it also
rechecks retained child permission waits. A waiting child or unreadable child
state discards the note. The audit retains execution timing and exit facts,
but no applicable note. A newer recorded lead event, the prompt record's latest
prompt included, also fences an older Stop even when its visible activity was
deduplicated. Native correlated
replays retain the stored decision without replacing later activity or
clearing later children.

Quiet notes use the existing `hold_notes` map and `hold_checks` audit. They do
not set `held`; no additional persisted boolean mirrors the note. The GUI
exposes `turn_end_quiet=true` and uses `indicators.quiet` (default `↪`) with
`colors.quiet` (default `#122033`). Other panes' ordinary attention outranks a
quiet completion. Held presentation and waiting permissions take precedence.
Quiet completion can be acknowledged like an ordinary Stop. A later human
prompt and completion receive ordinary presentation unless independently
proved quiet. All checks share the budget, each with its own deadline as
described above.

A quiet check registered on a lead Claude or Codex `UserPromptSubmit` or
`PreToolUse` hook line, or an Agy `PreInvocation` or `PreToolUse` hook line, also runs as a turn starts, before Attention writes a
new `thinking` activity, with `phase` `before_thinking`. It runs at every lead
prompt (on Agy, only a lead `PreInvocation` that submits a new user prompt, not
a background wakeup or `invocationNum > 0`), a prompt typed while a turn runs included, and at a lead tool call
when the pane's activity is not a shown `thinking`: the first tool call of a
turn that had no prompt, as after a `Stop` hook continued the turn, and the
one after a permission prompt was answered. It runs once more at the first
lead tool call after a prompt, on that prompt's `thinking`. As of Claude Code
2.1.331 the prompt's row, which says where the prompt came from
(`promptSource`, `turnOrigin`), is not yet in
the session's transcript when the prompt's hook runs, and is there at that
call; the check's `lifecycle` names the prompt (`latest_prompt`) and holds its
observation, with the turn id. Any other tool call while the pane shows
`thinking`, or while a sub-agent's permission prompt holds its `notify`, runs
no check and keeps the stored note. A program can be asked more than once
at a turn's first tool calls: tool calls whose hooks run at the same moment as
the first each find no tool call recorded yet. A Codex or Agy
tool call that asks the user writes `notify` and runs no check. Hold checks
do not run at this phase (`not_applicable`).

The input is the one above for quiet checks, with `phase` `before_thinking`,
`source_event` `UserPromptSubmit`, `PreInvocation` or `PreToolUse`, and the prompt or tool
observation as `prospective_observation`. It has no `reply` and no
`background_tasks`. At a prompt (`UserPromptSubmit` or lead-prompt `PreInvocation`) it adds `prompt`, the content object
`HookDelivery.prompt` uses (`availability`, and `text` when available),
whatever `--include-prompt` says. A
binding that has recorded nothing yet, as before its first prompt, gives no
`lifecycle`, and the check still runs; history that exists but cannot be read
gives `history_unavailable`. A program prints nothing for a `phase` it does not
know.

Attention applies the note to the `thinking` activity's `hold_notes` after
the same snapshot recheck (a binding with no lifecycle file must still have
none); changed evidence discards it with `evidence_changed`. A later prompt
runs the check again, and its answer replaces the note, an empty one removing
it. The answer at a turn's first tool call replaces the prompt's note the
same way; a check that gives no answer there (a failure, a timeout, changed
evidence) leaves the prompt's note. The outcomes of checks at this phase
appear only in the hook's report. The default bar keeps the
thinking indicator and tints the tab with `colors.thinking_quiet` (default
`#0f2a3f`), ranked below every ordinary mark, as a quiet completion is. The `Stop` check is unchanged: a turn
marked as it started gets its own answer when it ends.

The Rust and Lua validators of Attention 1.15.1 and earlier accept notes only
on a `stop`, so an older plugin shows nothing for a pane whose `thinking`
carries one until the turn's `Stop` replaces it; update readers and writers
together, as above. Attention 1.15.1 and earlier record a check registered on
these lines as `not_dispatched` with `not_applicable` and write the event as
before.
### Scoped headless inspection

```sh
printf '%s\n' "$SCOPE_JSON" | attention inspect --scope - --json
```

Obtain `$SCOPE_JSON` from a selected public bindings row: `{ "address": row.address, "launch_id": row.launch_id, "binding_id": row.binding_id }`. All identity components are canonical. Unknown fields are rejected. `binding_id` can be omitted or null to leave that expectation unspecified; canonical serialization omits it. Address and launch remain required. A changed launch/binding is reported, never automatically followed. A binding can change while its agent keeps running: as of Codex 0.162.0 and `agy` 1.5.16, a new session started in the same process (`/new`, or `/clear` and `--resume` in `agy`) can replace the pane's current binding with that session's, under the conditions the [accepted limitations](accepted-limitations.md#after-codex-new-the-earlier-sessions-turns-are-not-shown) give, and a scope naming the earlier binding then answers `binding_changed`. The current binding names the newest session its host started, which may not be the session the pane shows. `complete` on a bindings answer describes that set, not the row: read `pane_presence`, `binding_health`, `reader_confidence` and `current` on the row, then inspect it. `current` is true for the binding that the pane's claim and its launch's current-binding record name, also after that binding has ended or its pane is gone, so a reader that wants live agents also requires `binding_phase` `active` and `pane_presence` `present`. An incomplete bindings listing does not make a present row unusable.

`result` is `PaneFacts`: requested `scope`, `scope_relation` (`matched`, `launch_changed`, `binding_changed`, `unavailable`), `binding`, `pane_presence`, `reader_confidence`, `binding_health`, `activity`, `binding_end`, `children`, `review`, `lifecycle`, `host` and facet-owned diagnostics. It does not report the user's mute; the pane view and hook deliveries do. `binding` is a validated existing `BindingRow`, or null when no matched metadata is available; its `pane_presence`, `reader_confidence` and `binding_health` are the answer's own. Null alone does not establish an unbound pane. `binding_health` follows the same rule as a `bindings` row: it rests on the binding, end, claim and current-binding records, and is `conflicted` when the same provider session is live at another pane address. A scope that is no longer current reads `valid` with `reader_confidence` `unconfirmed`. `reader_confidence` is `confirmed` exactly when the row is the pane's current binding and the pane is present, unless another pane address holds the session too and this binding's recorded agent process is proven gone (see the [record contract](record-contract.md)): that binding is no rival and reads `unconfirmed`; an unavailable activity or child presence set is reported in its own facet and does not lower it. Binding health is not a permission claim. Presence and provider binding phase remain independent: an ended provider can be in a present pane. Lifecycle validity does not by itself change the base identity/read-confidence axes; inspect its own availability and the envelope completeness.

Activity and binding-end facets contain `availability`, optional `record`, and `diagnostics`. Activity is present, absent, cleared, expired, unavailable, invalid or unsupported. Present/expired retain the validated activity record with native type/source/target, event ID, timestamps and supplied TTL/frame/label. Cleared retains the applicable clear record, whose stored fields need not include a write timestamp. Absent or failed reads omit `record`. Badge acknowledgement cannot hide this raw activity facet. Effective binding-end records retain reason, event/timestamps, the optional `binding_event_id` of the binding event they end, and optional Attention maintenance `operation_id`; an end of an earlier binding of the same id is absent. That operation ID is not a controller dispatch token.

The review collection contains availability, `count`, `evidence` and diagnostics. A successful empty collection can have availability present and count zero. Degraded reads may retain independently validated evidence.

The children facet contains `availability`, `count`, `waiting`, `coverage` and diagnostics. It is read from the binding's one `children.json`, which holds the sub-agents running now ([record contract](record-contract.md#child-presence)). `availability` says how that read went: present, absent, invalid, unsupported or unavailable. `count` is the number of running sub-agents, and `waiting` how many of them asked for permission and have done nothing since. `coverage` says what the count means. It is decided in this order, since which children count depends on the end: `ended`; `none`; a failed read of the end record (`invalid`, `unsupported` or `unavailable`, by how it failed); a failed read of the set (the same three); and otherwise `known`:

| `coverage` | When | `count` |
|---|---|---|
| `ended` | The binding's end record ends the binding | 0 |
| `none` | The provider records no sub-agents (Pi) | 0 |
| `invalid` | The binding's end record, or the set, fails validation, or the set names another provider than its binding | 0 |
| `unsupported` | The end record or the set declares a future schema | 0 |
| `unavailable` | The end record or the set could not be read | 0 |
| `known` | The set was read and names its binding's provider, or there is none | The sub-agents the set holds; 0 when there is no set, or when the binding has an end the set has not applied |

Only `ended`, `none` and `known` give a count to rely on. Under the other three a zero means unknown, not none; the plugin draws those as `+?`. When the binding record itself, or the pane's current-binding pointer, cannot be read, `inspect` reports every facet `unavailable`. When the file cannot be opened, the plugin reuses a binding record it read before and goes on counting; otherwise it shows no count and reports `binding_health` `invalid`, or `future_schema` when the record declares a newer schema. `inspect` has no earlier read to fall back on, where the plugin keeps counting its last successful read of the same file. A scope with no selected binding reads `known` with availability absent. `known` is what the command recorded, not what runs: a sub-agent whose end was never reported stays counted, and a Codex sub-agent still working after its parent's stop is not counted until its next event ([accepted limitations](accepted-limitations.md#the-sub-agent-count-depends-on-how-claude-code-and-codex-send-hooks)).

The host facet names the binding's agent process: the one whose own hook proved it runs on the pane's terminal, by naming itself in `WEZTERM_ATTENTION_HOST_PID` as the hook is the process's child. It names a process, not which of that process's sessions the pane shows. It contains `availability`; `reason` unless that is `available`; `checked_at_unix_ns` when a check ran and the clock could be read; and `record` only when `available`. `inspect` checks the recorded host again while it answers, inside the reads that bracket the answer, the way the writer's proof does without the hook; the table gives each way the check fails. Only `available` vouches for the host: refuse any other value, one not in the table, and a missing `host` facet, which an older `attention` gives. `checked_at_unix_ns` says when the answer was read and nothing more: a consumer that acts on the host inspects again immediately before acting, and compares the record with the one it acted on.

`record` holds `pid`, a JSON integer; `start`, with `seconds` in decimal text and `microseconds` an integer below 1,000,000; `boot_session_id`, a lowercase UUID; `terminal`, with `path`, `device` in decimal text and `fingerprint`, which is opaque and compared byte for byte; `admitted`, with the `source_event` and `written_at_unix_ns` of the hook that recorded this host; and `foreground`, whether the host's process group was its terminal's foreground group at the check, which is a fact, not a permission. Timestamps are 20-digit nanosecond counts, as in every record.

| `availability` | `reason` | When |
|---|---|---|
| `available` | — | The check found the host as recorded |
| `absent` | `none_recorded` | The scope selects no binding, or no hook of this binding proved a host: none named its agent, the session runs detached from any pane terminal (Codex's shared app-server), or the binding predates the record. As of Codex 0.162.0 a new session runs `SessionStart` only with its first prompt, so it has no host before that |
| `unavailable` | `scope_not_matched` | `scope_relation` is not `matched` |
| `unavailable` | `binding_ended` | The binding has ended |
| `unavailable` | `host_exited` | No process has the recorded pid, or one that has exited and is not yet reaped |
| `unavailable` | `host_replaced` | The pid belongs to a process that started at another time, or runs as another user |
| `unavailable` | `boot_changed` | The machine booted since the host was recorded |
| `unavailable` | `terminal_changed` | The host's controlling terminal is another one or none, the recorded path names another device or none, its fingerprint changed, or the pane's mux server has exited |
| `unavailable` | `host_contested` | A second process was proved for this binding while the recorded one ran, or could not be read; it lasts until the recorded one is gone and another proof replaces it |
| `unavailable` | `probe_unavailable` | The process table, the boot, a terminal, the host record or the binding record could not be read |
| `invalid` | `record_invalid` | The host record does not validate, or declares a newer schema |
| `unsupported` | `platform_unsupported` | Not macOS, where hooks prove no host |

The pid, start and boot stay the same when the host replaces its program with `exec`, so `available` does not say which program runs; a consumer that needs to know checks the process itself, against this pid, start and boot. The facet adds no diagnostics to the answer: an unreadable or invalid host record is reported in the facet alone, so `complete` and the exit code are unchanged by it.

Lifecycle uses the existing GUI observation/request/relation/floor names, and the same `latest_prompt` and `answer_observation_ids`. Headless availability is available, absent, unavailable, invalid or unsupported; there is no cached fallback. Missing snapshot IDs, correlations, optional native fields, floors and a `latest_prompt` with no prompt behind it are omitted. Arrays remain arrays when empty. Each file's two pool floors are preserved when present. Optional badge acknowledgement is separate from raw activity and native relations.

The reader checks claim/current pointer before and after assembly and rechecks socket identity. Rotation discards the assembled facts and answers `scope_relation` `unavailable`, unless the scope's server is shown to have exited, which reads the pane `verified_absent`. A stable binding does not make independently written files one atomic snapshot. Inspection does not create directories, write acknowledgements, prune records or start WezTerm. `result.timing_ms` has the same `pane_list`, `process_list` and `records` fields as `bindings`. Complete valid reads, including explicit absence, exit 0; changed/degraded evidence exits 1; invalid scope/arguments exit 2. Complete means this requested response was represented, not complete history or task success.

### Wait on one binding's events

```sh
printf '%s\n' "$SCOPE_JSON" | attention observe --scope - --for turn_end --timeout-ms 60000
```

The scope is `inspect`'s, one binding per call; obtain it the same way. Observe reads only that binding's record files — no pane listing, process probe or host check, and it writes nothing — so its cost does not depend on the mux being answerable.

Without `--since` and with the default `--timeout-ms 0`, the answer is a **baseline**: `result.outcome` is `baseline`, `result.events` is empty even when events are already recorded, and `result.cursor` is the position to resume from. With `--timeout-ms` set, a first call waits from that baseline position and answers `events` or `timeout` instead. The baseline pins the binding the launch's current-binding pointer then selects; a scope that names another binding answers `binding_replaced`, and one whose launch selects no binding yet answers `unavailable` with a null cursor.

With `--since CURSOR`, the answer is what the binding recorded since that position. `--for` is repeatable over `prompt`, `answer`, `turn_end` and `request` (omitted means `prompt`, `answer` and `turn_end`), and `--call <tool call id>` narrows `answer` events to one call; it does not narrow `request` events. A `prompt` event is a lead `prompt_submitted` observation, or a new `latest_prompt` (so a prompt typed while a turn ran is reported although no pool holds it; the prompt record keeps only the latest, so a prompt superseded in its turn before any read of it may never be reported, and several prompts in one turn can arrive as the latest alone). A `prompt` event from the prompt record carries no `turn_id`, because the record keeps none; take it from the hook delivery of that prompt. An `answer` event is a prompt the prompt record names as answering a call (`kind` `prompt_submitted`), which carries `tool_call_id` and `question_index`, or a blocking question's tool result (`kind` `tool_result`) (Claude Code's `AskUserQuestion`, Codex's `request_user_input`, Agy's `ask_question`) that names its call and came back without an error or an interruption. Such a result carries `tool_call_id` and no `question_index`, because it answers every question of its call at once, and it says the question tool returned an answer, not that a person gave it. Codex runs its PostToolUse hook only for a call that succeeded, so every Codex result counts (Codex source at `26ad281fd1`, 2026-10-28). As of Claude Code 2.1.319, a question the user dismissed with Esc leaves no result. As of `agy` 1.5.16, both answered and Esc-skipped `ask_question` calls send `PostToolUse` with an empty `error` string, so `answer` reports that the call returned. A `turn_end` event is a lead observation that ends a turn for the binding's provider (the table under [Which observations end a turn](#which-observations-end-a-turn)), including a follower-produced one: its `source_event` says so (`task_complete`, `session_status`, `agy_status`). An event reports that a turn ended, never that it succeeded; an `attempt_outcome` event carries the observation's `error_code` when it has one. A `request` event is a lead observation that asks the user for something, classified as [request groups](#requests-are-evidence-not-a-pending-state-service) are: an `approval_requested` (a permission prompt), a `tool_preflight` of a [blocking question](#requests-are-evidence-not-a-pending-state-service) or of a permission tool (Codex's `request_permissions`; `protocol/v2.json`'s `tool_classification` names them all), a nonblocking question's publication (its accepted `tool_result`; the preflight is only an attempt), an `elicitation_requested`, or a `notice`, which Attention records from Claude Code's `Notification` hook when its `notification_type` is `permission_prompt`, `elicitation_dialog` or `elicitation_url_dialog`. It carries `request_kind`, the `kind` of its group in `inspect`'s lifecycle `requests` (`approval`, `permission`, `question`, `elicitation` or `notice`), and a question's `question_mode`. A `question` or `permission` request carries `tool_name`, and `tool_call_id` when the hook named the call; an `approval` request carries `tool_name` when the hook named the tool, and never `tool_call_id`, so `tool_name` is what tells a permission prompt for `Bash` from the one raised for `AskUserQuestion`; an `elicitation` or `notice` request carries neither. Any other tool result, an elicitation's selection, an automatic denial and a generic tool's call are no request events. One prompt on the screen can be more than one request event: Claude Code (as of 2.1.319) raises a permission request for its own question dialog, so an `AskUserQuestion` call is a `question` request and then an `approval` request for the same tool, and it can send a `notice` for a permission prompt it is showing. A request event says that the agent asked, not that the request is still open: read the binding's requests with `inspect`, or wait for `answer --call` on a question. As of Codex 0.166.0, a `request_user_input` call outside Plan mode is such a case: its PreToolUse hook runs, so it is a `question` request, then the call fails without showing the question, and no `answer` follows. A sub-agent's permission prompt is no `request` event, and neither is an Agy lead's command permission prompt: as of `agy` 1.5.25 it runs no hook, and on macOS it shows only as the lead's `notify` ([accepted limitations](accepted-limitations.md#an-agy-permission-prompt-is-seen-only-from-its-status-databases)). No event carries prompt or reply text.

The cursor is opaque, and tied to the scope and the filter set (`--for` and `--call`) it was taken under: reusing one under a different scope or filter set is a usage error, because observations the first set passed over are already inside it. Diffing is by observation id, not timestamp, so an observation stamped below the cursor's newest stamp — a follower's end, stamped just after an earlier record of its turn or of the turns before it — is still reported while its pool retains it, and each retained observation is reported once across a chain.

Outcomes are in `result.outcome`:

| Outcome | Meaning | `result.cursor` |
|---|---|---|
| `baseline` | The starting position; no events. | The position. |
| `events` | At least one waited-for event since the cursor. Non-matching observations advance the cursor without being reported. | Advance past everything seen. |
| `timeout` | `--timeout-ms` (default 0: one read) passed with no waited-for event. A complete answer (exit 0). | Advanced to the last read, so a wait loop does not re-scan. |
| `gap` | Retention moved past the cursor: a pool's retention floor moved since the cursor or since the last read of a blocking call, a lifecycle file or prompt record that was there at the cursor is gone, or the prompt record no longer holds an answer the cursor knew. What was stored and evicted inside that window may never be reported, so a wait that crosses an eviction answers `gap` rather than a survivors-only `timeout`; re-baseline and wait again. | `null`. Take a fresh baseline. |
| `binding_replaced` | The claim no longer names the launch, or the pointer selects another binding; `result.current_binding_id` names the replacement when one is selected. Observe never follows it. | `null`. |
| `unavailable` | The claim, pointer, binding, a lifecycle file or the prompt record could not be read, is invalid, or declares a future schema. | The latest position successfully read — the input cursor after a single read — so the caller retries from there. |

Exit 0 for `baseline`, `events` and `timeout`; 1 for `gap`, `binding_replaced` and `unavailable`; 2 for a bad scope, cursor or flag combination, as with `inspect`. The deadline is checked between reads of the record files, which are small and bounded, so an answer can land shortly after it. Observe is not a wake mechanism and not an input channel: it exits when it answers, and what a caller does on waking — including any granted input to a pane — is the caller's own.

### GUI view callback

```lua
attention.apply_to_config(config, {
  settled_title_fallback = false,
  on_view_change = function(change)
    -- Update application-owned presentation. Return promptly.
  end,
})
```

Initial/updated messages contain `kind`, GUI-local `window_id`, full `scope` and detached `view`. The view has every field `get_attention_view` returns except `frame`. Scope has address, launch and a launch or binding target. Scope-lost messages contain only `kind`, `window_id` and `previous_scope`. Window context is not source identity or control permission. An unpublished pane, or one no launch has claimed, never gets a fabricated v2 scope.

Each window has its own baseline, and messages are not ordered across windows: a pane moved from one window to another is `scope_lost` in one and `initial` in the other, in whichever order the two windows poll. A window counts as closed only when it is gone from both `wezterm.gui.gui_windows()` and `wezterm.mux.all_windows()`, so switching workspaces does not report the hidden panes as lost. A confirmed source replacement emits loss before initial; ending the same binding is an update. Fresh target selection can establish a degraded new binding view. Unavailable target selection retains the last established scope only as degraded context; it does not restore old facts. Lifecycle-only, confidence and floor changes count; spinner animation alone does not. Delivery follows cache refresh and configured acknowledgement, including in unfocused windows.

Registration is once per module. A repeated `apply_to_config` is named once in the WezTerm log and does not replace the callback. A successful normal configuration reload starts a fresh module baseline; a window override event alone does not. Callbacks are cooperative: exceptions and reentrant delivery are contained, but an infinite callback cannot be preempted. An error is logged as `on_view_change failed: <error>; future polls remain enabled`, once per distinct error and for at most 16 distinct errors. Schedule expensive work outside the poll. With title fallback disabled, polls do no process-title sampling, title-state comparison or title-only redraw/advice. Default rendering and review/acknowledgement remain supported.

### Executable application recipes

- `examples/reply-sink.mjs` stores exact supplied content and its full source scope in an application-owned file. It does not prove the last received delivery is the newest/current reply; a resolver must check identity and own its ordering/idempotency policy.
- `examples/follow-up.lua` consumes normalized publication facts, answer IDs, the latest prompt and per-window callbacks. Local dismissal updates presentation immediately and does not answer a provider question. It is optional: `examples/wezterm.lua` loads it only when the file exists beside it.
- `node examples/checkpoint.mjs /absolute/attention /absolute/socket /absolute/wezterm /absolute/checkpoint.json [LIMIT]` brackets topology with two socket binding queries, reading every row unless LIMIT is given. It reads an incomplete answer when every diagnostic names the panes it is about. A failed or truncated query, an incomplete answer no diagnostic explains, a pane the list shows that Attention could not probe or reads as not present, or socket rotation between the two queries preserves the old checkpoint; when a diagnostic caused it, the error names that diagnostic. A pane that closes between the list and the second query therefore costs that minute's save. Only the panes `wezterm cli list` shows are judged. A listed pane whose current row is in doubt (duplicate current rows, a `binding_conflict` about its session, a `binding_health` other than `valid`, an unconfirmed reader, or a row that differs between the two queries) is saved with `binding: null` and a `binding_unknown_reason`; null stays unknown, never "no agent". A `binding_conflict` whose session is the current row of exactly one listed pane, and that names no pane under another server, keeps that row with `binding_note` `conflict_resolved_by_topology` when the conflict is all that is wrong with it; a pane the conflict names through another row, such as a binding a resume replaced, keeps its own current row. `excluded_sessions` lists each session a restore must not add back, with its `reason`: `gone_before_capture` when the query before the list shows it active in a pane the list omits and neither query shows it active in a listed pane, and `bound_under_another_server` when its `binding_conflict` also names a pane under another server. A checkpoint of an earlier server is kept as `<file>.<incarnation_id>.json` before it is replaced, and the newest 20 of those stay. Topology uses explicit `--no-auto-start`; no identity hashing or private record paths are copied. The two query durations are reported in milliseconds.
- `node examples/inspect.mjs /absolute/attention /absolute/socket [LIMIT]` performs bounded discovery (100 rows unless LIMIT is given) followed by exact-scope inspections of the trusted current rows; the other current rows are listed as `uncertain` with a reason. Incomplete discovery stops before inspection; degraded or changed scope fails rather than following another occupant.
- `node examples/restore.mjs /absolute/checkpoint.json /absolute/attention /absolute/socket /absolute/wezterm [--apply]` prints a plan to bring back a checkpoint of a server that is gone; with `--apply` it opens the plan through the socket and types each resume line. It is the only recipe that acts on panes, and it acts only on panes it opened in the same run: new windows, tabs and splits rebuilt from the recorded rectangles (a zoomed tab's pane from its neighbours), each in its recorded directory when that directory exists here; a pane whose directory is gone, or whose URL names another host, opens in the default directory. Tab titles, the active pane and zoom use `cli list` fields and `set-tab-title` from WezTerm 20230408-112425-69ae8472 and `zoom-pane` from 20240127-113634-bbcac864; when `cli list` gives no `is_zoomed`, restore opens a zoomed tab as a chain of splits, and a command WezTerm refuses is reported as `presentation_failed`. A resume line is `claude --resume <id>` or `codex --no-daemon resume <id>` (as of Claude Code 2.1.319 and Codex 0.166.0) after `env CLAUDE_CONFIG_DIR=<dir>` or `env CODEX_HOME=<dir>` from the row's `config_dir`, or after `env -u` of that variable when the row has none, and it is typed without Enter. No line is typed for a pane whose binding is unknown or ended, a session running in a listed pane of the target, a provider other than Claude Code or Codex, a session id that is not a plain identifier or starts with `-`, a `config_dir` that is not a clean absolute path, a row whose transcript file does not name its session, a directory that no longer exists, a binding with no directory in a pane whose own directory is unknown or gone, or a line with a Unicode control character (C0, DEL or C1) from a caller's own line builder. Active sessions of the checkpointed server that the checkpoint lacks open as new tabs when one current row holds each, it gets a line by these rules in its recorded directory, and the checkpoint's `excluded_sessions` does not list it. The others are listed in `added` as `not_added` with a reason (an `excluded_sessions` entry's own), or as `already_running`. When the realm cannot be read, none is added: the plan's `added_unavailable` says so, and `--apply` prints an `added_unavailable` line first, counts it as a failure and exits 1. A checkpoint of the running server is refused, naming the earlier servers' checkpoints, newest first. `--apply` prints one JSON line per event: each pane created, each line staged, each retried split, each failure, and a final `done`. A spawn or split that fails or is uncertain, or a new server on the socket (a different socket file), stops the run and names every pane opened so far. A line that is refused (`line_refused`), fails to type (`type_failed`) or may have typed (`type_uncertain`) is reported, the run goes on, and the exit code is 1. As of WezTerm 20260905-195314-b99b1ca2, a split refused with "No space for split!" still leaves a pane in the mux that `cli list` does not show; restore retries such a split once without `--percent` and reports each refusal as `hidden_pane_possible`.

The Node process recipes use 10-second subprocess deadlines and an 8 MiB output budget. These are example I/O budgets, not agent-state thresholds. They retain failure instead of inferring absence. Checkpoint replacement uses a private temporary file plus rename; no cross-file atomicity or disk-durability guarantee is added. Tests supply synthetic topology/content and production CLI responses. None of these examples installs hooks, accesses the clipboard or grants controller permission; restore reproduces a recorded profile and chooses none.