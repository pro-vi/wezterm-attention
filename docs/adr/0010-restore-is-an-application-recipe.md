# ADR 0010: Restore is an application recipe; Attention never spawns a pane or sends input

- **Status:** Accepted
- **Date:** 2026-11-09
- **Amended:** 2026-12-20 — the Node checkpoint and restore recipes were retired from the core repository; the core principle stands.
- **Deciders:** maintainer

## Context

When a mux server stops, every agent in its panes stops with it. Attention's records still name each pane's agent session, its directory and its profile, and a reader of the launch post asked whether restore scripts come with Attention. Restoring means opening panes and typing a resume command into each, which is acting on panes. Attention's command and plugin record and draw; nothing in `src/` or `plugin/` spawns a pane or sends input to one, and the consumer guide says Attention "does not control the provider".

## Decision

Restore belongs outside Attention as an application recipe built on Attention's public records (`attention bindings`, `attention inspect`) and WezTerm's `cli`. Attention's command and plugin keep to recording and drawing: neither spawns a pane or sends input to one.

*(Amended 2026-12-20: the bundled Node checkpoint and restore example recipes under `examples/` were retired from the core repository; see [tombstones](../tombstones.md). External applications own checkpointing and restore directly.)*

## Rationale

An `attention restore` command was the alternative. It would make the record writer an actor on panes, so a fault in it could type into a pane, and every consumer would have to trust it with that. Keeping restore outside the command ensures acting code is owned by the application that invokes it, with its own policy (account launchers, permission flags, checkpoint retention), rather than coupling the record writer to pane control.

## Consequences

- Attention's command and plugin never spawn panes or send input to them.
- Attention's command gains nothing to keep restore working; a consumer that wants restore builds it on the public `attention bindings` and `attention inspect` contracts and stock WezTerm's `cli` (ADR 0007).
- Any checkpoint format and acting policy belong to the application, not to Attention's public contract.

## Revisit Triggers

- Several applications reimplement the same acting logic and drift apart, so a shared, versioned contract would cost less than copies.

## References

- [Consumer guide: executable application recipes](../consumer-guide.md#executable-application-recipes).
- [Tombstones](../tombstones.md) for the last tracked revision of the retired checkpoint and restore recipes.
