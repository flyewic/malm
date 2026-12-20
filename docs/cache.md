<!-- aliases: shared-cache, sccache -->
# cache

Global shared build-cache settings (honored only in `~/.config/malm/config.toml`).

Project `malm.toml` files cannot set `[cache]`, keeping untrusted repos from redirecting compiler wrappers or cache directories. Project `[env]` can still override individual variables (for example, `RUSTC_WRAPPER = ""` to opt out of `sccache`).

## Fields

| Field | Type | Description |
| --- | --- | --- |
| `root` | `string` | Base directory for shared caches (defaults to `<cache_dir>/shared`) |
| `sccache.enabled` | `boolean` | Export `RUSTC_WRAPPER=sccache`, `SCCACHE_DIR`, and optional `SCCACHE_CACHE_SIZE` |
| `sccache.dir` | `string` | Override `SCCACHE_DIR` (defaults to `<root>/sccache`) |
| `sccache.size` | `size` | Optional `SCCACHE_CACHE_SIZE` cap (base-1024 units, e.g. `"500M"`, `"10G"`) |
| `cargo.target_dir` | `string` | `CARGO_TARGET_DIR` mode: `"off"` (default), `"shared"`, or `"per_parent"` |
| `cargo.dir` | `string` | Override base path for shared `CARGO_TARGET_DIR` (defaults to `<root>/cargo-target`) |
| `cargo.home` | `boolean` | Export `CARGO_HOME=<root>/cargo` to centralize Cargo registry and git caches |
| `go` | `boolean` | Export `GOCACHE=<root>/go-build` and `GOMODCACHE=<root>/go-mod` |
| `uv` | `boolean` | Export `UV_CACHE_DIR=<root>/uv` |
| `pip` | `boolean` | Export `PIP_CACHE_DIR=<root>/pip` |
| `npm` | `boolean` | Export `NPM_CONFIG_CACHE=<root>/npm` |

## Example

```toml
[cache]
go = true
uv = true

[cache.sccache]
enabled = true
size = "10G"

[cache.cargo]
target_dir = "off" # set "shared" or "per_parent" for worktrees
```
