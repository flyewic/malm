//! Core orchestration engine for `malm`: discovery, lockfile sync, caching, and `hook-env`.

#![forbid(unsafe_code)]

pub mod cache;
pub mod discovery;
pub mod paths;

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use log::{debug, warn};
use malm_backend::{BackendError, BackendRegistry, RealizeRequest, ResolveContext, SearchResult};
use malm_core::config::{
    CONFIG_FILENAME, ConfigError, ConfigFile, LOCKFILE_FILENAME, ResolvedToolSpec, ToolSpec,
};
use malm_core::edit;
use malm_core::env::{
    ENV_DIFF_VAR, ENV_HASH_VAR, EnvLookup, EnvPatch, EnvState, EnvStateError, compute_transition,
};
use malm_core::gc::ResolvedGcConfig;
use malm_core::hash::compute_env_key;
use malm_core::lockfile::{LockedPackage, Lockfile, LockfileError, PackageKind};
use malm_core::shell::{Shell, render_mutations};
use malm_core::version::PackageSpec;
use serde::Serialize;
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::cache::{
    CACHE_SCHEMA_VERSION, CachedEnv, CleanOptions, CleanReport, EnvCache, EnvSource,
    create_private_dir,
};
use crate::discovery::{
    DiscoveredEnv, DiscoveredLayer, RawDiscovered, RawLayer, discover_global, discover_raw,
    find_nearest_config,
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
    /// No `malm.toml` found when an explicit project config was required.
    #[error("no `{CONFIG_FILENAME}` found in `{}` or parent directories", .0.display())]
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
        let guard = self.lock_config(&target)?;
        let discovered = discover_raw(&self.paths, cwd)?.parse()?;
        for name in packages {
            let owner = discovered.layers.iter().rfind(|layer| {
                layer.declares(PackageKind::Tool, name)
                    || layer.declares(PackageKind::Library, name)
            });
            match owner {
                None => return Err(EngineError::UnknownPackage(name.clone())),
                Some(layer) if layer.config_path != target => {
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
        if raw
            .layers
            .last()
            .is_none_or(|layer| layer.config_path != target_config)
        {
            raw.layers.push(self.new_layer(target_config, target));
        }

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
        let edited = edit_last_layer(raw, |text| edit::set_packages(text, kind, &entries))?;

        let discovered = edited.parse()?;
        let gc = discovered.resolved.gc.clone();
        let (_, summary) =
            self.commit(discovered, SyncMode::LockMissing, &[], ConfigWrite::Replace)?;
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

        let mut removed = Vec::new();
        let edited = edit_last_layer(raw, |text| {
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
        let mut fallback = discovered.layers.last().cloned();
        let rebuild_error =
            match self.commit(discovered, SyncMode::LockMissing, &[], ConfigWrite::Replace) {
                Ok(_) => None,
                Err(err) => {
                    if let Some(ref mut layer) = fallback {
                        let mut lock = layer.lockfile.take().unwrap_or_default();
                        lock.packages
                            .retain(|_, pkg| layer.declares(pkg.kind, &pkg.name));
                        set_layer_lock(layer, lock)?;
                        write_layer(layer, ConfigWrite::Replace)?;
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

        let (patch, gc_roots) = self.realize_locked(&env_key, &locked, &BTreeMap::new())?;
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

    /// Returns the nearest project config, or the global one outside any project.
    fn nearest_config(&self, cwd: &Path) -> Result<PathBuf, EngineError> {
        find_nearest_config(cwd)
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

    /// Serializes processes that read, build, and rewrite the same config and lockfile.
    fn lock_config(&self, config_path: &Path) -> Result<(File, File), EngineError> {
        let id = blake3::hash(config_path.as_os_str().as_encoded_bytes()).to_hex();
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
        config_write: ConfigWrite,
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

        let primary = discovered.layers.last().cloned();
        let should_refresh = |kind: PackageKind, name: &str| {
            mode == SyncMode::ForceUpdate
                && primary.as_ref().is_some_and(|p| p.declares(kind, name))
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
                &mut merged_lock,
                &|name| should_refresh(kind, name),
            )?);
        }

        // Every package is pinned next to the closest config that declares it. A pin that a closer
        // config overrides stays, since the directories above still use it.
        let owners: Vec<Option<usize>> = active_packages
            .iter()
            .map(|pkg| {
                discovered
                    .layers
                    .iter()
                    .rposition(|layer| layer.declares(pkg.kind, &pkg.name))
            })
            .collect();
        let mut lockfile_updated = false;
        for (idx, layer) in discovered.layers.iter_mut().enumerate() {
            let existing = layer.lockfile.clone().unwrap_or_default();
            let mut desired = Lockfile::default();
            for (pkg, owner) in active_packages.iter().zip(&owners) {
                if *owner == Some(idx) {
                    desired.insert(pkg.clone());
                } else if layer.declares(pkg.kind, &pkg.name)
                    && let Some(shadowed) = existing.get(pkg.kind, &pkg.name)
                {
                    desired.insert(shadowed.clone());
                }
            }
            if existing != desired {
                set_layer_lock(layer, desired)?;
                lockfile_updated = true;
            }
        }
        if lockfile_updated {
            discovered.recompute_key();
        }

        let (patch, gc_roots) = self.realize_locked(
            &discovered.env_key,
            &active_packages,
            &discovered.resolved.env,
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
        if let Some((own, inherited)) = discovered.layers.split_last() {
            write_layer(own, config_write)?;
            for layer in inherited {
                write_layer(layer, ConfigWrite::Keep)?;
            }
        }

        let summary = InstallSummary {
            env_key: discovered.env_key,
            packages: active_packages,
            lockfile_updated,
        };
        Ok((cached, summary))
    }

    fn realize_locked(
        &self,
        env_key: &str,
        packages: &[LockedPackage],
        config_env: &BTreeMap<String, String>,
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
            };
            let realized = backend.realize(&req)?;
            merged_patch.merge(realized.patch);
            all_gc_roots.extend(realized.gc_roots);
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
enum ConfigWrite {
    Keep,
    Replace,
}

fn resolve_section(
    registry: &BackendRegistry,
    specs: &BTreeMap<String, ResolvedToolSpec>,
    kind: PackageKind,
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
                    && locked.backend == spec.backend
                    && locked.requested == spec.version.to_string()
                    && spec.version.matches(&locked.resolved_version)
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
fn write_layer(layer: &DiscoveredLayer, config_write: ConfigWrite) -> Result<(), EngineError> {
    if config_write == ConfigWrite::Replace {
        write_file(&layer.config_path, &layer.config_bytes)?;
    }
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

/// Applies `edit` to the text of the closest layer's config.
fn edit_last_layer(
    mut raw: RawDiscovered,
    edit: impl FnOnce(&str) -> Result<String, ConfigError>,
) -> Result<RawDiscovered, EngineError> {
    if let Some(layer) = raw.layers.last_mut() {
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
    use malm_core::version::{PackageSpec, VersionReq};
    use tempfile::TempDir;

    use super::{ConfigTarget, EMPTY_HASH_PREFIX, Engine, EngineError, HookOutput, InstallSummary};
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
}
