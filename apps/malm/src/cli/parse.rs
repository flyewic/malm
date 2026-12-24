//! Hand-rolled top-level CLI argument parser and shared parsing helpers for `malm`.

use std::ffi::OsString;

use super::help::{
    CHECK_HELP, DOCTOR_HELP, HELP_HELP, INIT_HELP, INSTALL_HELP, LIST_HELP, MAIN_HELP, SEARCH_HELP,
    SHELL_HELP, TASKS_HELP, TYPES_HELP, USE_HELP, VERSION, VERSIONS_HELP,
};
use super::subcommands::{
    parse_cache, parse_clean, parse_complete, parse_explain, parse_hook_env, parse_remove,
    parse_run, parse_shell_pos, parse_update, parse_validate, parse_x,
};
use super::types::{Cli, Commands, ParseOutcome};
use crate::output::{AppError, Result};

/// Cursor over raw CLI arguments (after `argv[0]`).
pub(super) struct ArgIter<I> {
    args: I,
    pub(super) json: bool,
}

impl<I: Iterator<Item = OsString>> ArgIter<I> {
    fn new(mut args: I) -> Self {
        // Skip program name (`argv[0]`).
        drop(args.next());
        Self { args, json: false }
    }

    pub(super) fn next_os(&mut self) -> Option<OsString> {
        self.args.next()
    }

    pub(super) fn next_str(&mut self) -> Result<Option<String>> {
        let Some(raw) = self.args.next() else {
            return Ok(None);
        };
        raw.into_string()
            .map(Some)
            .map_err(|bad| AppError::msg(format!("invalid UTF-8 argument: `{}`", bad.display())))
    }

    fn next_value(&mut self, flag: &str) -> Result<String> {
        self.next_str()?
            .ok_or_else(|| AppError::msg(format!("missing value for `{flag}`")))
    }

    /// Matches either `--flag <val>` or `--flag=<val>`.
    pub(super) fn take_flag_value(&mut self, arg: &str, flag: &str) -> Result<Option<String>> {
        if arg == flag {
            return self.next_value(flag).map(Some);
        }
        if let Some(rest) = arg.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
            return Ok(Some(rest.to_owned()));
        }
        Ok(None)
    }

    pub(super) fn rest_os(&mut self) -> Vec<OsString> {
        self.args.by_ref().collect()
    }
}

