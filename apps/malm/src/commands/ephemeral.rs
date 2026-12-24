//! Ephemeral environment subcommands (`shell`, `x`) and process execution helpers.

use std::borrow::Cow;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode};

use malm_core::env::{EnvLookup, EnvMutation, EnvPatch, compute_transition};
use malm_core::lockfile::PackageKind;
use malm_engine::ShellHookMode;

use super::{Command, CommandContext, current_dir, parse_specs};
use crate::cli::EphemeralArgs;
use crate::output::{AppError, Result, engine_err_to_report, with_spinner};

impl Command for EphemeralArgs {
    fn execute(&self, ctx: &CommandContext<'_>) -> Result<ExitCode> {
        run_ephemeral(ctx, self, None)
    }
}

pub(super) fn run_ephemeral(
    ctx: &CommandContext<'_>,
    args: &EphemeralArgs,
    cmd: Option<&[OsString]>,
) -> Result<ExitCode> {
    let parsed = if args.specs.is_empty() {
        Vec::new()
    } else {
        parse_specs(&args.specs)?
    };
    let pkg_kind = if args.lib {
        PackageKind::Library
    } else {
        PackageKind::Tool
    };
    let shell_hook = if args.shell_hook {
        ShellHookMode::Capture
    } else {
        ShellHookMode::Skip
    };
    let cwd = current_dir()?;
    let patch = with_spinner(ctx.mode, "preparing ephemeral environment...", || {
        let mut merged = EnvPatch::default();
        if let Some(dev_shell) = args.flake.as_deref() {
            let flake_patch = ctx
                .engine
                .ephemeral_flake_env(&cwd, dev_shell, shell_hook)?;
            merged.merge(flake_patch);
        }
        if !parsed.is_empty() {
            let pkg_patch = ctx
                .engine
                .ephemeral_env(&parsed, pkg_kind, args.backend.as_deref())?;
            merged.merge(pkg_patch);
        }
        Ok(merged)
    })
    .map_err(engine_err_to_report)?;

    if let Some(command_line) = cmd {
        let (program, cmd_args) = command_line
            .split_first()
            .ok_or_else(|| AppError::msg("missing command after `--`"))?;
        run_with_patch(program, cmd_args, &patch)
    } else {
        let shell_bin = env::var_os("SHELL")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OsString::from("/bin/sh"));
        run_with_patch(&shell_bin, &[], &patch)
    }
}

/// On-demand lookup against the live process environment (avoids copying every env var on `hook-env`).
pub(super) struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get_var(&self, key: &str) -> Option<Cow<'_, str>> {
        env::var(key).ok().map(Cow::Owned)
    }

    fn has_var(&self, key: &str) -> bool {
        env::var_os(key).is_some()
    }
}

pub(super) fn validate_path_utf8() -> Result<()> {
    if let Some(path) = env::var_os("PATH")
        && path.to_str().is_none()
    {
        return Err(AppError::msg(
            "PATH contains non-UTF-8 bytes; malm cannot safely modify it",
        ));
    }
    Ok(())
}

/// Runs `program` with `patch` applied on top of the current environment.
///
/// `__MALM_HASH` and `__MALM_DIFF` are inherited on purpose: they tell the hook in a subshell that
/// the project env is already active, so it doesn't prepend the project's tools over the requested
/// ones.
fn run_with_patch(program: &OsStr, args: &[OsString], patch: &EnvPatch) -> Result<ExitCode> {
    validate_path_utf8()?;
    let (mutations, _) = compute_transition(&ProcessEnv, None, Some(patch));

    let effective_path = mutations
        .iter()
        .rev()
        .find_map(|m| match m {
            EnvMutation::Set { key, value } if key == "PATH" => Some(Some(value.clone())),
            EnvMutation::Unset { key } if key == "PATH" => Some(None),
            EnvMutation::Set { .. } | EnvMutation::Unset { .. } => None,
        })
        .unwrap_or_else(|| env::var("PATH").ok());

    let mut command = ProcessCommand::new(resolve_in_path(program, effective_path.as_deref()));
    command.args(args);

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

    Ok(match run_command(&mut command) {
        Ok(code) => code,
        Err(err) => {
            anstream::eprintln!("malm: failed to run `{}`: {err}", program.display());
            ExitCode::from(if err.kind() == ErrorKind::NotFound {
                127
            } else {
                126
            })
        }
    })
}

/// Replaces malm with the command, so signals and exit statuses need no forwarding.
#[cfg(unix)]
fn run_command(command: &mut ProcessCommand) -> io::Result<ExitCode> {
    use std::os::unix::process::CommandExt as _;
    Err(command.exec())
}

#[cfg(not(unix))]
fn run_command(command: &mut ProcessCommand) -> io::Result<ExitCode> {
    let status = command.status()?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}

fn resolve_in_path(program: &OsStr, path_var: Option<&str>) -> PathBuf {
    if program.as_encoded_bytes().contains(&b'/') {
        return PathBuf::from(program);
    }
    path_var
        .unwrap_or_default()
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join(program))
        .find(|candidate| is_executable_file(candidate))
        .unwrap_or_else(|| PathBuf::from(program))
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
