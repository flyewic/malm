//! Built-in agent manual printed by `malm --skill`.

/// Self-contained Markdown skill/manual for AI coding agents driving `malm`.
pub(crate) const SKILL_MANUAL: &str = r#"# malm: Agent Skill Manual

`malm` is a fast, Nix-backed dev environment manager with pluggable backends.
Use `--json` on any inspection or mutation command for structured machine-readable output.

## Core Commands

- `malm init`: create a starter `malm.toml` in the current directory.
- `malm use <pkg[@ver]>...`: add/update tools in the nearest `malm.toml`, lock, and install.
  - Flags: `--lib` (add under `[libraries]`), `--backend <name>`, `--global` / `-g`.
  - Version syntax: `latest`, `20` (latest 20.x.y), `20.11` (latest 20.11.x), `20.11.1` (exact).
- `malm remove <name>...`: remove packages from `malm.toml` and `malm.lock`, then refresh cache.
  - Flags: `--tool`, `--lib`, `--global` / `-g`.
- `malm install`: resolve unlocked packages, update `malm.lock`, realize backends, populate cache.
- `malm update [pkg...]`: re-resolve version prefixes against backend indexes and rebuild.
- `malm shell <pkg[@ver]>...`: launch an ephemeral interactive subshell with those packages.
- `malm x <pkg[@ver]>... -- <cmd> [args...]`: run a one-off command in an ephemeral environment.
- `malm search <query>` / `malm versions <pkg>`: query backend package index (Nixhub v2).
- `malm doctor`: inspect discovered configs, cache status, active hash, and backends.
- `malm clean`: granular cache cleanup.
  - Flags: `--dry-run`, `--stale`, `--ephemeral`, `--older-than <dur>`, `--index`, `--repo <path>`, `--ignore <path>`, `--all`, `--nix-gc`.
- `malm activate <bash|zsh|fish>`: print shell hook script.
- `malm completions <bash|zsh|fish>`: print shell tab completions.

## Configuration (`malm.toml` and `~/.config/malm/config.toml`)

Hierarchical discovery: global `~/.config/malm/config.toml` -> parent `malm.toml` -> closest `malm.toml`.
Security: `auto_build` and `[gc]` are honored ONLY in the global config, and high-risk env vars (`LD_PRELOAD`, `PATH`, `PROMPT_COMMAND`, `NIX_CONFIG`, etc.) are blocked in `[env]`.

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

## Tips for Agents

- Prefer `malm --json doctor`, `malm --json install`, `malm --json clean --dry-run`, `malm --json search <q>`, and `malm --json versions <pkg>` when parsing output programmatically.
- Use `malm x <pkg>@<ver> -- <cmd>` to run a tool at a specific version without modifying `malm.toml`.
- `malm clean --dry-run` is safe and never deletes files.
"#;
