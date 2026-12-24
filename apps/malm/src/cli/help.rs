//! Help text and version constants for the `malm` CLI.

pub(super) const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(super) const MAIN_HELP: &str = "\
Usage: malm [OPTIONS] [COMMAND]

Commands:
  init         Create a starter `malm.toml` (or `--luau` for `malm.luau`)
  use          Add or update tools (or `--lib` libraries) in `malm.toml`, lock, and install
  remove       Remove tools or libraries from `malm.toml`, update `malm.lock`, and refresh cache
  install      Resolve unlocked packages, realize all backends, and populate the env cache
  update       Re-resolve version prefixes against backend indexes and rebuild
  list         List tools and libraries declared in the active environment
  run          Run a declared task (and its dependencies) inside the project environment
  tasks        List tasks declared in `malm.toml` or `malm.luau`
  check        Validate `malm.toml`, typecheck `malm.luau`, and check the task DAG
  validate     Validate config, backend compatibility, host readiness, and lockfile checksums
  types        Print `@malm` Luau types (or `--setup` to configure `.luaurc` for editors)
  explain      Show reference docs for `malm.luau`, `malm.toml`, `task`, `ctx`, and more
  shell        Launch an ephemeral subshell with the requested packages
  x            Run a one-off command inside an ephemeral environment
  search       Search a backend's package index
  versions     List available versions for a package
  activate     Print the shell hook script to eval in your shell rc file
  completions  Generate shell tab-completion scripts (`bash`, `zsh`, or `fish`)
  hook-env     Internal hot-path hook called by `malm activate` on `cd` / prompt
  doctor       Inspect discovered configs, cache status, and active environment
  clean        Clean cached environments, GC roots, and index files with granular filters
  cache        Manage the local environment cache and GC roots
  help         Print this message or the help of the given subcommand

Options:
      --json   Emit machine-readable JSON on stdout
      --skill  Print the built-in agent skill manual (Markdown) and exit
  -h, --help   Print help
  -V, --version Print version
";

pub(super) const INSTALL_HELP: &str = "Usage: malm install\n\nResolve unlocked packages, realize all backends, and populate the env cache.\n";

pub(super) const LIST_HELP: &str =
    "Usage: malm list [--json]\n\nList tools and libraries declared in the active environment.\n";

pub(super) const CHECK_HELP: &str = "Usage: malm check [--json]\n\nValidate `malm.toml`, typecheck `malm.luau`, and verify the task DAG.\n";

pub(super) const DOCTOR_HELP: &str = "Usage: malm doctor [--json]\n\nInspect discovered configs, cache status, and active environment.\n";

pub(super) const HELP_HELP: &str =
    "Usage: malm help [COMMAND]\n\nPrint this message or the help of the given subcommand.\n";

pub(super) const INIT_HELP: &str = "Usage: malm init [--luau] [--flake[=<REF>]]\n\nCreate a starter `malm.toml` (or `malm.luau` with `--luau`) in the current directory.\n\nOptions:\n      --luau           Generate `malm.luau` instead of `malm.toml`\n      --flake[=<REF>]  Configure `[flake]` devShell (defaults to `.#default`)\n";

pub(super) const TYPES_HELP: &str = "Usage: malm types [--setup]\n\nPrint `@malm` Luau type definitions, or with `--setup` write `.malm/malm.luau` and configure `.luaurc` for Zed/VS Code/Neovim.\n";

pub(super) const TASKS_HELP: &str = "Usage: malm tasks [--all] [--json]\n\nList tasks declared in `malm.toml` or `malm.luau`.\n\nOptions:\n  -a, --all   Include private tasks\n";

pub(super) const RUN_HELP: &str = "Usage: malm run [OPTIONS] [TASK] [ARGS...] [-- <PASSTHROUGH>...]\n\nRun a task (and its dependencies) inside the project's resolved environment.\nWith no TASK, runs the configured default task (`[settings].default_task`).\n\nOptions:\n      --dry-run   Print planned steps and commands without executing\n  -y, --yes       Skip interactive confirmation prompts\n      --no-deps   Run only the named task without its dependencies\n";

pub(super) const USE_HELP: &str = "Usage: malm use [OPTIONS] <SPECS>...\n\nOptions:\n      --lib              Add packages under `[libraries]`\n      --backend <NAME>   Explicit backend override\n  -g, --global           Edit global config\n";

pub(super) const REMOVE_HELP: &str = "Usage: malm remove [OPTIONS] <NAMES>...\n\nOptions:\n      --tool      Only remove from `[tools]`\n      --lib       Only remove from `[libraries]`\n  -g, --global    Edit global config\n";

pub(super) const UPDATE_HELP: &str = "Usage: malm update [PACKAGES]...\n\nRe-resolve version prefixes against backend indexes and rebuild.\n";

pub(super) const SHELL_HELP: &str = "Usage: malm shell [OPTIONS] [SPECS]...\n\nOptions:\n      --flake <REF>      Enter a Nix flake `devShell` (e.g. `.#default`)\n      --shell-hook       Evaluate `shellHook` once at build time and capture its env diff\n      --lib              Treat specs as `[libraries]`\n      --backend <NAME>   Explicit backend override\n";

pub(super) const X_HELP: &str = "Usage: malm x [OPTIONS] [SPECS]... -- <CMD>...\n\nOptions:\n      --flake <REF>      Run inside a Nix flake `devShell` (e.g. `.#default`)\n      --shell-hook       Evaluate `shellHook` once at build time and capture its env diff\n      --lib              Treat specs as `[libraries]`\n      --backend <NAME>   Explicit backend override\n";

pub(super) const SEARCH_HELP: &str = "Usage: malm search [OPTIONS] <QUERY>\n\nOptions:\n      --backend <NAME>   Explicit backend override\n";

pub(super) const VERSIONS_HELP: &str = "Usage: malm versions [OPTIONS] <PACKAGE>\n\nOptions:\n      --backend <NAME>   Explicit backend override\n";

pub(super) const EXPLAIN_HELP: &str = "Usage: malm explain [TOPIC]\n\nShow field and API documentation for malm configs and scripts (like `kubectl explain`).\nRun `malm explain` with no topic to list all topics.\n";

pub(super) const VALIDATE_HELP: &str = "Usage: malm validate [OPTIONS]\n\nValidate configs, Luau types, task DAG, backend compatibility, host readiness, and lockfile checksums.\n\nOptions:\n      --backend <NAME>   Test compatibility against a specific backend (`nix`, `aqua`)\n";

pub(super) const HOOK_ENV_HELP: &str = "Usage: malm hook-env --shell <bash|zsh|fish>\n";

pub(super) const CLEAN_HELP: &str = "Usage: malm clean [OPTIONS]\n\nOptions:\n      --dry-run             Preview without deleting\n      --all                 Clean all non-ignored caches and index files\n      --stale               Clean stale project caches\n      --ephemeral           Clean ephemeral `shell`/`x` caches\n      --older-than <DUR>    Clean envs unused for longer than duration\n      --index               Clean cached index files\n      --repo <PATH>         Restrict cleanup to repo prefix (repeatable)\n      --ignore <PATH>       Protect repo prefix from cleanup (repeatable)\n      --nix-gc              Run `nix-collect-garbage` after unpinning\n";

pub(super) const CACHE_HELP: &str = "Usage: malm cache <COMMAND>\n\nCommands:\n  gc  Remove broken or superseded env cache entries and orphaned GC roots\n";

pub(super) const COMPLETE_HELP: &str = "Usage: malm __complete <tasks|task-args|packages> [ARGS...]\n\nInternal helper for dynamic shell tab completions.\n";
