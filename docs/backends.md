<!-- aliases: backend, nix, aqua -->
# backends

Pluggable package backends supported by `malm` (`nix` and `aqua`).

## Fields

| Backend | Kinds | Description |
| --- | --- | --- |
| `nix` | `tools, libraries` | Default Nix backend via Nixhub v2 index (with local `nixpkgs` flake fallback when offline/missing) and direct store-path realization; auto-falls back to `mkShellNoCC` when a library ships `nix-support/setup-hook` (requires `nix` on PATH). Override the index endpoint via `MALM_NIXHUB_URL` or global `[settings].nixhub_url` |
| `aqua` | `tools` | Zero-prerequisite prebuilt binaries from `aquaproj/aqua-registry` + GitHub Releases with per-platform (`linux`/`darwin`, `amd64`/`arm64`) HTTPS + SHA-256/SHA-512 checksum pinning in `malm.lock` |

## Example

```toml
[settings]
default_backend = "aqua"

[tools]
ripgrep = "14.1"
jq = { version = "1.7", backend = "nix" }
nixfmt = { flake = "nixpkgs#nixfmt" }
dev-rust = { flake = ".#dev-rust" }

[libraries]
openssl = { version = "3.6", backend = "nix" }
```
