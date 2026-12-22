//! Core orchestration engine for `malm`: discovery, lockfile sync, caching, and `hook-env`.

#![forbid(unsafe_code)]

pub mod cache;
pub mod discovery;
pub mod paths;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use log::{debug, warn};
use malm_backend::{
    BackendDiagnostic, BackendError, BackendRegistry, DiagnosticSeverity, RealizeRequest,
    ResolveContext, SearchResult,
};
use malm_core::cache::{CargoTargetMode, ResolvedCacheConfig};
use malm_core::config::{
    CONFIG_FILENAME, ConfigError, ConfigFile, LOCKFILE_FILENAME, ResolvedToolSpec, SCRIPT_FILENAME,
    ToolSpec,
};
use malm_core::edit;
use malm_core::env::{
    ENV_DIFF_VAR, ENV_HASH_VAR, EnvLookup, EnvPatch, EnvState, EnvStateError, compute_transition,
};
use malm_core::gc::ResolvedGcConfig;
use malm_core::hash::compute_env_key;
use malm_core::lockfile::{LockedPackage, Lockfile, LockfileError, PackageKind};
use malm_core::shell::{Shell, render_mutations};
use malm_core::task::{
    TaskArgSpec, TaskError, render_command, resolve_execution_order, validate_task_graph,
};
use malm_core::version::PackageSpec;
use malm_script::ScriptError;
use serde::Serialize;
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::cache::{
    CACHE_SCHEMA_VERSION, CachedEnv, CleanOptions, CleanReport, EnvCache, EnvSource,
    create_private_dir,
};
use crate::discovery::{
    DiscoveredEnv, DiscoveredLayer, RawDiscovered, RawLayer, discover_global, discover_raw,
    find_nearest_project_config,
};
use crate::paths::MalmPaths;

/// Prefix stored in `__MALM_HASH` when `auto_build = false` hits an uncached env,
/// so the `run 'malm install'` notice is emitted once per directory/config change.
pub const MISS_HASH_PREFIX: &str = "miss:";

/// Prefix stored in `__MALM_HASH` when activation failed, so a broken config or build is reported
/// once instead of being retried at every prompt.
pub const FAILED_HASH_PREFIX: &str = "failed:";

/// Prefix stored in `__MALM_HASH` when every `malm.toml` is empty (e.g. fresh `malm init`), so
/// `hook-env` doesn't parse them again at every prompt.
pub const EMPTY_HASH_PREFIX: &str = "empty:";

/// Errors returned by [`Engine`] operations.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Config parsing or validation failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Lockfile parsing or serialization failed.
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    /// A specific config file failed to parse or validate.
    #[error("`{}`: {source}", path.display())]
    ConfigIn {
        /// Path to the invalid config.
        path: PathBuf,
        /// Underlying config error.
        #[source]
        source: ConfigError,
    },
    /// A `malm.luau` script failed to typecheck, compile, or execute.
    #[error("`{}`: {source}", path.display())]
    ScriptIn {
        /// Path to the failing `malm.luau`.
        path: PathBuf,
        /// Underlying Luau error.
        #[source]
        source: ScriptError,
    },
    /// Task validation, dependency resolution, or argument binding failed.
    #[error(transparent)]
    Task(#[from] TaskError),
    /// A specific lockfile failed to parse or validate.
    #[error("`{}`: {source}", path.display())]
    LockfileIn {
        /// Path to the invalid lockfile.
        path: PathBuf,
        /// Underlying lockfile error.
        #[source]
        source: LockfileError,
    },
    /// Backend resolution or realization failed.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Shell env state encoding/decoding failed.
    #[error(transparent)]
    EnvState(#[from] EnvStateError),
    /// No `malm.toml` or `malm.luau` found when an explicit project config was required.
    #[error(
        "no `{CONFIG_FILENAME}` or `{SCRIPT_FILENAME}` found in `{}` or parent directories",
        .0.display()
    )]
    NoConfigFound(PathBuf),
    /// Global config file was not found when requested explicitly.
    #[error("global config `{}` does not exist", .0.display())]
    GlobalConfigNotFound(PathBuf),
    /// Requested package name in `malm update` is not declared in config.
    #[error("package `{0}` is not declared in `malm.toml`")]
    UnknownPackage(String),
    /// Requested package is inherited, so its pin lives in another lockfile.
    #[error("package `{name}` is declared in `{}`, run `malm update` there", path.display())]
    InheritedPackage {
        /// Requested package name.
        name: String,
        /// Config that declares it.
        path: PathBuf,
    },
    /// Config or lockfile exceeded the safe size limit.
    #[error("file `{}` is larger than {limit} bytes", path.display())]
    ConfigTooLarge {
        /// Path to the oversized file.
        path: PathBuf,
        /// Largest accepted size in bytes.
        limit: usize,
    },
    /// Config or lockfile contained invalid UTF-8.
    #[error("file `{}` is not valid UTF-8: {source}", path.display())]
    InvalidUtf8 {
        /// Path to the invalid file.
        path: PathBuf,
        /// Underlying UTF-8 error.
        #[source]
        source: std::str::Utf8Error,
    },
    /// Filesystem I/O error with associated path.
    #[error("I/O error on `{}`: {source}", path.display())]
    IoPath {
        /// Path involved in the failed I/O operation.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Generic filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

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

/// Dependency resolution mode for [`Engine::prepare_task_run`].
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
    /// Registered backend names.
    pub backends: Vec<String>,
}

/// Target scope for `malm use` and `malm remove`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigTarget {
    /// Nearest project `malm.toml` (or `cwd/malm.toml` when creating).
    Project,
    /// Global `~/.config/malm/config.toml`.
    Global,
}

type RegistryFactory = Box<dyn Fn(&Path) -> BackendRegistry + Send + Sync>;

/// Coordinates config discovery, lockfile syncing, backend realization, and env caching.
pub struct Engine {
    paths: MalmPaths,
    cache: EnvCache,
    registry: OnceLock<BackendRegistry>,
    registry_factory: Option<RegistryFactory>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("paths", &self.paths)
            .field("registry_initialized", &self.registry.get().is_some())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Creates an [`Engine`] with an already-constructed [`BackendRegistry`].
    pub fn new(paths: MalmPaths, registry: BackendRegistry) -> Self {
        let cache = EnvCache::new(
            paths.cache_dir.clone(),
            paths.envs_dir(),
            paths.gcroots_dir(),
        );
        let cell = OnceLock::new();
        drop(cell.set(registry));
        Self {
            paths,
            cache,
            registry: cell,
            registry_factory: None,
        }
    }

    /// Creates an [`Engine`] that lazily constructs its [`BackendRegistry`] on first backend use.
    ///
    /// Keeps the `hook-env` hot path free of HTTP client / TLS initialization on cache hits and no-ops.
    pub fn with_lazy_registry<F>(paths: MalmPaths, factory: F) -> Self
    where
        F: Fn(&Path) -> BackendRegistry + Send + Sync + 'static,
    {
        let cache = EnvCache::new(
            paths.cache_dir.clone(),
            paths.envs_dir(),
            paths.gcroots_dir(),
        );
        Self {
            paths,
            cache,
            registry: OnceLock::new(),
            registry_factory: Some(Box::new(factory)),
        }
    }

    /// Returns the configured [`MalmPaths`].
    pub fn paths(&self) -> &MalmPaths {
        &self.paths
    }

    fn registry(&self) -> &BackendRegistry {
        self.registry.get_or_init(|| {
            self.registry_factory
                .as_ref()
                .map_or_else(BackendRegistry::new, |f| f(&self.paths.cache_dir))
        })
    }

    /// Hot-path hook invoked by the shell at every prompt.
    ///
    /// Config and build problems never fail the hook. They revert the previous environment
    /// and are reported once through [`HookOutput::notice`]. `progress` is called before a build
    /// starts, since that can block the prompt for a while.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::EnvState`] if the revert record cannot be encoded.
    pub fn hook_env<E: EnvLookup + ?Sized>(
        &self,
        cwd: &Path,
        shell: Shell,
        current_env: &E,
        progress: &dyn Fn(&str),
    ) -> Result<HookOutput, EngineError> {
        let active_val = current_env.get_var(ENV_HASH_VAR);
        let session = HookSession {
            shell,
            current_env,
            active: active_val.as_deref(),
        };

        let raw = match discover_raw(&self.paths, cwd) {
            Ok(raw) => raw,
            Err(err) => {
                let marker = format!("{FAILED_HASH_PREFIX}discovery");
                return Ok(session.deactivate(&marker, failure_notice(&err)));
            }
        };
        if raw.layers.is_empty() {
            return Ok(session.idle(None));
        }

        let marker = raw.env_key.clone();
        if session.active == Some(marker.as_str()) && session.is_still_applied() {
            if self.cache.is_valid(&marker) {
                return Ok(HookOutput::default());
            }
        } else if let Some(env) = self.cache.read_valid(&marker) {
            debug!("hook-env cache hit: env_key={marker}");
            return session.activate(&env.patch, &marker);
        }

        // Already handled for exactly these files: stay quiet until they or the cache change.
        if let Some(active) = session.active
            && [MISS_HASH_PREFIX, FAILED_HASH_PREFIX, EMPTY_HASH_PREFIX]
                .iter()
                .any(|prefix| active.strip_prefix(prefix) == Some(marker.as_str()))
        {
            return Ok(HookOutput::default());
        }

        // Security: never evaluate project `malm.luau` scripts on `cd` unless `auto_build = true`
        // is enabled in the user's global config.
        let has_project_luau = raw.layers.iter().any(|layer| {
            !layer.is_global
                && layer
                    .config_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == SCRIPT_FILENAME)
        });
        if has_project_luau && !global_auto_build(&raw) {
            let miss_marker = format!("{MISS_HASH_PREFIX}{marker}");
            let notice = "malm: env not built, run 'malm install'".to_owned();
            return Ok(session.deactivate(&miss_marker, notice));
        }

        let discovered = match raw.parse() {
            Ok(discovered) => discovered,
            Err(err) => {
                let failed_marker = format!("{FAILED_HASH_PREFIX}{marker}");
                return Ok(session.deactivate(&failed_marker, failure_notice(&err)));
            }
        };
        if discovered.resolved.is_empty() {
            let empty_marker = format!("{EMPTY_HASH_PREFIX}{marker}");
            return Ok(session.idle(Some(&empty_marker)));
        }
        if !discovered.resolved.auto_build {
            let miss_marker = format!("{MISS_HASH_PREFIX}{marker}");
            let notice = "malm: env not built, run 'malm install'".to_owned();
            return Ok(session.deactivate(&miss_marker, notice));
        }

