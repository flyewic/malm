//! Styled terminal output, BrokenPipe-safe writers, JSON rendering, spinners, and diagnostics.

use std::fmt::{self, Write as _};
use std::io::{self, ErrorKind, IsTerminal as _, Write as _};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anstyle::{AnsiColor, Style};
use malm_backend::BackendError;
use malm_core::config::ConfigError;
use malm_core::gc::DurationError;
use malm_core::version::VersionError;
use malm_engine::EngineError;
use serde::Serialize;

/// Lightweight CLI error type without `std::backtrace` / DWARF symbolizer overhead.
#[derive(Debug)]
pub(crate) struct AppError {
    rendered: String,
    preformatted: bool,
}

impl AppError {
    pub(crate) fn msg(message: impl fmt::Display) -> Self {
        Self {
            rendered: message.to_string(),
            preformatted: false,
        }
    }

    pub(crate) fn styled(rendered: String) -> Self {
        Self {
            rendered,
            preformatted: true,
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.rendered)
    }
}

impl From<fmt::Error> for AppError {
    fn from(err: fmt::Error) -> Self {
        Self::msg(err)
    }
}

impl From<VersionError> for AppError {
    fn from(err: VersionError) -> Self {
        Self::msg(err)
    }
}

impl From<DurationError> for AppError {
    fn from(err: DurationError) -> Self {
        Self::msg(err)
    }
}

/// CLI result alias using [`AppError`].
pub(crate) type Result<T> = std::result::Result<T, AppError>;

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

fn red_bold() -> Style {
    Style::new().fg_color(Some(AnsiColor::Red.into())).bold()
}

/// Replaces control characters so untrusted package metadata can't send terminal escape sequences.
pub(crate) fn sanitize_terminal(input: &str) -> String {
    input
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

/// Writes styled text to stdout with automatic ANSI stripping on non-TTYs and clean `BrokenPipe` handling.
pub(crate) fn write_styled_out(text: &str) -> Result<()> {
    let mut stdout = anstream::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(err) if err.kind() != ErrorKind::BrokenPipe => {
            Err(AppError::msg(format!("failed to write to stdout: {err}")))
        }
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Writes raw bytes to stdout (for shell scripts / completions) with clean `BrokenPipe` handling.
pub(crate) fn write_raw_out(bytes: &[u8]) -> Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Err(err) if err.kind() != ErrorKind::BrokenPipe => {
            Err(AppError::msg(format!("failed to write to stdout: {err}")))
        }
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Writes styled text to stdout and returns [`ExitCode::SUCCESS`].
pub(crate) fn print_out(text: &str) -> Result<ExitCode> {
    write_styled_out(text)?;
    Ok(ExitCode::SUCCESS)
}

/// Prints a value as pretty JSON on stdout with clean `BrokenPipe` handling.
pub(crate) fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|err| AppError::msg(format!("failed to serialize JSON output: {err}")))?;
    text.push('\n');
    write_raw_out(text.as_bytes())
}

/// Prints a top-level error to stderr with ANSI auto-stripping.
pub(crate) fn print_error(err: &AppError) {
    let r = red_bold();
    let mut stderr = anstream::stderr().lock();
    if err.preformatted {
        drop(writeln!(stderr, "{err}"));
    } else {
        drop(writeln!(stderr, "{r}error:{r:#} {err}"));
    }
    drop(stderr.flush());
}

/// Runs `f` with a lightweight stderr spinner when in human mode on a TTY. Never used on `hook-env`.
pub(crate) fn with_spinner<T, F>(mode: OutputMode, message: &str, f: F) -> T
where
    F: FnOnce() -> T,
{
    if mode == OutputMode::Json || !io::stderr().is_terminal() {
        return f();
    }

    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let msg = message.to_owned();

    let handle = thread::spawn(move || {
        const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let c = cyan();
        let mut idx = 0usize;
        while !flag.load(Ordering::Relaxed) {
            let frame = FRAMES.get(idx % FRAMES.len()).copied().unwrap_or("⠋");
            let mut stderr = anstream::stderr().lock();
            drop(write!(stderr, "\r{c}{frame}{c:#} {msg}"));
            drop(stderr.flush());
            drop(stderr);
            idx = idx.wrapping_add(1);
            thread::sleep(Duration::from_millis(80));
        }
        let mut stderr = anstream::stderr().lock();
        drop(write!(stderr, "\r\x1b[2K"));
        drop(stderr.flush());
    });

    let result = f();
    done.store(true, Ordering::Relaxed);
    drop(handle.join());
    result
}

fn fmt_push(out: &mut String, args: fmt::Arguments<'_>) {
    if out.write_fmt(args).is_ok() {}
}

fn diagnostic(message: impl fmt::Display, help: Option<&str>) -> AppError {
    let r = red_bold();
    let c = cyan();
    let mut rendered = format!("{r}error:{r:#} {message}");
    if let Some(help) = help {
        fmt_push(&mut rendered, format_args!("\n  {c}help:{c:#} {help}"));
    }
    AppError::styled(rendered)
}