/// Parses CLI arguments from an iterator starting with `argv[0]`.
pub(crate) fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<ParseOutcome> {
    let mut it = ArgIter::new(args.into_iter());
    let mut skill = false;
    let mut subcmd: Option<String> = None;

    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Print(MAIN_HELP.to_owned())),
            "-V" | "--version" => return Ok(ParseOutcome::Print(format!("malm {VERSION}\n"))),
            "--json" => it.json = true,
            "--skill" => skill = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` (run `malm --help`)"
                )));
            }
            _ => {
                subcmd = Some(arg);
                break;
            }
        }
    }

    if skill && it.json {
        return Err(AppError::msg("`--skill` cannot be combined with `--json`"));
    }
    if skill && subcmd.is_some() {
        return Err(AppError::msg(
            "`--skill` cannot be combined with a subcommand",
        ));
    }
    if skill {
        return Ok(ParseOutcome::Run(Cli {
            json: false,
            skill: true,
            command: None,
        }));
    }

    let Some(name) = subcmd else {
        return Ok(ParseOutcome::Run(Cli {
            json: it.json,
            skill: false,
            command: None,
        }));
    };

    let command = match parse_subcommand(&name, &mut it)? {
        SubOutcome::Help(text) => return Ok(ParseOutcome::Print(text)),
        SubOutcome::Cmd(cmd) => cmd,
    };

    Ok(ParseOutcome::Run(Cli {
        json: it.json,
        skill: false,
        command: Some(command),
    }))
}

pub(super) enum SubOutcome {
    Help(String),
    Cmd(Commands),
}

fn parse_subcommand<I: Iterator<Item = OsString>>(
    name: &str,
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    match name {
        "init" => parse_flag_cmd(it, INIT_HELP, &["--luau"], |luau| Commands::Init { luau }),
        "install" => parse_no_args(it, INSTALL_HELP, Commands::Install),
        "list" | "ls" => parse_no_args(it, LIST_HELP, Commands::List),
        "help" => parse_help(it),
        "run" => parse_run(it),
        "tasks" => parse_flag_cmd(it, TASKS_HELP, &["-a", "--all"], |all| Commands::Tasks {
            all,
        }),
        "check" => parse_no_args(it, CHECK_HELP, Commands::Check),
        "validate" => parse_validate(it),
        "types" => parse_flag_cmd(it, TYPES_HELP, &["--setup"], |setup| Commands::Types {
            setup,
        }),
        "explain" => parse_explain(it),
        "doctor" => parse_no_args(it, DOCTOR_HELP, Commands::Doctor),
        "use" => parse_specs_cmd(it, "use", USE_HELP, true, |specs, lib, backend, global| {
            Commands::Use {
                specs,
                lib,
                backend,
                global,
            }
        }),
        "remove" => parse_remove(it),
        "update" => parse_update(it),
        "shell" => parse_specs_cmd(it, "shell", SHELL_HELP, false, |specs, lib, backend, _| {
            Commands::Shell {
                specs,
                lib,
                backend,
            }
        }),
        "x" => parse_x(it),
        "search" => parse_backend_arg(
            it,
            "search",
            SEARCH_HELP,
            "`malm search` requires a query",
            |query, backend| Commands::Search { query, backend },
        ),
        "versions" => parse_backend_arg(
            it,
            "versions",
            VERSIONS_HELP,
            "`malm versions` requires a package name",
            |package, backend| Commands::Versions { package, backend },
        ),
        "activate" => parse_shell_pos(it, "activate", |shell| Commands::Activate { shell }),
        "completions" => {
            parse_shell_pos(it, "completions", |shell| Commands::Completions { shell })
        }
        "__complete" => parse_complete(it),
        "hook-env" => parse_hook_env(it),
        "clean" => parse_clean(it),
        "cache" => parse_cache(it),
        other => Err(AppError::msg(format!(
            "unrecognized subcommand `{other}` (run `malm --help`)"
        ))),
    }
}

fn parse_help<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut target: Option<String> = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "--json" => it.json = true,
            "-h" | "--help" => return Ok(SubOutcome::Help(HELP_HELP.to_owned())),
            _ => {
                if target.is_some() {
                    return Err(AppError::msg(format!("unexpected argument `{arg}`")));
                }
                target = Some(arg);
            }
        }
    }
    let Some(cmd) = target else {
        return Ok(SubOutcome::Help(MAIN_HELP.to_owned()));
    };
    if cmd == "help" {
        return Ok(SubOutcome::Help(HELP_HELP.to_owned()));
    }
    let mut help_it = ArgIter::new([OsString::from("malm"), OsString::from("--help")].into_iter());
    parse_subcommand(&cmd, &mut help_it)
}

fn parse_no_args<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
    help: &str,
    cmd: Commands,
) -> Result<SubOutcome> {
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(help.to_owned())),
            "--json" => it.json = true,
            other => return Err(AppError::msg(format!("unexpected argument `{other}`"))),
        }
    }
    Ok(SubOutcome::Cmd(cmd))
}

fn parse_flag_cmd<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
    help: &str,
    flags: &[&str],
    build: impl FnOnce(bool) -> Commands,
) -> Result<SubOutcome> {
    let mut enabled = false;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(help.to_owned())),
            "--json" => it.json = true,
            s if flags.contains(&s) => enabled = true,
            other => return Err(AppError::msg(format!("unexpected argument `{other}`"))),
        }
    }
    Ok(SubOutcome::Cmd(build(enabled)))
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "internal helper distinguishing `use` (allows --global) from `shell`"
)]
fn parse_specs_cmd<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
    name: &str,
    help: &str,
    allow_global: bool,
    build: impl FnOnce(Vec<String>, bool, Option<String>, bool) -> Commands,
) -> Result<SubOutcome> {
    let mut specs = Vec::new();
    let mut lib = false;
    let mut backend = None;
    let mut global = false;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            specs.push(arg);
            continue;
        }
        if let Some(val) = it.take_flag_value(&arg, "--backend")? {
            backend = Some(val);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(SubOutcome::Help(help.to_owned())),
            "--json" => it.json = true,
            "--lib" => lib = true,
            "-g" | "--global" if allow_global => global = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `{name}`"
                )));
            }
            _ => specs.push(arg),
        }
    }
    if specs.is_empty() {
        return Err(AppError::msg(format!(
            "`malm {name}` requires at least one package spec"
        )));
    }
    Ok(SubOutcome::Cmd(build(specs, lib, backend, global)))
}

fn parse_backend_arg<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
    name: &str,
    help: &str,
    missing_msg: &str,
    build: impl FnOnce(String, Option<String>) -> Commands,
) -> Result<SubOutcome> {
    let mut value = None;
    let mut backend = None;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            if value.is_none() {
                value = Some(arg);
                continue;
            }
            return Err(AppError::msg(format!("unexpected argument `{arg}`")));
        }
        if let Some(val) = it.take_flag_value(&arg, "--backend")? {
            backend = Some(val);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(SubOutcome::Help(help.to_owned())),
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `{name}`"
                )));
            }
            _ if value.is_none() => value = Some(arg),
            _ => return Err(AppError::msg(format!("unexpected argument `{arg}`"))),
        }
    }
    let value = value.ok_or_else(|| AppError::msg(missing_msg))?;
    Ok(SubOutcome::Cmd(build(value, backend)))
}