        progress("malm: building environment...");
        match self.auto_build(cwd) {
            Ok(env) => session.activate(&env.patch, &env.env_key),
            Err(err) => {
                let failed_marker = format!("{FAILED_HASH_PREFIX}{marker}");
                let notice = format!(
                    "{}\nmalm: run 'malm install' to retry",
                    failure_notice(&err)
                );
                Ok(session.deactivate(&failed_marker, notice))
            }
        }
    }

    fn auto_build(&self, cwd: &Path) -> Result<CachedEnv, EngineError> {
        let target = self.nearest_config(cwd)?;
        let _lock = self.lock_config(&target)?;
        // Another shell may have finished the same build while this one waited for the lock.
        let raw = discover_raw(&self.paths, cwd)?;
        if let Some(cached) = self.cache.read_valid(&raw.env_key) {
            return Ok(cached);
        }
        let (cached, _) =
            self.commit(raw.parse()?, SyncMode::LockMissing, &[], ConfigWrite::Keep)?;
        Ok(cached)
    }

    /// Resolves unlocked packages, realizes all backends, and updates `malm.lock` and the cache.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found, or resolution/realization fails. Files are only written once the environment has been built.
    pub fn install(&self, cwd: &Path) -> Result<InstallSummary, EngineError> {
        let target = self.nearest_config(cwd)?;
        let guard = self.lock_config(&target)?;
        let discovered = discover_raw(&self.paths, cwd)?.parse()?;
        let gc = discovered.resolved.gc.clone();
        let (_, summary) =
            self.commit(discovered, SyncMode::LockMissing, &[], ConfigWrite::Keep)?;
        drop(guard);
        self.maybe_auto_gc(Some(&gc));
        Ok(summary)
    }

    /// Re-resolves `packages` (or everything the nearest config declares) and rebuilds.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found, a requested package is unknown or inherited
    /// from another config, or realization fails.
    pub fn update(&self, cwd: &Path, packages: &[String]) -> Result<InstallSummary, EngineError> {
        let target = self.nearest_config(cwd)?;
        let target_lock_path = self.lock_path_for(&target);
        let guard = self.lock_config(&target)?;
        let discovered = discover_raw(&self.paths, cwd)?.parse()?;
        for name in packages {
            let owner = discovered.layers.iter().rfind(|layer| {
                layer.declares(PackageKind::Tool, name)
                    || layer.declares(PackageKind::Library, name)
            });
            match owner {
                None => return Err(EngineError::UnknownPackage(name.clone())),
                Some(layer) if layer.lock_path != target_lock_path => {
                    return Err(EngineError::InheritedPackage {
                        name: name.clone(),
                        path: layer.config_path.clone(),
                    });
                }
                Some(_) => {}
            }
        }
        let gc = discovered.resolved.gc.clone();
        let (_, summary) = self.commit(
            discovered,
            SyncMode::ForceUpdate,
            packages,
            ConfigWrite::Keep,
        )?;
        drop(guard);
        self.maybe_auto_gc(Some(&gc));
        Ok(summary)
    }

    /// Adds or updates `specs` in `target_config` and builds the resulting environment.
    ///
    /// Comments and formatting in the config are kept. Changing the global config also rebuilds the
    /// project at `cwd`, if that was built before, so it stays active.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if resolution or realization fails. In that case neither the config nor the lockfile has been touched.
    pub fn use_packages(
        &self,
        target_config: &Path,
        cwd: &Path,
        target: ConfigTarget,
        specs: &[PackageSpec],
        kind: PackageKind,
        backend_override: Option<&str>,
    ) -> Result<InstallSummary, EngineError> {
        let inheriting = self.built_project(cwd, target);
        let guard = self.lock_config(target_config)?;
        let mut raw = self.discover_target(target_config, target)?;
        let target_idx = if let Some(idx) = raw
            .layers
            .iter()
            .position(|layer| layer.config_path == target_config)
        {
            idx
        } else {
            let new_layer = self.new_layer(target_config, target);
            // Keep `malm.toml` before any `malm.luau` sharing the same lockfile.
            let insert_idx = raw
                .layers
                .iter()
                .position(|layer| layer.lock_path == new_layer.lock_path)
                .unwrap_or(raw.layers.len());
            raw.layers.insert(insert_idx, new_layer);
            insert_idx
        };

        let entries: Vec<(String, ToolSpec)> = specs
            .iter()
            .map(|spec| {
                let version = spec.version.to_string();
                let entry = match spec.backend.as_deref().or(backend_override) {
                    Some(backend) => ToolSpec::detailed(version, Some(backend.to_owned())),
                    None => ToolSpec::Simple(version),
                };
                (spec.name.clone(), entry)
            })
            .collect();
        let edited = edit_layer_at(raw, target_idx, |text| {
            edit::set_packages(text, kind, &entries)
        })?;

        let discovered = edited.parse()?;
        let gc = discovered.resolved.gc.clone();
        let (_, summary) = self.commit(
            discovered,
            SyncMode::LockMissing,
            &[],
            ConfigWrite::Replace(target_config),
        )?;
        drop(guard);
        self.rebuild_project(inheriting);
        self.maybe_auto_gc(Some(&gc));
        Ok(summary)
    }

    /// Removes `names` from `target_config` and `malm.lock`, then rebuilds what remains.
    ///
    /// The removal sticks even if rebuilding fails, so a broken package can always be removed.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if the config is missing, or files cannot be written.
    pub fn remove_packages(
        &self,
        target_config: &Path,
        cwd: &Path,
        target: ConfigTarget,
        names: &[String],
        kind_filter: Option<PackageKind>,
    ) -> Result<RemoveSummary, EngineError> {
        if !target_config.is_file() {
            return Err(match target {
                ConfigTarget::Global => {
                    EngineError::GlobalConfigNotFound(target_config.to_path_buf())
                }
                ConfigTarget::Project => EngineError::NoConfigFound(cwd.to_path_buf()),
            });
        }
        let inheriting = self.built_project(cwd, target);
        let guard = self.lock_config(target_config)?;
        let raw = self.discover_target(target_config, target)?;
        let Some(target_idx) = raw
            .layers
            .iter()
            .position(|layer| layer.config_path == target_config)
        else {
            return Err(match target {
                ConfigTarget::Global => {
                    EngineError::GlobalConfigNotFound(target_config.to_path_buf())
                }
                ConfigTarget::Project => EngineError::NoConfigFound(cwd.to_path_buf()),
            });
        };

        let mut removed = Vec::new();
        let edited = edit_layer_at(raw, target_idx, |text| {
            let (text, hits) = edit::remove_packages(text, names, kind_filter)?;
            removed = hits;
            Ok(text)
        })?;
        if removed.is_empty() {
            return Ok(RemoveSummary {
                removed,
                rebuild_error: None,
            });
        }

        let discovered = edited.parse()?;
        let fallback_layers = discovered.layers.clone();
        let rebuild_error = match self.commit(
            discovered,
            SyncMode::LockMissing,
            &[],
            ConfigWrite::Replace(target_config),
        ) {
            Ok(_) => None,
            Err(err) => {
                if let Some(mut layer) = fallback_layers.get(target_idx).cloned() {
                    let shared_lock_path = layer.lock_path.clone();
                    let mut lock = layer.lockfile.take().unwrap_or_default();
                    lock.packages.retain(|_, pkg| {
                        fallback_layers.iter().any(|sibling| {
                            sibling.lock_path == shared_lock_path
                                && sibling.declares(pkg.kind, &pkg.name)
                        })
                    });
                    set_layer_lock(&mut layer, lock)?;
                    write_layer(&layer, ConfigWrite::Replace(target_config))?;
                }
                Some(err)
            }
        };
        drop(guard);
        self.rebuild_project(inheriting);
        Ok(RemoveSummary {
            removed,
            rebuild_error,
        })
    }

    /// Returns `cwd` if it is in a project whose env is built and about to change with the global one.
    fn built_project<'a>(&self, cwd: &'a Path, target: ConfigTarget) -> Option<&'a Path> {
        let raw = discover_raw(&self.paths, cwd).ok()?;
        (target == ConfigTarget::Global
            && raw.layers.last().is_some_and(|layer| !layer.is_global)
            && self.cache.is_valid(&raw.env_key))
        .then_some(cwd)
    }

    fn rebuild_project(&self, project: Option<&Path>) {
        if let Some(cwd) = project
            && let Err(err) = self.install(cwd)
        {
            warn!("could not rebuild the current project, run `malm install`: {err}");
        }
    }

    /// Resolves and realizes an ad-hoc ephemeral environment for `malm shell` / `malm x`.
    ///
    /// Reuses the environment cache so repeated `malm shell node@22` invocations are instant.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if resolution or realization fails.
    pub fn ephemeral_env(
        &self,
        specs: &[PackageSpec],
        kind: PackageKind,
        backend_override: Option<&str>,
    ) -> Result<EnvPatch, EngineError> {
        let default_backend = self.default_backend_name();
        let ctx = ResolveContext::default();
        let gc_lock = self.lock_gc_shared()?;
        let registry = self.registry();

        let locked: Vec<LockedPackage> = if specs.len() <= 1 {
            specs
                .iter()
                .map(|spec| {
                    let backend_name = spec
                        .backend
                        .as_deref()
                        .or(backend_override)
                        .unwrap_or(&default_backend);
                    Ok(registry.get(backend_name)?.resolve(
                        &spec.name,
                        kind,
                        &spec.version,
                        &ctx,
                    )?)
                })
                .collect::<Result<Vec<_>, EngineError>>()?
        } else {
            std::thread::scope(|scope| {
                #[expect(
                    clippy::needless_collect,
                    reason = "must spawn all worker threads before joining"
                )]
                let handles: Vec<_> = specs
                    .iter()
                    .map(|spec| {
                        let backend_name = spec
                            .backend
                            .as_deref()
                            .or(backend_override)
                            .unwrap_or(&default_backend);
                        let ctx = &ctx;
                        scope.spawn(move || -> Result<LockedPackage, EngineError> {
                            Ok(registry.get(backend_name)?.resolve(
                                &spec.name,
                                kind,
                                &spec.version,
                                ctx,
                            )?)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().map_err(|_panic| {
                            EngineError::Io(std::io::Error::other(
                                "package resolution worker thread panicked",
                            ))
                        })?
                    })
                    .collect::<Result<Vec<_>, EngineError>>()
            })?
        };

        let key_payload = serde_json::to_vec(&locked)
            .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
        let env_key = compute_env_key(&[("ephemeral", &key_payload)]);

        if let Some(cached) = self.cache.read_valid(&env_key) {
            return Ok(cached.patch);
        }

        let (patch, gc_roots) = self.realize_locked(
            &env_key,
            &locked,
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            &BTreeMap::new(),
        )?;
        let cached = CachedEnv {
            version: CACHE_SCHEMA_VERSION,
            env_key,
            source: EnvSource::Ephemeral {
                packages: locked
                    .iter()
                    .map(|p| format!("{}@{}", p.name, p.resolved_version))
                    .collect(),
            },
            patch: patch.clone(),
            gc_roots,
        };
        self.cache.write(&cached)?;
        drop(gc_lock);
        self.maybe_auto_gc(None);
        Ok(patch)
    }

    /// Searches a backend's package index.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::Backend`] if the backend is unknown or the search fails.
    pub fn search(
        &self,
        backend_override: Option<&str>,
        query: &str,
    ) -> Result<Vec<SearchResult>, EngineError> {
        let name = backend_override.map_or_else(|| self.default_backend_name(), ToOwned::to_owned);
        Ok(self.registry().get(&name)?.search(query)?)
    }

    /// Lists available versions for a package in a backend.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::Backend`] if the backend is unknown or the lookup fails.
    pub fn versions(
        &self,
        backend_override: Option<&str>,
        package: &str,
    ) -> Result<Vec<String>, EngineError> {
        let name = backend_override.map_or_else(|| self.default_backend_name(), ToOwned::to_owned);
        Ok(self.registry().get(&name)?.list_versions(package)?)
    }

    /// Inspects the active environment state for `malm doctor`.
    ///
    /// Never aborts on a broken `malm.toml`/`malm.lock`; surfaces the error in `config_error`.
    pub fn doctor<E: EnvLookup + ?Sized>(&self, cwd: &Path, current_env: &E) -> DoctorReport {
        let backends = self
            .registry()
            .names()
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let active_hash = current_env
            .get_var(ENV_HASH_VAR)
            .map(std::borrow::Cow::into_owned);

        let raw = match discover_raw(&self.paths, cwd) {
            Ok(r) => r,
            Err(err) => {
                return DoctorReport {
                    config_files: Vec::new(),
                    config_error: Some(err.to_string()),
                    env_key: None,
                    active_hash,
                    cached: false,
                    auto_build: false,
                    backends,
                };
            }
        };

        let config_files: Vec<PathBuf> = raw.layers.iter().map(|l| l.config_path.clone()).collect();
        match raw.parse() {
            Ok(discovered) => {
                let has_active_env =
                    !discovered.layers.is_empty() && !discovered.resolved.is_empty();
                let cached = has_active_env && self.cache.is_valid(&discovered.env_key);
                DoctorReport {
                    config_files,
                    config_error: None,
                    env_key: has_active_env.then_some(discovered.env_key),
                    active_hash,
                    cached,
                    auto_build: discovered.resolved.auto_build,
                    backends,
                }
            }
            Err(err) => DoctorReport {
                config_files,
                config_error: Some(err.to_string()),
                env_key: None,
                active_hash,
                cached: false,
                auto_build: false,
                backends,
            },
        }
    }

    /// Lists all tools and libraries declared in the active config stack for `cwd`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery, Luau evaluation, or lockfile parsing fails.
    pub fn list_packages(&self, cwd: &Path) -> Result<Vec<PackageInfo>, EngineError> {
        let discovered = discover_raw(&self.paths, cwd)?.parse()?;

        let mut sources: BTreeMap<(PackageKind, String), PathBuf> = BTreeMap::new();
        let mut locked: BTreeMap<(PackageKind, String), LockedPackage> = BTreeMap::new();
        for layer in &discovered.layers {
            for name in layer.config.tools.keys() {
                sources.insert((PackageKind::Tool, name.clone()), layer.config_path.clone());
            }
            for name in layer.config.libraries.keys() {
                sources.insert(
                    (PackageKind::Library, name.clone()),
                    layer.config_path.clone(),
                );
            }
            if let Some(ref lockfile) = layer.lockfile {
                for pkg in lockfile.packages.values() {
                    if layer.declares(pkg.kind, &pkg.name) {
                        locked.insert((pkg.kind, pkg.name.clone()), pkg.clone());
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(
            discovered.resolved.tools.len() + discovered.resolved.libraries.len(),
        );
        for (kind, map) in [
            (PackageKind::Tool, &discovered.resolved.tools),
            (PackageKind::Library, &discovered.resolved.libraries),
        ] {
            for (name, spec) in map {
                let key = (kind, name.clone());
                let requested = spec.requested_label();
                let locked_ver = locked.get(&key).and_then(|entry| {
                    let valid = is_locked_reusable(entry, spec)
                        && self
                            .registry()
                            .get(&spec.backend)
                            .is_ok_and(|backend| backend.has_host_platform(entry));
                    valid.then(|| entry.resolved_version.clone())
                });
                out.push(PackageInfo {
                    name: name.clone(),
                    kind,
                    requested,
                    locked: locked_ver,
                    backend: spec.backend.clone(),
                    source: sources
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| cwd.to_path_buf()),
                });
            }
        }
        Ok(out)
    }

    /// Lists all tasks declared in the active config stack for `cwd`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery, Luau evaluation, or task validation fails.
    pub fn list_tasks(
        &self,
        cwd: &Path,
        visibility: TaskVisibility,
    ) -> Result<Vec<TaskInfo>, EngineError> {
        let discovered = discover_raw(&self.paths, cwd)?.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;

        let mut sources = BTreeMap::new();
        for layer in &discovered.layers {
            for name in layer.config.tasks.keys() {
                sources.insert(name.clone(), layer.config_path.clone());
            }
        }

        let mut out = Vec::new();
        for (name, spec) in &discovered.resolved.tasks {
            if spec.private && visibility == TaskVisibility::PublicOnly {
                continue;
            }
            out.push(TaskInfo {
                name: name.clone(),
                desc: spec.desc.clone(),
                depends: spec.depends.clone(),
                args: spec.args.clone(),
                confirm: spec.confirm,
                private: spec.private,
                default: discovered.resolved.default_task.as_deref() == Some(name.as_str()),
                source: sources
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| cwd.to_path_buf()),
            });
        }
        Ok(out)
    }

    /// Validates all discovered `malm.toml` and `malm.luau` files (including Luau static
    /// typechecking) and verifies the task dependency graph is acyclic.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found or any config, script, or task is invalid.
    pub fn check_project(&self, cwd: &Path) -> Result<CheckReport, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let discovered = raw.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;
        Ok(CheckReport {
            config_files: discovered
                .layers
                .iter()
                .map(|l| l.config_path.clone())
                .collect(),
            tools: discovered.resolved.tools.len(),
            libraries: discovered.resolved.libraries.len(),
            tasks: discovered.resolved.tasks.len(),
            env_key: discovered.env_key,
        })
    }

    /// Validates config syntax, Luau types, task DAG, backend compatibility (`[tools]` vs
    /// `[libraries]`), host readiness, and lockfile checksum integrity.
    ///
    /// Pass `backend_override` (e.g. `Some("aqua")`) to test compatibility against a specific
    /// backend without editing `malm.toml`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found or any config/script/task fails to parse.
    #[expect(
        clippy::too_many_lines,
        reason = "aggregates config, backend, lockfile, and host diagnostics into one report"
    )]
    pub fn validate_project(
        &self,
        cwd: &Path,
        backend_override: Option<&str>,
    ) -> Result<ValidateReport, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let discovered = raw.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;

        let registry = self.registry();
        let mut diagnostics = Vec::new();
        let mut used_backends = BTreeSet::new();

        for (kind, map) in [
            (PackageKind::Tool, &discovered.resolved.tools),
            (PackageKind::Library, &discovered.resolved.libraries),
        ] {
            for (name, spec) in map {
                let target_backend = backend_override.unwrap_or(spec.backend.as_str());
                used_backends.insert(target_backend.to_owned());

                let Ok(backend) = registry.get(target_backend) else {
                    diagnostics.push(BackendDiagnostic::error(
                        "unknown_backend",
                        format!(
                            "`{name}` targets unknown backend `{target_backend}` (available: {})",
                            registry.names().join(", ")
                        ),
                    ));
                    continue;
                };

                if spec.flake.is_some() && target_backend != "nix" {
                    diagnostics.push(BackendDiagnostic::error(
                        "unsupported_flake",
                        format!(
                            "`{name}` uses a Nix `flake` reference, which backend `{target_backend}` does not support"
                        ),
                    ));
                    continue;
                }

                if !backend.supports_kind(kind) {
                    let kind_label = match kind {
                        PackageKind::Tool => "[tools]",
                        PackageKind::Library => "[libraries]",
                    };
                    diagnostics.push(BackendDiagnostic::error(
                        "unsupported_kind",
                        format!(
                            "`{name}` is declared under {kind_label}, which backend `{target_backend}` does not support"
                        ),
                    ));
                    continue;
                }

                let locked_entry = discovered
                    .layers
                    .iter()
                    .rev()
                    .find(|layer| layer.declares(kind, name))
                    .and_then(|layer| {
                        layer
                            .lockfile
                            .as_ref()
                            .and_then(|lockfile| lockfile.get(kind, name))
                    });
                if let Some(entry) = locked_entry {
                    if entry.backend == target_backend {
                        let requested = spec.requested_label();
                        let version_ok =
                            spec.flake.is_some() || spec.version.matches(&entry.resolved_version);
                        let flake_flag_ok = if entry.backend == "nix" {
                            entry.is_explicit_flake() == spec.flake.is_some()
                        } else {
                            true
                        };
                        if entry.requested == requested && version_ok && flake_flag_ok {
                            diagnostics.extend(backend.validate_locked(entry));
                        } else {
                            diagnostics.push(BackendDiagnostic::warning(
                                "stale_lock",
                                format!(
                                    "`{name}` is locked at `{}` as `{}@{}` but config requests `{requested}` (run `malm install`)",
                                    entry.backend, entry.name, entry.resolved_version
                                ),
                            ));
                        }
                    } else {
                        diagnostics.push(BackendDiagnostic::warning(
                            "backend_mismatch",
                            format!(
                                "`{name}` is locked for backend `{}` but targets `{target_backend}` (run `malm install` or `malm update {name}`)",
                                entry.backend
                            ),
                        ));
                    }
                } else {
                    diagnostics.push(BackendDiagnostic::warning(
                        "unlocked_package",
                        format!("`{name}` is not pinned in malm.lock (run `malm install`)"),
                    ));
                }
            }
        }

        collect_host_diagnostics(
            registry,
            &discovered.resolved,
            backend_override,
            &mut used_backends,
            &mut diagnostics,
        );

        let ok = !diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error);

        Ok(ValidateReport {
            ok,
            config_files: discovered
                .layers
                .iter()
                .map(|l| l.config_path.clone())
                .collect(),
            backends: used_backends.into_iter().collect(),
            tools: discovered.resolved.tools.len(),
            libraries: discovered.resolved.libraries.len(),
            tasks: discovered.resolved.tasks.len(),
            diagnostics,
        })
    }
}

