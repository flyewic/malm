//! Styled terminal output, BrokenPipe-safe writers, JSON rendering, spinners, and `miette` diagnostics.

use std::io::{self, ErrorKind, IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::time::Duration;

use anstyle::{AnsiColor, Style};
use indicatif::{ProgressBar, ProgressStyle};
use malm_backend::BackendError;
use malm_core::config::ConfigError;
use malm_engine::EngineError;
use miette::{Diagnostic, IntoDiagnostic as _, NamedSource, Report, SourceSpan, WrapErr as _};
use serde::Serialize;

/// Output formatting mode selected by `--json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Human,
    Json,
}

pub(crate) fn green_bold() -> Style {
    Style::new().fg_color(Some(AnsiColor::Green.into())).bold()
}

pub(crate) fn cyan() -> Style {
    Style::new().fg_color(Some(AnsiColor::Cyan.into()))
}

pub(crate) fn dim() -> Style {
    Style::new().dimmed()
}

pub(crate) fn yellow() -> Style {
    Style::new().fg_color(Some(AnsiColor::Yellow.into()))
}

/// Replaces control characters so untrusted package metadata can't send terminal escape sequences.
pub(crate) fn sanitize_terminal(input: &str) -> String {
    input
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

/// Writes styled text to stdout with automatic ANSI stripping on non-TTYs and clean `BrokenPipe` handling.
pub(crate) fn write_styled_out(text: &str) -> miette::Result<()> {
    let mut stdout = anstream::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(err) if err.kind() != ErrorKind::BrokenPipe => Err(err)
            .into_diagnostic()
            .wrap_err("failed to write to stdout"),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Writes raw bytes to stdout (for shell scripts / completions) with clean `BrokenPipe` handling.
pub(crate) fn write_raw_out(bytes: &[u8]) -> miette::Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Err(err) if err.kind() != ErrorKind::BrokenPipe => Err(err)
            .into_diagnostic()
            .wrap_err("failed to write to stdout"),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Writes styled text to stdout and returns [`ExitCode::SUCCESS`].
pub(crate) fn print_out(text: &str) -> miette::Result<ExitCode> {
    write_styled_out(text)?;
    Ok(ExitCode::SUCCESS)
}

/// Prints a value as pretty JSON on stdout with clean `BrokenPipe` handling.
pub(crate) fn print_json<T: Serialize>(value: &T) -> miette::Result<()> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|err| miette::miette!("failed to serialize JSON output: {err}"))?;
    text.push('\n');
    write_raw_out(text.as_bytes())
}

/// Runs `f` with a stderr spinner when in human mode on a TTY. Never used on `hook-env`.
pub(crate) fn with_spinner<T, F>(mode: OutputMode, message: &str, f: F) -> T
where
    F: FnOnce() -> T,
{
    if mode == OutputMode::Json || !io::stderr().is_terminal() {
        return f();
    }

    let pb = ProgressBar::new_spinner();
    if let Ok(style) = ProgressStyle::with_template("{spinner:.cyan} {msg}") {
        pb.set_style(style.tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]));
    }
    pb.set_message(message.to_owned());
    pb.enable_steady_tick(Duration::from_millis(80));
    let result = f();
    pb.finish_and_clear();
    result
}

