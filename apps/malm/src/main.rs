//! `malm` CLI: fast, Nix-backed dev environment manager with pluggable backends.

#![forbid(unsafe_code)]
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI binary output"
)]

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use malm_backend::BackendRegistry;
use malm_backend_nix::NixBackend;
use malm_core::config::CONFIG_FILENAME;
use malm_core::env::{EnvMutation, EnvPatch, apply_mutations, compute_transition};
use malm_core::gc::parse_duration;
use malm_core::lockfile::PackageKind;
use malm_core::shell::{Shell, render_activate};
use malm_core::version::PackageSpec;
use malm_engine::cache::{CleanOptions, expand_tilde};
use malm_engine::discovery::find_nearest_config;
use malm_engine::paths::MalmPaths;
use malm_engine::{ConfigTarget, EMPTY_HASH_PREFIX, Engine, MISS_HASH_PREFIX};

#[derive(Debug, Parser)]
#[command(
    name = "malm",
    version,
    about = "Fast, Nix-backed dev environment manager with pluggable backends"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Create a starter `malm.toml` in the current directory.
    Init,
    /// Add or update tools (or `--lib` libraries) in `malm.toml`, lock, and install.
    Use {
        /// Package specs in `[backend:]name[@version]` format.
        #[arg(required = true)]
        specs: Vec<String>,
        /// Add packages under `[libraries]` instead of `[tools]`.
        #[arg(long)]
        lib: bool,
        /// Explicit backend override (e.g. `nix`).
        #[arg(long)]
        backend: Option<String>,
        /// Edit the global `~/.config/malm/config.toml` instead of local `malm.toml`.
        #[arg(long, short)]
        global: bool,
    },
    /// Remove tools or libraries from `malm.toml`, update `malm.lock`, and refresh cache.
    Remove {
        /// Package names to remove.
        #[arg(required = true)]
        names: Vec<String>,
        /// Only remove from `[tools]`.
        #[arg(long, conflicts_with = "lib")]
        tool: bool,
        /// Only remove from `[libraries]`.
        #[arg(long, conflicts_with = "tool")]
        lib: bool,
        /// Edit the global `~/.config/malm/config.toml` instead of local `malm.toml`.
        #[arg(long, short)]
        global: bool,
    },
    /// Resolve unlocked packages, realize all backends, and populate the env cache.
    Install,
    /// Re-resolve version prefixes against backend indexes and rebuild.
    Update {
        /// Optional package names to update (updates all when omitted).
        packages: Vec<String>,
    },
    /// Launch an ephemeral subshell with the requested packages.
    Shell {
        /// Package specs in `[backend:]name[@version]` format.
        #[arg(required = true)]
        specs: Vec<String>,
        /// Treat specs as `[libraries]` instead of `[tools]`.
        #[arg(long)]
        lib: bool,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
    },
    /// Run a one-off command inside an ephemeral environment.
    X {
        /// Package specs followed by `-- <command> [args...]`.
        #[arg(required = true)]
        specs: Vec<String>,
        /// Treat specs as `[libraries]` instead of `[tools]`.
        #[arg(long)]
        lib: bool,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
        /// Command and arguments to execute after `--`.
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Search a backend's package index.
    Search {
        /// Search query.
        query: String,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
    },
    /// List available versions for a package.
    Versions {
        /// Package name.
        package: String,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
    },
    /// Print the shell hook script to eval in your shell rc file.
    Activate {
        /// Target shell (`bash`, `zsh`, or `fish`).
        shell: Shell,
    },
    /// Internal hot-path hook called by `malm activate` on `cd` / prompt.
    HookEnv {
        /// Target shell (`bash`, `zsh`, or `fish`).
        #[arg(long)]
        shell: Shell,
    },
    /// Inspect discovered configs, cache status, and active environment.
    Doctor,
    /// Clean cached environments, GC roots, and index files with granular filters.
    Clean(CleanArgs),
    /// Manage the local environment cache and GC roots.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
}

#[derive(Debug, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "CLI flags for `malm clean`")]
struct CleanArgs {
    /// Preview what would be cleaned without deleting anything.
    #[arg(long)]
    dry_run: bool,
    /// Clean all non-ignored cached envs, GC roots, and index files.
    #[arg(long)]
    all: bool,
    /// Clean envs whose project was deleted or whose config/lockfile changed.
    #[arg(long)]
    stale: bool,
    /// Clean cached `malm shell` / `malm x` ephemeral environments.
    #[arg(long)]
    ephemeral: bool,
    /// Clean envs unused for longer than this duration (e.g. `7d`, `24h`, `30m`).
    #[arg(long)]
    older_than: Option<String>,
    /// Clean cached Nixhub index JSON files.
    #[arg(long)]
    index: bool,
    /// Restrict cleanup to specific repo path(s) or prefixes (repeatable).
    #[arg(long = "repo")]
    repos: Vec<String>,
    /// Protect specific repo path(s) or prefixes from cleanup (repeatable).
    #[arg(long = "ignore")]
    ignore: Vec<String>,
    /// Run `nix-collect-garbage` after unpinning GC roots.
    #[arg(long)]
    nix_gc: bool,
}