fn collect_host_diagnostics(
    registry: &BackendRegistry,
    resolved: &malm_core::config::ResolvedConfig,
    backend_override: Option<&str>,
    used_backends: &mut BTreeSet<String>,
    diagnostics: &mut Vec<BackendDiagnostic>,
) {
    if used_backends.is_empty() {
        let fallback = backend_override.unwrap_or(&resolved.default_backend);
        used_backends.insert(fallback.to_owned());
    }

    for backend_name in &*used_backends {
        if let Ok(backend) = registry.get(backend_name) {
            diagnostics.extend(backend.check_host());
        } else if resolved.tools.is_empty() && resolved.libraries.is_empty() {
            diagnostics.push(BackendDiagnostic::error(
                "unknown_backend",
                format!(
                    "configured backend `{backend_name}` is unknown (available: {})",
                    registry.names().join(", ")
                ),
            ));
        }
    }
}

impl Engine {
    /// Plans a task (and optionally its DAG dependencies) without realizing or mutating the
    /// environment or lockfiles. Safe for `--dry-run` and pre-confirmation checks.
    ///
    /// When `task_name` is `None`, runs `[settings].default_task`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery, script evaluation, task resolution,
    /// or argument binding fails.
    pub fn plan_task_run(
        &self,
        cwd: &Path,
        task_name: Option<&str>,
        raw_args: &[String],
        deps_mode: TaskDepsMode,
    ) -> Result<TaskPlan, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let discovered = raw.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;

        let resolved_name = match task_name {
            Some(name) => name.to_owned(),
            None => discovered
                .resolved
                .default_task
                .clone()
                .ok_or(TaskError::NoDefaultTask)?,
        };
        let target_name = resolved_name.as_str();

        let order: Vec<String> = if deps_mode == TaskDepsMode::SkipDeps {
            if !discovered.resolved.tasks.contains_key(target_name) {
                return Err(TaskError::UnknownTask(target_name.to_owned()).into());
            }
            vec![target_name.to_owned()]
        } else {
            resolve_execution_order(&discovered.resolved.tasks, target_name)?
                .into_iter()
                .map(str::to_owned)
                .collect()
        };

        // Project tasks default to their config's directory; global tasks run in `cwd`.
        let mut task_roots = BTreeMap::new();
        let mut task_sources = BTreeMap::new();
        for layer in &discovered.layers {
            for name in layer.config.tasks.keys() {
                task_sources.insert(name.clone(), layer.config_path.clone());
            }
            if layer.is_global {
                continue;
            }
            let root = config_parent_dir(&layer.config_path);
            for name in layer.config.tasks.keys() {
                task_roots.insert(name.clone(), root.clone());
            }
        }

