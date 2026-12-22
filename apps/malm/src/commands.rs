//! Subcommand handlers for `malm`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use malm_backend::DiagnosticSeverity;
use malm_core::cache::format_byte_size;
use malm_core::config::{CONFIG_FILENAME, SCRIPT_FILENAME};
use malm_core::env::{EnvLookup, EnvMutation, EnvPatch, compute_transition};
use malm_core::gc::parse_duration;
use malm_core::lockfile::PackageKind;
use malm_core::shell::{Shell, render_activate};
use malm_core::task::TaskArgSpec;
use malm_core::version::PackageSpec;
use malm_engine::cache::{CleanOptions, expand_tilde};
use malm_engine::discovery::find_nearest_config;
use malm_engine::{
    ConfigTarget, EMPTY_HASH_PREFIX, Engine, FAILED_HASH_PREFIX, InstallSummary, MISS_HASH_PREFIX,
    TaskDepsMode, TaskVisibility,
};
use malm_script::{
    DEFAULT_LUAURC, EDITOR_MODULE_REL_PATH, HostContext, LUAURC_FILENAME, STARTER_LUAU,
    TaskRuntime, malm_editor_module, run_malm_luau_task,
};
use serde::Serialize;

use crate::cli::{CleanArgs, CompleteKind, RunArgs, render_completions};
use crate::output::{
    AppError, OutputMode, Result, cyan, dim, engine_err_to_report, green_bold, print_json,
    print_out, red_bold, sanitize_terminal, with_spinner, write_raw_out, write_styled_out, yellow,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitFormat {
    Toml,
    Luau,
}

pub(crate) fn cmd_init(format: InitFormat, mode: OutputMode) -> Result<ExitCode> {
    let (filename, template) = match format {
        InitFormat::Luau => (SCRIPT_FILENAME, STARTER_LUAU),
        InitFormat::Toml => (
            CONFIG_FILENAME,
            "\
# [settings]
# default_backend = \"nix\"
# default_task = \"hello\"
# auto_build = false

[tools]
# ripgrep = \"15.2\"
# node = \"22\"

[libraries]
# openssl = \"3.6\"
# pkg-config = \"latest\"

[env]
# RUST_LOG = \"info\"

# [tasks.hello]
# desc = \"Example task\"
# run = \"echo hello\"
",
        ),
    };
    let cwd = current_dir()?;
    let dest = cwd.join(filename);
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&dest)
        .map_err(|err| {
            if err.kind() == ErrorKind::AlreadyExists {
                AppError::msg(format!("`{}` already exists", dest.display()))
            } else {
                AppError::msg(format!("failed to create `{}`: {err}", dest.display()))
            }
        })?;
    file.write_all(template.as_bytes())
        .map_err(|err| AppError::msg(format!("failed to write `{}`: {err}", dest.display())))?;

    if format == InitFormat::Luau {
        setup_editor_types(&cwd)?;
    }

    if mode == OutputMode::Json {
        #[derive(Serialize)]
        struct InitOut<'a> {
            created: &'a Path,
        }
        print_json(&InitOut { created: &dest })?;
        return Ok(ExitCode::SUCCESS);
    }

    let g = green_bold();
    print_out(&format!("{g}created{g:#} {}\n", dest.display()))
}

pub(crate) fn cmd_use(
    engine: &Engine,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cfg_target: ConfigTarget,
    mode: OutputMode,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let cfg_path = resolve_target_config(engine, cfg_target)?;
    let cwd = cwd_for(cfg_target)?;
    let summary = with_spinner(mode, "resolving & installing packages...", || {
        engine.use_packages(&cfg_path, &cwd, cfg_target, &parsed, pkg_kind, backend)
    })
    .map_err(engine_err_to_report)?;
    render_summary("ready", &summary, mode)
}

