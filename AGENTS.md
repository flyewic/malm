# Malm Agent Guide

Read this file first before making any changes.

## Project Summary

Malm is a fast, Nix-backed dev environment manager with pluggable backends written in Rust:

- **`malm-core`** (`crates/malm-core`): Pure Rust domain logic with zero I/O (version specs and prefix matching, `malm.toml` and `malm.lock` schemas, hierarchical config merging, `EnvPatch` / `EnvState` diff and revert state machine, comment-preserving `malm.toml` edits, shell codegen for bash/zsh/fish, `blake3` env keys).
- **`malm-backend`** (`crates/malm-backend`): `Backend` and `VersionIndex` traits plus `BackendRegistry`.
- **`malm-backend-nix`** (`crates/malm-backend-nix`): Nix backend with Nixhub v2 index client, local disk cache, direct store-path realization, `symlinkJoin` fallback, and `mkShell` env capture for `[libraries]`.
- **`malm-engine`** (`crates/malm-engine`): Config discovery, lockfile sync, env cache, `hook-env` fast path, and command orchestration (100% testable with a mock backend).
- **`malm`** (`apps/malm`): Thin `clap` CLI binary.

## Non-Negotiable Rules

1. **Respect crate layering** (enforced by `cargo run -p xtask -- deps`):
   - `malm-core` never depends on any other `malm-*` crate and stays 100% pure (zero I/O).
   - `malm-backend` depends only on `malm-core`.
   - `malm-backend-nix` depends only on `malm-core` and `malm-backend`.
   - `malm-engine` depends only on `malm-core` and `malm-backend`.
   - `malm` (`apps/malm`) wires everything together.
2. **Zero `unsafe`:** Workspace lint forbids `unsafe_code`.
3. **No silent panics:** `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout`, and `print_stderr` are denied in non-test code.
4. **Run `cargo run -p xtask -- check` before every commit:** Formatting, crate layering, `clippy -D warnings`, and all tests must pass cleanly.
