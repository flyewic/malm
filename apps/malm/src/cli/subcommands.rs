//! Subcommand-specific CLI argument parsers for `malm`.

use std::ffi::OsString;

use malm_core::shell::Shell;

use super::help::{
    CACHE_HELP, CLEAN_HELP, COMPLETE_HELP, EXPLAIN_HELP, HOOK_ENV_HELP, INIT_HELP, REMOVE_HELP,
    RUN_HELP, SHELL_HELP, UPDATE_HELP, VALIDATE_HELP, X_HELP,
};
use super::parse::{ArgIter, SubOutcome};
use super::types::{CacheAction, CleanArgs, Commands, CompleteKind, EphemeralArgs, RunArgs};
use crate::output::{AppError, Result};

pub(super) fn parse_init<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut luau = false;
    let mut flake: Option<String> = None;
    let mut flake_takes_opt_arg = false;
    while let Some(arg) = it.next_str()? {
        let allow_flake_arg = std::mem::take(&mut flake_takes_opt_arg);
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(INIT_HELP.to_owned())),
            "--json" => it.json = true,
            "--luau" => luau = true,
            "--flake" => {
                flake = Some(".#default".to_owned());
                flake_takes_opt_arg = true;
            }
            s if s.starts_with("--flake=") => {
                let val = s.strip_prefix("--flake=").unwrap_or("");
                if val.is_empty() {
                    return Err(AppError::msg("`--flake=` requires a non-empty flake ref"));
                }
                flake = Some(val.to_owned());
            }
            other if allow_flake_arg && !other.starts_with('-') => {
                flake = Some(other.to_owned());
            }
            other => return Err(AppError::msg(format!("unexpected argument `{other}`"))),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Init { luau, flake }))
}

pub(super) fn parse_shell<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut env = EphemeralArgs::default();
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            env.specs.push(arg);
            continue;
        }
        if let Some(val) = it.take_flag_value(&arg, "--backend")? {
            env.backend = Some(val);
            continue;
        }
        if let Some(val) = it.take_flag_value(&arg, "--flake")? {
            env.flake = Some(val);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(SubOutcome::Help(SHELL_HELP.to_owned())),
            "--json" => it.json = true,
            "--lib" => env.lib = true,
            "--shell-hook" => env.shell_hook = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `shell`"
                )));
            }
            _ => env.specs.push(arg),
        }
    }
    if env.specs.is_empty() && env.flake.is_none() {
        return Err(AppError::msg(
            "`malm shell` requires at least one package spec or `--flake <REF>`",
        ));
    }
    Ok(SubOutcome::Cmd(Commands::Shell(env)))
}

pub(super) fn parse_run<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut out = RunArgs::default();
    let mut task: Option<String> = None;

    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "--" => {
                out.passthrough = it.rest_os();
                break;
            }
            "-h" | "--help" => return Ok(SubOutcome::Help(RUN_HELP.to_owned())),
            "--json" => it.json = true,
            "--dry-run" => out.dry_run = true,
            "-y" | "--yes" => out.yes = true,
            "--no-deps" => out.no_deps = true,
            s if s.starts_with('-') && task.is_none() => {
                return Err(AppError::msg(format!("unexpected option `{s}`")));
            }
            _ => {
                if task.is_none() {
                    task = Some(arg);
                } else {
                    out.args.push(arg);
                }
            }
        }
    }

    out.task = task;
    Ok(SubOutcome::Cmd(Commands::Run(out)))
}

pub(super) fn parse_remove<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    let mut names = Vec::new();
    let mut tool = false;
    let mut lib = false;
    let mut global = false;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            names.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(SubOutcome::Help(REMOVE_HELP.to_owned())),
            "--json" => it.json = true,
            "--tool" => tool = true,
            "--lib" => lib = true,
            "-g" | "--global" => global = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `remove`"
                )));
            }
            _ => names.push(arg),
        }
    }
    if tool && lib {
        return Err(AppError::msg("`--tool` and `--lib` cannot be combined"));
    }
    if names.is_empty() {
        return Err(AppError::msg(
            "`malm remove` requires at least one package name",
        ));
    }
    Ok(SubOutcome::Cmd(Commands::Remove {
        names,
        tool,
        lib,
        global,
    }))
}

