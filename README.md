# malm

Fast, Nix-backed dev environment manager with pluggable backends.

## Quick start

```toml
# malm.toml
[settings]
default_backend = "nix"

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

### Building environments

malm never builds or applies a project's environment on its own. `cd` into a project, look at its
`malm.toml`, and run `malm install`. After the files change, run it again.

To build automatically instead, set `auto_build = true` under `[settings]` in the global
`~/.config/malm/config.toml`. Every `malm.toml` you `cd` into then takes effect without asking, so think
twice if you clone repos you don't trust. Projects can't turn this on themselves.

### `[env]` limits

Names that shells reserve (`path`, `UID`, ...) or that can hijack programs (`PATH`, `LD_PRELOAD`, ...) are
rejected. malm restores the previous value of exported variables when you leave a project, but it can't
see unexported shell variables with the same name, so those are lost.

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
malm cache gc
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
