//! Built-in agent manual printed by `malm --skill`.

/// Self-contained Markdown skill/manual for AI coding agents driving `malm`.
pub(crate) const SKILL_MANUAL: &str = r#"# malm: Agent Skill Manual

`malm` is a fast, Nix-backed dev environment manager and task runner with pluggable backends and optional type-checked Luau scripting (`malm.luau`).
Use `--json` on any inspection or mutation command for structured machine-readable output.

## Core Commands

- `malm init [--luau]`: create a starter `malm.toml` (or `malm.luau` with `--luau`) in the current directory.
- `malm use <pkg[@ver]>...`: add/update tools in the nearest `malm.toml`, lock, and install.
  - Flags: `--lib` (add under `[libraries]`), `--backend <name>`, `--global` / `-g`.
  - Version syntax: `latest`, `20` (latest 20.x.y), `20.11` (latest 20.11.x), `20.11.1` (exact).
- `malm remove <name>...`: remove packages from `malm.toml` and `malm.lock`, then refresh cache.
  - Flags: `--tool`, `--lib`, `--global` / `-g`.
- `malm install`: resolve unlocked packages, update `malm.lock`, realize backends, populate cache.
- `malm update [pkg...]`: re-resolve version prefixes against backend indexes and rebuild.
- `malm list` (alias `ls`): list tools and libraries declared in the active environment, with requested/locked versions and source configs.
- `malm run [task] [args...] [-- <passthrough...>]`: run a task (and its DAG dependencies) inside the project's resolved environment.
  - With no `task`, runs `[settings].default_task` (or `malm.set_default_task(name)` in `malm.luau`).
  - Flags: `--dry-run`, `--yes` / `-y` (skip `confirm` prompts), `--no-deps`.
  - Positional args or `name=value` pairs bind to `{{name}}` placeholders in task commands; trailing `-- ...` args forward as `$@`.
- `malm tasks [--all]`: list tasks declared in `malm.toml` or `malm.luau` (`--all` includes `private = true` tasks; the selected default is marked `(default)`).
- `malm check`: validate `malm.toml`, statically typecheck `malm.luau`, and verify the task dependency graph is acyclic.
- `malm validate [--backend <name>]`: validate configs, Luau types, task DAG, backend compatibility (`[tools]` vs `[libraries]`), host readiness (e.g. `nix` availability), and `malm.lock` checksum integrity. Pass `--backend aqua|nix` to test compatibility against a specific backend without editing configs.
- `malm types [--setup]`: print `@malm` Luau type definitions (with `---` hover docs), or with `--setup` write `.malm/malm.luau` and `.luaurc` so Zed/VS Code/Neovim (`luau-lsp`) resolve `require("@malm")` automatically.
- `malm explain [topic]`: inspect authoritative API and schema docs generated directly from `@malm` Luau types and `docs/*.md`.
  - Topics: `malm.luau` (`luau`), `malm.luau.task` (`task`), `malm.luau.ctx` (`ctx`), `malm.luau.ctx.fs` (`ctx.fs`, `fs`), `malm.luau.ctx.path` (`ctx.path`, `path`), `malm.luau.ctx.json` (`ctx.json`, `json`), `malm.luau.ctx.style` (`ctx.style`, `style`), `malm.luau.ctx.ui` (`ctx.ui`, `ui`), `malm.toml` (`toml`), `backends` (`nix`, `aqua`), `env`, `gc`, `versions`, plus any Luau type name (`ExecResult`, `TaskSpec`, `MalmConfig`, `ToolSpec`, etc.).
  - Run `malm explain` (or `malm --json explain`) to list all topics and types with their source paths.
- `malm help [subcommand]`: print top-level or subcommand usage help.
- `malm shell <pkg[@ver]>...`: launch an ephemeral interactive subshell with those packages.
- `malm x <pkg[@ver]>... -- <cmd> [args...]`: run a one-off command in an ephemeral environment.
- `malm search <query>` / `malm versions <pkg>`: query backend package index (Nixhub v2).
- `malm doctor`: inspect discovered configs, cache status, active hash, and backends.
- `malm clean`: granular cache cleanup.
  - Flags: `--dry-run`, `--stale`, `--ephemeral`, `--older-than <dur>`, `--index`, `--repo <path>`, `--ignore <path>`, `--all`, `--nix-gc`.
- `malm activate <bash|zsh|fish>`: print shell hook script.
- `malm completions <bash|zsh|fish>`: print shell tab completions.

## Configuration (`malm.toml`, `malm.luau`, and `~/.config/malm/config.toml`)

Hierarchical discovery: global `~/.config/malm/config.toml` -> parent `malm.toml`/`malm.luau` -> closest `malm.toml` -> closest `malm.luau`.
When a directory contains both `malm.toml` and `malm.luau`, `malm.toml` applies first and `malm.luau` overlays on top.
Security: `auto_build`, `nixhub_url`, `[cache]`, and `[gc]` are honored ONLY in the global config, high-risk env vars (`LD_PRELOAD`, `PATH`, `PROMPT_COMMAND`, `NIX_CONFIG`, `MALM_NIXHUB_URL`, etc.) are blocked in `[env]`, and `malm.luau` runs inside a metered, sandboxed Luau VM with static typechecking before execution. `hook-env` hashes raw bytes and never executes `malm.luau` on cache hits.