pub(super) fn parse_update<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    let mut packages = Vec::new();
    let mut positional_only = false;
    while let Some(arg) = it.next_str()? {
        if positional_only {
            packages.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(SubOutcome::Help(UPDATE_HELP.to_owned())),
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `update`"
                )));
            }
            _ => packages.push(arg),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Update { packages }))
}

pub(super) fn parse_x<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut env = EphemeralArgs::default();
    let mut cmd = Vec::new();

    while let Some(raw) = it.next_os() {
        if raw == "--" {
            cmd = it.rest_os();
            break;
        }
        let arg = raw
            .into_string()
            .map_err(|bad| AppError::msg(format!("invalid UTF-8 argument: `{}`", bad.display())))?;
        if let Some(val) = it.take_flag_value(&arg, "--backend")? {
            env.backend = Some(val);
            continue;
        }
        if let Some(val) = it.take_flag_value(&arg, "--flake")? {
            env.flake = Some(val);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(X_HELP.to_owned())),
            "--json" => it.json = true,
            "--lib" => env.lib = true,
            "--shell-hook" => env.shell_hook = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!("unexpected option `{s}` for `x`")));
            }
            _ => env.specs.push(arg),
        }
    }
    if env.specs.is_empty() && env.flake.is_none() {
        return Err(AppError::msg(
            "`malm x` requires at least one package spec or `--flake <REF>`",
        ));
    }
    if cmd.is_empty() {
        return Err(AppError::msg("`malm x` requires `-- <command> [args...]`"));
    }
    Ok(SubOutcome::Cmd(Commands::X { env, cmd }))
}

pub(super) fn parse_explain<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    let mut topic = None;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            if topic.is_none() {
                topic = Some(arg);
                continue;
            }
            return Err(AppError::msg(format!("unexpected argument `{arg}`")));
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(SubOutcome::Help(EXPLAIN_HELP.to_owned())),
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `explain`"
                )));
            }
            _ if topic.is_none() => topic = Some(arg),
            _ => return Err(AppError::msg(format!("unexpected argument `{arg}`"))),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Explain { topic }))
}

pub(super) fn parse_validate<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    let mut backend = None;
    while let Some(arg) = it.next_str()? {
        if let Some(val) = it.take_flag_value(&arg, "--backend")? {
            backend = Some(val);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(VALIDATE_HELP.to_owned())),
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `validate`"
                )));
            }
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `validate`"
                )));
            }
        }
    }
    Ok(SubOutcome::Cmd(Commands::Validate { backend }))
}

pub(super) fn parse_shell_pos<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
    name: &str,
    build: impl FnOnce(Shell) -> Commands,
) -> Result<SubOutcome> {
    let mut shell_arg = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(format!(
                    "Usage: malm {name} <bash|zsh|fish>\n"
                )));
            }
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `{name}`"
                )));
            }
            _ if shell_arg.is_none() => shell_arg = Some(arg),
            _ => return Err(AppError::msg(format!("unexpected argument `{arg}`"))),
        }
    }
    let raw = shell_arg.ok_or_else(|| {
        AppError::msg(format!(
            "`malm {name}` requires a shell (`bash`, `zsh`, or `fish`)"
        ))
    })?;
    let shell: Shell = raw.parse().map_err(AppError::msg)?;
    Ok(SubOutcome::Cmd(build(shell)))
}