#[derive(Debug, Subcommand)]
enum CacheAction {
    /// Remove broken env cache entries and orphaned GC roots.
    Gc,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("malm: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[expect(clippy::too_many_lines, reason = "CLI subcommand dispatch")]
fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let paths = MalmPaths::discover();

    // Lazily initialize backends so `hook-env` no-ops/cache-hits never construct HTTP/TLS clients.
    let engine = Engine::with_lazy_registry(paths, |cache_dir| {
        let mut registry = BackendRegistry::new();
        match NixBackend::with_nixhub(cache_dir) {
            Ok(nix) => registry.register(Box::new(nix)),
            Err(err) => eprintln!("malm: warning: {err}"),
        }
        registry
    });

    match cli.command {
        Commands::Init => cmd_init(&current_cwd()?),
        Commands::Use {
            specs,
            lib,
            backend,
            global,
        } => {
            let cfg_target = target(global);
            let cwd = if cfg_target == ConfigTarget::Global {
                cwd_or_root()
            } else {
                current_cwd()?
            };
            cmd_use(
                &engine,
                &cwd,
                &specs,
                kind(lib),
                backend.as_deref(),
                cfg_target,
            )
        }
        Commands::Remove {
            names,
            tool,
            lib,
            global,
        } => {
            let filter = if tool {
                Some(PackageKind::Tool)
            } else if lib {
                Some(PackageKind::Library)
            } else {
                None
            };
            let cfg_target = target(global);
            let cwd = if cfg_target == ConfigTarget::Global {
                cwd_or_root()
            } else {
                current_cwd()?
            };
            cmd_remove(&engine, &cwd, &names, filter, cfg_target)
        }
        Commands::Install => {
            let summary = engine.install(&current_cwd()?)?;
            print_summary("installed", &summary);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Update { packages } => {
            let summary = engine.update(&current_cwd()?, &packages)?;
            print_summary("updated", &summary);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Shell {
            specs,
            lib,
            backend,
        } => cmd_ephemeral(&engine, &specs, kind(lib), backend.as_deref(), None),
        Commands::X {
            specs,
            lib,
            backend,
            cmd,
        } => cmd_ephemeral(&engine, &specs, kind(lib), backend.as_deref(), Some(&cmd)),
        Commands::Search { query, backend } => cmd_search(&engine, backend.as_deref(), &query),
        Commands::Versions { package, backend } => {
            for v in engine.versions(backend.as_deref(), &package)? {
                println!("{}", sanitize_terminal(&v));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Activate { shell } => {
            let exe = env::args()
                .next()
                .filter(|arg| Path::new(arg).is_absolute())
                .or_else(|| {
                    env::current_exe()
                        .ok()
                        .and_then(|p| p.into_os_string().into_string().ok())
                })
                .unwrap_or_else(|| "malm".to_owned());
            print!("{}", render_activate(shell, &exe));
            Ok(ExitCode::SUCCESS)
        }
        Commands::HookEnv { shell } => cmd_hook_env(&engine, &current_cwd()?, shell),
        Commands::Doctor => cmd_doctor(&engine, &current_cwd()?),
        Commands::Clean(args) => {
            let cwd = current_cwd()?;
            cmd_clean_args(&engine, &cwd, &args)
        }
        Commands::Cache {
            action: CacheAction::Gc,
        } => {
            let mut opts = CleanOptions::from_gc_config(&engine.global_gc_config());
            opts.stale = true;
            cmd_clean(&engine, &opts)
        }
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "maps clap --lib flag into PackageKind"
)]
fn kind(lib: bool) -> PackageKind {
    if lib {
        PackageKind::Library
    } else {
        PackageKind::Tool
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "maps clap --global flag into ConfigTarget"
)]
fn target(global: bool) -> ConfigTarget {
    if global {
        ConfigTarget::Global
    } else {
        ConfigTarget::Project
    }
}

fn current_cwd() -> Result<PathBuf> {
    env::current_dir().context("failed to read current working directory")
}

fn cwd_or_root() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

fn sanitize_terminal(input: &str) -> String {
    input
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

fn resolve_target_config(engine: &Engine, cwd: &Path, cfg_target: ConfigTarget) -> PathBuf {
    match cfg_target {
        ConfigTarget::Global => engine.paths().global_config_file(),
        ConfigTarget::Project => {
            find_nearest_config(cwd).unwrap_or_else(|| cwd.join(CONFIG_FILENAME))
        }
    }
}

fn cmd_init(cwd: &Path) -> Result<ExitCode> {
    let dest = cwd.join(CONFIG_FILENAME);
    let template = "\
# [settings]
# default_backend = \"nix\"
# auto_build = false

[tools]
# ripgrep = \"15.2\"
# node = \"22\"

[libraries]
# openssl = \"3.6\"
# pkg-config = \"latest\"

[env]
# RUST_LOG = \"info\"
";
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&dest).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::anyhow!("`{}` already exists", dest.display())
        } else {
            anyhow::Error::new(err).context(format!("failed to create `{}`", dest.display()))
        }
    })?;
    file.write_all(template.as_bytes())
        .with_context(|| format!("failed to write `{}`", dest.display()))?;
    println!("created {}", dest.display());
    Ok(ExitCode::SUCCESS)
}

fn cmd_use(
    engine: &Engine,
    cwd: &Path,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let cfg_path = resolve_target_config(engine, cwd, cfg_target);
    let summary = engine.use_packages(&cfg_path, cwd, cfg_target, &parsed, pkg_kind, backend)?;
    print_summary("ready", &summary);
    Ok(ExitCode::SUCCESS)
}

fn cmd_remove(
    engine: &Engine,
    cwd: &Path,
    names: &[String],
    kind_filter: Option<PackageKind>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let cfg_path = resolve_target_config(engine, cwd, cfg_target);
    let removed = engine.remove_packages(&cfg_path, cwd, cfg_target, names, kind_filter)?;
    if removed.is_empty() {
        eprintln!("malm: no matching packages found");
        Ok(ExitCode::FAILURE)
    } else {
        println!("removed: {}", removed.join(", "));
        Ok(ExitCode::SUCCESS)
    }
}

fn cmd_ephemeral(
    engine: &Engine,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cmd: Option<&[String]>,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let patch = engine.ephemeral_env(&parsed, pkg_kind, backend)?;
    if let Some(command_line) = cmd {
        let (program, args) = command_line
            .split_first()
            .context("missing command after `--`")?;
        spawn_with_patch(program, args, &patch)
    } else {
        let shell_bin = env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        spawn_with_patch(&shell_bin, &[], &patch)
    }
}

fn cmd_search(engine: &Engine, backend: Option<&str>, query: &str) -> Result<ExitCode> {
    let hits = engine.search(backend, query)?;
    for hit in hits.iter().take(25) {
        let name = sanitize_terminal(&hit.name);
        let summary = sanitize_terminal(&hit.summary);
        if summary.is_empty() {
            println!("{name}");
        } else {
            println!("{name:<28} {summary}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_hook_env(engine: &Engine, cwd: &Path, shell: Shell) -> Result<ExitCode> {
    let current_env = current_env_map()?;
    let output = engine.hook_env(cwd, shell, &current_env)?;
    if let Some(notice) = output.notice {
        eprintln!("{notice}");
    }
    if !output.script.is_empty() {
        print!("{}", output.script);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_clean_args(engine: &Engine, cwd: &Path, args: &CleanArgs) -> Result<ExitCode> {
    let parsed_age = args
        .older_than
        .as_deref()
        .map(parse_duration)
        .transpose()
        .map_err(anyhow::Error::from)?;
    let mut opts = if !args.all
        && !args.stale
        && !args.ephemeral
        && parsed_age.is_none()
        && !args.index
        && args.repos.is_empty()
    {
        let mut base = CleanOptions::from_gc_config(&engine.global_gc_config());
        base.stale = true;
        base
    } else {
        CleanOptions {
            all: args.all,
            stale: args.stale,
            ephemeral: args.ephemeral,
            older_than: parsed_age,
            index: args.index,
            ..CleanOptions::default()
        }
    };
    opts.dry_run = args.dry_run;
    if args.nix_gc {
        opts.nix_gc = true;
    }
    if !args.repos.is_empty() {
        opts.include_repos = args
            .repos
            .iter()
            .map(|r| resolve_cli_path(cwd, r))
            .collect();
    }
    for ig in &args.ignore {
        opts.ignore_repos.push(resolve_cli_path(cwd, ig));
    }
    cmd_clean(engine, &opts)
}

fn cmd_clean(engine: &Engine, opts: &CleanOptions) -> Result<ExitCode> {
    let report = engine.clean(opts)?;
    let verb = if report.dry_run {
        "would remove"
    } else {
        "removed"
    };

    for item in &report.removed_envs {
        println!("  {verb} {} ({})", item.label, item.reason);
    }

    if report.removed_envs.is_empty()
        && report.removed_gcroots == 0
        && report.removed_index_files == 0
    {
        println!("nothing to clean");
    } else {
        println!(
            "{verb} {} env(s), {} orphaned gc root(s), {} index file(s)",
            report.removed_envs.len(),
            report.removed_gcroots,
            report.removed_index_files
        );
    }

    if report.nix_gc_ran {
        println!("ran nix-collect-garbage");
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_cli_path(cwd: &Path, raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

fn cmd_doctor(engine: &Engine, cwd: &Path) -> Result<ExitCode> {
    let current_env = current_env_map()?;
    let report = engine.doctor(cwd, &current_env);
    println!("backends:   {}", report.backends.join(", "));
    println!("auto_build: {}", report.auto_build);
    println!("cached:     {}", report.cached);
    println!(
        "env_key:    {}",
        report.env_key.as_deref().unwrap_or("<none>")
    );
    match report.active_hash.as_deref() {
        Some(h) if h.starts_with(MISS_HASH_PREFIX) => {
            println!(
                "active:     <unbuilt: {}>",
                h.trim_start_matches(MISS_HASH_PREFIX)
            );
        }
        Some(h) if h.starts_with(EMPTY_HASH_PREFIX) => {
            println!("active:     <empty>");
        }
        Some(h) => println!("active:     {h}"),
        None => println!("active:     <none>"),
    }
    if report.config_files.is_empty() {
        println!("configs:    <none>");
    } else {
        println!("configs:");
        for path in &report.config_files {
            println!("  - {}", path.display());
        }
    }
    if let Some(err) = &report.config_error {
        println!("error:      {}", sanitize_terminal(err));
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

fn print_summary(verb: &str, summary: &malm_engine::InstallSummary) {
    for pkg in &summary.packages {
        println!(
            "  {} {}@{} ({})",
            pkg.kind.key_prefix(),
            sanitize_terminal(&pkg.name),
            sanitize_terminal(&pkg.resolved_version),
            sanitize_terminal(&pkg.backend)
        );
    }
    println!("{verb} ({})", short_key(&summary.env_key));
}

fn parse_specs(raw: &[String]) -> Result<Vec<PackageSpec>> {
    raw.iter()
        .map(|s| PackageSpec::parse(s).map_err(anyhow::Error::from))
        .collect()
}

fn current_env_map() -> Result<BTreeMap<String, String>> {
    if let Some(path) = env::var_os("PATH")
        && path.to_str().is_none()
    {
        anyhow::bail!("PATH contains non-UTF-8 bytes; malm cannot safely modify it");
    }
    Ok(env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect())
}

fn spawn_with_patch(program: &str, args: &[String], patch: &EnvPatch) -> Result<ExitCode> {
    let mut env_map = current_env_map()?;
    let (mutations, _) = compute_transition(&env_map, None, Some(patch));
    apply_mutations(&mut env_map, &mutations);

    let mut command = Command::new(resolve_in_path(
        program,
        env_map.get("PATH").map(String::as_str),
    ));
    command.args(args);

    // Apply only delta mutations so unrelated non-UTF-8 host env vars are preserved intact.
    for mutation in &mutations {
        match mutation {
            EnvMutation::Set { key, value } => {
                command.env(key, value);
            }
            EnvMutation::Unset { key } => {
                command.env_remove(key);
            }
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Replace `malm` directly with the target process so Ctrl-C / signals and exit codes
        // behave identically to running the shell or command directly.
        let err = command.exec();
        if err.kind() == std::io::ErrorKind::NotFound {
            eprintln!("malm: command not found: `{program}`");
            Ok(ExitCode::from(127))
        } else if err.kind() == std::io::ErrorKind::PermissionDenied {
            eprintln!("malm: permission denied: `{program}`");
            Ok(ExitCode::from(126))
        } else {
            Err(anyhow::Error::new(err).context(format!("failed to exec `{program}`")))
        }
    }

    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .with_context(|| format!("failed to spawn `{program}`"))?;

        let code = status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .map_or(ExitCode::FAILURE, ExitCode::from);
        Ok(code)
    }
}

fn resolve_in_path(program: &str, path_var: Option<&str>) -> PathBuf {
    if program.contains('/') {
        return PathBuf::from(program);
    }
    if let Some(path_str) = path_var {
        for dir in path_str.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join(program);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    PathBuf::from(program)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn short_key(key: &str) -> &str {
    key.get(..12).unwrap_or(key)
}