        let mut steps = Vec::with_capacity(order.len());
        for name in &order {
            let Some(spec) = discovered.resolved.tasks.get(name) else {
                return Err(TaskError::UnknownTask(name.clone()).into());
            };
            let provided = if name == target_name { raw_args } else { &[] };
            let bound = spec.bind_args(name, provided)?;
            let (commands, script_path) = if spec.run.is_script() {
                (Vec::new(), task_sources.get(name).cloned())
            } else {
                let cmds = spec
                    .run
                    .commands()
                    .iter()
                    .map(|tpl| render_command(name, tpl, &bound))
                    .collect::<Result<Vec<_>, _>>()?;
                (cmds, None)
            };

            let base_dir = task_roots
                .get(name)
                .cloned()
                .unwrap_or_else(|| cwd.to_path_buf());
            let working_dir = match spec.dir {
                Some(ref rel) => base_dir.join(rel),
                None => base_dir,
            };

            steps.push(PreparedTaskStep {
                name: name.clone(),
                desc: spec.desc.clone(),
                working_dir,
                env: spec.env.clone(),
                commands,
                script_path,
                bound_args: bound,
                confirm: spec.confirm,
            });
        }

        Ok(TaskPlan {
            env_is_empty: discovered.resolved.is_empty(),
            steps,
        })
    }

    /// Resolves and returns the active project's [`EnvPatch`], reusing the cache when valid
    /// or building and locking the environment on demand.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery, resolution, or realization fails.
    pub fn resolve_project_env(&self, cwd: &Path) -> Result<EnvPatch, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Ok(EnvPatch::default());
        }
        if let Some(cached) = self.cache.read_valid(&raw.env_key) {
            return Ok(cached.patch);
        }
        let discovered = raw.parse()?;
        if discovered.resolved.is_empty() {
            return Ok(EnvPatch::default());
        }
        let target = self.nearest_config(cwd)?;
        let guard = self.lock_config(&target)?;
        let fresh = discover_raw(&self.paths, cwd)?.parse()?;
        let (cached, _) = self.commit(fresh, SyncMode::LockMissing, &[], ConfigWrite::Keep)?;
        drop(guard);
        Ok(cached.patch)
    }

    /// Runs granular cleanup of cached environments, GC roots, and index files, waiting for running
    /// builds first.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if cache cleanup fails.
    pub fn clean(&self, opts: &CleanOptions) -> Result<CleanReport, EngineError> {
        let lock = self.open_lock("gc")?;
        ignore_unsupported(lock.lock())?;
        Ok(self.cache.clean(&self.paths, opts)?)
    }

    /// Loads the resolved global `[gc]` policy from `~/.config/malm/config.toml`.
    pub fn global_gc_config(&self) -> ResolvedGcConfig {
        let global = self.paths.global_config_file();
        if let Ok(raw) = fs::read_to_string(global)
            && let Ok(cfg) = ConfigFile::from_toml_str(&raw)
            && let Ok(gc) = ResolvedGcConfig::resolve(&cfg.gc)
        {
            return gc;
        }
        ResolvedGcConfig::default()
    }

    /// Runs automatic cleanup opportunistically on cold-path commands if `[gc].enabled = true`
    /// and `[gc].interval` has elapsed since the last run. Never called on `hook-env`.
    ///
    /// Callers must have dropped their own locks. If another process is building, cleanup is left
    /// to a later command.
    fn maybe_auto_gc(&self, known_gc: Option<&ResolvedGcConfig>) {
        let owned_gc;
        let gc = if let Some(gc) = known_gc {
            gc
        } else {
            owned_gc = self.global_gc_config();
            &owned_gc
        };
        if !gc.enabled {
            return;
        }
        let stamp = self.paths.cache_dir.join(".last-gc");
        if let Ok(meta) = fs::metadata(&stamp)
            && let Ok(modified) = meta.modified()
            && let Ok(elapsed) = SystemTime::now().duration_since(modified)
            && elapsed < gc.interval
        {
            return;
        }
        let Ok(lock) = self.open_lock("gc") else {
            return;
        };
        if matches!(lock.try_lock(), Err(TryLockError::WouldBlock)) {
            return;
        }
        drop(write_atomic(&stamp, b""));
        let opts = CleanOptions::from_gc_config(gc);
        if let Err(err) = self.cache.clean(&self.paths, &opts) {
            warn!("automatic cleanup failed: {err}");
        }
    }

    fn default_backend_name(&self) -> String {
        let global = self.paths.global_config_file();
        if let Ok(raw) = fs::read_to_string(global)
            && let Ok(cfg) = ConfigFile::from_toml_str(&raw)
            && let Some(backend) = cfg.settings.default_backend
        {
            return backend;
        }
        malm_core::config::DEFAULT_BACKEND.to_owned()
    }

    fn discover_target(
        &self,
        target_config: &Path,
        target: ConfigTarget,
    ) -> Result<RawDiscovered, EngineError> {
        match target {
            ConfigTarget::Global => discover_global(&self.paths),
            ConfigTarget::Project => discover_raw(&self.paths, &config_parent_dir(target_config)),
        }
    }

    fn new_layer(&self, target_config: &Path, target: ConfigTarget) -> RawLayer {
        let (lock_path, is_global) = match target {
            ConfigTarget::Global => (self.paths.global_lock_file(), true),
            ConfigTarget::Project => (target_config.with_file_name(LOCKFILE_FILENAME), false),
        };
        RawLayer {
            config_path: target_config.to_path_buf(),
            config_bytes: Vec::new(),
            lock_path,
            lock_bytes: None,
            is_global,
        }
    }

    /// Returns the nearest project config (`malm.luau` or `malm.toml`), or the global one outside any project.
    fn nearest_config(&self, cwd: &Path) -> Result<PathBuf, EngineError> {
        find_nearest_project_config(cwd)
            .or_else(|| Some(self.paths.global_config_file()).filter(|path| path.is_file()))
            .ok_or_else(|| EngineError::NoConfigFound(cwd.to_path_buf()))
    }

    fn open_lock(&self, name: &str) -> Result<File, EngineError> {
        let dir = self.paths.locks_dir();
        let path = dir.join(format!("{name}.lock"));
        create_private_dir(&dir)
            .and_then(|()| {
                File::options()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&path)
            })
            .map_err(|source| EngineError::IoPath { path, source })
    }

    /// Keeps `malm clean` from deleting GC roots of a build that hasn't been cached yet.
    fn lock_gc_shared(&self) -> Result<File, EngineError> {
        let lock = self.open_lock("gc")?;
        ignore_unsupported(lock.lock_shared())?;
        Ok(lock)
    }

    /// Returns the lockfile path paired with `config_path`.
    fn lock_path_for(&self, config_path: &Path) -> PathBuf {
        if config_path == self.paths.global_config_file() {
            self.paths.global_lock_file()
        } else {
            config_path.with_file_name(LOCKFILE_FILENAME)
        }
    }

    /// Serializes processes that read, build, and rewrite the same config and lockfile.
    ///
    /// Hashes the paired lockfile path so `malm.toml` and `malm.luau` in the same directory
    /// coordinate on the exact same lock.
    fn lock_config(&self, config_path: &Path) -> Result<(File, File), EngineError> {
        let lock_path = self.lock_path_for(config_path);
        let id = blake3::hash(lock_path.as_os_str().as_encoded_bytes()).to_hex();
        let lock = self.open_lock(id.as_str())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                warn!("waiting for another malm process in this project");
                ignore_unsupported(lock.lock())?;
            }
            Err(TryLockError::Error(err)) => ignore_unsupported(Err(err))?,
        }
        Ok((lock, self.lock_gc_shared()?))
    }

    /// Resolves, builds, and caches `discovered`, then writes the files that changed.
    ///
    /// Nothing in the project changes unless the build succeeds.
    fn commit(
        &self,
        mut discovered: DiscoveredEnv,
        mode: SyncMode,
        update_filter: &[String],
        config_write: ConfigWrite<'_>,
    ) -> Result<(CachedEnv, InstallSummary), EngineError> {
        // Each layer pins only what it declares itself, and the closest one wins.
        let mut merged_lock = Lockfile::default();
        for layer in &discovered.layers {
            let Some(ref lock) = layer.lockfile else {
                continue;
            };
            for pkg in lock.packages.values() {
                if layer.declares(pkg.kind, &pkg.name) {
                    merged_lock.insert(pkg.clone());
                }
            }
        }

        let primary_lock_path = discovered.layers.last().map(|l| l.lock_path.clone());
        let primary_layers: Vec<DiscoveredLayer> = discovered
            .layers
            .iter()
            .filter(|l| primary_lock_path.as_deref() == Some(l.lock_path.as_path()))
            .cloned()
            .collect();
        let should_refresh = |kind: PackageKind, name: &str| {
            mode == SyncMode::ForceUpdate
                && primary_layers.iter().any(|p| p.declares(kind, name))
                && (update_filter.is_empty() || update_filter.iter().any(|n| n == name))
        };

        let mut active_packages = Vec::new();
        for (kind, specs) in [
            (PackageKind::Tool, &discovered.resolved.tools),
            (PackageKind::Library, &discovered.resolved.libraries),
        ] {
            active_packages.extend(resolve_section(
                self.registry(),
                specs,
                kind,
                &discovered.layers,
                &mut merged_lock,
                &|name| should_refresh(kind, name),
            )?);
        }

        let (distinct_lock_paths, lockfile_updated) =
            sync_layer_lockfiles(&mut discovered, &active_packages)?;
        if lockfile_updated {
            discovered.recompute_key();
        }

        let project_dir = discovered.primary_layer().and_then(|l| {
            if l.is_global {
                None
            } else {
                l.config_path.parent()
            }
        });
        let mut package_dirs = BTreeMap::new();
        for pkg in &active_packages {
            if let Some(dir) = declaring_config_dir(&discovered.layers, pkg.kind, &pkg.name) {
                package_dirs.insert((pkg.kind, pkg.name.clone()), dir.to_path_buf());
            }
        }
        let cache_env = self.resolve_cache_env(&discovered.resolved.cache, project_dir);
        let (patch, gc_roots) = self.realize_locked(
            &discovered.env_key,
            &active_packages,
            &cache_env,
            &discovered.resolved.env,
            project_dir,
            &package_dirs,
        )?;

        let cached = CachedEnv {
            version: CACHE_SCHEMA_VERSION,
            env_key: discovered.env_key.clone(),
            source: EnvSource::Project {
                config_paths: discovered
                    .layers
                    .iter()
                    .map(|layer| layer.config_path.clone())
                    .collect(),
            },
            patch,
            gc_roots,
        };
        if !discovered.resolved.is_empty() {
            self.cache.write(&cached)?;
        }

        if let ConfigWrite::Replace(target_path) = config_write
            && let Some(layer) = discovered
                .layers
                .iter()
                .find(|l| l.config_path == target_path)
        {
            write_file(&layer.config_path, &layer.config_bytes)?;
        }
        for lp in &distinct_lock_paths {
            if let Some(layer) = discovered.layers.iter().find(|l| l.lock_path == *lp) {
                write_layer_lock(layer)?;
            }
        }

        let summary = InstallSummary {
            env_key: discovered.env_key,
            packages: active_packages,
            lockfile_updated,
        };
        Ok((cached, summary))
    }

    fn resolve_cache_env(
        &self,
        cache_cfg: &ResolvedCacheConfig,
        project_dir: Option<&Path>,
    ) -> BTreeMap<String, String> {
        if !cache_cfg.is_enabled() {
            return BTreeMap::new();
        }
        let root_path = cache_cfg
            .root
            .as_deref()
            .map(cache::expand_tilde)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| self.paths.shared_cache_dir());
        let root_str = root_path.to_string_lossy();
        let sccache_dir = cache_cfg
            .sccache_dir
            .as_deref()
            .map(cache::expand_tilde)
            .filter(|p| p.is_absolute())
            .map(|p| p.to_string_lossy().into_owned());
        let cargo_target_dir = match cache_cfg.cargo_target_dir {
            CargoTargetMode::Off => None,
            CargoTargetMode::Shared => cache_cfg
                .cargo_target_base
                .as_deref()
                .map(cache::expand_tilde)
                .filter(|p| p.is_absolute())
                .map(|p| p.to_string_lossy().into_owned()),
            CargoTargetMode::PerParent => {
                let base = cache_cfg
                    .cargo_target_base
                    .as_deref()
                    .map(cache::expand_tilde)
                    .filter(|p| p.is_absolute())
                    .unwrap_or_else(|| root_path.join("cargo-target"));
                let bucket = project_dir
                    .and_then(Path::parent)
                    .map_or_else(|| "default".to_owned(), parent_bucket_name);
                Some(base.join(bucket).to_string_lossy().into_owned())
            }
        };
        cache_cfg.build_env(
            &root_str,
            sccache_dir.as_deref(),
            cargo_target_dir.as_deref(),
        )
    }

    fn realize_locked(
        &self,
        env_key: &str,
        packages: &[LockedPackage],
        cache_env: &BTreeMap<String, String>,
        config_env: &BTreeMap<String, String>,
        project_dir: Option<&Path>,
        package_dirs: &BTreeMap<(PackageKind, String), PathBuf>,
    ) -> Result<(EnvPatch, Vec<PathBuf>), EngineError> {
        let mut grouped: BTreeMap<&str, Vec<LockedPackage>> = BTreeMap::new();
        for pkg in packages {
            grouped
                .entry(pkg.backend.as_str())
                .or_default()
                .push(pkg.clone());
        }

        let mut merged_patch = EnvPatch::default();
        let mut all_gc_roots = Vec::new();

        for (backend_name, pkgs) in grouped {
            let backend = self.registry().get(backend_name)?;
            let req = RealizeRequest {
                env_key,
                packages: &pkgs,
                cache_dir: &self.paths.cache_dir,
                project_dir,
                package_dirs: package_dirs.clone(),
            };
            let realized = backend.realize(&req)?;
            merged_patch.merge(realized.patch);
            all_gc_roots.extend(realized.gc_roots);
        }

        // Global [cache] vars apply first so project [env] can still override or clear them.
        for (k, v) in cache_env {
            merged_patch.env_set.insert(k.clone(), v.clone());
        }
        for (k, v) in config_env {
            merged_patch.env_set.insert(k.clone(), v.clone());
        }

        Ok((merged_patch, all_gc_roots))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncMode {
    LockMissing,
    ForceUpdate,
}

/// Whether [`Engine::commit`] also rewrites the config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigWrite<'a> {
    Keep,
    Replace(&'a Path),
}

fn is_locked_reusable(locked: &LockedPackage, spec: &ResolvedToolSpec) -> bool {
    let version_ok = spec.flake.is_some() || spec.version.matches(&locked.resolved_version);
    let flake_flag_ok = if locked.backend == "nix" {
        locked.is_explicit_flake() == spec.flake.is_some()
    } else {
        true
    };
    locked.backend == spec.backend
        && locked.requested == spec.requested_label()
        && version_ok
        && flake_flag_ok
}

fn declaring_config_dir<'a>(
    layers: &'a [DiscoveredLayer],
    kind: PackageKind,
    name: &str,
) -> Option<&'a Path> {
    layers
        .iter()
        .rfind(|layer| layer.declares(kind, name))
        .and_then(|layer| layer.config_path.parent())
}