pub(super) fn parse_hook_env<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    let mut shell_arg = None;
    while let Some(arg) = it.next_str()? {
        if let Some(val) = it.take_flag_value(&arg, "--shell")? {
            shell_arg = Some(val);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(HOOK_ENV_HELP.to_owned())),
            "--json" => it.json = true,
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `hook-env`"
                )));
            }
        }
    }
    let raw = shell_arg
        .ok_or_else(|| AppError::msg("`malm hook-env` requires `--shell <bash|zsh|fish>`"))?;
    let shell: Shell = raw.parse().map_err(AppError::msg)?;
    Ok(SubOutcome::Cmd(Commands::HookEnv { shell }))
}

pub(super) fn parse_clean<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut args = CleanArgs::default();
    while let Some(arg) = it.next_str()? {
        if let Some(val) = it.take_flag_value(&arg, "--older-than")? {
            args.older_than = Some(val);
            continue;
        }
        if let Some(val) = it.take_flag_value(&arg, "--repo")? {
            args.repos.push(val);
            continue;
        }
        if let Some(val) = it.take_flag_value(&arg, "--ignore")? {
            args.ignore.push(val);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(CLEAN_HELP.to_owned())),
            "--json" => it.json = true,
            "--dry-run" => args.dry_run = true,
            "--all" => args.all = true,
            "--stale" => args.stale = true,
            "--ephemeral" => args.ephemeral = true,
            "--index" => args.index = true,
            "--nix-gc" => args.nix_gc = true,
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `clean`"
                )));
            }
        }
    }
    Ok(SubOutcome::Cmd(Commands::Clean(args)))
}

pub(super) fn parse_cache<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut action = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(CACHE_HELP.to_owned())),
            "--json" => it.json = true,
            "gc" if action.is_none() => action = Some(CacheAction::Gc),
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `cache` (expected `gc`)"
                )));
            }
        }
    }
    let action = action.ok_or_else(|| AppError::msg("`malm cache` requires subcommand `gc`"))?;
    Ok(SubOutcome::Cmd(Commands::Cache { action }))
}

pub(super) fn parse_complete<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    let Some(kind) = it.next_str()? else {
        return Err(AppError::msg(
            "`malm __complete` requires a target (`tasks`, `task-args`, or `packages`)",
        ));
    };
    match kind.as_str() {
        "-h" | "--help" => Ok(SubOutcome::Help(COMPLETE_HELP.to_owned())),
        "tasks" => {
            if let Some(arg) = it.next_str()? {
                return Err(AppError::msg(format!(
                    "unexpected argument `{arg}` for `__complete tasks`"
                )));
            }
            Ok(SubOutcome::Cmd(Commands::Complete(CompleteKind::Tasks)))
        }
        "task-args" => {
            let task = it
                .next_str()?
                .ok_or_else(|| AppError::msg("`malm __complete task-args` requires a task name"))?;
            let mut cur = String::new();
            let mut prior = Vec::new();
            let mut positional_only = false;
            while let Some(arg) = it.next_str()? {
                if positional_only {
                    prior.push(arg);
                    continue;
                }
                if arg == "--" {
                    positional_only = true;
                } else if let Some(val) = it.take_flag_value(&arg, "--cur")? {
                    cur = val;
                } else {
                    prior.push(arg);
                }
            }
            Ok(SubOutcome::Cmd(Commands::Complete(
                CompleteKind::TaskArgs { task, cur, prior },
            )))
        }
        "packages" => {
            let mut tool = false;
            let mut lib = false;
            while let Some(arg) = it.next_str()? {
                match arg.as_str() {
                    "--tool" => tool = true,
                    "--lib" => lib = true,
                    other => {
                        return Err(AppError::msg(format!(
                            "unexpected argument `{other}` for `__complete packages`"
                        )));
                    }
                }
            }
            Ok(SubOutcome::Cmd(Commands::Complete(
                CompleteKind::Packages { tool, lib },
            )))
        }
        other => Err(AppError::msg(format!(
            "unknown `__complete` target `{other}` (expected `tasks`, `task-args`, or `packages`)"
        ))),
    }
}