### Declarative `malm.toml`

```toml
[settings]
default_backend = "nix"
default_task = "test" # optional: bare `malm run` executes this task
auto_build = false # global-only

[tools]
ripgrep = "15.2"
node = "22"

[libraries]
openssl = "3.6"
pkg-config = "latest"

[env]
RUST_LOG = "info"

[tasks.fmt]
desc = "Check formatting"
run = "cargo fmt --all -- --check"

[tasks.test]
desc = "Run test suite"
depends = ["fmt"]
run = ["cargo test --workspace"]
env = { RUST_BACKTRACE = "1" }

[gc] # global-only
enabled = false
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

### Programmable `malm.luau` (Type-Checked Luau, `xmake`-style DSL)

`malm.luau` imports `local malm = require("@malm")` and calls builder functions directly (no `return` required):
- Environment & packages: `malm.set_backend(name)`, `malm.set_default_task(name)`, `malm.add_tool(name, ver?, opts?)`, `malm.add_tools({ "pkg@ver", ... } | { pkg = "ver" })`, `malm.add_library(name, ver?, opts?)`, `malm.add_libraries(...)`, `malm.set_env(k, v)`, `malm.set_envs({ ... })`, `malm.is_os(os)`, `malm.is_arch(arch)`.
- Tasks: `malm.task(name, function(t) ... end)` with `t.desc`, `t.depends(...)`, `t.env(k, v)`, `t.dir(path)`, `t.arg(name, { default?, desc?, choices? })`, `t.confirm()`, `t.private()`, `t.run(cmd)`, and `t.on_run(function(ctx) ... end)`.
- `TaskContext` (`ctx` in `on_run`): `ctx.os`, `ctx.arch`, `ctx.cwd`, `ctx.args`, `ctx.passthrough`, `ctx.yes`, `ctx.env(name)`, `ctx.which(bin)`, `ctx.exec(cmd|opts)`, `ctx.try_exec(cmd|opts)`, `ctx.capture(cmd|opts)`, `ctx.try_capture(cmd|opts)`, `ctx.is_tty()`, `ctx.is_root()`, `ctx.confirm(prompt, default?)`, `ctx.prompt(prompt, opts?)`, `ctx.select(prompt, choices, default?)`, `ctx.multi_select(prompt, choices, defaults?)`, `ctx.fs.{exists,is_file,is_dir,read,write,mkdir,read_dir,remove,remove_dir,copy,chmod}`, `ctx.path.{join,basename,dirname}`, `ctx.json.{decode,encode}`, `ctx.style.{bold,dim,red,green,yellow,blue,cyan}`, `ctx.ui.{header,steps,kv,table,panel}`, `ctx.print`, `ctx.eprint`, `ctx.info`, `ctx.ok`, `ctx.warn`, `ctx.error`.
- Run `malm types --setup` (done automatically by `malm init --luau`) to write `.malm/malm.luau` and `.luaurc` for full `--!strict` autocomplete in Zed, VS Code, and Neovim.

```luau
--!strict
local malm = require("@malm")

malm.add_tools({ "ripgrep@15.2", "fd@latest" })
malm.add_libraries({ "openssl@3.6", "pkg-config@latest" })
malm.set_env("RUST_LOG", "info")
malm.set_default_task("build")

if malm.is_os("linux") then
    malm.add_library("alsa", "1.2")
end

malm.task("fmt", function(t)
    t.desc("Check formatting")
    t.run("cargo fmt --all -- --check")
end)

malm.task("build", function(t)
    t.desc("Build binary")
    t.depends("fmt")
    t.arg("profile", { default = "debug", desc = "Cargo profile" })
    t.on_run(function(ctx)
        ctx.exec({ "cargo", "build", "--profile", ctx.args.profile })
    end)
end)
```

## Tips for Agents

- Use `malm --json explain [topic]` (e.g. `malm --json explain task`, `malm --json explain ctx.fs`, `malm --json explain malm.toml`) instead of guessing field names or Luau signatures; it reads directly from the `@malm` type definitions and `docs/*.md`.
- Prefer `malm --json doctor`, `malm --json list`, `malm --json check`, `malm --json validate`, `malm --json tasks`, `malm --json run <task> --dry-run`, `malm --json install`, `malm --json clean --dry-run`, `malm --json search <q>`, and `malm --json versions <pkg>` when parsing output programmatically.
- Run `malm check` after editing `malm.toml` or `malm.luau` to catch Luau type errors, unknown fields, and task dependency cycles immediately.
- In `malm.luau`, Luau has no `0o755` octal literals; pass hex (e.g. `0x1ed` for `0755`) to `ctx.fs.chmod`.
- Use `malm run <task> --yes` in non-interactive sessions when a task sets `confirm = true`.
- Set `[settings].default_task` in `malm.toml` (or `malm.set_default_task("name")` in `malm.luau`) so bare `malm run` executes that task; `malm tasks` marks it `(default)`.
- Use `malm x <pkg>@<ver> -- <cmd>` to run a tool at a specific version without modifying `malm.toml`.
- `malm clean --dry-run` is safe and never deletes files.
"#;
