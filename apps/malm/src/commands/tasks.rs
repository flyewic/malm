//! Task execution and listing subcommands: `run` and `tasks`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command as ProcessCommand, ExitCode, Stdio};

use malm_core::env::{EnvMutation, EnvPatch, compute_transition};
use malm_engine::{TaskDepsMode, TaskVisibility};
use malm_script::{HostContext, TaskRuntime, run_malm_luau_task};
use serde::Serialize;

use super::ephemeral::{ProcessEnv, validate_path_utf8};
use super::{Command, CommandContext, current_dir};
use crate::cli::RunArgs;
use crate::output::{
    AppError, OutputMode, Result, cyan, dim, engine_err_to_report, print_json, print_out,
    sanitize_terminal, with_spinner, yellow,
};

#[derive(Serialize)]
struct RunOut<'a> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_step: Option<&'a str>,
    steps: &'a [malm_engine::PreparedTaskStep],
}

impl Command for RunArgs {
    fn execute(&self, ctx: &CommandContext<'_>) -> Result<ExitCode> {
        let cwd = current_dir()?;
        let deps_mode = if self.no_deps {
            TaskDepsMode::SkipDeps
        } else {
            TaskDepsMode::IncludeDeps
        };
        let plan = ctx
            .engine
            .plan_task_run(&cwd, self.task.as_deref(), &self.args, deps_mode)
            .map_err(engine_err_to_report)?;

        if self.dry_run {
            return render_task_dry_run(&plan.steps, ctx.mode);
        }

        confirm_task_steps(&plan.steps, self.yes, ctx.mode)?;

        let env_patch = if plan.env_is_empty {
            EnvPatch::default()
        } else {
            with_spinner(ctx.mode, "preparing environment...", || {
                ctx.engine.resolve_project_env(&cwd)
            })
            .map_err(engine_err_to_report)?
        };

        validate_path_utf8()?;
        let (mutations, _) = compute_transition(&ProcessEnv, None, Some(&env_patch));

        let last_idx = plan.steps.len().saturating_sub(1);
        for (idx, step) in plan.steps.iter().enumerate() {
            let is_target = idx == last_idx;
            if let Some(ref script_path) = step.script_path {
                if let Some(code) = run_luau_task_step(
                    step,
                    script_path,
                    &mutations,
                    &self.passthrough,
                    is_target,
                    self.yes,
                    ctx.mode,
                )? {
                    if ctx.mode == OutputMode::Json {
                        print_json(&RunOut {
                            ok: false,
                            exit_code: Some(code),
                            failed_step: Some(&step.name),
                            steps: &plan.steps,
                        })?;
                    }
                    return Ok(ExitCode::from(code));
                }
                continue;
            }
            for cmd in &step.commands {
                if let Some(code) = run_shell_task_cmd(
                    step,
                    cmd,
                    &mutations,
                    &self.passthrough,
                    is_target,
                    ctx.mode,
                )? {
                    if ctx.mode == OutputMode::Json {
                        print_json(&RunOut {
                            ok: false,
                            exit_code: Some(code),
                            failed_step: Some(&step.name),
                            steps: &plan.steps,
                        })?;
                    }
                    return Ok(ExitCode::from(code));
                }
            }
        }

        if ctx.mode == OutputMode::Json {
            print_json(&RunOut {
                ok: true,
                exit_code: Some(0),
                failed_step: None,
                steps: &plan.steps,
            })?;
        }

        Ok(ExitCode::SUCCESS)
    }
}

pub(super) fn cmd_tasks(ctx: &CommandContext<'_>, visibility: TaskVisibility) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let tasks = ctx
        .engine
        .list_tasks(&cwd, visibility)
        .map_err(engine_err_to_report)?;

    if ctx.mode == OutputMode::Json {
        print_json(&tasks)?;
        return Ok(ExitCode::SUCCESS);
    }

    if tasks.is_empty() {
        let d = dim();
        return print_out(&format!("{d}no tasks declared{d:#}\n"));
    }

    let c = cyan();
    let d = dim();
    let rows: Vec<(String, String)> = tasks
        .iter()
        .map(|task| {
            let name = sanitize_terminal(&task.name);
            let args_suffix = if task.args.is_empty() {
                String::new()
            } else {
                let formatted: Vec<String> = task
                    .args
                    .iter()
                    .map(|a| {
                        if let Some(ref def) = a.default {
                            format!(
                                "[{}={}]",
                                sanitize_terminal(&a.name),
                                sanitize_terminal(def)
                            )
                        } else {
                            format!("<{}>", sanitize_terminal(&a.name))
                        }
                    })
                    .collect();
                format!(" {}", formatted.join(" "))
            };
            let marker = if task.default { " (default)" } else { "" };
            let label = format!("{name}{args_suffix}{marker}");
            let desc = task.desc.as_deref().map_or_default(sanitize_terminal);
            (label, desc)
        })
        .collect();

    let max_label = rows
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0);

    let mut out = String::new();
    for (label, desc) in &rows {
        if desc.is_empty() {
            writeln!(out, "{c}{label}{c:#}")?;
        } else {
            let pad = " ".repeat(max_label.saturating_sub(label.chars().count()) + 2);
            writeln!(out, "{c}{label}{c:#}{pad}{d}{desc}{d:#}")?;
        }
    }
    print_out(&out)
}

