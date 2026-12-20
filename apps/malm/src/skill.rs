//! Built-in agent manual printed by `malm --skill`.

/// Self-contained Markdown skill/manual for AI coding agents driving `malm`.
pub(crate) const SKILL_MANUAL: &str = r#"# malm: Agent Skill Manual

`malm` is a fast, Nix-backed dev environment manager and task runner with pluggable backends and optional type-checked Luau scripting (`malm.luau`).
Use `--json` on any inspection or mutation command for structured machine-readable output.

## Core Commands

- `malm init [--luau]`: create a starter `malm.toml` (or `malm.luau` with `--luau`) in the current directory.
- `malm use <pkg[@ver]>...`: add/update tools in the nearest `malm.toml`, lock, and install.
  - Flags: `--lib` (add under `[libraries]`), `--backend <name>`, `--global` / `-g`.
  - Version syntax: `latest`, `20` (latest 20.x.y), `20.11` (latest 20.11.x), `20.11.1` (exact).
- `malm remove <name>...`: remove packages from `malm.toml` and `malm.lock`, then refresh cache.
  - Flags: `--tool`, `--lib`, `--global` / `-g`.
- `malm install`: resolve unlocked packages, update `malm.lock`, realize backends, populate cache.
- `malm update [pkg...]`: re-resolve version prefixes against backend indexes and rebuild.
- `malm list` (alias `ls`): list tools and libraries declared in the active environment, with requested/locked versions and source configs.
- `malm run <task> [args...] [-- <passthrough...>]`: run a task (and its DAG dependencies) inside the project's resolved environment.
  - Flags: `--dry-run`, `--yes` / `-y` (skip `confirm` prompts), `--no-deps`.
  - Positional args or `name=value` pairs bind to `{{name}}` placeholders in task commands; trailing `-- ...` args forward as `$@`.
- `malm tasks [--all]`: list tasks declared in `malm.toml` or `malm.luau` (`--all` includes `private = true` tasks).
- `malm check`: validate `malm.toml`, statically typecheck `malm.luau`, and verify the task dependency graph is acyclic.
- `malm types`: print `malm.d.luau` type definitions for `luau-lsp` (e.g. `malm types > malm.d.luau`).
- `malm shell <pkg[@ver]>...`: launch an ephemeral interactive subshell with those packages.
- `malm x <pkg[@ver]>... -- <cmd> [args...]`: run a one-off command in an ephemeral environment.
- `malm search <query>` / `malm versions <pkg>`: query backend package index (Nixhub v2).
- `malm doctor`: inspect discovered configs, cache status, active hash, and backends.
- `malm clean`: granular cache cleanup.
  - Flags: `--dry-run`, `--stale`, `--ephemeral`, `--older-than <dur>`, `--index`, `--repo <path>`, `--ignore <path>`, `--all`, `--nix-gc`.
- `malm activate <bash|zsh|fish>`: print shell hook script.
- `malm completions <bash|zsh|fish>`: print shell tab completions.

## Configuration (`malm.toml`, `malm.luau`, and `~/.config/malm/config.toml`)

Hierarchical discovery: global `~/.config/malm/config.toml` -> parent `malm.toml`/`malm.luau` -> closest `malm.toml` -> closest `malm.luau`.
When a directory contains both `malm.toml` and `malm.luau`, `malm.toml` applies first and `malm.luau` overlays on top.
Security: `auto_build` and `[gc]` are honored ONLY in the global config, high-risk env vars (`LD_PRELOAD`, `PATH`, `PROMPT_COMMAND`, `NIX_CONFIG`, etc.) are blocked in `[env]`, and `malm.luau` runs inside a metered, sandboxed Luau VM with static typechecking before execution. `hook-env` hashes raw bytes and never executes `malm.luau` on cache hits.

### Declarative `malm.toml`

```toml
[settings]
default_backend = "nix"
auto_build = false # global-only

[tools]
ripgrep = "15.2"
node = "22"

[libraries]
openssl = "3.6"
pkg-config = "latest"

[env]
RUST_LOG = "info"

[tasks.fmt]
desc = "Check formatting"
run = "cargo fmt --all -- --check"

[tasks.test]
desc = "Run test suite"
depends = ["fmt"]
run = ["cargo test --workspace"]
env = { RUST_BACKTRACE = "1" }

[gc] # global-only
enabled = false
interval = "24h"
stale = true
ephemeral_older_than = "7d"
older_than = "30d"
index_older_than = "14d"
nix_gc = false
ignore_repos = ["~/Projects/malm"]

[[gc.rules]]
path = "/tmp"
older_than = "1d"
```

### Programmable `malm.luau` (Type-Checked Luau)

`malm.luau` receives a read-only `args` global (`{ os, arch, profile }`) and must return a `MalmConfig` table.

```luau
--!strict
local libraries: { [string]: ToolSpec } = {
    openssl = "3.6",
    ["pkg-config"] = "latest",
}

if args.os == "linux" then
    libraries.alsa = "1.2"
end

local tasks: { [string]: TaskSpec } = {
    fmt = {
        desc = "Check formatting",
        run = "cargo fmt --all -- --check",
    },
    build = {
        desc = "Build binary",
        depends = { "fmt" },
        args = {
            { name = "profile", default = "debug", desc = "Cargo profile" },
        },
        run = "cargo build --profile {{profile}}",
    },
}

local cfg: MalmConfig = {
    tools = { ripgrep = "15.2", fd = "latest" },
    libraries = libraries,
    env = { RUST_LOG = "info" },
    tasks = tasks,
}

return cfg
```

## Tips for Agents

- Prefer `malm --json doctor`, `malm --json check`, `malm --json tasks`, `malm --json run <task> --dry-run`, `malm --json install`, `malm --json clean --dry-run`, `malm --json search <q>`, and `malm --json versions <pkg>` when parsing output programmatically.
- Run `malm check` after editing `malm.toml` or `malm.luau` to catch Luau type errors, unknown fields, and task dependency cycles immediately.
- Use `malm run <task> --yes` in non-interactive sessions when a task sets `confirm = true`.
- Use `malm x <pkg>@<ver> -- <cmd>` to run a tool at a specific version without modifying `malm.toml`.
- `malm clean --dry-run` is safe and never deletes files.
"#;
