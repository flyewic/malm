//! Package management subcommands: `use`, `remove`, `install`, `update`, `list`.

use std::fmt::Write as _;
use std::process::ExitCode;

use malm_core::lockfile::PackageKind;
use malm_engine::ConfigTarget;
use serde::Serialize;

use super::{
    CommandContext, current_dir, cwd_for, parse_specs, render_summary, resolve_target_config,
};
use crate::output::{
    AppError, OutputMode, Result, cyan, dim, engine_err_to_report, green_bold, print_json,
    print_out, sanitize_terminal, with_spinner, write_styled_out, yellow,
};

pub(super) fn cmd_use(
    ctx: &CommandContext<'_>,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let cfg_path = resolve_target_config(ctx.engine, cfg_target)?;
    let cwd = cwd_for(cfg_target)?;
    let summary = with_spinner(ctx.mode, "resolving & installing packages...", || {
        ctx.engine
            .use_packages(&cfg_path, &cwd, cfg_target, &parsed, pkg_kind, backend)
    })
    .map_err(engine_err_to_report)?;
    render_summary("ready", &summary, ctx.mode)
}

pub(super) fn cmd_remove(
    ctx: &CommandContext<'_>,
    names: &[String],
    kind_filter: Option<PackageKind>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let cfg_path = resolve_target_config(ctx.engine, cfg_target)?;
    let cwd = cwd_for(cfg_target)?;
    let summary = with_spinner(ctx.mode, "updating environment...", || {
        ctx.engine
            .remove_packages(&cfg_path, &cwd, cfg_target, names, kind_filter)
    })
    .map_err(engine_err_to_report)?;

    let unknown: Vec<&str> = names
        .iter()
        .filter(|name| !summary.removed.contains(name))
        .map(String::as_str)
        .collect();

    if ctx.mode == OutputMode::Json {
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

pub(super) fn cmd_install(ctx: &CommandContext<'_>) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let summary = with_spinner(ctx.mode, "installing environment...", || {
        ctx.engine.install(&cwd)
    })
    .map_err(engine_err_to_report)?;
    render_summary("installed", &summary, ctx.mode)
}

pub(super) fn cmd_update(ctx: &CommandContext<'_>, packages: &[String]) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let summary = with_spinner(ctx.mode, "updating packages...", || {
        ctx.engine.update(&cwd, packages)
    })
    .map_err(engine_err_to_report)?;
    render_summary("updated", &summary, ctx.mode)
}

pub(super) fn cmd_list(ctx: &CommandContext<'_>) -> Result<ExitCode> {
    struct ListRow {
        name: String,
        kind: &'static str,
        version: String,
        version_len: usize,
        backend: String,
        source: String,
    }

    let cwd = current_dir()?;
    let packages = ctx
        .engine
        .list_packages(&cwd)
        .map_err(engine_err_to_report)?;

    if ctx.mode == OutputMode::Json {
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
