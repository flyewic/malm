//! Subcommand interface, context, dispatch, and shared helpers for `malm`.

mod ephemeral;
mod maintenance;
mod packages;
mod project;
mod query;
mod shell_hook;
mod tasks;

use std::env;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use malm_core::config::CONFIG_FILENAME;
use malm_core::lockfile::PackageKind;
use malm_core::version::PackageSpec;
use malm_engine::discovery::find_nearest_config;
use malm_engine::{ConfigTarget, Engine, InstallSummary, TaskVisibility};

use crate::cli::{CacheAction, Commands};
use crate::explain;
use crate::output::{
    AppError, OutputMode, Result, cyan, dim, green_bold, print_json, print_out, sanitize_terminal,
};

/// Shared execution context passed to every CLI command.
pub(crate) struct CommandContext<'a> {
    pub(crate) engine: &'a Engine,
    pub(crate) mode: OutputMode,
}

impl<'a> CommandContext<'a> {
    pub(crate) const fn new(engine: &'a Engine, mode: OutputMode) -> Self {
        Self { engine, mode }
    }
}

/// Generic interface implemented by executable CLI commands.
pub(crate) trait Command {
    fn execute(&self, ctx: &CommandContext<'_>) -> Result<ExitCode>;
}

impl Command for Commands {
    fn execute(&self, ctx: &CommandContext<'_>) -> Result<ExitCode> {
        match self {
            Self::Init { luau } => {
                let format = if *luau {
                    project::InitFormat::Luau
                } else {
                    project::InitFormat::Toml
                };
                project::cmd_init(format, ctx)
            }
            Self::Use {
                specs,
                lib,
                backend,
                global,
            } => packages::cmd_use(
                ctx,
                specs,
                package_kind(*lib),
                backend.as_deref(),
                config_target(*global),
            ),
            Self::Remove {
                names,
                tool,
                lib,
                global,
            } => {
                let filter = if *tool {
                    Some(PackageKind::Tool)
                } else if *lib {
                    Some(PackageKind::Library)
                } else {
                    None
                };
                packages::cmd_remove(ctx, names, filter, config_target(*global))
            }
            Self::Install => packages::cmd_install(ctx),
            Self::Update { packages } => packages::cmd_update(ctx, packages),
            Self::List => packages::cmd_list(ctx),
            Self::Run(args) => args.execute(ctx),
            Self::Tasks { all } => {
                let visibility = if *all {
                    TaskVisibility::IncludePrivate
                } else {
                    TaskVisibility::PublicOnly
                };
                tasks::cmd_tasks(ctx, visibility)
            }
            Self::Check => project::cmd_check(ctx),
            Self::Validate { backend } => project::cmd_validate(ctx, backend.as_deref()),
            Self::Types { setup } => {
                let action = if *setup {
                    project::TypesAction::Setup
                } else {
                    project::TypesAction::Print
                };
                project::cmd_types(action, ctx)
            }
            Self::Explain { topic } => explain::cmd_explain(topic.as_deref(), ctx.mode),
            Self::Shell {
                specs,
                lib,
                backend,
            } => ephemeral::cmd_ephemeral(ctx, specs, package_kind(*lib), backend.as_deref(), None),
            Self::X {
                specs,
                lib,
                backend,
                cmd,
            } => ephemeral::cmd_ephemeral(
                ctx,
                specs,
                package_kind(*lib),
                backend.as_deref(),
                Some(cmd),
            ),
            Self::Search { query, backend } => query::cmd_search(ctx, backend.as_deref(), query),
            Self::Versions { package, backend } => {
                query::cmd_versions(ctx, backend.as_deref(), package)
            }
            Self::Activate { shell } => shell_hook::cmd_activate(*shell),
            Self::Completions { shell } => shell_hook::cmd_completions(*shell),
            Self::Complete(kind) => kind.execute(ctx),
            Self::HookEnv { shell } => shell_hook::cmd_hook_env(ctx, *shell),
            Self::Doctor => maintenance::cmd_doctor(ctx),
            Self::Clean(args) => args.execute(ctx),
            Self::Cache {
                action: CacheAction::Gc,
            } => maintenance::cmd_cache_gc(ctx),
        }
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "maps CLI --lib flag into PackageKind"
)]
fn package_kind(lib: bool) -> PackageKind {
    if lib {
        PackageKind::Library
    } else {
        PackageKind::Tool
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "maps CLI --global flag into ConfigTarget"
)]
fn config_target(global: bool) -> ConfigTarget {
    if global {
        ConfigTarget::Global
    } else {
        ConfigTarget::Project
    }
}

pub(super) fn render_summary(
    verb: &str,
    summary: &InstallSummary,
    mode: OutputMode,
) -> Result<ExitCode> {
    if mode == OutputMode::Json {
        print_json(summary)?;
        return Ok(ExitCode::SUCCESS);
    }
    let g = green_bold();
    let c = cyan();
    let d = dim();
    let mut out = String::new();
    for pkg in &summary.packages {
        writeln!(
            out,
            "  {d}{}{d:#} {c}{}{c:#}@{} {d}({}){d:#}",
            pkg.kind.key_prefix(),
            sanitize_terminal(&pkg.name),
            sanitize_terminal(&pkg.resolved_version),
            sanitize_terminal(&pkg.backend)
        )?;
    }
    writeln!(
        out,
        "{g}{verb}{g:#} {d}({}){d:#}",
        short_key(&summary.env_key)
    )?;
    print_out(&out)
}

pub(super) fn current_dir() -> Result<PathBuf> {
    env::current_dir()
        .map_err(|err| AppError::msg(format!("failed to read current working directory: {err}")))
}

/// Global commands also work from a deleted directory.
pub(super) fn cwd_or_root() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

pub(super) fn cwd_for(cfg_target: ConfigTarget) -> Result<PathBuf> {
    match cfg_target {
        ConfigTarget::Global => Ok(cwd_or_root()),
        ConfigTarget::Project => current_dir(),
    }
}

pub(super) fn resolve_target_config(engine: &Engine, cfg_target: ConfigTarget) -> Result<PathBuf> {
    match cfg_target {
        ConfigTarget::Global => Ok(engine.paths().global_config_file()),
        ConfigTarget::Project => {
            let cwd = current_dir()?;
            Ok(find_nearest_config(&cwd).unwrap_or_else(|| cwd.join(CONFIG_FILENAME)))
        }
    }
}

pub(super) fn parse_specs(raw: &[String]) -> Result<Vec<PackageSpec>> {
    raw.iter()
        .map(|s| PackageSpec::parse(s).map_err(AppError::from))
        .collect()
}

pub(super) fn short_key(key: &str) -> &str {
    key.get(..12).unwrap_or(key)
}