fn resolve_section(
    registry: &BackendRegistry,
    specs: &BTreeMap<String, ResolvedToolSpec>,
    kind: PackageKind,
    layers: &[DiscoveredLayer],
    merged_lock: &mut Lockfile,
    should_refresh: &dyn Fn(&str) -> bool,
) -> Result<Vec<LockedPackage>, EngineError> {
    enum Slot<'a> {
        Cached(LockedPackage),
        Pending(&'a str, &'a ResolvedToolSpec, bool),
    }

    let mut slots = Vec::with_capacity(specs.len());
    let mut pending_count = 0usize;
    for (name, spec) in specs {
        let refresh = should_refresh(name);
        let reusable = merged_lock
            .get(kind, name)
            .filter(|locked| {
                !refresh
                    && is_locked_reusable(locked, spec)
                    && registry
                        .get(&spec.backend)
                        .is_ok_and(|backend| backend.has_host_platform(locked))
            })
            .cloned();

        if let Some(pkg) = reusable {
            slots.push(Slot::Cached(pkg));
        } else {
            pending_count += 1;
            slots.push(Slot::Pending(name.as_str(), spec, refresh));
        }
    }

    if pending_count == 0 {
        return Ok(slots
            .into_iter()
            .filter_map(|slot| match slot {
                Slot::Cached(pkg) => Some(pkg),
                Slot::Pending(..) => None,
            })
            .collect());
    }

    if pending_count == 1 {
        let mut packages = Vec::with_capacity(slots.len());
        for slot in slots {
            match slot {
                Slot::Cached(pkg) => packages.push(pkg),
                Slot::Pending(name, spec, refresh) => {
                    let ctx = ResolveContext {
                        existing_lock: Some(merged_lock),
                        refresh,
                        flake_ref: spec.flake.as_deref(),
                        config_dir: declaring_config_dir(layers, kind, name),
                    };
                    let resolved = resolve_one_pkg(registry, name, kind, spec, &ctx)?;
                    merged_lock.insert(resolved.clone());
                    packages.push(resolved);
                }
            }
        }
        return Ok(packages);
    }

    let existing_lock: &Lockfile = merged_lock;
    let resolved_pending: Vec<LockedPackage> = std::thread::scope(|scope| {
        #[expect(
            clippy::needless_collect,
            reason = "must spawn all worker threads before joining"
        )]
        let handles: Vec<_> = slots
            .iter()
            .filter_map(|slot| match *slot {
                Slot::Cached(_) => None,
                Slot::Pending(name, spec, refresh) => Some(scope.spawn(move || {
                    let ctx = ResolveContext {
                        existing_lock: Some(existing_lock),
                        refresh,
                        flake_ref: spec.flake.as_deref(),
                        config_dir: declaring_config_dir(layers, kind, name),
                    };
                    resolve_one_pkg(registry, name, kind, spec, &ctx)
                })),
            })
            .collect();

        handles
            .into_iter()
            .map(|h| {
                h.join().map_err(|_panic| {
                    EngineError::Io(std::io::Error::other(
                        "package resolution worker thread panicked",
                    ))
                })?
            })
            .collect::<Result<Vec<_>, EngineError>>()
    })?;

    let mut resolved_iter = resolved_pending.into_iter();
    let mut packages = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            Slot::Cached(pkg) => packages.push(pkg),
            Slot::Pending(..) => {
                if let Some(resolved) = resolved_iter.next() {
                    merged_lock.insert(resolved.clone());
                    packages.push(resolved);
                }
            }
        }
    }
    Ok(packages)
}

fn resolve_one_pkg(
    registry: &BackendRegistry,
    name: &str,
    kind: PackageKind,
    spec: &ResolvedToolSpec,
    ctx: &ResolveContext<'_>,
) -> Result<LockedPackage, EngineError> {
    Ok(registry
        .get(&spec.backend)?
        .resolve(name, kind, &spec.version, ctx)?)
}

/// Writes a layer's lockfile (and config, if edited).
fn write_layer(layer: &DiscoveredLayer, config_write: ConfigWrite<'_>) -> Result<(), EngineError> {
    if matches!(config_write, ConfigWrite::Replace(path) if path == layer.config_path) {
        write_file(&layer.config_path, &layer.config_bytes)?;
    }
    write_layer_lock(layer)
}

fn write_layer_lock(layer: &DiscoveredLayer) -> Result<(), EngineError> {
    match layer.lock_bytes {
        Some(ref bytes) => {
            if fs::read(&layer.lock_path).ok().as_ref() != Some(bytes) {
                write_file(&layer.lock_path, bytes)?;
            }
        }
        None => match fs::remove_file(&layer.lock_path) {
            Err(source) if source.kind() != ErrorKind::NotFound => {
                return Err(EngineError::IoPath {
                    path: layer.lock_path.clone(),
                    source,
                });
            }
            Ok(()) | Err(_) => {}
        },
    }
    Ok(())
}

/// Checks whether the global layer in `raw` sets `settings.auto_build = true` without
/// parsing or evaluating any project `malm.luau` files.
fn global_auto_build(raw: &RawDiscovered) -> bool {
    let Some(global) = raw.layers.iter().find(|l| l.is_global) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&global.config_bytes) else {
        return false;
    };
    ConfigFile::from_toml_str(text)
        .ok()
        .and_then(|cfg| cfg.settings.auto_build)
        .unwrap_or(false)
}

/// Aggregates desired lockfile pins per distinct `lock_path` (so `malm.toml` and `malm.luau`
/// in the same directory share one consistent lockfile) and updates all layers in each group.
fn sync_layer_lockfiles(
    discovered: &mut DiscoveredEnv,
    active_packages: &[LockedPackage],
) -> Result<(Vec<PathBuf>, bool), EngineError> {
    let owner_lock_paths: Vec<Option<PathBuf>> = active_packages
        .iter()
        .map(|pkg| {
            discovered
                .layers
                .iter()
                .rfind(|layer| layer.declares(pkg.kind, &pkg.name))
                .map(|layer| layer.lock_path.clone())
        })
        .collect();

    let mut distinct_lock_paths: Vec<PathBuf> = Vec::new();
    for layer in &discovered.layers {
        if !distinct_lock_paths.contains(&layer.lock_path) {
            distinct_lock_paths.push(layer.lock_path.clone());
        }
    }

    let mut lockfile_updated = false;
    for lp in &distinct_lock_paths {
        let existing = discovered
            .layers
            .iter()
            .find(|l| l.lock_path == *lp)
            .and_then(|l| l.lockfile.clone())
            .unwrap_or_default();
        let mut desired = Lockfile::default();
        for (pkg, owner_lp) in active_packages.iter().zip(&owner_lock_paths) {
            if owner_lp.as_ref() == Some(lp) {
                desired.insert(pkg.clone());
            } else {
                let declared_here = discovered
                    .layers
                    .iter()
                    .any(|l| l.lock_path == *lp && l.declares(pkg.kind, &pkg.name));
                if declared_here && let Some(shadowed) = existing.get(pkg.kind, &pkg.name) {
                    desired.insert(shadowed.clone());
                }
            }
        }
        if existing != desired {
            for layer in &mut discovered.layers {
                if layer.lock_path == *lp {
                    set_layer_lock(layer, desired.clone())?;
                }
            }
            lockfile_updated = true;
        }
    }
    Ok((distinct_lock_paths, lockfile_updated))
}

/// Replaces a layer's lockfile in memory. An empty lockfile means no file at all.
fn set_layer_lock(layer: &mut DiscoveredLayer, lock: Lockfile) -> Result<(), EngineError> {
    if lock.packages.is_empty() {
        layer.lock_bytes = None;
        layer.lockfile = None;
    } else {
        layer.lock_bytes = Some(lock.to_toml_string()?.into_bytes());
        layer.lockfile = Some(lock);
    }
    Ok(())
}

/// Applies `edit` to the text of the layer at `idx`.
fn edit_layer_at(
    mut raw: RawDiscovered,
    idx: usize,
    edit: impl FnOnce(&str) -> Result<String, ConfigError>,
) -> Result<RawDiscovered, EngineError> {
    if let Some(layer) = raw.layers.get_mut(idx) {
        let text = std::str::from_utf8(&layer.config_bytes).map_err(|source| {
            EngineError::InvalidUtf8 {
                path: layer.config_path.clone(),
                source,
            }
        })?;
        let edited = edit(text).map_err(|source| EngineError::ConfigIn {
            path: layer.config_path.clone(),
            source,
        })?;
        layer.config_bytes = edited.into_bytes();
    }
    Ok(RawDiscovered::new(raw.layers))
}

