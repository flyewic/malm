//! Diagnostics and cache maintenance subcommands: `doctor`, `clean`, `cache gc`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use malm_core::cache::format_byte_size;
use malm_core::gc::parse_duration;
use malm_engine::cache::{CleanOptions, expand_tilde};
use malm_engine::{EMPTY_HASH_PREFIX, FAILED_HASH_PREFIX, MISS_HASH_PREFIX};

use super::ephemeral::{ProcessEnv, validate_path_utf8};
use super::{Command, CommandContext, current_dir, cwd_or_root};
use crate::cli::CleanArgs;
use crate::output::{
    OutputMode, Result, cyan, dim, engine_err_to_report, green_bold, print_json, print_out,
    sanitize_terminal, with_spinner, write_styled_out, yellow,
};

pub(super) fn cmd_doctor(ctx: &CommandContext<'_>) -> Result<ExitCode> {
    validate_path_utf8()?;
    let report = ctx.engine.doctor(&current_dir()?, &ProcessEnv);

    if ctx.mode == OutputMode::Json {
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
    if let Some(ref dev_shell) = report.flake_dev_shell {
        writeln!(out, "{d}flake:{d:#}      {c}{dev_shell}{c:#}")?;
    }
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

impl Command for CleanArgs {
    fn execute(&self, ctx: &CommandContext<'_>) -> Result<ExitCode> {
        let cwd = cwd_or_root();
        let parsed_age = self.older_than.as_deref().map(parse_duration).transpose()?;

        let gc = ctx.engine.global_gc_config();
        let mut opts = if !self.all
            && !self.stale
            && !self.ephemeral
            && parsed_age.is_none()
            && !self.index
            && self.repos.is_empty()
        {
            let mut base = CleanOptions::from_gc_config(&gc);
            base.stale = true;
            base
        } else {
            // Always keep global ignore_repos and per-path rules so explicit flags never delete protected repos.
            let base = CleanOptions::from_gc_config(&gc);
            CleanOptions {
                all: self.all,
                stale: self.stale,
                ephemeral: self.ephemeral,
                older_than: parsed_age,
                index: self.index,
                ignore_repos: base.ignore_repos,
                rules: base.rules,
                ..CleanOptions::default()
            }
        };
        opts.dry_run = self.dry_run;
        if self.nix_gc {
            opts.nix_gc = true;
        }
        if !self.repos.is_empty() {
            opts.include_repos = self
                .repos
                .iter()
                .map(|r| resolve_cli_path(&cwd, r))
                .collect();
        }
        for ig in &self.ignore {
            opts.ignore_repos.push(resolve_cli_path(&cwd, ig));
        }

        cmd_clean(ctx, &opts)
    }
}

pub(super) fn cmd_cache_gc(ctx: &CommandContext<'_>) -> Result<ExitCode> {
    let mut opts = CleanOptions::from_gc_config(&ctx.engine.global_gc_config());
    opts.stale = true;
    cmd_clean(ctx, &opts)
}

fn cmd_clean(ctx: &CommandContext<'_>, opts: &CleanOptions) -> Result<ExitCode> {
    let report = with_spinner(ctx.mode, "cleaning cache...", || ctx.engine.clean(opts))
        .map_err(engine_err_to_report)?;

    if ctx.mode == OutputMode::Json {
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

fn resolve_cli_path(cwd: &Path, raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}
