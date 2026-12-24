//! Core orchestration engine for `malm`: discovery, lockfile sync, caching, and `hook-env`.

#![forbid(unsafe_code)]

pub mod cache;
pub mod discovery;
pub mod paths;

mod error;
mod fs;
mod hook;
mod inspect;
mod packages;
mod sync;
mod tasks;
mod types;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use log::warn;
use malm_backend::BackendRegistry;
use malm_core::config::ConfigFile;
use malm_core::gc::ResolvedGcConfig;

use crate::cache::{CleanOptions, CleanReport, EnvCache};
use crate::discovery::{find_nearest_project_config, find_nearest_project_or_flake};
use crate::fs::ignore_unsupported;
use crate::paths::MalmPaths;

pub use error::EngineError;
pub(crate) use fs::write_atomic;
pub use types::{
    CheckReport, ConfigTarget, DoctorReport, EMPTY_HASH_PREFIX, FAILED_HASH_PREFIX, HookOutput,
    InstallSummary, MISS_HASH_PREFIX, PackageInfo, PreparedTaskStep, RemoveSummary, ShellHookMode,
    TaskDepsMode, TaskInfo, TaskPlan, TaskVisibility, ValidateReport,
};

type RegistryFactory = Box<dyn Fn(&Path) -> BackendRegistry + Send + Sync>;

/// Coordinates config discovery, lockfile syncing, backend realization, and env caching.
pub struct Engine {
    pub(crate) paths: MalmPaths,
    pub(crate) cache: EnvCache,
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

    pub(crate) fn registry(&self) -> &BackendRegistry {
        self.registry.get_or_init(|| {
            self.registry_factory
                .as_ref()
                .map_or_else(BackendRegistry::new, |f| f(&self.paths.cache_dir))
        })
    }

    /// Returns the nearest project config (`malm.luau` or `malm.toml`), a bare `flake.nix` when
    /// global `auto_flake = true` and no project config is closer, or the global config outside
    /// any project.
    pub(crate) fn nearest_config(&self, cwd: &Path) -> Result<PathBuf, EngineError> {
        let project = if self.global_auto_flake_enabled() {
            find_nearest_project_or_flake(cwd)
        } else {
            find_nearest_project_config(cwd)
        };
        project
            .or_else(|| Some(self.paths.global_config_file()).filter(|path| path.is_file()))
            .ok_or_else(|| EngineError::NoConfigFound(cwd.to_path_buf()))
    }

    fn global_auto_flake_enabled(&self) -> bool {
        let path = self.paths.global_config_file();
        let Ok(text) = std::fs::read_to_string(path) else {
            return false;
        };
        ConfigFile::from_toml_str(&text)
            .ok()
            .and_then(|cfg| cfg.settings.auto_flake)
            .unwrap_or(false)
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
        if let Ok(raw) = std::fs::read_to_string(global)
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
    pub(crate) fn maybe_auto_gc(&self, known_gc: Option<&ResolvedGcConfig>) {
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
        if let Ok(meta) = std::fs::metadata(&stamp)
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
}
