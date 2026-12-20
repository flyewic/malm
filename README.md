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
malm validate              # check backend compatibility, host readiness, and lockfile checksums
malm validate --backend aqua # test project compatibility against aqua backend
malm tasks                 # list declared tasks (selected default is marked)
malm run test              # run task + dependencies inside the project env
malm run                   # run [settings].default_task
malm types --setup         # write .malm/malm.luau + .luaurc for Zed/VS Code/Neovim
malm explain [topic]       # inspect docs for malm.luau, task, ctx, malm.toml, cache, gc, etc.
malm shell node@22
malm x ripgrep@15.2 -- rg --version
malm search ripgrep
malm versions ripgrep
malm cache gc
malm clean --dry-run
malm clean --older-than 30d --ephemeral --ignore ~/Projects/malm
malm clean --artifacts --older-than 14d --scan ~/Projects
```

### Programmable configs & tasks (`malm.luau`)

For conditional setups (OS/arch branching) and scripted DAG tasks, add a `malm.luau` (standalone or overlaying `malm.toml`). `malm` statically typechecks `malm.luau` inside a pure-Rust sandboxed Luau VM (`ruau`) before running it, while `hook-env` hashes raw bytes and never runs Luau on cache hits.

```luau
--!strict
local malm = require("@malm")

malm.add_tools({ "ripgrep@15.2", "fd@latest" })
malm.add_library("openssl", "3.6")
if malm.is_os("linux") then
    malm.add_library("alsa", "1.2")
end

malm.task("fmt", function(t)
    t.desc("Check formatting")
    t.run("cargo fmt --all -- --check")
end)

malm.task("test", function(t)
    t.desc("Run tests")
    t.depends("fmt")
    t.on_run(function(ctx)
        ctx.exec({ "cargo", "test", "--workspace" })
    end)
end)
```

### Shared build caches (`~/.config/malm/config.toml`)

Project `malm.toml` files can't set `[cache]`, so untrusted repos can't redirect compiler wrappers or cache dirs. Individual projects can still override vars in `[env]` (for example, `RUSTC_WRAPPER = ""` to opt out of `sccache`).

```toml
[cache]
go = true
uv = true

[cache.sccache]
enabled = true
size = "10G"

[cache.cargo]
target_dir = "off" # "shared" or "per_parent" for worktree folders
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
artifacts = true
artifact_older_than = "14d"
scan_dirs = ["~/Projects"]
shared_max_size = "20G"
ignore_repos = ["~/Projects/malm"]

[[gc.rules]]
path = "/tmp"
older_than = "1d"
```

## Development

```sh
cargo run -p xtask -- check
```
