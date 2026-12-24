//! Backend index query subcommands: `search` and `versions`.

use std::fmt::Write as _;
use std::process::ExitCode;

use super::CommandContext;
use crate::output::{
    OutputMode, Result, cyan, dim, engine_err_to_report, print_json, print_out, sanitize_terminal,
    with_spinner,
};

pub(super) fn cmd_search(
    ctx: &CommandContext<'_>,
    backend: Option<&str>,
    query: &str,
) -> Result<ExitCode> {
    let hits = with_spinner(ctx.mode, "searching index...", || {
        ctx.engine.search(backend, query)
    })
    .map_err(engine_err_to_report)?;

    if ctx.mode == OutputMode::Json {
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

pub(super) fn cmd_versions(
    ctx: &CommandContext<'_>,
    backend: Option<&str>,
    package: &str,
) -> Result<ExitCode> {
    let versions = with_spinner(ctx.mode, "fetching versions...", || {
        ctx.engine.versions(backend, package)
    })
    .map_err(engine_err_to_report)?;

    if ctx.mode == OutputMode::Json {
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
