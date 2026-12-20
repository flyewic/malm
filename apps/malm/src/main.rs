//! `malm` CLI: fast, Nix-backed dev environment manager with pluggable backends.

#![forbid(unsafe_code)]
#![expect(clippy::print_stderr, reason = "CLI binary output")]

mod cli;
mod commands;
mod output;
mod skill;

use std::io;
use std::process::ExitCode;

use clap::Parser as _;
use malm_backend::BackendRegistry;
use malm_backend_nix::NixBackend;
use malm_core::lockfile::PackageKind;
use malm_engine::cache::CleanOptions;
use malm_engine::paths::MalmPaths;
use malm_engine::{ConfigTarget, Engine};
use miette::{Result, bail};

use crate::cli::{CacheAction, Cli, Commands};
use crate::output::{OutputMode, write_raw_out};

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    match run() {
        Ok(code) => code,
        Err(report) => {
            eprintln!("{report:?}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    cli.validate()?;

    if cli.skill {
        write_raw_out(skill::SKILL_MANUAL.as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }

    let Some(command) = cli.command else {
        bail!("a subcommand (or `--skill`) is required (run `malm --help`)");
    };

    let mode = if cli.json {
        OutputMode::Json
    } else {
        OutputMode::Human
    };

    let paths = MalmPaths::discover();
    let engine = Engine::with_lazy_registry(paths, |cache_dir| {
        let mut registry = BackendRegistry::new();
        match NixBackend::with_nixhub(cache_dir) {
            Ok(nix) => registry.register(Box::new(nix)),
            Err(err) => eprintln!("malm: warning: {err}"),
        }
        registry
    });

    match command {
        Commands::Init => commands::cmd_init(mode),
        Commands::Use {
            specs,
            lib,
            backend,
            global,
        } => commands::cmd_use(
            &engine,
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
            commands::cmd_remove(&engine, &names, filter, target(global), mode)
        }
        Commands::Install => commands::cmd_install(&engine, mode),
        Commands::Update { packages } => commands::cmd_update(&engine, &packages, mode),
        Commands::Shell {
            specs,
            lib,
            backend,
        } => commands::cmd_ephemeral(&engine, &specs, kind(lib), backend.as_deref(), None, mode),
        Commands::X {
            specs,
            lib,
            backend,
            cmd,
        } => commands::cmd_ephemeral(
            &engine,
            &specs,
            kind(lib),
            backend.as_deref(),
            Some(&cmd),
            mode,
        ),
        Commands::Search { query, backend } => {
            commands::cmd_search(&engine, backend.as_deref(), &query, mode)
        }
        Commands::Versions { package, backend } => {
            commands::cmd_versions(&engine, backend.as_deref(), &package, mode)
        }
        Commands::Activate { shell } => commands::cmd_activate(shell),
        Commands::Completions { shell } => commands::cmd_completions(shell),
        Commands::HookEnv { shell } => commands::cmd_hook_env(&engine, shell),
        Commands::Doctor => commands::cmd_doctor(&engine, mode),
        Commands::Clean(args) => commands::cmd_clean_args(&engine, &args, mode),
        Commands::Cache {
            action: CacheAction::Gc,
        } => {
            let mut opts = CleanOptions::from_gc_config(&engine.global_gc_config());
            opts.stale = true;
            commands::cmd_clean(&engine, &opts, mode)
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
