# ADR 0003: Agent-friendly host and feature isolation

- Status: accepted
- Date: 2026-08-29

## Context

Wren's crate DAG already keeps the deterministic core free of I/O. Product
behavior still accumulated as match arms and inventories in shared TUI roots
(`NATIVE_COMMANDS`, `CUSTOM_EX_PLUGINS`, `impl App` in `app/commands.rs`).
Agents copy the nearest working pattern, so those shared roots become the
default place to add Git, LSP, pickers, and debug workflows.

## Decision

Wren follows five host rules, enforced by layout, the compiler, and CI:

1. The conventional path requires fewer decisions than a shortcut.
2. Forbidden dependencies fail mechanically.
3. Every durable value has one obvious writer.
4. New product work adds isolated files rather than branches in shared roots.
5. Exceptions are narrow, explicit, and reviewed as architecture changes.

The public nouns are Feature, Entrypoint, Client, Host, and Package Boundary.

- `wren-host` names the contract and never imports `wren-tui`.
- Application features live under `crates/wren-tui/src/features/<name>/` with a
  reserved `entrypoint.rs`.
- The TUI build discovers those entrypoints; adding a feature does not edit a
  shared command inventory.
- `DurableClientState` mutates only through `apply`.
- `scripts/architecture-check.py` plus `scripts/layer-check.py` fail forbidden
  edges. Reviewed exceptions live in `architecture/exceptions.toml`.

## Alternatives rejected

- Keep a single `NATIVE_COMMANDS` table: shortest path for humans, but every
  product command becomes a shared-root edit.
- Runtime plugin scan of the filesystem: unnecessary for a compiled editor and
  would hide missing features until process start.
- Moving the whole `App` type behind `dyn Host` in one step: too large a
  behavior change; the typed `Host` trait documents the box while handlers
  still receive `App` as the host implementation.
