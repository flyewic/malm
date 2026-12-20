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
malm clean --dry-run
malm clean --older-than 30d --ephemeral --ignore ~/Projects/malm
```

### Automatic granular cleanup (`~/.config/malm/config.toml`)

```toml
[gc]
enabled = true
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

## Development

```sh
cargo run -p xtask -- check
```
