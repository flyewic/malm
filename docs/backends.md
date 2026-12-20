<!-- aliases: backend, nix, aqua, brew, homebrew -->
# backends

Pluggable package backends supported by `malm` (`nix`, `aqua`, and `brew`).

## Fields

| Backend | Kinds | Description |
| --- | --- | --- |
| `nix` | `tools, libraries` | Default Nix backend via Nixhub v2 index and direct store-path realization (requires `nix` on PATH) |
| `aqua` | `tools` | Zero-prerequisite prebuilt binaries from `aquaproj/aqua-registry` + GitHub Releases with HTTPS + SHA-256/SHA-512 checksum pinning |
| `brew` | `tools, libraries` | Linux (`x86_64`/`aarch64`) Homebrew bottles from `formulae.brew.sh` + `ghcr.io` with mandatory SHA-256 verification, pinned transitive dependency pouring, closure-keyed content-addressed prefixes, and ELF RPATH/interpreter + pkg-config relocation (no `brew` CLI; `patchelf` required) |

## Example

```toml
[settings]
default_backend = "aqua"

[tools]
ripgrep = "14.1"
jq = { version = "latest", backend = "brew" }

[libraries]
openssl = { version = "latest", backend = "brew" }
```
