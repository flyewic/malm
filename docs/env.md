<!-- aliases: environment, security -->
# env

Environment variable precedence, restoration semantics, and security restrictions.

## Fields

| Rule | Scope | Description |
| --- | --- | --- |
| Layer precedence | discovery | Global `~/.config/malm/config.toml` -> parent dirs -> closest `malm.toml` -> closest `malm.luau` |
| Blocked keys | security | High-risk vars (`PATH`, `LD_PRELOAD`, `LD_LIBRARY_PATH`, `DYLD_*`, `PROMPT_COMMAND`, `BASH_ENV`, `ENV`, `ZDOTDIR`, `NIX_CONFIG`, etc.) are rejected |
| Reserved keys | security | Shell-reserved names (`UID`, `EUID`, `PPID`, `PWD`, `SHLVL`, `IFS`, `path`, `status`, etc.) are rejected |
| Restoration | shell hook | Exported vars are saved and restored when leaving a project; unexported shell vars with the same name cannot be seen by `malm` |
| Auto-build | global only | `auto_build = true` is honored only in `~/.config/malm/config.toml`; project configs cannot enable it |
| Hook fast path | `hook-env` | Hashes raw `malm.toml`, `malm.luau`, and `malm.lock` bytes and never runs Luau on cache hits |

## Example

```toml
[env]
RUST_LOG = "info"
DATABASE_URL = "postgres://localhost:5432/dev"
```
