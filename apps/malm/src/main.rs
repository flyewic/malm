//! `malm` CLI: fast, Nix-backed dev environment manager with pluggable backends.

#![forbid(unsafe_code)]
#![expect(clippy::print_stderr, reason = "CLI binary output")]

mod cli;
mod commands;
mod explain;
mod output;
mod skill;

use std::env;
use std::process::ExitCode;

use log::{Level, LevelFilter, Metadata, Record};
use malm_backend::BackendRegistry;
use malm_backend_aqua::AquaBackend;
use malm_backend_nix::NixBackend;
use malm_core::lockfile::PackageKind;
use malm_engine::cache::CleanOptions;
use malm_engine::paths::MalmPaths;
use malm_engine::{ConfigTarget, Engine, TaskVisibility};

use crate::cli::{CacheAction, Commands, ParseOutcome, parse_args};
use crate::output::{AppError, OutputMode, Result, print_error, write_raw_out};

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        if metadata.level() > log::max_level() {
            return false;
        }
        metadata.level() <= Level::Warn || metadata.target().starts_with("malm")
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let level = match record.level() {
                Level::Error => "error",
                Level::Warn => "warn",
                Level::Info => "info",
                Level::Debug => "debug",
                Level::Trace => "trace",
            };
            eprintln!("malm: {level}: {}", record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

fn init_logger() {
    let level = env::var("RUST_LOG")
        .ok()
        .as_deref()
        .and_then(parse_rust_log_level)
        .unwrap_or(LevelFilter::Warn);
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(level);
    }
}

fn parse_rust_log_level(raw: &str) -> Option<LevelFilter> {
    let mut best = None;
    for part in raw.split(',') {
        let token = part.trim();
        let level_str = match token.split_once('=') {
            Some((target, lvl)) if target.starts_with("malm") => lvl.trim(),
            Some(_) => continue,
            None => token,
        };
        let parsed = match level_str.to_ascii_lowercase().as_str() {
            "off" => LevelFilter::Off,
            "error" => LevelFilter::Error,
            "warn" => LevelFilter::Warn,
            "info" => LevelFilter::Info,
            "debug" => LevelFilter::Debug,
            "trace" => LevelFilter::Trace,
            _ => continue,
        };
        best = Some(best.map_or(parsed, |cur: LevelFilter| cur.max(parsed)));
    }
    best
}

fn main() -> ExitCode {
    init_logger();

    match run() {
        Ok(code) => code,
        Err(err) => {
            print_error(&err);
            ExitCode::FAILURE
        }
    }
}

fn build_engine() -> Engine {
    let paths = MalmPaths::discover();
    let global_config_path = paths.global_config_file();
    Engine::with_lazy_registry(paths, move |cache_dir| {
        let mut registry = BackendRegistry::new();
        let nixhub_url = resolve_nixhub_url(&global_config_path);
        match NixBackend::with_nixhub_url(cache_dir, nixhub_url.as_deref()) {
            Ok(nix) => registry.register(Box::new(nix)),
            Err(err) => eprintln!("malm: warning: {err}"),
        }
        registry.register(Box::new(AquaBackend::new(cache_dir.to_path_buf())));
        registry
    })
}

fn resolve_nixhub_url(global_config_path: &std::path::Path) -> Option<String> {
    if let Ok(raw) = env::var("MALM_NIXHUB_URL")
        && !raw.trim().is_empty()
    {
        if let Some(valid) = malm_core::config::normalize_https_url(&raw) {
            return Some(valid);
        }
        eprintln!(
            "malm: warning: ignoring invalid MALM_NIXHUB_URL `{}`",
            raw.trim()
        );
    }
    let text = std::fs::read_to_string(global_config_path).ok()?;
    let cfg = malm_core::config::ConfigFile::from_toml_str(&text).ok()?;
    let url = cfg.settings.nixhub_url?;
    malm_core::config::normalize_https_url(&url)
}

fn run() -> Result<ExitCode> {
    let cli = match parse_args(env::args_os())? {
        ParseOutcome::Print(text) => {
            write_raw_out(text.as_bytes())?;
            return Ok(ExitCode::SUCCESS);
        }
        ParseOutcome::Run(cli) => cli,
    };

    if cli.skill {
        write_raw_out(skill::SKILL_MANUAL.as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }

    let Some(command) = cli.command else {
        return Err(AppError::msg(
            "a subcommand (or `--skill`) is required (run `malm --help`)",
        ));
    };

    let mode = if cli.json {
        OutputMode::Json
    } else {
        OutputMode::Human
    };

    let engine = build_engine();
    dispatch(command, &engine, mode)
}

fn dispatch(command: Commands, engine: &Engine, mode: OutputMode) -> Result<ExitCode> {
    match command {
        Commands::Init { luau } => {
            let format = if luau {
                commands::InitFormat::Luau
            } else {
                commands::InitFormat::Toml
            };
            commands::cmd_init(format, mode)
        }
        Commands::Use {
            specs,
            lib,
            backend,
            global,
        } => commands::cmd_use(
            engine,
            &specs,
            kind(lib),
            backend.as_deref(),
            target(global),
            mode,
        ),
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
            commands::cmd_remove(engine, &names, filter, target(global), mode)
        }
        Commands::Install => commands::cmd_install(engine, mode),
        Commands::Update { packages } => commands::cmd_update(engine, &packages, mode),
        Commands::List => commands::cmd_list(engine, mode),
        Commands::Run(args) => commands::cmd_run(engine, &args, mode),
        Commands::Tasks { all } => {
            let visibility = if all {
                TaskVisibility::IncludePrivate
            } else {
                TaskVisibility::PublicOnly
            };
            commands::cmd_tasks(engine, visibility, mode)
        }
        Commands::Check => commands::cmd_check(engine, mode),
        Commands::Validate { backend } => commands::cmd_validate(engine, backend.as_deref(), mode),
        Commands::Types { setup } => {
            let action = if setup {
                commands::TypesAction::Setup
            } else {
                commands::TypesAction::Print
            };
            commands::cmd_types(action, mode)
        }
        Commands::Explain { topic } => explain::cmd_explain(topic.as_deref(), mode),
        Commands::Shell {
            specs,
            lib,
            backend,
        } => commands::cmd_ephemeral(engine, &specs, kind(lib), backend.as_deref(), None, mode),
        Commands::X {
            specs,
            lib,
            backend,
            cmd,
        } => commands::cmd_ephemeral(
            engine,
            &specs,
            kind(lib),
            backend.as_deref(),
            Some(&cmd),
            mode,
        ),
        Commands::Search { query, backend } => {
            commands::cmd_search(engine, backend.as_deref(), &query, mode)
        }
        Commands::Versions { package, backend } => {
            commands::cmd_versions(engine, backend.as_deref(), &package, mode)
        }
        Commands::Activate { shell } => commands::cmd_activate(shell),
        Commands::Completions { shell } => commands::cmd_completions(shell),
        Commands::Complete(kind) => commands::cmd_complete(engine, &kind),
        Commands::HookEnv { shell } => commands::cmd_hook_env(engine, shell),
        Commands::Doctor => commands::cmd_doctor(engine, mode),
        Commands::Clean(args) => commands::cmd_clean_args(engine, &args, mode),
        Commands::Cache {
            action: CacheAction::Gc,
        } => {
            let mut opts = CleanOptions::from_gc_config(&engine.global_gc_config());
            opts.stale = true;
            commands::cmd_clean(engine, &opts, mode)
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
