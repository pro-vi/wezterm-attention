# End-to-end checks for Attention

Use a disposable local checkout. Run `sh scripts/install-cli.sh` there and
check the commit with `bin/attention --version`. The command on `PATH` can
point to a different checkout. The checks below use synthetic events and
temporary state.

## Run a focused check

Run `cargo test --test lifecycle_spec <name> -- --exact` with a full name
from the table. The delivery check invokes the CLI with a real consumer
process. The other checks call the library to control event times and writes.

| Action | Check | What to verify |
| --- | --- | --- |
| Deliver content to a consumer | `hook_consumer::admitted_content_is_transient_scoped_and_runs_after_locks_release` | Only requested content reaches the consumer. It stays out of state files. |
| Retry a tool call | `same_claim_event_reaches_snapshot` | The retry preserves the badge and snapshot. |
| Type again while a Stop check runs | `hold_check::a_same_turn_prompt_committed_during_quiet_check_supersedes_the_stop` | The old Stop is superseded and its quiet note stays off the activity. |
| Replace the binding during a check | `hold_check::binding_rotation_during_hold_check_cannot_follow_new_occupant` | The old hook has no admitted scope or confirmed end. |
| Resume observation after eviction | `observe::retention_past_the_cursor_is_a_gap_not_the_survivors` | The reply reports a gap. |
| Return to work after an earlier permission request was evicted | `claude_esc_turn_end::a_permission_wait_cannot_cross_a_gap_that_may_hide_another_request` | The second notification stays visible when either request could explain the wait. |
| Replace a permission notification before the follower writes | `claude_esc_turn_end::a_permission_wait_checks_the_pinned_activity_before_opening_history` | The follower reads the lifecycle history only if the activity id still matches. |
| Stop with unreadable history | `a_stop_cannot_quarantine_an_unreadable_history` | The hook reports a partial write and leaves the path intact. |
| Claude Stop with a newer activity or clear schema | `turn_endings::a_stop_checks_activity_and_clear_before_opening_history` | The hook reports the schema error without opening the lifecycle history. |
| Codex Interrupt without a snapshot and with a newer activity or end schema | `turn_endings::an_interrupt_without_a_snapshot_checks_activity_and_end_before_opening_prompts` | The hook reports the schema error without opening the prompt record. |

Run `cargo test --lib failure_of_snapshot_write_reports_partial_state`
to fail individual writes. A fresh Antigravity Stop must be on disk before
its execution number is saved. When repairing a missing number, the number
must be saved before new history can evict the Stop.

## Run the full suite

Run `sh tests/gate.sh` with no controlling terminal. It also checks shell
startup and claim publication, the Lua view with and without a built writer,
and the provider fixtures. The second Lua run requires the built writer
to be present in this checkout at the start. Check the gate's skip messages
before claiming live provider or GUI coverage.