pub(crate) fn cmd_remove(
    engine: &Engine,
    names: &[String],
    kind_filter: Option<PackageKind>,
    cfg_target: ConfigTarget,
    mode: OutputMode,
) -> Result<ExitCode> {
    let cfg_path = resolve_target_config(engine, cfg_target)?;
    let cwd = cwd_for(cfg_target)?;
    let summary = with_spinner(mode, "updating environment...", || {
        engine.remove_packages(&cfg_path, &cwd, cfg_target, names, kind_filter)
    })
    .map_err(engine_err_to_report)?;

    let unknown: Vec<&str> = names
        .iter()
        .filter(|name| !summary.removed.contains(name))
        .map(String::as_str)
        .collect();

    if mode == OutputMode::Json {
        #[derive(Serialize)]
        struct RemoveOut<'a> {
            removed: &'a [String],
            unknown: &'a [&'a str],
            rebuild_error: Option<String>,
        }
        print_json(&RemoveOut {
            removed: &summary.removed,
            unknown: &unknown,
            rebuild_error: summary.rebuild_error.as_ref().map(ToString::to_string),
        })?;
        return Ok(if unknown.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    if !summary.removed.is_empty() {
        let g = green_bold();
        write_styled_out(&format!(
            "{g}removed:{g:#} {}\n",
            summary.removed.join(", ")
        ))?;
    }
    if let Some(err) = summary.rebuild_error {
        let y = yellow();
        anstream::eprintln!("{y}malm:{y:#} the remaining environment could not be rebuilt: {err}");
    }
    if !unknown.is_empty() {
        return Err(AppError::msg(format!(
            "not declared in `{}`: {}",
            cfg_path.display(),
            unknown.join(", ")
        )));
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn cmd_install(engine: &Engine, mode: OutputMode) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let summary = with_spinner(mode, "installing environment...", || engine.install(&cwd))
        .map_err(engine_err_to_report)?;
    render_summary("installed", &summary, mode)
}

pub(crate) fn cmd_list(engine: &Engine, mode: OutputMode) -> Result<ExitCode> {
    struct ListRow {
        name: String,
        kind: &'static str,
        version: String,
        version_len: usize,
        backend: String,
        source: String,
    }

    let cwd = current_dir()?;
    let packages = engine.list_packages(&cwd).map_err(engine_err_to_report)?;

    if mode == OutputMode::Json {
        print_json(&packages)?;
        return Ok(ExitCode::SUCCESS);
    }

    if packages.is_empty() {
        let d = dim();
        return print_out(&format!("{d}no tools or libraries declared{d:#}\n"));
    }

    let c = cyan();
    let d = dim();
    let y = yellow();

    let rows: Vec<ListRow> = packages
        .iter()
        .map(|pkg| {
            let name = sanitize_terminal(&pkg.name);
            let kind = match pkg.kind {
                PackageKind::Tool => "tool",
                PackageKind::Library => "lib",
            };
            let requested = sanitize_terminal(&pkg.requested);
            let (version, version_len) = if let Some(ref resolved) = pkg.locked {
                let res = sanitize_terminal(resolved);
                let text = format!("{requested} -> {res}");
                let len = text.chars().count();
                (text, len)
            } else {
                let len = requested.chars().count() + " (unlocked)".len();
                (format!("{requested} {y}(unlocked){y:#}"), len)
            };
            ListRow {
                name,
                kind,
                version,
                version_len,
                backend: sanitize_terminal(&pkg.backend),
                source: pkg.source.display().to_string(),
            }
        })
        .collect();

    let name_w = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0)
        .max("NAME".len());
    let kind_w = rows
        .iter()
        .map(|r| r.kind.len())
        .max()
        .unwrap_or(0)
        .max("KIND".len());
    let ver_w = rows
        .iter()
        .map(|r| r.version_len)
        .max()
        .unwrap_or(0)
        .max("VERSION".len());
    let backend_w = rows
        .iter()
        .map(|r| r.backend.chars().count())
        .max()
        .unwrap_or(0)
        .max("BACKEND".len());

    let mut out = String::new();
    writeln!(
        out,
        "{d}{:<name_w$}  {:<kind_w$}  {:<ver_w$}  {:<backend_w$}  SOURCE{d:#}",
        "NAME", "KIND", "VERSION", "BACKEND",
    )?;
    for row in &rows {
        let name_pad = " ".repeat(name_w.saturating_sub(row.name.chars().count()));
        let kind_pad = " ".repeat(kind_w.saturating_sub(row.kind.len()));
        let ver_pad = " ".repeat(ver_w.saturating_sub(row.version_len));
        let backend_pad = " ".repeat(backend_w.saturating_sub(row.backend.chars().count()));
        writeln!(
            out,
            "{c}{}{c:#}{name_pad}  {d}{}{d:#}{kind_pad}  {}{ver_pad}  {d}{}{d:#}{backend_pad}  {d}{}{d:#}",
            row.name, row.kind, row.version, row.backend, row.source,
        )?;
    }
    print_out(&out)
}

