# Tombstones

Retired material, newest first. Each entry says what it was, why it went, what to read instead, and how to get the last text back.

## 2026-12-20 · examples/checkpoint.mjs, examples/restore.mjs, tests/javascript/restore_recipe.mjs

- **Was:** Node application recipes that saved a WezTerm mux checkpoint (`examples/checkpoint.mjs`) and planned or applied pane restoration after a mux restart (`examples/restore.mjs`), with their unit test (`tests/javascript/restore_recipe.mjs`).
- **Why:** retired from the core repository so Attention stays focused on recording and presentation; [ADR 0010](adr/0010-restore-is-an-application-recipe.md) keeps the core principle that restore belongs to external applications.
- **Now:** `examples/inspect.mjs` for bounded discovery and exact-scope inspection, and [Consumer guide](consumer-guide.md) for the `attention bindings` and `attention inspect` contracts.
- **Last text:** `git show v1.21.0:examples/checkpoint.mjs`, `git show v1.21.0:examples/restore.mjs`, `git show v1.21.0:tests/javascript/restore_recipe.mjs`
- **Reopen when:** multiple downstream applications duplicate the same restore logic and need a shared contract (see [ADR 0010](adr/0010-restore-is-an-application-recipe.md#revisit-triggers)).

## 2026-12-20 · tests/fixtures/v2/check.py, tests/fixtures/consumer-migration/, pre-ADR-0002 subagent_* kinds

- **Was:** an independent Python protocol validator (`tests/fixtures/v2/check.py`), a 0.6-to-v2 consumer migration fixture suite (`tests/fixtures/consumer-migration/`), and pre-1.0 per-child sub-agent record kinds (`subagent_presence`, `subagent_clear`, `subagent_retention_floor`).
- **Why:** Rust (`src/protocol.rs`) and Lua (`plugin/protocol.lua`) already cross-validate the shared protocol fixtures (`tests/fixtures/v2/protocol-cases.json`), and pre-`children.json` per-child files belong to pre-1.0 builds only.
- **Now:** `protocol/v2.json` (`child_presence_set`), `tests/rust/claim_publish_spec.rs`, and `tests/lua/auto_clear_spec.lua`.
- **Last text:** `git show v1.21.0:tests/fixtures/v2/check.py`, `git show v1.21.0:tests/fixtures/consumer-migration`
- **Reopen when:** a third runtime validator is introduced.

## 2026-10-09 · docs/reviews/2026-09-08-attention-hook-map.md

- **Was:** a table of every Claude Code, Codex and Pi hook name beside what Attention recorded for it, written 2026-09-08 and last updated 2026-09-23 (Claude Code 2.1.266, Codex 0.153.4, Pi 0.84.4).
- **Why:** no file linked to it, and it predates the held turn end and quiet completion, which it never mentions.
- **Now:** `docs/record-contract.md` for which events are recorded, and `attention hooks describe --provider <provider>` for the hooks Attention registers.
- **Last text:** `git show v1.0.0:docs/reviews/2026-09-08-attention-hook-map.md`
- **Reopen when:** not recorded.
