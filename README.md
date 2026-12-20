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
malm init                  # create starter malm.toml
malm init --luau           # create starter malm.luau (type-checked Luau)
malm use ripgrep@15.2 fd@latest
malm use --lib openssl@3.6 pkg-config@latest
malm install
malm list                  # list active tools and libraries
malm check                 # validate configs, typecheck malm.luau, check task DAG
malm tasks                 # list declared tasks
malm run test              # run task + dependencies inside the project env
malm types > malm.d.luau   # generate Luau type definitions for luau-lsp
malm shell node@22
malm x ripgrep@15.2 -- rg --version
malm search ripgrep
malm versions ripgrep
malm cache gc
malm clean --dry-run
malm clean --older-than 30d --ephemeral --ignore ~/Projects/malm
```

### Programmable configs & tasks (`malm.luau`)

For conditional setups (OS/arch branching) and DAG tasks, add a `malm.luau` (standalone or overlaying `malm.toml`). `malm` statically typechecks `malm.luau` inside a pure-Rust sandboxed Luau VM (`ruau`) before running it, while `hook-env` hashes raw bytes and never runs Luau on cache hits.

```luau
--!strict
local libraries: { [string]: ToolSpec } = { openssl = "3.6" }
if args.os == "linux" then
    libraries.alsa = "1.2"
end

local cfg: MalmConfig = {
    tools = { ripgrep = "15.2", fd = "latest" },
    libraries = libraries,
    tasks = {
        fmt = { desc = "Check formatting", run = "cargo fmt --all -- --check" },
        test = { desc = "Run tests", depends = { "fmt" }, run = "cargo test --workspace" },
    },
}
return cfg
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