pub(crate) fn cmd_tasks(
    engine: &Engine,
    visibility: TaskVisibility,
    mode: OutputMode,
) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let tasks = engine
        .list_tasks(&cwd, visibility)
        .map_err(engine_err_to_report)?;

    if mode == OutputMode::Json {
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

pub(crate) fn cmd_check(engine: &Engine, mode: OutputMode) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let report = engine.check_project(&cwd).map_err(engine_err_to_report)?;

    if mode == OutputMode::Json {
        print_json(&report)?;
        return Ok(ExitCode::SUCCESS);
    }

    let g = green_bold();
    let d = dim();
    let mut out = String::new();
    writeln!(
        out,
        "{g}ok{g:#} {} tools, {} libraries, {} tasks {d}({}){d:#}",
        report.tools,
        report.libraries,
        report.tasks,
        short_key(&report.env_key),
    )?;
    for path in &report.config_files {
        writeln!(out, "  {d}{}{d:#}", path.display())?;
    }
    print_out(&out)
}

pub(crate) fn cmd_validate(
    engine: &Engine,
    backend_override: Option<&str>,
    mode: OutputMode,
) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let report = engine
        .validate_project(&cwd, backend_override)
        .map_err(engine_err_to_report)?;

    if mode == OutputMode::Json {
        print_json(&report)?;
        return Ok(if report.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let green = green_bold();
    let red = red_bold();
    let warn = yellow();
    let code = cyan();
    let dimmed = dim();
    let mut out = String::new();
    let status = if report.ok {
        format!("{green}valid{green:#}")
    } else {
        format!("{red}invalid{red:#}")
    };
    writeln!(
        out,
        "{status} {} tools, {} libraries, {} tasks {dimmed}(backends: {}){dimmed:#}",
        report.tools,
        report.libraries,
        report.tasks,
        report.backends.join(", "),
    )?;
    for path in &report.config_files {
        writeln!(out, "  {dimmed}{}{dimmed:#}", path.display())?;
    }
    for diag in &report.diagnostics {
        let label = match diag.severity {
            DiagnosticSeverity::Error => format!("{red}error{red:#}"),
            DiagnosticSeverity::Warning => format!("{warn}warn{warn:#}"),
        };
        writeln!(
            out,
            "  {label} {code}[{}]{code:#} {}",
            sanitize_terminal(&diag.code),
            sanitize_terminal(&diag.message),
        )?;
    }
    write_styled_out(&out)?;
    Ok(if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypesAction {
    Print,
    Setup,
}

pub(crate) fn cmd_types(action: TypesAction, mode: OutputMode) -> Result<ExitCode> {
    if action == TypesAction::Print {
        write_raw_out(malm_editor_module().as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }

    let cwd = current_dir()?;
    let (stub_path, luaurc_path) = setup_editor_types(&cwd)?;
    if mode == OutputMode::Json {
        #[derive(Serialize)]
        struct TypesSetupOut<'a> {
            types_file: &'a Path,
            luaurc: &'a Path,
        }
        print_json(&TypesSetupOut {
            types_file: &stub_path,
            luaurc: &luaurc_path,
        })?;
        return Ok(ExitCode::SUCCESS);
    }

    let g = green_bold();
    let d = dim();
    print_out(&format!(
        "{g}configured{g:#} {} {d}and{d:#} {}\n",
        stub_path.display(),
        luaurc_path.display()
    ))
}

fn setup_editor_types(dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let stub_path = dir.join(EDITOR_MODULE_REL_PATH);
    if let Some(parent) = stub_path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            AppError::msg(format!("failed to create `{}`: {err}", parent.display()))
        })?;
    }
    fs::write(&stub_path, malm_editor_module()).map_err(|err| {
        AppError::msg(format!("failed to write `{}`: {err}", stub_path.display()))
    })?;

    let luaurc_path = dir.join(LUAURC_FILENAME);
    let updated_rc = if luaurc_path.is_file() {
        let raw = fs::read_to_string(&luaurc_path).map_err(|err| {
            AppError::msg(format!("failed to read `{}`: {err}", luaurc_path.display()))
        })?;
        let mut doc: serde_json::Value = serde_json::from_str(&raw).map_err(|err| {
            AppError::msg(format!(
                "failed to parse `{}` as JSON: {err}",
                luaurc_path.display()
            ))
        })?;
        let Some(root) = doc.as_object_mut() else {
            return Err(AppError::msg(format!(
                "`{}` must contain a JSON object",
                luaurc_path.display()
            )));
        };
        let aliases = root
            .entry("aliases")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let Some(aliases_map) = aliases.as_object_mut() else {
            return Err(AppError::msg(format!(
                "`aliases` in `{}` must be a JSON object",
                luaurc_path.display()
            )));
        };
        aliases_map.insert(
            "malm".to_owned(),
            serde_json::Value::String(EDITOR_MODULE_REL_PATH.to_owned()),
        );
        let mut pretty = serde_json::to_string_pretty(&doc)
            .map_err(|err| AppError::msg(format!("failed to serialize `.luaurc`: {err}")))?;
        pretty.push('\n');
        pretty
    } else {
        DEFAULT_LUAURC.to_owned()
    };

    fs::write(&luaurc_path, updated_rc).map_err(|err| {
        AppError::msg(format!(
            "failed to write `{}`: {err}",
            luaurc_path.display()
        ))
    })?;
    Ok((stub_path, luaurc_path))
}

