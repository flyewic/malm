//! Project scaffolding and validation subcommands: `init`, `check`, `validate`, `types`.

use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use malm_backend::DiagnosticSeverity;
use malm_core::config::{CONFIG_FILENAME, SCRIPT_FILENAME};
use malm_script::{
    DEFAULT_LUAURC, EDITOR_MODULE_REL_PATH, LUAURC_FILENAME, STARTER_LUAU, malm_editor_module,
};
use serde::Serialize;

use super::{CommandContext, current_dir, short_key};
use crate::output::{
    AppError, OutputMode, Result, cyan, dim, engine_err_to_report, green_bold, print_json,
    print_out, red_bold, sanitize_terminal, write_raw_out, write_styled_out, yellow,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InitFormat {
    Toml,
    Luau,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TypesAction {
    Print,
    Setup,
}

pub(super) fn cmd_init(
    format: InitFormat,
    flake: Option<&str>,
    ctx: &CommandContext<'_>,
) -> Result<ExitCode> {
    if let Some(raw_ref) = flake
        && !malm_core::config::is_safe_flake_ref(raw_ref.trim())
    {
        return Err(AppError::msg(format!(
            "invalid Nix flake reference `{raw_ref}`"
        )));
    }
    let (filename, template): (&str, String) = match (format, flake) {
        (InitFormat::Luau, Some(dev_shell)) => {
            let dev_shell = dev_shell.trim();
            (
                SCRIPT_FILENAME,
                format!(
                    "--!strict\nlocal malm = require(\"@malm\")\n\nmalm.use_flake(\"{dev_shell}\")\n\n-- malm.add_tool(\"ripgrep\", \"15.2\")\n-- malm.set_env(\"RUST_LOG\", \"info\")\n"
                ),
            )
        }
        (InitFormat::Luau, None) => (SCRIPT_FILENAME, STARTER_LUAU.to_owned()),
        (InitFormat::Toml, Some(dev_shell)) => {
            let dev_shell = dev_shell.trim();
            (
                CONFIG_FILENAME,
                format!(
                    "\
[flake]
dev_shell = \"{dev_shell}\"
# watch = [\"rust-toolchain.toml\"]
# shell_hook = false

# [tools]
# ripgrep = \"15.2\"

# [env]
# RUST_LOG = \"info\"
"
                ),
            )
        }
        (InitFormat::Toml, None) => (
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
"
            .to_owned(),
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

    if ctx.mode == OutputMode::Json {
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

pub(super) fn cmd_check(ctx: &CommandContext<'_>) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let report = ctx
        .engine
        .check_project(&cwd)
        .map_err(engine_err_to_report)?;

    if ctx.mode == OutputMode::Json {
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

pub(super) fn cmd_validate(
    ctx: &CommandContext<'_>,
    backend_override: Option<&str>,
) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let report = ctx
        .engine
        .validate_project(&cwd, backend_override)
        .map_err(engine_err_to_report)?;

    if ctx.mode == OutputMode::Json {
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

pub(super) fn cmd_types(action: TypesAction, ctx: &CommandContext<'_>) -> Result<ExitCode> {
    if action == TypesAction::Print {
        write_raw_out(malm_editor_module().as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }

    let cwd = current_dir()?;
    let (stub_path, luaurc_path) = setup_editor_types(&cwd)?;
    if ctx.mode == OutputMode::Json {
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
