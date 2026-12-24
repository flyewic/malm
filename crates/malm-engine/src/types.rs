//! Public report, summary, and configuration types for [`crate::Engine`].

use std::collections::BTreeMap;
use std::path::PathBuf;

use malm_backend::BackendDiagnostic;
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::task::TaskArgSpec;
use serde::Serialize;

#[cfg(doc)]
use crate::Engine;
use crate::error::EngineError;

/// Prefix stored in `__MALM_HASH` when `auto_build = false` hits an uncached env,
/// so the `run 'malm install'` notice is emitted once per directory/config change.
pub const MISS_HASH_PREFIX: &str = "miss:";

/// Prefix stored in `__MALM_HASH` when activation failed, so a broken config or build is reported
/// once instead of being retried at every prompt.
pub const FAILED_HASH_PREFIX: &str = "failed:";

/// Prefix stored in `__MALM_HASH` when every `malm.toml` is empty (e.g. fresh `malm init`), so
/// `hook-env` doesn't parse them again at every prompt.
pub const EMPTY_HASH_PREFIX: &str = "empty:";

/// Output of [`Engine::hook_env`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HookOutput {
    /// Shell code to `eval` / `source` on stdout (empty when nothing changed).
    pub script: String,
    /// Optional status message for stderr, only set when something new needs reporting.
    pub notice: Option<String>,
}

/// Summary returned by [`Engine::install`], [`Engine::update`], and [`Engine::use_packages`].
#[derive(Debug, Clone, Serialize)]
pub struct InstallSummary {
    /// Deterministic environment key written to the cache.
    pub env_key: String,
    /// Locked packages realized into this environment.
    pub packages: Vec<LockedPackage>,
    /// Whether any `malm.lock` was updated.
    pub lockfile_updated: bool,
}

/// Filter for [`Engine::list_tasks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskVisibility {
    /// Only public tasks (`private = false`).
    PublicOnly,
    /// All tasks, including `private = true`.
    IncludePrivate,
}

/// Dependency resolution mode for [`Engine::plan_task_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDepsMode {
    /// Resolve and run task dependencies in topological order.
    IncludeDeps,
    /// Run only the requested task without dependencies.
    SkipDeps,
}

/// Summary of a single declared tool or library returned by [`Engine::list_packages`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackageInfo {
    /// Package name.
    pub name: String,
    /// Tool or library.
    pub kind: PackageKind,
    /// Requested version spec from config (e.g. `"15.2"` or `"latest"`).
    pub requested: String,
    /// Resolved version pinned in `malm.lock`, if locked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<String>,
    /// Backend name (e.g. `"nix"`).
    pub backend: String,
    /// Path to the config file (`malm.toml`, `malm.luau`, or global `config.toml`) that declared it.
    pub source: PathBuf,
}

/// Summary of a single declared task returned by [`Engine::list_tasks`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskInfo {
    /// Task name.
    pub name: String,
    /// Optional human-readable description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// Direct dependency task names.
    pub depends: Vec<String>,
    /// Declared positional/named arguments.
    pub args: Vec<TaskArgSpec>,
    /// Whether the task requires confirmation unless `--yes` is passed.
    pub confirm: bool,
    /// Whether the task is hidden from default listing.
    pub private: bool,
    /// Whether this task is selected by `[settings].default_task`.
    pub default: bool,
    /// Path to the config (`malm.toml` or `malm.luau`) that declared this task.
    pub source: PathBuf,
}

/// Validation summary returned by [`Engine::check_project`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    /// Discovered config files that were validated.
    pub config_files: Vec<PathBuf>,
    /// Number of resolved tools.
    pub tools: usize,
    /// Number of resolved libraries.
    pub libraries: usize,
    /// Number of validated tasks.
    pub tasks: usize,
    /// Deterministic environment key covering all discovered configs and lockfiles.
    pub env_key: String,
}

/// Full backend compatibility and integrity report returned by [`Engine::validate_project`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidateReport {
    /// True when no error-severity diagnostics were produced.
    pub ok: bool,
    /// Discovered config files that were validated.
    pub config_files: Vec<PathBuf>,
    /// Backends referenced by the project (or checked via `--backend`).
    pub backends: Vec<String>,
    /// Number of resolved tools.
    pub tools: usize,
    /// Number of resolved libraries.
    pub libraries: usize,
    /// Number of validated tasks.
    pub tasks: usize,
    /// Backend compatibility, host-readiness, and lockfile checksum diagnostics.
    pub diagnostics: Vec<BackendDiagnostic>,
}

/// A single rendered task step ready for execution by the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreparedTaskStep {
    /// Task name.
    pub name: String,
    /// Optional description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// Working directory where the task's commands should execute.
    pub working_dir: PathBuf,
    /// Per-task environment variable overrides.
    pub env: BTreeMap<String, String>,
    /// Rendered shell commands to execute sequentially (empty for Luau script tasks).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// Path to `malm.luau` when this step runs an imperative Luau `run = function(ctx)` callback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_path: Option<PathBuf>,
    /// Bound task arguments for this step.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub bound_args: BTreeMap<String, String>,
    /// Whether this step requires interactive confirmation.
    pub confirm: bool,
}

/// Planned task execution steps returned by [`Engine::plan_task_run`] without realizing the env.
#[derive(Debug, Clone)]
pub struct TaskPlan {
    /// Whether the resolved project environment has no tools, libraries, or `[env]`.
    pub env_is_empty: bool,
    /// Ordered execution steps (dependencies first, target last).
    pub steps: Vec<PreparedTaskStep>,
}

/// Result of [`Engine::remove_packages`].
#[derive(Debug)]
pub struct RemoveSummary {
    /// Names that were declared and have been removed.
    pub removed: Vec<String>,
    /// Why the remaining environment couldn't be rebuilt, if it couldn't.
    pub rebuild_error: Option<EngineError>,
}

/// Diagnostic snapshot returned by [`Engine::doctor`].
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    /// Discovered config file paths (in precedence order).
    pub config_files: Vec<PathBuf>,
    /// Why the configs or lockfiles could not be loaded, if they couldn't.
    pub config_error: Option<String>,
    /// Current deterministic environment key (if any non-empty config was found).
    pub env_key: Option<String>,
    /// Active hash currently exported in the shell (`__MALM_HASH`).
    pub active_hash: Option<String>,
    /// Whether the current environment is cached and its GC roots are intact.
    pub cached: bool,
    /// Whether `auto_build` is enabled in the global config.
    pub auto_build: bool,
    /// Active Nix flake `devShell` reference, if configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flake_dev_shell: Option<String>,
    /// Registered backend names.
    pub backends: Vec<String>,
}

/// Whether build-time `shellHook` env capture should run for a flake `devShell`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellHookMode {
    /// Do not execute `shellHook`.
    Skip,
    /// Run `shellHook` once at build time and capture its exported env diff.
    Capture,
}

/// Target scope for `malm use` and `malm remove`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigTarget {
    /// Nearest project `malm.toml` (or `cwd/malm.toml` when creating).
    Project,
    /// Global `~/.config/malm/config.toml`.
    Global,
}