fn render_task_dry_run(
    steps: &[malm_engine::PreparedTaskStep],
    mode: OutputMode,
) -> Result<ExitCode> {
    if mode == OutputMode::Json {
        #[derive(Serialize)]
        struct DryRunOut<'a> {
            dry_run: bool,
            steps: &'a [malm_engine::PreparedTaskStep],
        }
        print_json(&DryRunOut {
            dry_run: true,
            steps,
        })?;
        return Ok(ExitCode::SUCCESS);
    }

    let c = cyan();
    let d = dim();
    let mut out = String::new();
    for step in steps {
        writeln!(
            out,
            "{c}{}{c:#} {d}({}){d:#}",
            sanitize_terminal(&step.name),
            step.working_dir.display()
        )?;
        if let Some(ref script_path) = step.script_path {
            writeln!(out, "  (luau function in {})", script_path.display())?;
        }
        for cmd in &step.commands {
            writeln!(out, "  $ {}", sanitize_terminal(cmd))?;
        }
    }
    print_out(&out)
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "internal helper forwarding is_target flag"
)]
fn run_shell_task_cmd(
    step: &malm_engine::PreparedTaskStep,
    cmd: &str,
    mutations: &[EnvMutation],
    passthrough: &[OsString],
    is_target: bool,
    mode: OutputMode,
) -> Result<Option<u8>> {
    let mut command = ProcessCommand::new("sh");
    command.arg("-c").arg(cmd);
    if is_target && !passthrough.is_empty() {
        command.arg("_").args(passthrough);
    }
    command.current_dir(&step.working_dir);
    if mode == OutputMode::Json {
        command.stdout(Stdio::from(io::stderr()));
    }
    for mutation in mutations {
        match mutation {
            EnvMutation::Set { key, value } => {
                command.env(key, value);
            }
            EnvMutation::Unset { key } => {
                command.env_remove(key);
            }
        }
    }
    for (k, v) in &step.env {
        command.env(k, v);
    }
    let status = command.status().map_err(|err| {
        AppError::msg(format!(
            "failed to execute task `{}` command `{cmd}`: {err}",
            sanitize_terminal(&step.name)
        ))
    })?;
    if status.success() {
        Ok(None)
    } else {
        Ok(Some(
            status
                .code()
                .and_then(|c| u8::try_from(c).ok())
                .unwrap_or(1),
        ))
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "internal helper forwarding is_target and auto_yes flags"
)]
fn run_luau_task_step(
    step: &malm_engine::PreparedTaskStep,
    script_path: &Path,
    mutations: &[EnvMutation],
    passthrough: &[OsString],
    is_target: bool,
    auto_yes: bool,
    mode: OutputMode,
) -> Result<Option<u8>> {
    let source = fs::read_to_string(script_path).map_err(|err| {
        AppError::msg(format!("failed to read `{}`: {err}", script_path.display()))
    })?;
    let mut effective_env: BTreeMap<String, String> = env::vars().collect();
    for mutation in mutations {
        match mutation {
            EnvMutation::Set { key, value } => {
                effective_env.insert(key.clone(), value.clone());
            }
            EnvMutation::Unset { key } => {
                effective_env.remove(key);
            }
        }
    }
    for (k, v) in &step.env {
        effective_env.insert(k.clone(), v.clone());
    }
    let passthrough_strings = if is_target {
        passthrough
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    } else {
        Vec::new()
    };
    let runtime = TaskRuntime {
        cwd: step.working_dir.clone(),
        env: effective_env,
        args: step.bound_args.clone(),
        passthrough: passthrough_strings,
        json_mode: mode == OutputMode::Json,
        auto_yes,
    };
    let filename = script_path.display().to_string();
    match run_malm_luau_task(
        &source,
        &filename,
        &step.name,
        &HostContext::default(),
        runtime,
    ) {
        Ok(()) => Ok(None),
        Err(err) => {
            anstream::eprintln!(
                "malm: task `{}` failed: {err}",
                sanitize_terminal(&step.name)
            );
            Ok(Some(1))
        }
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "CLI --yes flag forwarded to confirmation helper"
)]
fn confirm_task_steps(
    steps: &[malm_engine::PreparedTaskStep],
    auto_yes: bool,
    mode: OutputMode,
) -> Result<()> {
    for step in steps {
        if step.confirm && !auto_yes {
            if mode == OutputMode::Json {
                return Err(AppError::msg(format!(
                    "task `{}` requires confirmation; pass `--yes` in non-interactive mode",
                    step.name
                )));
            }
            let safe_name = sanitize_terminal(&step.name);
            let y = yellow();
            anstream::eprint!("{y}malm:{y:#} run task `{safe_name}`? [y/N] ");
            let mut answer = String::new();
            io::stdin()
                .read_line(&mut answer)
                .map_err(|err| AppError::msg(format!("failed to read confirmation: {err}")))?;
            let trimmed = answer.trim();
            if !trimmed.eq_ignore_ascii_case("y") && !trimmed.eq_ignore_ascii_case("yes") {
                return Err(AppError::msg(format!("aborted task `{safe_name}`")));
            }
        }
    }
    Ok(())
}
