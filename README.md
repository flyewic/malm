# malm

Fast, Nix-backed dev environment manager with pluggable backends.

## Quick start

```toml
# malm.toml
[settings]
default_backend = "nix"
auto_build = false

[tools]
ripgrep = "15.2"
fd = "latest"

[libraries]
openssl = "3.6"
pkg-config = "latest"

[env]
RUST_LOG = "info"
```

Activate in your shell:

```sh
# zsh
eval "$(malm activate zsh)"

# bash
eval "$(malm activate bash)"

# fish
malm activate fish | source
```

Common commands:

```sh
malm init
malm use ripgrep@15.2 fd@latest
malm use --lib openssl@3.6 pkg-config@latest
malm install
malm shell node@22
malm x ripgrep@15.2 -- rg --version
malm search ripgrep
malm versions ripgrep
```

## Development

```sh
cargo run -p xtask -- check
```
