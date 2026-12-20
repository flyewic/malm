# AGENTS.md

`malm` manages dev environments with pluggable backends (Nix, Aqua, Homebrew) and optional Luau configs.

## Layout

- `crates/malm-core`: Pure domain types and state machines (configs, lockfiles, versions, `EnvPatch`/`EnvState`, shell codegen, `[cache]`, `[gc]`, tasks, `blake3` keys). No I/O.
- `crates/malm-backend`: `Backend` and `VersionIndex` traits, `BackendRegistry`, and shared archive/checksum helpers.
- `crates/malm-backend-nix`: Nix backend (Nixhub v2 client, local index cache, store-path realization, `symlinkJoin` fallback, `mkShell` capture for `[libraries]`).
- `crates/malm-backend-aqua`: Aqua registry backend.
- `crates/malm-backend-brew`: Homebrew bottle backend.
- `crates/malm-script`: Sandboxed Luau VM (`ruau`) for `malm.luau` configs and scripted tasks.
- `crates/malm-engine`: Config discovery, lockfile sync, env cache, `hook-env` fast path, GC, and command orchestration.
- `apps/malm`: CLI binary (hand-rolled arg parser, no `clap`), completions, and docs-driven `malm explain` built from `docs/*.md`.
- `xtask`: Repo checks (`check`, `deps`).

## Rules

- Run `cargo run -p xtask -- check` before committing. It checks `cargo fmt`, crate layering, `clippy --all-targets -- -D warnings`, and all workspace tests.
- Crate layering is enforced by `xtask/src/deps.rs`:
  - `malm-core` depends on no workspace crates and only non-dev external crates listed in `CORE_EXTERNAL_DEPS`.
  - `malm-backend` and `malm-script` depend only on `malm-core`.
  - `malm-backend-{aqua,brew,nix}` depend only on `malm-core` and `malm-backend`.
  - `malm-engine` depends only on `malm-core`, `malm-backend`, and `malm-script`.
  - `apps/malm` wires them together.
  - Every crate must keep `[lints] workspace = true`.
- Workspace lints forbid `unsafe_code` and deny `clone_on_ref_ptr`, `rc_buffer`, `rc_mutex`, `await_holding_lock`, `todo`, `unimplemented`, `unwrap_used`, `expect_used`, `panic`, `dbg_macro`, `print_stdout`, and `print_stderr` (with test allowances in `clippy.toml` for panics, prints, and indexing). Suppress lints locally with `#[expect(lint, reason = "...")]`, not `#[allow]`.
- Keep global-only settings (`auto_build`, `[gc]`, `[cache]`) out of `apply_project_layer`.
- `hook-env` must stay off the Luau VM and heavy work on cache hits.
- Adding or changing `docs/*.md` updates `malm explain` automatically via `apps/malm/build.rs`.