#[derive(Serialize)]
struct RunOut<'a> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_step: Option<&'a str>,
    steps: &'a [malm_engine::PreparedTaskStep],
}

pub(crate) fn cmd_run(engine: &Engine, args: &RunArgs, mode: OutputMode) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let deps_mode = if args.no_deps {
        TaskDepsMode::SkipDeps
    } else {
        TaskDepsMode::IncludeDeps
    };
    let plan = engine
        .plan_task_run(&cwd, args.task.as_deref(), &args.args, deps_mode)
        .map_err(engine_err_to_report)?;

    if args.dry_run {
        return render_task_dry_run(&plan.steps, mode);
    }

    confirm_task_steps(&plan.steps, args.yes, mode)?;

    let env_patch = if plan.env_is_empty {
        EnvPatch::default()
    } else {
        with_spinner(mode, "preparing environment...", || {
            engine.resolve_project_env(&cwd)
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
                &args.passthrough,
                is_target,
                args.yes,
                mode,
            )? {
                if mode == OutputMode::Json {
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
            if let Some(code) =
                run_shell_task_cmd(step, cmd, &mutations, &args.passthrough, is_target, mode)?
            {
                if mode == OutputMode::Json {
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

    if mode == OutputMode::Json {
        print_json(&RunOut {
            ok: true,
            exit_code: Some(0),
            failed_step: None,
            steps: &plan.steps,
        })?;
    }

    Ok(ExitCode::SUCCESS)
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
    let mut command = Command::new("sh");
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

pub(crate) fn cmd_update(
    engine: &Engine,
    packages: &[String],
    mode: OutputMode,
) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let summary = with_spinner(mode, "updating packages...", || {
        engine.update(&cwd, packages)
    })
    .map_err(engine_err_to_report)?;
    render_summary("updated", &summary, mode)
}

pub(crate) fn cmd_ephemeral(
    engine: &Engine,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cmd: Option<&[OsString]>,
    mode: OutputMode,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let patch = with_spinner(mode, "preparing ephemeral environment...", || {
        engine.ephemeral_env(&parsed, pkg_kind, backend)
    })
    .map_err(engine_err_to_report)?;

    if let Some(command_line) = cmd {
        let (program, args) = command_line
            .split_first()
            .ok_or_else(|| AppError::msg("missing command after `--`"))?;
        run_with_patch(program, args, &patch)
    } else {
        let shell_bin = env::var_os("SHELL")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OsString::from("/bin/sh"));
        run_with_patch(&shell_bin, &[], &patch)
    }
}

pub(crate) fn cmd_search(
    engine: &Engine,
    backend: Option<&str>,
    query: &str,
    mode: OutputMode,
) -> Result<ExitCode> {
    let hits = with_spinner(mode, "searching index...", || engine.search(backend, query))
        .map_err(engine_err_to_report)?;

    if mode == OutputMode::Json {
        print_json(&hits)?;
        return Ok(ExitCode::SUCCESS);
    }

    if hits.is_empty() {
        let d = dim();
        return print_out(&format!(
            "{d}no packages matched `{}`{d:#}\n",
            sanitize_terminal(query)
        ));
    }

    let c = cyan();
    let d = dim();
    let shown: Vec<(String, String)> = hits
        .iter()
        .take(25)
        .map(|hit| {
            (
                sanitize_terminal(&hit.name),
                sanitize_terminal(&hit.summary),
            )
        })
        .collect();
    let max_name = shown
        .iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0);

    let mut out = String::new();
    for (name, summary) in &shown {
        if summary.is_empty() {
            writeln!(out, "{c}{name}{c:#}")?;
        } else {
            let pad = " ".repeat(max_name.saturating_sub(name.chars().count()) + 2);
            writeln!(out, "{c}{name}{c:#}{pad}{d}{summary}{d:#}")?;
        }
    }
    if hits.len() > shown.len() {
        writeln!(
            out,
            "{d}... and {} more (use --json for all {}){d:#}",
            hits.len() - shown.len(),
            hits.len(),
        )?;
    }
    print_out(&out)
}

pub(crate) fn cmd_versions(
    engine: &Engine,
    backend: Option<&str>,
    package: &str,
    mode: OutputMode,
) -> Result<ExitCode> {
    let versions = with_spinner(mode, "fetching versions...", || {
        engine.versions(backend, package)
    })
    .map_err(engine_err_to_report)?;

    if mode == OutputMode::Json {
        print_json(&versions)?;
        return Ok(ExitCode::SUCCESS);
    }

    if versions.is_empty() {
        let d = dim();
        return print_out(&format!(
            "{d}no versions found for `{}`{d:#}\n",
            sanitize_terminal(package)
        ));
    }

    let mut out = String::new();
    for version in versions {
        writeln!(out, "{}", sanitize_terminal(&version))?;
    }
    print_out(&out)
}

pub(crate) fn cmd_activate(shell: Shell) -> Result<ExitCode> {
    let exe = env::args()
        .next()
        .filter(|arg| Path::new(arg).is_absolute())
        .or_else(|| {
            env::current_exe()
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
        })
        .unwrap_or_else(|| "malm".to_owned());
    write_raw_out(render_activate(shell, &exe).as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn cmd_completions(shell: Shell) -> Result<ExitCode> {
    write_raw_out(render_completions(shell).as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn cmd_complete(engine: &Engine, kind: &CompleteKind) -> Result<ExitCode> {
    let Ok(cwd) = current_dir() else {
        return Ok(ExitCode::SUCCESS);
    };
    let mut out = String::new();
    match kind {
        CompleteKind::Tasks => {
            if let Ok(tasks) = engine.list_tasks(&cwd, TaskVisibility::PublicOnly) {
                for task in tasks {
                    let desc = task
                        .desc
                        .as_deref()
                        .or(task.default.then_some("default task"));
                    write_completion_line(&mut out, &task.name, desc);
                }
            }
        }
        CompleteKind::TaskArgs { task, cur, prior } => {
            if let Ok(tasks) = engine.list_tasks(&cwd, TaskVisibility::IncludePrivate)
                && let Some(found) = tasks.into_iter().find(|t| t.name == *task)
            {
                for (value, desc) in complete_task_args(&found.args, cur, prior) {
                    write_completion_line(&mut out, &value, desc.as_deref());
                }
            }
        }
        CompleteKind::Packages { tool, lib } => {
            if let Ok(packages) = engine.list_packages(&cwd) {
                let mut entries: BTreeMap<String, String> = BTreeMap::new();
                for pkg in packages {
                    if *tool && !*lib && pkg.kind != PackageKind::Tool {
                        continue;
                    }
                    if *lib && !*tool && pkg.kind != PackageKind::Library {
                        continue;
                    }
                    let kind_label = match pkg.kind {
                        PackageKind::Tool => "tool",
                        PackageKind::Library => "library",
                    };
                    entries
                        .entry(pkg.name)
                        .or_insert_with(|| format!("{kind_label} ({})", pkg.requested));
                }
                for (name, desc) in entries {
                    write_completion_line(&mut out, &name, Some(&desc));
                }
            }
        }
    }
    write_raw_out(out.as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

fn complete_task_args(
    args: &[TaskArgSpec],
    cur: &str,
    prior: &[String],
) -> Vec<(String, Option<String>)> {
    if let Some((key, _)) = cur.split_once('=') {
        let Some(spec) = args.iter().find(|a| a.name == key) else {
            return Vec::new();
        };
        return spec
            .choices
            .iter()
            .map(|choice| (format!("{key}={choice}"), spec.desc.clone()))
            .collect();
    }

    let mut bound: BTreeSet<&str> = BTreeSet::new();
    let mut positional_idx = 0usize;
    for raw in prior {
        if let Some((key, _)) = raw.split_once('=')
            && args.iter().any(|a| a.name == key)
        {
            bound.insert(key);
            continue;
        }
        while args
            .get(positional_idx)
            .is_some_and(|spec| bound.contains(spec.name.as_str()))
        {
            positional_idx += 1;
        }
        if let Some(spec) = args.get(positional_idx) {
            bound.insert(spec.name.as_str());
            positional_idx += 1;
        }
    }
    while args
        .get(positional_idx)
        .is_some_and(|spec| bound.contains(spec.name.as_str()))
    {
        positional_idx += 1;
    }

    let Some(spec) = args.get(positional_idx) else {
        return Vec::new();
    };
    let desc = spec.desc.clone().or_else(|| Some(spec.name.clone()));
    spec.choices
        .iter()
        .map(|choice| (choice.clone(), desc.clone()))
        .collect()
}

fn write_completion_line(out: &mut String, value: &str, desc: Option<&str>) {
    let clean_val = sanitize_completion_field(value);
    if clean_val.is_empty() {
        return;
    }
    out.push_str(&clean_val);
    if let Some(raw_desc) = desc {
        let clean_desc = sanitize_completion_field(raw_desc);
        if !clean_desc.is_empty() {
            out.push('\t');
            out.push_str(&clean_desc);
        }
    }
    out.push('\n');
}

fn sanitize_completion_field(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn cmd_hook_env(engine: &Engine, shell: Shell) -> Result<ExitCode> {
    validate_path_utf8()?;
    // In a deleted directory no project applies, so let the hook revert whatever is active.
    let cwd = cwd_or_root();
    let output = engine
        .hook_env(&cwd, shell, &ProcessEnv, &|message| {
            anstream::eprintln!("{message}");
        })
        .map_err(engine_err_to_report)?;
    if let Some(notice) = output.notice {
        let y = yellow();
        anstream::eprintln!("{y}{notice}{y:#}");
    }
    write_raw_out(output.script.as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn cmd_doctor(engine: &Engine, mode: OutputMode) -> Result<ExitCode> {
    validate_path_utf8()?;
    let report = engine.doctor(&current_dir()?, &ProcessEnv);

    if mode == OutputMode::Json {
        print_json(&report)?;
        return Ok(if report.config_error.is_some() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }

    let c = cyan();
    let d = dim();
    let g = green_bold();
    let y = yellow();
    let mut out = String::new();
    writeln!(
        out,
        "{d}backends:{d:#}   {c}{}{c:#}",
        report.backends.join(", ")
    )?;
    writeln!(out, "{d}auto_build:{d:#} {}", report.auto_build)?;
    if report.cached {
        writeln!(out, "{d}cached:{d:#}     {g}true{g:#}")?;
    } else {
        writeln!(out, "{d}cached:{d:#}     {y}false{y:#}")?;
    }
    writeln!(
        out,
        "{d}env_key:{d:#}    {}",
        report.env_key.as_deref().unwrap_or("<none>")
    )?;
    let active = report.active_hash.as_deref().unwrap_or("<none>");
    if let Some(key) = active.strip_prefix(MISS_HASH_PREFIX) {
        writeln!(out, "{d}active:{d:#}     {y}<unbuilt: {key}>{y:#}")?;
    } else if let Some(key) = active.strip_prefix(FAILED_HASH_PREFIX) {
        writeln!(out, "{d}active:{d:#}     {y}<failed: {key}>{y:#}")?;
    } else if active.starts_with(EMPTY_HASH_PREFIX) {
        writeln!(out, "{d}active:{d:#}     {d}<empty>{d:#}")?;
    } else {
        writeln!(out, "{d}active:{d:#}     {active}")?;
    }
    if report.config_files.is_empty() {
        writeln!(out, "{d}configs:{d:#}    <none>")?;
    } else {
        writeln!(out, "{d}configs:{d:#}")?;
        for path in &report.config_files {
            writeln!(out, "  - {}", path.display())?;
        }
    }
    if let Some(ref err) = report.config_error {
        writeln!(out, "{y}error:{y:#}      {}", sanitize_terminal(err))?;
        write_styled_out(&out)?;
        return Ok(ExitCode::FAILURE);
    }
    print_out(&out)
}

pub(crate) fn cmd_clean_args(
    engine: &Engine,
    args: &CleanArgs,
    mode: OutputMode,
) -> Result<ExitCode> {
    let cwd = cwd_or_root();
    let parsed_age = args.older_than.as_deref().map(parse_duration).transpose()?;

    let gc = engine.global_gc_config();
    let mut opts = if !args.all
        && !args.stale
        && !args.ephemeral
        && parsed_age.is_none()
        && !args.index
        && args.repos.is_empty()
    {
        let mut base = CleanOptions::from_gc_config(&gc);
        base.stale = true;
        base
    } else {
        // Always keep global ignore_repos and per-path rules so explicit flags never delete protected repos.
        let base = CleanOptions::from_gc_config(&gc);
        CleanOptions {
            all: args.all,
            stale: args.stale,
            ephemeral: args.ephemeral,
            older_than: parsed_age,
            index: args.index,
            ignore_repos: base.ignore_repos,
            rules: base.rules,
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
            .map(|r| resolve_cli_path(&cwd, r))
            .collect();
    }
    for ig in &args.ignore {
        opts.ignore_repos.push(resolve_cli_path(&cwd, ig));
    }

    cmd_clean(engine, &opts, mode)
}

pub(crate) fn cmd_clean(
    engine: &Engine,
    opts: &CleanOptions,
    mode: OutputMode,
) -> Result<ExitCode> {
    let report = with_spinner(mode, "cleaning cache...", || engine.clean(opts))
        .map_err(engine_err_to_report)?;

    if mode == OutputMode::Json {
        print_json(&report)?;
        return Ok(ExitCode::SUCCESS);
    }

    let g = green_bold();
    let d = dim();
    let verb = if report.dry_run {
        "would remove"
    } else {
        "removed"
    };

    let mut out = String::new();
    for item in &report.removed_envs {
        let size_note = if item.bytes > 0 {
            format!(", {}", format_byte_size(item.bytes))
        } else {
            String::new()
        };
        writeln!(
            out,
            "  {verb} {} {d}({}{size_note}){d:#}",
            sanitize_terminal(&item.label),
            item.reason
        )?;
    }
    if report.removed_envs.is_empty()
        && report.removed_gcroots == 0
        && report.removed_index_files == 0
    {
        writeln!(out, "{d}nothing to clean{d:#}")?;
    } else {
        writeln!(
            out,
            "{g}{verb}{g:#} {} env(s), {} orphaned gc root(s), {} index file(s) ({})",
            report.removed_envs.len(),
            report.removed_gcroots,
            report.removed_index_files,
            format_byte_size(report.reclaimed_bytes)
        )?;
    }

    if report.nix_gc_ran {
        writeln!(out, "{g}ran{g:#} nix-collect-garbage")?;
    }
    print_out(&out)
}

fn render_summary(verb: &str, summary: &InstallSummary, mode: OutputMode) -> Result<ExitCode> {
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

fn current_dir() -> Result<PathBuf> {
    env::current_dir()
        .map_err(|err| AppError::msg(format!("failed to read current working directory: {err}")))
}

/// Global commands also work from a deleted directory.
fn cwd_or_root() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

fn cwd_for(cfg_target: ConfigTarget) -> Result<PathBuf> {
    match cfg_target {
        ConfigTarget::Global => Ok(cwd_or_root()),
        ConfigTarget::Project => current_dir(),
    }
}

fn resolve_target_config(engine: &Engine, cfg_target: ConfigTarget) -> Result<PathBuf> {
    match cfg_target {
        ConfigTarget::Global => Ok(engine.paths().global_config_file()),
        ConfigTarget::Project => {
            let cwd = current_dir()?;
            Ok(find_nearest_config(&cwd).unwrap_or_else(|| cwd.join(CONFIG_FILENAME)))
        }
    }
}

fn resolve_cli_path(cwd: &Path, raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

fn parse_specs(raw: &[String]) -> Result<Vec<PackageSpec>> {
    raw.iter()
        .map(|s| PackageSpec::parse(s).map_err(AppError::from))
        .collect()
}

/// On-demand lookup against the live process environment (avoids copying every env var on `hook-env`).
struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get_var(&self, key: &str) -> Option<Cow<'_, str>> {
        env::var(key).ok().map(Cow::Owned)
    }

    fn has_var(&self, key: &str) -> bool {
        env::var_os(key).is_some()
    }
}

fn validate_path_utf8() -> Result<()> {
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

    let mut command = Command::new(resolve_in_path(program, effective_path.as_deref()));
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
fn run_command(command: &mut Command) -> io::Result<ExitCode> {
    use std::os::unix::process::CommandExt as _;
    Err(command.exec())
}

#[cfg(not(unix))]
fn run_command(command: &mut Command) -> io::Result<ExitCode> {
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

fn short_key(key: &str) -> &str {
    key.get(..12).unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use malm_core::task::TaskArgSpec;

    use super::complete_task_args;

    fn sample_args() -> Vec<TaskArgSpec> {
        vec![
            TaskArgSpec {
                name: "env".to_owned(),
                default: None,
                desc: Some("Target environment".to_owned()),
                choices: vec!["staging".to_owned(), "prod".to_owned()],
            },
            TaskArgSpec {
                name: "region".to_owned(),
                default: Some("us".to_owned()),
                desc: None,
                choices: vec!["us".to_owned(), "eu".to_owned()],
            },
        ]
    }

    #[test]
    fn complete_task_args_positional_and_named() {
        let args = sample_args();
        let first = complete_task_args(&args, "", &[]);
        assert_eq!(
            first,
            vec![
                ("staging".to_owned(), Some("Target environment".to_owned())),
                ("prod".to_owned(), Some("Target environment".to_owned())),
            ]
        );

        let second = complete_task_args(&args, "", &["prod".to_owned()]);
        assert_eq!(
            second,
            vec![
                ("us".to_owned(), Some("region".to_owned())),
                ("eu".to_owned(), Some("region".to_owned())),
            ]
        );

        let named = complete_task_args(&args, "env=s", &[]);
        assert_eq!(
            named,
            vec![
                (
                    "env=staging".to_owned(),
                    Some("Target environment".to_owned())
                ),
                ("env=prod".to_owned(), Some("Target environment".to_owned())),
            ]
        );

        let after_named = complete_task_args(&args, "", &["env=prod".to_owned()]);
        assert_eq!(
            after_named,
            vec![
                ("us".to_owned(), Some("region".to_owned())),
                ("eu".to_owned(), Some("region".to_owned())),
            ]
        );
    }
}