fn failure_notice(err: &EngineError) -> String {
    format!("malm: env not active: {err}")
}

/// The shell state one `hook-env` call works against.
struct HookSession<'a, E: EnvLookup + ?Sized> {
    shell: Shell,
    current_env: &'a E,
    active: Option<&'a str>,
}

impl<E: EnvLookup + ?Sized> HookSession<'_, E> {
    /// Checks that the active env's `PATH` entries survived, e.g. a login shell resetting `PATH`.
    fn is_still_applied(&self) -> bool {
        let Some(state) = decode_prev_state(self.current_env) else {
            return true;
        };
        let Some(added) = state.prepended.get("PATH") else {
            return true;
        };
        let path = self.current_env.get_var("PATH");
        let path_str = path.as_deref().unwrap_or_default();
        added
            .iter()
            .all(|entry| path_str.split(':').any(|segment| segment == entry))
    }

    fn activate(&self, patch: &EnvPatch, marker: &str) -> Result<HookOutput, EngineError> {
        let prev_state = decode_prev_state(self.current_env);
        let (mutations, next_state) =
            compute_transition(self.current_env, prev_state.as_ref(), Some(patch));
        let diff_b64 = match next_state {
            Some(ref state) => Some(state.encode()?),
            None => None,
        };
        Ok(HookOutput {
            script: render_mutations(self.shell, &mutations, Some(marker), diff_b64.as_deref()),
            notice: None,
        })
    }

    /// Reverts any previous env and remembers `marker` as the reason nothing is active.
    fn deactivate(&self, marker: &str, notice: String) -> HookOutput {
        if self.active == Some(marker) {
            return HookOutput::default();
        }
        HookOutput {
            script: self.revert_script(Some(marker)),
            notice: Some(notice),
        }
    }

    /// Reverts any previous env when no config asks for one.
    fn idle(&self, marker: Option<&str>) -> HookOutput {
        if self.active == marker && !self.current_env.has_var(ENV_DIFF_VAR) {
            return HookOutput::default();
        }
        HookOutput {
            script: self.revert_script(marker),
            notice: None,
        }
    }

    fn revert_script(&self, marker: Option<&str>) -> String {
        let prev_state = decode_prev_state(self.current_env);
        let (mutations, _) = compute_transition(self.current_env, prev_state.as_ref(), None);
        render_mutations(self.shell, &mutations, marker, None)
    }
}

fn decode_prev_state<E: EnvLookup + ?Sized>(current_env: &E) -> Option<EnvState> {
    let encoded = current_env.get_var(ENV_DIFF_VAR)?;
    match EnvState::decode(&encoded) {
        Ok(state) => Some(state),
        Err(err) => {
            warn!("failed to decode {ENV_DIFF_VAR}, ignoring corrupted diff state: {err}");
            None
        }
    }
}

/// Some network filesystems can't lock. Running unlocked there beats not running.
fn parent_bucket_name(parent: &Path) -> String {
    let raw_label = parent
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("root");
    let label: String = raw_label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let hash = blake3::hash(parent.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string();
    let short = hash.get(..8).unwrap_or(hash.as_str());
    let trimmed = label.trim_matches('-');
    if trimmed.is_empty() {
        short.to_owned()
    } else {
        format!("{trimmed}-{short}")
    }
}

fn ignore_unsupported(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(err) if err.kind() == ErrorKind::Unsupported => Ok(()),
        other => other,
    }
}

fn config_parent_dir(target_config: &Path) -> PathBuf {
    match target_config.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    write_atomic(path, bytes).map_err(|source| EngineError::IoPath {
        path: path.to_path_buf(),
        source,
    })
}

/// Replaces `path` atomically, writing through symlinks and keeping existing permissions.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let target = resolve_symlinks(path)?;
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;
    let mut tmp = new_temp_file(parent)?;
    tmp.write_all(bytes)?;
    if let Ok(meta) = fs::metadata(&target) {
        fs::set_permissions(tmp.path(), meta.permissions())?;
    }
    tmp.persist(&target).map_err(|err| err.error)?;
    Ok(())
}

/// Temp files default to mode 0600, which would stick to new configs and lockfiles.
fn new_temp_file(dir: &Path) -> std::io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    builder.tempfile_in(dir)
}

