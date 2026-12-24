<!-- aliases: toml, config -->
# malm.toml

Declarative project (`malm.toml`) and global (`~/.config/malm/config.toml`) configuration schema.

## Fields

| Field | Type | Description |
| --- | --- | --- |
| `[settings].default_backend` | `string` | Default backend for packages without an explicit backend (default: `"nix"`) |
| `[settings].default_task` | `string` | Task run when `malm run` is invoked without a task name; must be declared in `[tasks]` or `malm.luau` |
| `[settings].auto_build` | `boolean` | Auto-build environments on `cd` (honored only in `~/.config/malm/config.toml`) |
| `[settings].auto_flake` | `boolean` | Detect bare `flake.nix` directories without `malm.toml`/`malm.luau` (honored only in `~/.config/malm/config.toml`; requires one-time `malm install`) |
| `[settings].allow_shell_hook` | `boolean` | Allow `[flake].shell_hook = true` during `auto_build` on `cd` (honored only in `~/.config/malm/config.toml`) |
| `[settings].nixhub_url` | `string` | Custom HTTPS Nixhub v2 base URL (honored only in `~/.config/malm/config.toml`; overridden by `MALM_NIXHUB_URL`) |
| `[flake]` | `table` | Import a Nix flake `devShell` as the base environment (see `malm explain flake`) |
| `[tools]` | `table` | CLI tools added to `PATH`, e.g. `ripgrep = "15.2"`, `{ version = "15.2", backend = "nix" }`, or `{ flake = "nixpkgs#nixfmt" }` |
| `[libraries]` | `table` | Native libraries exposed via `PKG_CONFIG_PATH`, headers, and link flags (supports version specs or `{ flake = "..." }`) |
| `[env]` | `table` | Environment variables (`KEY = "value"`); blocked/reserved keys are rejected |
| `[tasks.<name>]` | `table` | Declarative task (`desc`, `depends`, `run`, `env`, `dir`, `args`, `confirm`, `private`) |
| `[gc]` | `table` | Automatic cleanup policy (honored only in `~/.config/malm/config.toml`; see `malm explain gc`) |
| `[cache]` | `table` | Shared build-cache env injection (honored only in `~/.config/malm/config.toml`; see `malm explain cache`) |

## Example

```toml
[settings]
default_backend = "nix"
default_task = "test"

[tools]
ripgrep = "15.2"
fd = "latest"

[libraries]
openssl = "3.6"
pkg-config = "latest"

[env]
RUST_LOG = "info"

[tasks.test]
desc = "Run test suite"
run = "cargo test --workspace"
```