/// Converts an [`EngineError`] into a styled [`AppError`] with actionable help text.
pub(crate) fn engine_err_to_report(err: EngineError) -> AppError {
    match err {
        EngineError::NoConfigFound(dir) => diagnostic(
            format_args!(
                "no `malm.toml` or `malm.luau` found in `{}` or parent directories",
                dir.display()
            ),
            Some(
                "run `malm init` (or `malm init --luau`) to create a starter config in this directory",
            ),
        ),
        EngineError::GlobalConfigNotFound(path) => diagnostic(
            format_args!("global config `{}` does not exist", path.display()),
            Some("run `malm use -g <pkg>` to create your global config"),
        ),
        EngineError::UnknownPackage(name) => diagnostic(
            format_args!("package `{name}` is not declared in `malm.toml`"),
            Some(&format!(
                "check `[tools]` and `[libraries]` in `malm.toml`, or run `malm use {name}` to add it"
            )),
        ),
        EngineError::InheritedPackage { name, path } => {
            let dir = path.parent().unwrap_or(&path).display();
            diagnostic(
                format_args!("package `{name}` is declared in `{}`", path.display()),
                Some(&format!("run `malm update {name}` in `{dir}` instead")),
            )
        }
        EngineError::Backend(BackendError::NoMatchingVersion {
            name,
            requested,
            available,
        }) => diagnostic(
            format_args!("no version of `{name}` matches `{requested}` (available: {available})"),
            Some(&format!(
                "run `malm versions {name}` to list all available versions"
            )),
        ),
        EngineError::Backend(BackendError::PackageNotFound { backend, name }) => diagnostic(
            format_args!("package `{name}` not found in backend `{backend}`"),
            Some(&format!(
                "run `malm search {name}` to find the exact package name"
            )),
        ),
        EngineError::Config(ConfigError::BlockedEnvKey(key))
        | EngineError::ConfigIn {
            source: ConfigError::BlockedEnvKey(key),
            ..
        } => diagnostic(
            format_args!("environment variable `{key}` is blocked in `[env]`"),
            Some(&format!(
                "remove `{key}` from `[env]`; high-risk loader, shell, and Nix variables are blocked for security"
            )),
        ),
        EngineError::Config(ConfigError::TomlParse(toml_err)) => toml_parse_report(&toml_err, None),
        EngineError::ConfigIn {
            path,
            source: ConfigError::TomlParse(toml_err),
        } => toml_parse_report(&toml_err, Some(&path)),
        EngineError::ScriptIn { path, source } => diagnostic(
            format_args!("`{}`: {source}", path.display()),
            Some(
                "run `malm types > malm.d.luau` for editor autocomplete, or `malm check` to validate",
            ),
        ),
        EngineError::Task(err) => diagnostic(
            err,
            Some("run `malm tasks` to list declared tasks and their arguments"),
        ),
        other @ (EngineError::Config(_)
        | EngineError::ConfigIn { .. }
        | EngineError::Lockfile(_)
        | EngineError::LockfileIn { .. }
        | EngineError::Backend(_)
        | EngineError::EnvState(_)
        | EngineError::ConfigTooLarge { .. }
        | EngineError::InvalidUtf8 { .. }
        | EngineError::IoPath { .. }
        | EngineError::Io(_)) => diagnostic(other, None),
    }
}

fn toml_parse_report(err: &toml::de::Error, known_path: Option<&Path>) -> AppError {
    let help = "check `malm.toml` syntax and field names";
    let Some(range) = err.span() else {
        return diagnostic(
            format_args!("failed to parse config TOML: {err}"),
            Some(help),
        );
    };
    let path = known_path.map(Path::to_path_buf).or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| malm_engine::discovery::find_nearest_config(&cwd))
    });
    let Some(path) = path else {
        return diagnostic(
            format_args!("failed to parse config TOML: {err}"),
            Some(help),
        );
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return diagnostic(
            format_args!("failed to parse config TOML: {err}"),
            Some(help),
        );
    };

    let Some(prefix) = contents.get(..range.start.min(contents.len())) else {
        return diagnostic(
            format_args!("failed to parse config TOML: {err}"),
            Some(help),
        );
    };
    let line_num = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |pos| pos + 1);
    let col = prefix.get(line_start..).map_or(0, |s| s.chars().count()) + 1;
    let line_text = contents
        .get(line_start..)
        .and_then(|rest| rest.split('\n').next())
        .unwrap_or("")
        .trim_end_matches('\r');
    let span_chars = contents
        .get(range.start.min(contents.len())..range.end.min(contents.len()))
        .map_or(1, |s| {
            s.split('\n')
                .next()
                .map_or(1, |first| first.chars().count().max(1))
        });

    let r = red_bold();
    let c = cyan();
    let d = dim();
    let mut rendered = format!(
        "{r}error:{r:#} {}\n  {d}-->{d:#} {}:{line_num}:{col}\n",
        err.message(),
        path.display()
    );
    let num_str = line_num.to_string();
    let pad = " ".repeat(num_str.len());
    fmt_push(&mut rendered, format_args!("  {pad} {d}|{d:#}\n"));
    fmt_push(
        &mut rendered,
        format_args!("  {d}{num_str} |{d:#} {line_text}\n"),
    );
    fmt_push(
        &mut rendered,
        format_args!(
            "  {pad} {d}|{d:#} {}{r}{}{r:#}\n",
            " ".repeat(col.saturating_sub(1)),
            "^".repeat(span_chars)
        ),
    );
    fmt_push(&mut rendered, format_args!("  {c}help:{c:#} {help}"));
    AppError::styled(rendered)
}