/// Follows `path` while it is a symlink, including to a file that doesn't exist yet.
fn resolve_symlinks(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    // Same limit Linux uses before reporting a symlink loop.
    for _ in 0..40 {
        match fs::read_link(&current) {
            Ok(next) => current = current.parent().unwrap_or(Path::new("")).join(next),
            Err(_) => return Ok(current),
        }
    }
    Err(std::io::Error::other(format!(
        "too many levels of symlinks at `{}`",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use malm_backend::{
        Backend, BackendError, BackendRegistry, RealizeRequest, RealizedEnv, ResolveContext,
        SearchResult,
    };
    use malm_core::env::{ENV_DIFF_VAR, ENV_HASH_VAR, EnvPatch};
    use malm_core::lockfile::{LockedPackage, Lockfile, PackageKind};
    use malm_core::shell::Shell;
    use malm_core::task::TaskError;
    use malm_core::version::{PackageSpec, VersionReq};
    use tempfile::TempDir;

    use super::{
        ConfigTarget, EMPTY_HASH_PREFIX, Engine, EngineError, HookOutput, InstallSummary,
        TaskDepsMode, TaskVisibility,
    };
    use crate::cache::CleanOptions;
    use crate::paths::MalmPaths;

    #[derive(Default)]
    struct MockState {
        realize_calls: AtomicUsize,
        fail_realize: AtomicBool,
        has_new_release: AtomicBool,
    }

    struct MockBackend(Arc<MockState>);

    impl Backend for MockBackend {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn resolve(
            &self,
            name: &str,
            kind: PackageKind,
            req: &VersionReq,
            ctx: &ResolveContext<'_>,
        ) -> Result<LockedPackage, BackendError> {
            let mut versions = vec!["1.0.0".to_owned(), "1.2.3".to_owned(), "1.2.5".to_owned()];
            if ctx.refresh && self.0.has_new_release.load(Ordering::SeqCst) {
                versions.push("1.2.6".to_owned());
            }
            let best = req
                .select_best(&versions)
                .filter(|_| name != "typo")
                .ok_or_else(|| BackendError::NoMatchingVersion {
                    name: name.to_owned(),
                    requested: req.to_string(),
                    available: versions.join(", "),
                })?;
            Ok(LockedPackage {
                name: name.to_owned(),
                kind,
                backend: "mock".to_owned(),
                requested: req.to_string(),
                resolved_version: best.to_owned(),
                backend_data: toml::Table::new(),
            })
        }

        fn list_versions(&self, _name: &str) -> Result<Vec<String>, BackendError> {
            Ok(vec!["1.2.5".to_owned(), "1.2.3".to_owned()])
        }

        fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError> {
            Ok(vec![SearchResult {
                name: query.to_owned(),
                summary: "mock tool".to_owned(),
            }])
        }

        fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
            self.0.realize_calls.fetch_add(1, Ordering::SeqCst);
            if self.0.fail_realize.load(Ordering::SeqCst) {
                return Err(BackendError::Realize("offline".to_owned()));
            }
            let root = req.cache_dir.join("gcroots").join(req.env_key);
            fs::create_dir_all(&root)?;
            let mut patch = EnvPatch::default();
            for pkg in req.packages {
                patch
                    .path_prepend
                    .push(format!("/mock/{}-{}/bin", pkg.name, pkg.resolved_version));
            }
            Ok(RealizedEnv {
                patch,
                gc_roots: vec![root],
            })
        }
    }

    /// Parses the single-quoted `export` / `unset` lines of a zsh script back into an env map.
    fn eval(env: &mut BTreeMap<String, String>, script: &str) {
        for line in script.lines() {
            if let Some((key, value)) = line.strip_prefix("export ").and_then(|l| l.split_once('='))
            {
                env.insert(key.to_owned(), value.trim_matches('\'').to_owned());
            } else if let Some(key) = line.strip_prefix("unset ") {
                env.remove(key);
            }
        }
    }

    struct Fixture {
        tmp: TempDir,
        state: Arc<MockState>,
        engine: Engine,
        env: BTreeMap<String, String>,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let paths = MalmPaths {
                config_dir: tmp.path().join("config"),
                cache_dir: tmp.path().join("cache"),
            };
            fs::create_dir_all(&paths.config_dir).unwrap();
            fs::write(
                paths.global_config_file(),
                "[settings]\ndefault_backend = \"mock\"\n",
            )
            .unwrap();
            let state = Arc::new(MockState::default());
            let mut registry = BackendRegistry::new();
            registry.register(Box::new(MockBackend(Arc::clone(&state))));
            Self {
                tmp,
                state,
                engine: Engine::new(paths, registry),
                env: BTreeMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]),
            }
        }

        fn project(&self, name: &str, config: &str) -> PathBuf {
            let dir = self.tmp.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("malm.toml"), config).unwrap();
            dir
        }

        fn enable_auto_build(&self) {
            fs::write(
                self.engine.paths().global_config_file(),
                "[settings]\ndefault_backend = \"mock\"\nauto_build = true\n",
            )
            .unwrap();
        }

        /// Runs the hook and applies its script, like a shell prompt would.
        fn prompt(&mut self, dir: &Path) -> HookOutput {
            let out = self
                .engine
                .hook_env(dir, Shell::Zsh, &self.env, &|_| {})
                .unwrap();
            eval(&mut self.env, &out.script);
            out
        }

        fn ephemeral(&self, spec: &str) {
            let spec = PackageSpec::parse(spec).unwrap();
            drop(
                self.engine
                    .ephemeral_env(&[spec], PackageKind::Tool, None)
                    .unwrap(),
            );
        }

        fn use_tool(&self, dir: &Path, spec: &str) -> Result<InstallSummary, EngineError> {
            self.engine.use_packages(
                &dir.join("malm.toml"),
                dir,
                ConfigTarget::Project,
                &[PackageSpec::parse(spec).unwrap()],
                PackageKind::Tool,
                None,
            )
        }
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).unwrap()
    }

    #[test]
    fn warns_once_then_activates_after_install_and_reverts_on_leave() {
        let mut fx = Fixture::new();
        let dir = fx.project("p", "[tools]\ndemo = \"1.2\"\n[env]\nHELLO = \"world\"\n");

        assert!(fx.prompt(&dir).notice.unwrap().contains("malm install"));
        assert_eq!(fx.prompt(&dir), HookOutput::default());

        let summary = fx.engine.install(&dir).unwrap();
        assert!(summary.lockfile_updated);
        assert!(dir.join("malm.lock").is_file());

        assert!(fx.prompt(&dir).notice.is_none());
        assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/usr/bin");
        assert_eq!(fx.env["HELLO"], "world");
        assert!(fx.env.contains_key(ENV_DIFF_VAR));
        assert_eq!(fx.prompt(&dir), HookOutput::default());

        let outside = fx.tmp.path().to_path_buf();
        fx.prompt(&outside);
        assert_eq!(fx.env["PATH"], "/usr/bin");
        assert!(!fx.env.contains_key("HELLO"));
        assert!(!fx.env.contains_key(ENV_DIFF_VAR));
        // Only the marker for the global config, which declares nothing, is left.
        assert!(fx.env[ENV_HASH_VAR].starts_with(EMPTY_HASH_PREFIX));
        assert_eq!(fx.prompt(&outside), HookOutput::default());
    }

    #[test]
    fn project_cannot_enable_auto_build() {
        let mut fx = Fixture::new();
        let dir = fx.project(
            "p",
            "[settings]\nauto_build = true\n[tools]\ndemo = \"1\"\n",
        );
        assert!(fx.prompt(&dir).notice.unwrap().contains("malm install"));
        assert_eq!(fx.state.realize_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn child_install_keeps_shadowed_pins_and_adds_inherited_ones() {
        let fx = Fixture::new();
        let parent = fx.project("p", "[tools]\nshared = \"1.0\"\n");
        fx.engine.install(&parent).unwrap();
        fs::write(
            parent.join("malm.toml"),
            "[tools]\nshared = \"1.0\"\npar = \"1\"\n",
        )
        .unwrap();
        let child = fx.project("p/child", "[tools]\nshared = \"1.2\"\n");
        fx.engine.install(&child).unwrap();

        let pins = |dir: &Path| {
            let lock = Lockfile::from_toml_str(&read(dir, "malm.lock")).unwrap();
            let versions = lock.packages.into_values();
            versions
                .map(|p| (p.name, p.resolved_version))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(pins(&parent)["shared"], "1.0.0");
        assert_eq!(pins(&parent)["par"], "1.2.5");
        assert_eq!(
            pins(&child),
            BTreeMap::from([("shared".to_owned(), "1.2.5".to_owned())])
        );
    }

    #[test]
    fn failures_revert_the_previous_env_and_are_reported_once() {
        let mut fx = Fixture::new();
        let good = fx.project("good", "[env]\nSECRET = \"1\"\n");
        fx.engine.install(&good).unwrap();

        let broken = fx.project("broken", "tools = [[\n");
        fx.prompt(&good);
        let notice = fx.prompt(&broken).notice.unwrap();
        assert!(notice.contains("broken/malm.toml"), "{notice}");
        assert!(!fx.env.contains_key("SECRET"));
        assert_eq!(fx.prompt(&broken), HookOutput::default());

        fx.enable_auto_build();
        fx.engine.install(&good).unwrap();
        let offline = fx.project("offline", "[tools]\ndemo = \"1\"\n");
        fx.state.fail_realize.store(true, Ordering::SeqCst);
        fx.prompt(&good);
        assert!(fx.prompt(&offline).notice.unwrap().contains("offline"));
        assert!(!fx.env.contains_key("SECRET"));
        fx.prompt(&offline);
        fx.prompt(&offline);
        assert_eq!(fx.state.realize_calls.load(Ordering::SeqCst), 1);

        fx.state.fail_realize.store(false, Ordering::SeqCst);
        fx.engine.install(&offline).unwrap();
        fx.prompt(&offline);
        assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/usr/bin");
    }

    #[test]
    fn reapplies_when_a_child_shell_reset_path() {
        let mut fx = Fixture::new();
        let dir = fx.project("p", "[tools]\ndemo = \"1.2\"\n");
        fx.engine.install(&dir).unwrap();
        fx.prompt(&dir);
        fx.env.insert("PATH".to_owned(), "/bin".to_owned());
        fx.prompt(&dir);
        assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/bin");
    }

    #[test]
    fn failed_use_and_update_leave_files_untouched() {
        let fx = Fixture::new();
        let dir = fx.project("p", "# keep me\n[tools]\ndemo = \"1\" # pinned\n");
        fx.engine.install(&dir).unwrap();
        let (config, lock) = (read(&dir, "malm.toml"), read(&dir, "malm.lock"));

        assert!(fx.use_tool(&dir, "typo").is_err());
        fx.state.fail_realize.store(true, Ordering::SeqCst);
        fx.state.has_new_release.store(true, Ordering::SeqCst);
        assert!(fx.use_tool(&dir, "other").is_err());
        assert!(fx.engine.update(&dir, &[]).is_err());
        assert_eq!(read(&dir, "malm.toml"), config);
        assert_eq!(read(&dir, "malm.lock"), lock);

        fx.state.fail_realize.store(false, Ordering::SeqCst);
        fx.use_tool(&dir, "other@1.0").unwrap();
        let edited = read(&dir, "malm.toml");
        assert!(edited.contains("# keep me"));
        assert!(edited.contains("demo = \"1\" # pinned"));
        assert!(edited.contains("other = \"1.0\""));
    }

    #[test]
    fn use_creates_a_config() {
        let mut fx = Fixture::new();
        let dir = fx.tmp.path().join("new");
        fs::create_dir_all(&dir).unwrap();
        fx.use_tool(&dir, "demo").unwrap();
        assert!(fx.prompt(&dir).notice.is_none());
        assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/usr/bin");
    }

    #[test]
    fn remove_sticks_even_when_the_rebuild_fails() {
        let fx = Fixture::new();
        let dir = fx.project("p", "[tools]\na = \"1\"\nb = \"1\"\n");
        fx.engine.install(&dir).unwrap();
        fx.state.fail_realize.store(true, Ordering::SeqCst);

        let remove = |name: &str| {
            fx.engine
                .remove_packages(
                    &dir.join("malm.toml"),
                    &dir,
                    ConfigTarget::Project,
                    &[name.to_owned()],
                    None,
                )
                .unwrap()
        };
        let summary = remove("a");
        assert_eq!(summary.removed, vec!["a"]);
        assert!(summary.rebuild_error.is_some());
        assert_eq!(read(&dir, "malm.toml"), "[tools]\nb = \"1\"\n");
        let lock = Lockfile::from_toml_str(&read(&dir, "malm.lock")).unwrap();
        assert_eq!(lock.packages.len(), 1);

        fx.state.fail_realize.store(false, Ordering::SeqCst);
        assert!(remove("b").rebuild_error.is_none());
        assert!(!dir.join("malm.lock").exists());
    }

    #[test]
    fn update_refreshes_own_packages_and_rejects_others() {
        let fx = Fixture::new();
        let parent = fx.project("p", "[tools]\npar = \"1\"\n");
        fx.engine.install(&parent).unwrap();
        let child = fx.project("p/child", "[tools]\nkid = \"1\"\n");
        fx.engine.install(&child).unwrap();
        let lock = Lockfile::from_toml_str(&read(&child, "malm.lock")).unwrap();
        assert!(lock.get(PackageKind::Tool, "par").is_none());

        fx.state.has_new_release.store(true, Ordering::SeqCst);
        let summary = fx.engine.update(&child, &[]).unwrap();
        let versions: BTreeMap<&str, &str> = summary
            .packages
            .iter()
            .map(|p| (p.name.as_str(), p.resolved_version.as_str()))
            .collect();
        assert_eq!(versions["kid"], "1.2.6");
        assert_eq!(versions["par"], "1.2.5");

        assert!(matches!(
            fx.engine.update(&child, &["par".to_owned()]),
            Err(EngineError::InheritedPackage { .. })
        ));
        assert!(matches!(
            fx.engine.update(&child, &["nope".to_owned()]),
            Err(EngineError::UnknownPackage(_))
        ));
    }

    #[test]
    fn clean_drops_superseded_and_deleted_projects_only() {
        let mut fx = Fixture::new();
        let kept = fx.project("kept", "[tools]\ndemo = \"1\"\n");
        fx.engine.install(&kept).unwrap();
        fx.use_tool(&kept, "other").unwrap();
        let gone = fx.project("gone", "[tools]\ndemo = \"1\"\n");
        fx.engine.install(&gone).unwrap();
        fs::remove_dir_all(&gone).unwrap();
        fx.ephemeral("demo");

        let stale = CleanOptions {
            dry_run: true,
            stale: true,
            ..CleanOptions::default()
        };
        assert_eq!(fx.engine.clean(&stale).unwrap().removed_envs.len(), 2);
        let stale = CleanOptions {
            dry_run: false,
            ..stale
        };
        assert_eq!(fx.engine.clean(&stale).unwrap().removed_envs.len(), 2);
        assert_eq!(fx.engine.clean(&stale).unwrap().removed_envs.len(), 0);
        assert!(fx.prompt(&kept).notice.is_none());
        assert_eq!(fx.env[ENV_HASH_VAR].len(), 64);
    }

    #[test]
    fn clean_supports_ignore_and_ephemeral_filters() {
        let fx = Fixture::new();
        let kept = fx.project("kept", "[tools]\ndemo = \"1\"\n");
        fx.engine.install(&kept).unwrap();
        fx.ephemeral("demo");
        let opts = CleanOptions {
            all: true,
            ignore_repos: vec![kept.clone()],
            ..CleanOptions::default()
        };
        assert_eq!(fx.engine.clean(&opts).unwrap().removed_envs.len(), 1);
        assert!(fx.engine.doctor(&kept, &fx.env).cached);
    }

    #[test]
    fn auto_gc_runs_after_every_command_releases_its_locks() {
        let fx = Fixture::new();
        fs::write(
            fx.engine.paths().global_config_file(),
            "[settings]\ndefault_backend = \"mock\"\n[gc]\nenabled = true\ninterval = \"0s\"\nstale = true\n",
        )
        .unwrap();
        let dir = fx.project("p", "[tools]\ndemo = \"1\"\n");
        let envs = || fs::read_dir(fx.engine.paths().envs_dir()).unwrap().count();

        fx.engine.install(&dir).unwrap();
        fx.use_tool(&dir, "other").unwrap();
        assert_eq!(envs(), 1);
        fx.state.has_new_release.store(true, Ordering::SeqCst);
        fx.engine.update(&dir, &[]).unwrap();
        assert_eq!(envs(), 1);
        fs::remove_dir_all(&dir).unwrap();
        fx.ephemeral("demo");
        assert_eq!(envs(), 1);
    }

    #[test]
    fn a_missing_cache_entry_is_noticed_while_the_env_is_active() {
        let mut fx = Fixture::new();
        let dir = fx.project("p", "[tools]\ndemo = \"1\"\n");
        fx.engine.install(&dir).unwrap();
        fx.prompt(&dir);
        fs::remove_dir_all(fx.engine.paths().envs_dir()).unwrap();
        assert!(fx.prompt(&dir).notice.unwrap().contains("malm install"));
        assert_eq!(fx.env["PATH"], "/usr/bin");
    }

    #[cfg(unix)]
    #[test]
    fn global_use_writes_through_symlinks() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let fx = Fixture::new();
        let link = fx.engine.paths().global_config_file();
        let real = fx.tmp.path().join("dotfiles.toml");
        fs::rename(&link, &real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        symlink("../dotfiles.toml", &link).unwrap();

        fx.engine
            .use_packages(
                &link,
                fx.tmp.path(),
                ConfigTarget::Global,
                &[PackageSpec::parse("demo").unwrap()],
                PackageKind::Tool,
                None,
            )
            .unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(fs::read_to_string(&real).unwrap().contains("demo"));
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fx.engine.paths().global_lock_file().is_file());
    }

    #[test]
    fn global_use_keeps_a_built_project_active() {
        let mut fx = Fixture::new();
        let built = fx.project("built", "[tools]\ndemo = \"1\"\n");
        let unbuilt = fx.project("unbuilt", "[tools]\ndemo = \"1\"\n");
        fx.engine.install(&built).unwrap();
        for (dir, spec) in [(&built, "one"), (&unbuilt, "two")] {
            fx.engine
                .use_packages(
                    &fx.engine.paths().global_config_file(),
                    dir,
                    ConfigTarget::Global,
                    &[PackageSpec::parse(spec).unwrap()],
                    PackageKind::Tool,
                    None,
                )
                .unwrap();
            let is_built = spec == "one";
            assert_eq!(fx.prompt(dir).notice.is_none(), is_built, "{spec}");
        }
    }

    #[test]
    fn concurrent_updates_do_not_lose_writes() {
        let fx = Fixture::new();
        let dir = fx.project("p", "[tools]\n");
        std::thread::scope(|scope| {
            for idx in 0..8 {
                let (fx, dir) = (&fx, &dir);
                scope.spawn(move || fx.use_tool(dir, &format!("tool{idx}")).unwrap());
            }
        });
        let lock = Lockfile::from_toml_str(&read(&dir, "malm.lock")).unwrap();
        assert_eq!(lock.packages.len(), 8);
    }

    #[test]
    fn bare_run_requires_default_task() {
        let fx = Fixture::new();
        let dir = fx.project("p", "[tasks.test]\nrun = \"echo ok\"\n");
        let err = fx
            .engine
            .plan_task_run(&dir, None, &[], TaskDepsMode::IncludeDeps)
            .unwrap_err();
        assert!(matches!(err, EngineError::Task(TaskError::NoDefaultTask)));
    }

    #[test]
    fn luau_overlays_toml_and_prepares_task_dag() {
        let fx = Fixture::new();
        let dir = fx.project(
            "hybrid",
            r#"
[tools]
demo = "1"
"#,
        );
        fs::write(
            dir.join("malm.luau"),
            r#"
--!strict
local malm = require("@malm")
return malm.config({
    settings = { default_task = "build" },
    env = { MODE = "scripted" },
    tasks = {
        prep = {
            desc = "Prepare",
            run = "echo prep",
            private = true,
        },
        build = {
            desc = "Build",
            depends = { "prep" },
            args = {
                { name = "target", default = "debug" },
            },
            run = "echo build {{target}}",
        },
    },
})
"#,
        )
        .unwrap();

        let report = fx.engine.check_project(&dir).unwrap();
        assert_eq!(report.tools, 1);
        assert_eq!(report.tasks, 2);
        // Global config.toml + project malm.toml + project malm.luau (toml before luau).
        assert_eq!(report.config_files.len(), 3);
        assert!(report.config_files[1].ends_with("malm.toml"));
        assert!(report.config_files[2].ends_with("malm.luau"));

        let public_tasks = fx
            .engine
            .list_tasks(&dir, TaskVisibility::PublicOnly)
            .unwrap();
        assert_eq!(public_tasks.len(), 1);
        assert_eq!(public_tasks[0].name, "build");

        let all_tasks = fx
            .engine
            .list_tasks(&dir, TaskVisibility::IncludePrivate)
            .unwrap();
        assert_eq!(all_tasks.len(), 2);
        assert!(
            all_tasks
                .iter()
                .any(|task| task.name == "build" && task.default)
        );

        let plan = fx
            .engine
            .plan_task_run(
                &dir,
                Some("build"),
                &["release".into()],
                TaskDepsMode::IncludeDeps,
            )
            .unwrap();
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].name, "prep");
        assert_eq!(plan.steps[1].name, "build");
        assert_eq!(plan.steps[1].commands, vec!["echo build 'release'"]);

        let default_plan = fx
            .engine
            .plan_task_run(&dir, None, &[], TaskDepsMode::IncludeDeps)
            .unwrap();
        assert_eq!(default_plan.steps.len(), 2);
        assert_eq!(default_plan.steps[1].commands, vec!["echo build 'debug'"]);
        // Planning alone must not write malm.lock.
        assert!(!dir.join("malm.lock").exists());

        let env_patch = fx.engine.resolve_project_env(&dir).unwrap();
        assert_eq!(
            env_patch.env_set.get("MODE").map(String::as_str),
            Some("scripted")
        );
        // After resolving, the cache key must match `discover_raw` and `malm use` must preserve `malm.toml`.
        let doc = fx.engine.doctor(&dir, &BTreeMap::new());
        assert!(doc.cached, "hybrid dir must hit cache after install");
        fx.use_tool(&dir, "second").unwrap();
        let toml_text = read(&dir, "malm.toml");
        assert!(toml_text.contains("demo"));
        assert!(toml_text.contains("second"));
        // Updating a package declared in `malm.toml` must work even when `malm.luau` coexists.
        fx.engine.update(&dir, &["demo".into()]).unwrap();
    }

    #[test]
    fn hook_env_does_not_evaluate_malm_luau_when_auto_build_is_false() {
        let mut fx = Fixture::new();
        let dir = fx.tmp.path().join("untrusted-luau");
        fs::create_dir_all(&dir).unwrap();
        // Syntax error in malm.luau would produce `failed:` if evaluated; with auto_build=false it must be `miss:`.
        fs::write(dir.join("malm.luau"), "local broken = (").unwrap();
        let out = fx.prompt(&dir);
        assert!(
            out.notice
                .as_deref()
                .is_some_and(|n| n.contains("run 'malm install'")),
            "expected miss notice without evaluating malm.luau, got: {:?}",
            out.notice
        );
    }

    #[test]
    fn global_cache_injects_env_and_project_can_override_it() {
        let mut fx = Fixture::new();
        let global_cfg = fx.engine.paths().global_config_file();
        fs::create_dir_all(global_cfg.parent().unwrap()).unwrap();
        fs::write(
            &global_cfg,
            r#"
[settings]
default_backend = "mock"

[cache]
go = true

[cache.sccache]
enabled = true
size = "4G"

[cache.cargo]
target_dir = "per_parent"
"#,
        )
        .unwrap();

        let ws = fx.tmp.path().join("work");
        let app_a = ws.join("app-a");
        let app_b = ws.join("app-b");
        fs::create_dir_all(&app_a).unwrap();
        fs::create_dir_all(&app_b).unwrap();
        fs::write(app_a.join("malm.toml"), "[tools]\ndemo = \"1.2\"\n").unwrap();
        fs::write(app_b.join("malm.toml"), "[env]\nRUSTC_WRAPPER = \"\"\n").unwrap();

        let patch_a = fx.engine.resolve_project_env(&app_a).unwrap();
        let patch_b = fx.engine.resolve_project_env(&app_b).unwrap();
        let shared = fx.engine.paths().shared_cache_dir();

        assert_eq!(patch_a.env_set["RUSTC_WRAPPER"], "sccache");
        assert_eq!(
            patch_a.env_set["SCCACHE_DIR"],
            shared.join("sccache").to_string_lossy()
        );
        assert_eq!(patch_a.env_set["SCCACHE_CACHE_SIZE"], "4G");
        assert_eq!(
            patch_a.env_set["GOCACHE"],
            shared.join("go-build").to_string_lossy()
        );
        // Same parent directory -> same bucketed CARGO_TARGET_DIR.
        assert_eq!(
            patch_a.env_set["CARGO_TARGET_DIR"],
            patch_b.env_set["CARGO_TARGET_DIR"]
        );
        assert!(
            patch_a.env_set["CARGO_TARGET_DIR"]
                .starts_with(&shared.join("cargo-target").to_string_lossy().into_owned())
        );
        // Project [env] overrides global [cache].
        assert_eq!(patch_b.env_set["RUSTC_WRAPPER"], "");

        // Activation via hook_env exports the injected vars.
        let out = fx.prompt(&app_a);
        assert!(out.notice.is_none());
        assert_eq!(fx.env["RUSTC_WRAPPER"], "sccache");
    }

    struct FlakeMockBackend {
        host_present: AtomicBool,
        resolve_calls: AtomicUsize,
        last_refresh: AtomicBool,
        last_pkg_dir: std::sync::Mutex<Option<PathBuf>>,
    }

    struct FlakeBackendWrap(Arc<FlakeMockBackend>);

    impl Backend for FlakeBackendWrap {
        fn name(&self) -> &'static str {
            "nix"
        }

        fn resolve(
            &self,
            name: &str,
            kind: PackageKind,
            req: &VersionReq,
            ctx: &ResolveContext<'_>,
        ) -> Result<LockedPackage, BackendError> {
            self.0.resolve_calls.fetch_add(1, Ordering::SeqCst);
            self.0.last_refresh.store(ctx.refresh, Ordering::SeqCst);
            let mut data = toml::Table::new();
            if ctx.flake_ref.is_some() {
                data.insert("explicit_flake".to_owned(), toml::Value::Boolean(true));
            }
            Ok(LockedPackage {
                name: name.to_owned(),
                kind,
                backend: "nix".to_owned(),
                requested: ctx.flake_ref.map_or_else(|| req.to_string(), str::to_owned),
                resolved_version: "1.100.0".to_owned(),
                backend_data: data,
            })
        }

        fn list_versions(&self, _name: &str) -> Result<Vec<String>, BackendError> {
            Ok(vec!["1.100.0".to_owned()])
        }

        fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
            Ok(Vec::new())
        }

        fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
            if let Some(dir) = req
                .package_dirs
                .get(&(PackageKind::Tool, "rust".to_owned()))
            {
                *self.0.last_pkg_dir.lock().unwrap() = Some(dir.clone());
            }
            let root = req.cache_dir.join("gcroots").join(req.env_key);
            fs::create_dir_all(&root)?;
            Ok(RealizedEnv {
                patch: EnvPatch::default(),
                gc_roots: vec![root],
            })
        }

        fn has_host_platform(&self, _pkg: &LockedPackage) -> bool {
            self.0.host_present.load(Ordering::SeqCst)
        }
    }

    struct AquaStubBackend;

    impl Backend for AquaStubBackend {
        fn name(&self) -> &'static str {
            "aqua"
        }
        fn resolve(
            &self,
            _name: &str,
            _kind: PackageKind,
            _req: &VersionReq,
            _ctx: &ResolveContext<'_>,
        ) -> Result<LockedPackage, BackendError> {
            Err(BackendError::Realize("unused".to_owned()))
        }
        fn list_versions(&self, _name: &str) -> Result<Vec<String>, BackendError> {
            Ok(Vec::new())
        }
        fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
            Ok(Vec::new())
        }
        fn realize(&self, _req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
            Ok(RealizedEnv::default())
        }
    }

    #[test]
    fn flake_specs_validate_list_and_re_resolve_on_missing_host_platform() {
        let tmp = TempDir::new().unwrap();
        let backend = Arc::new(FlakeMockBackend {
            host_present: AtomicBool::new(true),
            resolve_calls: AtomicUsize::new(0),
            last_refresh: AtomicBool::new(true),
            last_pkg_dir: std::sync::Mutex::new(None),
        });

        let mut reg = BackendRegistry::new();
        reg.register(Box::new(FlakeBackendWrap(Arc::clone(&backend))));
        reg.register(Box::new(AquaStubBackend));
        let paths = MalmPaths {
            config_dir: tmp.path().join("config"),
            cache_dir: tmp.path().join("cache"),
        };
        let engine = Engine::new(paths, reg);

        let parent = tmp.path().join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::write(
            parent.join("malm.toml"),
            "[tools]\nrust = { flake = \".#dev-rust\" }\n",
        )
        .unwrap();
        fs::write(child.join("malm.toml"), "[env]\nFOO = \"bar\"\n").unwrap();

        engine.install(&child).unwrap();
        assert_eq!(backend.resolve_calls.load(Ordering::SeqCst), 1);
        // Inherited parent flake passes parent's dir in `package_dirs`, not child's dir.
        assert_eq!(
            backend.last_pkg_dir.lock().unwrap().as_deref(),
            Some(parent.as_path())
        );

        // Clean validate on nix, unsupported_flake error on --backend aqua.
        let ok_report = engine.validate_project(&child, None).unwrap();
        assert!(ok_report.ok);
        assert_eq!(ok_report.diagnostics, []);

        let aqua_report = engine.validate_project(&child, Some("aqua")).unwrap();
        assert!(!aqua_report.ok);
        assert!(
            aqua_report
                .diagnostics
                .iter()
                .any(|d| d.code == "unsupported_flake")
        );

        // When `has_host_platform` returns false, `list_packages` reports unlocked and `install`
        // re-resolves with `refresh = false`.
        backend.host_present.store(false, Ordering::SeqCst);
        let listed = engine.list_packages(&child).unwrap();
        assert_eq!(listed[0].locked, None);

        engine.install(&child).unwrap();
        assert_eq!(backend.resolve_calls.load(Ordering::SeqCst), 2);
        assert!(!backend.last_refresh.load(Ordering::SeqCst));
    }
}
