# ADR 0012: Every pane is read once per status interval, on a timer of the plugin's own

- **Status:** Accepted
- **Date:** 2026-12-24

## Context

WezTerm sends `update-status` for every title, progress report, modifier key and
tab switch, as well as on its timer (`update_title` in WezTerm source
`4fbd6b8e9`). Up to 1.22.0 each of those events read every pane's records on the
GUI thread. In one window with 116 agent panes a read opened about 1,440 files
and took 69 ms at the median, and events came twice a second.

## Decision

- **A window's panes are all read once per `status_update_interval`.** After a
  read the window is left alone for at least as long as the read took, up to an
  interval.
- **An event in between reads only what cannot wait:** the pane the user is
  looking at, and a pane whose activity has expired.
- **The plugin wakes itself.** WezTerm's own timer stops in a window where nothing
  changes and no Lua code sets a status text.
- **`attention.poll` follows the same rule.** `fresh = true` reads every pane now,
  for a caller about to read the views.

## Consequences

Positive:

- Polling took 6 % of the GUI thread's time in that window, where a read at each
  of the same events would have taken 10 %. More events add no full reads.

Negative:

- A tab the user is not in can show a change up to one interval late. With an
  interval of 1.5 s, a change at a random moment waited 0.85 s on average, against
  0.66 s before.
- A window nobody touches is read as often as a busy one.
- Polls overlap, because listing a folder, asking a window for its focus and
  running a command each let another event in. So reads are numbered, an older one
  never replaces what a newer one cached, and code added to a poll has to hold
  when another poll runs in the middle of it.
- While an `on_view_change` callback waits, other polls tell it nothing, and the
  next full read tells what differs by then. Queueing their messages was tried and
  removed: it could keep the callback, and its window's events, from ending.

## Revisit Triggers

- WezTerm lets Lua watch files, or wait for a change without a timer.
- A full read passes 100 ms at the median, or polling 10 % of the GUI thread's
  time, in a real window.

## References

- `poll_due_windows`, `run_poll_timer`, `poll_between_reads` and `M.poll` in
  `plugin/runtime.lua`
- [How often `attention.poll` reads](../configuration.md#how-often-attentionpoll-reads)
- The specs of when a window's panes are read, from "a burst of events reads a
  window's panes once" on, in `tests/lua/auto_clear_spec.lua`
