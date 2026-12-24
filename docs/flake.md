<!-- aliases: devshell, dev_shell -->
# flake

Import a Nix flake `devShell` as the base environment so `malm` can replace `nix develop` with instant cached `cd` activation, GC-rooted store paths, and composable `[tools]`, `[libraries]`, `[env]`, and `[cache]` layers.

## Fields

| Field | Type | Description |
| --- | --- | --- |
| `dev_shell` | `string` | Flake `devShell` reference (e.g. `".#default"`, `"."`, `"github:org/repo#dev"`) |
| `watch` | `string[]` | Extra project-relative files hashed for cache invalidation (e.g. `["rust-toolchain.toml"]`) |
| `shell_hook` | `boolean` | Evaluate `shellHook` once at build time and capture its exported env diff (default: `false`; honored on explicit `malm install` or when `[settings].allow_shell_hook = true` in `~/.config/malm/config.toml`) |

## Behavior

- **Capture & GC roots:** `malm` evaluates `nix print-dev-env --profile <gcroots>/<env_key>/dev-shell --json <ref>`, strips Nix/stdenv internal variables and stdenv's non-interactive `bash` from `PATH`, and caches the resulting `EnvPatch`.
- **Locking:** `flake.lock` remains the single source of truth; no `devShell` entries are duplicated into `malm.lock`.
- **Invalidation:** Sibling `flake.nix` and `flake.lock` are hashed on the `hook-env` fast path, plus any paths listed in `watch`.
- **Layering:** Flake `devShell` applies first; `[tools]`, `[libraries]`, `[cache]`, and `[env]` layer on top.
- **Auto-detect:** Setting `auto_flake = true` in `~/.config/malm/config.toml` detects bare `flake.nix` directories without `malm.toml`/`malm.luau` and prompts you to run `malm install` once before activating on `cd`.

## Example

```toml
[flake]
dev_shell = ".#default"
watch = ["rust-toolchain.toml"]
shell_hook = false
```

Or in `malm.luau`:

```lua
malm.use_flake(".#default", {
    watch = { "rust-toolchain.toml" },
})
```
