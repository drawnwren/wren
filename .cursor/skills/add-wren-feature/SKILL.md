---
name: add-wren-feature
description: Add product behavior to Wren as an isolated feature with a reserved entrypoint instead of editing shared inventories.
---

# Add a Wren feature

Wren assumes a narrow prompt and a few nearby files. The locally obvious change must be the globally correct change.

## Conventional path

1. Create `crates/wren-tui/src/features/<name>/`.
2. Add reserved `entrypoint.rs` declaring `ENTRYPOINT`, `COMMANDS`, and `EX_COMMANDS`.
3. Add `mod.rs` with the implementation. Do not register the feature in `lib.rs` or a shared command table; `build.rs` discovers folders that contain both files.
4. Keep durable client writes on `DurableClientState::apply`.
5. Do not import another feature. If you need a workspace primitive, use `crate::host::workspace`.

## Mechanical failures

`python3 scripts/architecture-check.py` and `python3 scripts/layer-check.py` must stay green. New exceptions belong in `architecture/exceptions.toml` and are architecture changes.

## Do not

- Add product commands to `crates/wren-tui/src/lib.rs`
- Reintroduce `NATIVE_COMMANDS` or `CUSTOM_EX_PLUGINS`
- Import `wren-tui` from `wren-host` or other framework crates
