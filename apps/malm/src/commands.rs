//! Subcommand handlers for `malm`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::CommandFactory as _;
use clap_complete::Shell as CompleteShell;
use malm_core::config::CONFIG_FILENAME;
use malm_core::env::{EnvMutation, EnvPatch, apply_mutations, compute_transition};
use malm_core::gc::parse_duration;
use malm_core::lockfile::PackageKind;
use malm_core::shell::{Shell, render_activate};
use malm_core::version::PackageSpec;
use malm_engine::cache::{CleanOptions, expand_tilde};
use malm_engine::discovery::find_nearest_config;
use malm_engine::{
    ConfigTarget, EMPTY_HASH_PREFIX, Engine, FAILED_HASH_PREFIX, InstallSummary, MISS_HASH_PREFIX,
};
use miette::{IntoDiagnostic as _, Result, WrapErr as _, bail, miette};
use serde::Serialize;

use crate::cli::{CleanArgs, Cli};
use crate::output::{
    OutputMode, cyan, dim, engine_err_to_report, green_bold, print_json, print_out,
    sanitize_terminal, with_spinner, write_raw_out, write_styled_out, yellow,
};

pub(crate) fn cmd_init(mode: OutputMode) -> Result<ExitCode> {
    let dest = current_dir()?.join(CONFIG_FILENAME);
    let template = "\
# [settings]
# default_backend = \"nix\"
# auto_build = false

[tools]
# ripgrep = \"15.2\"
# node = \"22\"

[libraries]
# openssl = \"3.6\"
# pkg-config = \"latest\"

[env]
# RUST_LOG = \"info\"
";
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&dest)
        .map_err(|err| {
            if err.kind() == ErrorKind::AlreadyExists {
                miette!("`{}` already exists", dest.display())
            } else {
                miette!("failed to create `{}`: {err}", dest.display())
            }
        })?;
    file.write_all(template.as_bytes())
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to write `{}`", dest.display()))?;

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
        bail!(
            "not declared in `{}`: {}",
            cfg_path.display(),
            unknown.join(", ")
        );
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn cmd_install(engine: &Engine, mode: OutputMode) -> Result<ExitCode> {
    let cwd = current_dir()?;
    let summary = with_spinner(mode, "installing environment...", || engine.install(&cwd))
        .map_err(engine_err_to_report)?;
    render_summary("installed", &summary, mode)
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
            .ok_or_else(|| miette!("missing command after `--`"))?;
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

    let c = cyan();
    let d = dim();
    let mut out = String::new();
    for hit in hits.iter().take(25) {
        let name = sanitize_terminal(&hit.name);
        let summary = sanitize_terminal(&hit.summary);
        if summary.is_empty() {
            writeln!(out, "{c}{name}{c:#}").into_diagnostic()?;
        } else {
            writeln!(out, "{c}{name:<28}{c:#} {d}{summary}{d:#}").into_diagnostic()?;
        }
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

    let mut out = String::new();
    for version in versions {
        writeln!(out, "{}", sanitize_terminal(&version)).into_diagnostic()?;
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
    let target = match shell {
        Shell::Bash => CompleteShell::Bash,
        Shell::Zsh => CompleteShell::Zsh,
        Shell::Fish => CompleteShell::Fish,
    };
    let mut cmd = Cli::command();
    let mut buf = Vec::new();
    clap_complete::generate(target, &mut cmd, "malm", &mut buf);
    write_raw_out(&buf)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn cmd_hook_env(engine: &Engine, shell: Shell) -> Result<ExitCode> {
    // In a deleted directory no project applies, so let the hook revert whatever is active.
    let cwd = cwd_or_root();
    let output = engine
        .hook_env(&cwd, shell, &current_env_map()?, &|message| {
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
    let report = engine.doctor(&current_dir()?, &current_env_map()?);

    if mode == OutputMode::Json {
        print_json(&report)?;
        return Ok(if report.config_error.is_some() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }

    let d = dim();
    let mut out = String::new();
    writeln!(out, "{d}backends:{d:#}   {}", report.backends.join(", ")).into_diagnostic()?;
    writeln!(out, "{d}auto_build:{d:#} {}", report.auto_build).into_diagnostic()?;
    writeln!(out, "{d}cached:{d:#}     {}", report.cached).into_diagnostic()?;
    writeln!(
        out,
        "{d}env_key:{d:#}    {}",
        report.env_key.as_deref().unwrap_or("<none>")
    )
    .into_diagnostic()?;
    let active = report.active_hash.as_deref().unwrap_or("<none>");
    if let Some(key) = active.strip_prefix(MISS_HASH_PREFIX) {
        writeln!(out, "{d}active:{d:#}     <unbuilt: {key}>").into_diagnostic()?;
    } else if let Some(key) = active.strip_prefix(FAILED_HASH_PREFIX) {
        writeln!(out, "{d}active:{d:#}     <failed: {key}>").into_diagnostic()?;
    } else if active.starts_with(EMPTY_HASH_PREFIX) {
        writeln!(out, "{d}active:{d:#}     <empty>").into_diagnostic()?;
    } else {
        writeln!(out, "{d}active:{d:#}     {active}").into_diagnostic()?;
    }
    if report.config_files.is_empty() {
        writeln!(out, "{d}configs:{d:#}    <none>").into_diagnostic()?;
    } else {
        writeln!(out, "{d}configs:{d:#}").into_diagnostic()?;
        for path in &report.config_files {
            writeln!(out, "  - {}", path.display()).into_diagnostic()?;
        }
    }
    if let Some(ref err) = report.config_error {
        let y = yellow();
        writeln!(out, "{y}error:{y:#}      {}", sanitize_terminal(err)).into_diagnostic()?;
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
    let parsed_age = args
        .older_than
        .as_deref()
        .map(parse_duration)
        .transpose()
        .into_diagnostic()?;

    let mut opts = if !args.all
        && !args.stale
        && !args.ephemeral
        && parsed_age.is_none()
        && !args.index
        && args.repos.is_empty()
    {
        let mut base = CleanOptions::from_gc_config(&engine.global_gc_config());
        base.stale = true;
        base
    } else {
        CleanOptions {
            all: args.all,
            stale: args.stale,
            ephemeral: args.ephemeral,
            older_than: parsed_age,
            index: args.index,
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
        writeln!(
            out,
            "  {verb} {} {d}({}){d:#}",
            sanitize_terminal(&item.label),
            item.reason
        )
        .into_diagnostic()?;
    }

    if report.removed_envs.is_empty()
        && report.removed_gcroots == 0
        && report.removed_index_files == 0
    {
        writeln!(out, "{d}nothing to clean{d:#}").into_diagnostic()?;
    } else {
        writeln!(
            out,
            "{g}{verb}{g:#} {} env(s), {} orphaned gc root(s), {} index file(s)",
            report.removed_envs.len(),
            report.removed_gcroots,
            report.removed_index_files
        )
        .into_diagnostic()?;
    }

    if report.nix_gc_ran {
        writeln!(out, "{g}ran{g:#} nix-collect-garbage").into_diagnostic()?;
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
        )
        .into_diagnostic()?;
    }
    writeln!(
        out,
        "{g}{verb}{g:#} {d}({}){d:#}",
        short_key(&summary.env_key)
    )
    .into_diagnostic()?;
    print_out(&out)
}

fn current_dir() -> Result<PathBuf> {
    env::current_dir()
        .into_diagnostic()
        .wrap_err("failed to read current working directory")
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
        .map(|s| PackageSpec::parse(s).into_diagnostic())
        .collect()
}

fn current_env_map() -> Result<BTreeMap<String, String>> {
    if let Some(path) = env::var_os("PATH")
        && path.to_str().is_none()
    {
        bail!("PATH contains non-UTF-8 bytes; malm cannot safely modify it");
    }
    Ok(env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect())
}

/// Runs `program` with `patch` applied on top of the current environment.
///
/// `__MALM_HASH` and `__MALM_DIFF` are inherited on purpose: they tell the hook in a subshell that
/// the project env is already active, so it doesn't prepend the project's tools over the requested
/// ones.
fn run_with_patch(program: &OsStr, args: &[OsString], patch: &EnvPatch) -> Result<ExitCode> {
    let mut env_map = current_env_map()?;
    let (mutations, _) = compute_transition(&env_map, None, Some(patch));
    apply_mutations(&mut env_map, &mutations);

    let mut command = Command::new(resolve_in_path(
        program,
        env_map.get("PATH").map(String::as_str),
    ));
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