/// Converts an [`EngineError`] into a rich [`miette::Report`] with actionable help text.
pub(crate) fn engine_err_to_report(err: EngineError) -> Report {
    match err {
        EngineError::NoConfigFound(dir) => miette::miette!(
            help = "run `malm init` to create a starter `malm.toml` in this directory",
            "no `malm.toml` found in `{}` or parent directories",
            dir.display()
        ),
        EngineError::GlobalConfigNotFound(path) => miette::miette!(
            help = "run `malm use -g <pkg>` to create your global config",
            "global config `{}` does not exist",
            path.display()
        ),
        EngineError::UnknownPackage(name) => miette::miette!(
            help = format!(
                "check `[tools]` and `[libraries]` in `malm.toml`, or run `malm use {name}` to add it"
            ),
            "package `{name}` is not declared in `malm.toml`"
        ),
        EngineError::InheritedPackage { name, path } => {
            let dir = path.parent().unwrap_or(&path).display();
            miette::miette!(
                help = format!("run `malm update {name}` in `{dir}` instead"),
                "package `{name}` is declared in `{}`",
                path.display(),
            )
        }
        EngineError::Backend(BackendError::NoMatchingVersion {
            name,
            requested,
            available,
        }) => miette::miette!(
            help = format!("run `malm versions {name}` to list all available versions"),
            "no version of `{name}` matches `{requested}` (available: {available})"
        ),
        EngineError::Backend(BackendError::PackageNotFound { backend, name }) => miette::miette!(
            help = format!("run `malm search {name}` to find the exact package name"),
            "package `{name}` not found in backend `{backend}`"
        ),
        EngineError::Config(ConfigError::BlockedEnvKey(key))
        | EngineError::ConfigIn {
            source: ConfigError::BlockedEnvKey(key),
            ..
        } => miette::miette!(
            help = format!(
                "remove `{key}` from `[env]`; high-risk loader, shell, and Nix variables are blocked for security"
            ),
            "environment variable `{key}` is blocked in `[env]`"
        ),
        EngineError::Config(ConfigError::TomlParse(toml_err)) => toml_parse_report(&toml_err, None),
        EngineError::ConfigIn {
            path,
            source: ConfigError::TomlParse(toml_err),
        } => toml_parse_report(&toml_err, Some(&path)),
        other @ (EngineError::Config(_)
        | EngineError::ConfigIn { .. }
        | EngineError::Lockfile(_)
        | EngineError::LockfileIn { .. }
        | EngineError::Backend(_)
        | EngineError::EnvState(_)
        | EngineError::ConfigTooLarge { .. }
        | EngineError::InvalidUtf8 { .. }
        | EngineError::IoPath { .. }
        | EngineError::Io(_)) => miette::miette!("{other}"),
    }
}

#[derive(Debug)]
struct TomlSpanDiagnostic {
    message: String,
    src: NamedSource<String>,
    span: SourceSpan,
}

impl std::fmt::Display for TomlSpanDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TomlSpanDiagnostic {}

impl Diagnostic for TomlSpanDiagnostic {
    fn source_code(&self) -> Option<&dyn miette::SourceCode> {
        Some(&self.src)
    }

    fn labels(&self) -> Option<Box<dyn Iterator<Item = miette::LabeledSpan> + '_>> {
        Some(Box::new(std::iter::once(miette::LabeledSpan::at(
            self.span,
            self.message.clone(),
        ))))
    }

    fn help<'a>(&'a self) -> Option<Box<dyn std::fmt::Display + 'a>> {
        Some(Box::new("check `malm.toml` syntax and field names"))
    }
}

fn toml_parse_report(err: &toml::de::Error, known_path: Option<&std::path::Path>) -> Report {
    let Some(range) = err.span() else {
        return miette::miette!(
            help = "check `malm.toml` syntax and field names",
            "failed to parse config TOML: {err}"
        );
    };
    let path = known_path.map(std::path::Path::to_path_buf).or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| malm_engine::discovery::find_nearest_config(&cwd))
    });
    let Some(path) = path else {
        return miette::miette!(
            help = "check `malm.toml` syntax and field names",
            "failed to parse config TOML: {err}"
        );
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return miette::miette!(
            help = "check `malm.toml` syntax and field names",
            "failed to parse config TOML: {err}"
        );
    };
    let len = range.end.saturating_sub(range.start).max(1);
    let diag = TomlSpanDiagnostic {
        message: err.message().to_owned(),
        src: NamedSource::new(path.display().to_string(), contents),
        span: SourceSpan::new(range.start.into(), len),
    };
    Report::new(diag)
}
