//! Core orchestration engine for `malm`: discovery, lockfile sync, caching, and `hook-env`.

#![forbid(unsafe_code)]

pub mod cache;
pub mod discovery;
pub mod paths;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use malm_backend::{BackendError, BackendRegistry, RealizeRequest, ResolveContext, SearchResult};
use malm_core::config::{CONFIG_FILENAME, ConfigError, ConfigFile, ResolvedToolSpec, ToolSpec};
use malm_core::edit::{remove_packages as edit_remove_packages, set_packages as edit_set_packages};
use malm_core::env::{
    ENV_DIFF_VAR, ENV_HASH_VAR, EnvPatch, EnvState, EnvStateError, compute_transition,
};
use malm_core::gc::ResolvedGcConfig;
use malm_core::hash::compute_env_key;
use malm_core::lockfile::{LockedPackage, Lockfile, LockfileError, PackageKind};
use malm_core::shell::{Shell, render_mutations};
use malm_core::version::PackageSpec;
use tempfile::NamedTempFile;
use thiserror::Error;
use tracing::{debug, warn};

use crate::cache::{
    CACHE_SCHEMA_VERSION, CachedEnv, CleanOptions, CleanReport, EnvCache, EnvSource,
};
use crate::discovery::{DiscoveredEnv, discover, discover_global, discover_raw};
use crate::paths::MalmPaths;

/// Prefix stored in `__MALM_HASH` when `auto_build = false` hits an uncached env,
/// so the `run 'malm install'` notice is emitted once per directory/config change.
pub const MISS_HASH_PREFIX: &str = "miss:";

/// Prefix stored in `__MALM_HASH` when a `malm.toml` exists but is empty (e.g. fresh `malm init`),
/// so `hook-env` stays on the zero-parse fast path.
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
    /// Config or lockfile exceeded the safe size limit.
    #[error("file `{}` is too large ({size} bytes)", path.display())]
    ConfigTooLarge {
        /// Path to the oversized file.
        path: PathBuf,
        /// File size in bytes.
        size: u64,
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
        source: io::Error,
    },
    /// Generic filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Output of [`Engine::hook_env`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOutput {
    /// Shell code to `eval` / `source` on stdout (empty when nothing changed).
    pub script: String,
    /// Optional one-line status message for stderr (e.g. when `auto_build = false` on cache miss).
    pub notice: Option<String>,
}

/// Summary returned by [`Engine::install`], [`Engine::update`], and [`Engine::use_packages`].
#[derive(Debug, Clone)]
pub struct InstallSummary {
    /// Deterministic environment key written to the cache.
    pub env_key: String,
    /// Locked packages realized into this environment.
    pub packages: Vec<LockedPackage>,
    /// Whether any `malm.lock` was updated.
    pub lockfile_updated: bool,
}

/// Diagnostic snapshot returned by [`Engine::doctor`].
#[derive(Debug, Clone)]
pub struct DoctorReport {
    /// Discovered config file paths (in precedence order).
    pub config_files: Vec<PathBuf>,
    /// Optional config/lockfile parse error if discovery failed.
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

    /// Hot-path directory hook invoked by the shell on `cd` / prompt.
    ///
    /// Hashes raw config/lockfile bytes first so steady-state no-ops and cache hits skip all
    /// TOML parsing and backend initialization.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery or auto-build fails.
    pub fn hook_env(
        &self,
        cwd: &Path,
        shell: Shell,
        current_env: &BTreeMap<String, String>,
    ) -> Result<HookOutput, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        let active_hash = current_env.get(ENV_HASH_VAR).map(String::as_str);

        // No config files in global or ancestor dirs: revert any active malm env.
        if raw.layers.is_empty() {
            return Ok(revert_to_clean(shell, current_env, active_hash, None));
        }

        // Ultra-fast no-op: active hash matches the raw config/lock bytes and the cache entry
        // (including schema version and GC roots) is still valid. If the cache disappeared,
        // fall through so auto-build or the miss notice can repair the shell.
        let empty_marker = format!("{EMPTY_HASH_PREFIX}{}", raw.env_key);
        let cached_entry = self.cache.read_valid(&raw.env_key);
        if active_hash == Some(empty_marker.as_str())
            || (active_hash == Some(raw.env_key.as_str()) && cached_entry.is_some())
        {
            return Ok(HookOutput {
                script: String::new(),
                notice: None,
            });
        }

        // Fast cache hit: skip TOML parsing and backend init completely.
        if let Some(cached) = cached_entry {
            debug!(env_key = %raw.env_key, "hook-env cache hit");
            let prev_state = decode_prev_state(current_env);
            return build_apply_output(
                shell,
                current_env,
                prev_state.as_ref(),
                &cached.patch,
                &cached.env_key,
            );
        }

        // Check if we already notified about this exact unbuilt env (avoids prompt spam).
        let miss_marker = format!("{MISS_HASH_PREFIX}{}", raw.env_key);
        if active_hash == Some(miss_marker.as_str()) {
            return Ok(HookOutput {
                script: String::new(),
                notice: None,
            });
        }

        // Cache miss: parse config to check emptiness and `auto_build`.
        let discovered = raw.parse()?;
        if discovered.resolved.is_empty() {
            return Ok(revert_to_clean(
                shell,
                current_env,
                active_hash,
                Some(&empty_marker),
            ));
        }

        let prev_state = decode_prev_state(current_env);

        if discovered.resolved.auto_build {
            let (cached, _) = self.sync_and_realize(discovered, SyncMode::LockMissing, &[])?;
            return build_apply_output(
                shell,
                current_env,
                prev_state.as_ref(),
                &cached.patch,
                &cached.env_key,
            );
        }

        // `auto_build = false`: revert any previous env, record `miss:<key>` so we only warn once.
        let (mutations, _) = compute_transition(current_env, prev_state.as_ref(), None);
        let script = render_mutations(shell, &mutations, Some(&miss_marker), None);
        Ok(HookOutput {
            script,
            notice: Some("malm: env not built, run 'malm install'".to_owned()),
        })
    }

    /// Resolves unlocked packages, updates `malm.lock`, realizes all backends, and populates the cache.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found or resolution/realization fails.
    pub fn install(&self, cwd: &Path) -> Result<InstallSummary, EngineError> {
        let discovered = discover(&self.paths, cwd)?;
        if discovered.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let (_cached, summary) = self.sync_and_realize(discovered, SyncMode::LockMissing, &[])?;
        self.maybe_auto_gc();
        Ok(summary)
    }

    /// Re-resolves `packages` (or all packages when empty) against backend indexes and rebuilds.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found, a requested package is unknown, or realization fails.
    pub fn update(&self, cwd: &Path, packages: &[String]) -> Result<InstallSummary, EngineError> {
        let discovered = discover(&self.paths, cwd)?;
        if discovered.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        for name in packages {
            if !discovered.resolved.tools.contains_key(name)
                && !discovered.resolved.libraries.contains_key(name)
            {
                return Err(EngineError::UnknownPackage(name.clone()));
            }
        }
        let (_, summary) = self.sync_and_realize(discovered, SyncMode::ForceUpdate, packages)?;
        self.maybe_auto_gc();
        Ok(summary)
    }

    /// Resolves `specs` first, then updates `target_config`, `malm.lock`, and the env cache.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if resolution, writing, or realization fails.
    pub fn use_packages(
        &self,
        target_config: &Path,
        cwd: &Path,
        target: ConfigTarget,
        specs: &[PackageSpec],
        kind: PackageKind,
        backend_override: Option<&str>,
    ) -> Result<InstallSummary, EngineError> {
        let _lock = self.lock_config(target_config, cwd)?;
        let existed = target_config.is_file();
        let raw = if existed {
            fs::read_to_string(target_config).map_err(|source| EngineError::IoPath {
                path: target_config.to_path_buf(),
                source,
            })?
        } else {
            String::new()
        };
        let cfg = if raw.trim().is_empty() {
            ConfigFile::default()
        } else {
            ConfigFile::from_toml_str(&raw)?
        };

        // Determine effective default backend across parent layers before pre-validating specs.
        let effective_default = cfg.settings.default_backend.unwrap_or_else(|| {
            if target == ConfigTarget::Project {
                let dir = config_parent_dir(target_config, cwd);
                discover(&self.paths, &dir).map_or_else(
                    |_| self.default_backend_name(),
                    |d| d.resolved.default_backend,
                )
            } else {
                self.default_backend_name()
            }
        });

        let pre_ctx = ResolveContext::default();
        for spec in specs {
            let backend_name = spec
                .backend
                .as_deref()
                .or(backend_override)
                .unwrap_or(&effective_default);
            let backend = self.registry().get(backend_name)?;
            drop(backend.resolve(&spec.name, kind, &spec.version, &pre_ctx)?);
        }

        let entries: Vec<(String, ToolSpec)> = specs
            .iter()
            .map(|spec| {
                let backend = spec
                    .backend
                    .as_deref()
                    .or(backend_override)
                    .map(ToOwned::to_owned);
                let entry = match backend {
                    Some(b) => ToolSpec::detailed(spec.version.to_string(), Some(b)),
                    None => ToolSpec::Simple(spec.version.to_string()),
                };
                (spec.name.clone(), entry)
            })
            .collect();
        let edited = edit_set_packages(&raw, kind, &entries)?;
        write_atomic(target_config, edited.as_bytes())?;

        let result = self.sync_after_config_edit(target_config, cwd, target);
        if let Err(err) = &result {
            Self::restore_config(target_config, existed.then_some(raw.as_str()), err);
        }
        if result.is_ok() {
            self.maybe_auto_gc();
        }
        result
    }

    /// Removes `names` from `target_config`, updates `malm.lock`, and refreshes the env cache.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if reading, writing, or re-caching fails.
    pub fn remove_packages(
        &self,
        target_config: &Path,
        cwd: &Path,
        target: ConfigTarget,
        names: &[String],
        kind_filter: Option<PackageKind>,
    ) -> Result<Vec<String>, EngineError> {
        let _lock = self.lock_config(target_config, cwd)?;
        if !target_config.is_file() {
            return Err(match target {
                ConfigTarget::Global => {
                    EngineError::GlobalConfigNotFound(target_config.to_path_buf())
                }
                ConfigTarget::Project => EngineError::NoConfigFound(cwd.to_path_buf()),
            });
        }
        let raw = fs::read_to_string(target_config).map_err(|source| EngineError::IoPath {
            path: target_config.to_path_buf(),
            source,
        })?;
        let (edited, removed) = edit_remove_packages(&raw, names, kind_filter)?;

        if !removed.is_empty() {
            write_atomic(target_config, edited.as_bytes())?;
            if let Err(err) = self.sync_after_config_edit(target_config, cwd, target) {
                Self::restore_config(target_config, Some(&raw), &err);
                return Err(err);
            }
        }

        Ok(removed)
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
        let mut locked = Vec::with_capacity(specs.len());

        for spec in specs {
            let backend_name = spec
                .backend
                .as_deref()
                .or(backend_override)
                .unwrap_or(&default_backend);
            let backend = self.registry().get(backend_name)?;
            let pkg = backend.resolve(&spec.name, kind, &spec.version, &ctx)?;
            locked.push(pkg);
        }

        let key_payload = serde_json::to_vec(&locked)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let env_key = compute_env_key(&[("ephemeral", &key_payload)]);

        if let Some(cached) = self.cache.read_valid(&env_key) {
            return Ok(cached.patch);
        }

        let (patch, gc_roots) = self.realize_locked(&env_key, &locked, &BTreeMap::new())?;
        let pkg_names: Vec<String> = locked
            .iter()
            .map(|p| format!("{}@{}", p.name, p.resolved_version))
            .collect();
        let cached = CachedEnv {
            version: CACHE_SCHEMA_VERSION,
            env_key,
            source: EnvSource::Ephemeral {
                packages: pkg_names,
            },
            patch: patch.clone(),
            gc_roots,
        };
        self.cache.write(&cached)?;
        self.maybe_auto_gc();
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
    pub fn doctor(&self, cwd: &Path, current_env: &BTreeMap<String, String>) -> DoctorReport {
        let backends = self
            .registry()
            .names()
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let active_hash = current_env.get(ENV_HASH_VAR).cloned();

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
                let cached = has_active_env && self.cache.read_valid(&discovered.env_key).is_some();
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

    /// Runs granular cleanup of cached environments, GC roots, and index files.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::Io`] if cache cleanup fails.
    pub fn clean(&self, opts: &CleanOptions) -> Result<CleanReport, EngineError> {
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
    fn maybe_auto_gc(&self) {
        let gc = self.global_gc_config();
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
        drop(write_atomic(&stamp, b""));
        let opts = CleanOptions::from_gc_config(&gc);
        if let Err(err) = self.cache.clean(&self.paths, &opts) {
            warn!(error = %err, "automatic cleanup failed");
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

    #[expect(
        clippy::too_many_lines,
        reason = "coordinates lock staging, realization, cache write, and atomic lock persistence"
    )]
    fn sync_and_realize(
        &self,
        mut discovered: DiscoveredEnv,
        mode: SyncMode,
        update_filter: &[String],
    ) -> Result<(CachedEnv, InstallSummary), EngineError> {
        // Merge only NON-STALE lockfile entries from each layer (lowest to highest precedence),
        // so a stale child lockfile entry can never poison an inherited parent package.
        let mut merged_lock = Lockfile::default();
        for layer in &discovered.layers {
            if let Some(ref lock) = layer.lockfile {
                for (k, pkg) in &lock.packages {
                    let declared_in_layer = match pkg.kind {
                        PackageKind::Tool => layer.config.tools.contains_key(&pkg.name),
                        PackageKind::Library => layer.config.libraries.contains_key(&pkg.name),
                    };
                    if declared_in_layer {
                        merged_lock.packages.insert(k.clone(), pkg.clone());
                    }
                }
            }
        }

        let mut lockfile_updated = false;
        let mut active_packages = Vec::new();

        resolve_section(
            self.registry(),
            &discovered.resolved.tools,
            PackageKind::Tool,
            &mut merged_lock,
            mode,
            update_filter,
            &mut lockfile_updated,
            &mut active_packages,
        )?;

        resolve_section(
            self.registry(),
            &discovered.resolved.libraries,
            PackageKind::Library,
            &mut merged_lock,
            mode,
            update_filter,
            &mut lockfile_updated,
            &mut active_packages,
        )?;

        // Sync every layer's lockfile for packages whose winning declaration lives in that layer.
        let mut owner_index: BTreeMap<(PackageKind, String), usize> = BTreeMap::new();
        for (idx, layer) in discovered.layers.iter().enumerate() {
            for name in layer.config.tools.keys() {
                owner_index.insert((PackageKind::Tool, name.clone()), idx);
            }
            for name in layer.config.libraries.keys() {
                owner_index.insert((PackageKind::Library, name.clone()), idx);
            }
        }

        let mut any_lock_changed = false;
        let mut pending_locks: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
        for (idx, layer) in discovered.layers.iter_mut().enumerate() {
            let mut desired = Lockfile::default();
            for pkg in &active_packages {
                if owner_index.get(&(pkg.kind, pkg.name.clone())) == Some(&idx) {
                    desired.insert(pkg.clone());
                }
            }

            if desired.packages.is_empty() {
                if layer.lock_bytes.is_some() || layer.lock_path.is_file() {
                    layer.lock_bytes = None;
                    layer.lockfile = None;
                    any_lock_changed = true;
                    pending_locks.push((layer.lock_path.clone(), None));
                }
            } else if layer.lockfile.as_ref() != Some(&desired) {
                let serialized = desired.to_toml_string()?;
                layer.lock_bytes = Some(serialized.clone().into_bytes());
                layer.lockfile = Some(desired);
                any_lock_changed = true;
                pending_locks.push((layer.lock_path.clone(), Some(serialized.into_bytes())));
            }
        }

        if any_lock_changed {
            discovered.recompute_key();
        }

        let (patch, gc_roots) = self.realize_locked(
            &discovered.env_key,
            &active_packages,
            &discovered.resolved.env,
        )?;

        let config_paths: Vec<PathBuf> = discovered
            .layers
            .iter()
            .map(|l| l.config_path.clone())
            .collect();
        let cached = CachedEnv {
            version: CACHE_SCHEMA_VERSION,
            env_key: discovered.env_key.clone(),
            source: EnvSource::Project { config_paths },
            patch,
            gc_roots,
        };
        if !discovered.resolved.is_empty() {
            self.cache.write(&cached)?;
        }

        // Commit lockfile updates only after realization and cache persistence succeeded.
        for (lock_path, contents) in pending_locks {
            match contents {
                Some(bytes) => write_atomic(&lock_path, &bytes)?,
                None => {
                    if lock_path.is_file() {
                        fs::remove_file(&lock_path).map_err(|source| EngineError::IoPath {
                            path: lock_path,
                            source,
                        })?;
                    }
                }
            }
        }
        if any_lock_changed {
            lockfile_updated = true;
        }

        let summary = InstallSummary {
            env_key: discovered.env_key,
            packages: active_packages,
            lockfile_updated,
        };
        Ok((cached, summary))
    }

    fn sync_after_config_edit(
        &self,
        target_config: &Path,
        cwd: &Path,
        target: ConfigTarget,
    ) -> Result<InstallSummary, EngineError> {
        match target {
            ConfigTarget::Global => {
                let global_env = discover_global(&self.paths)?;
                let (_, summary) = self.sync_and_realize(global_env, SyncMode::LockMissing, &[])?;
                // Best-effort refresh of the active cwd env if inside a project.
                if let Ok(cwd_env) = discover(&self.paths, cwd)
                    && cwd_env.layers.iter().any(|l| !l.is_global)
                    && let Err(err) = self.sync_and_realize(cwd_env, SyncMode::LockMissing, &[])
                {
                    warn!(error = %err, "failed refreshing active project env after global config edit");
                }
                Ok(summary)
            }
            ConfigTarget::Project => {
                let discover_dir = config_parent_dir(target_config, cwd);
                let discovered = discover(&self.paths, &discover_dir)?;
                let (_, summary) = self.sync_and_realize(discovered, SyncMode::LockMissing, &[])?;
                Ok(summary)
            }
        }
    }

    fn restore_config(target_config: &Path, original: Option<&str>, cause: &EngineError) {
        let restored = match original {
            Some(original) => write_atomic(target_config, original.as_bytes()),
            None => match fs::remove_file(target_config) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(EngineError::IoPath {
                    path: target_config.to_path_buf(),
                    source,
                }),
            },
        };
        if let Err(err) = restored {
            warn!(
                error = %err,
                cause = %cause,
                path = %target_config.display(),
                "failed to roll back config after sync failure"
            );
        }
    }

    fn lock_config(&self, target_config: &Path, cwd: &Path) -> Result<fs::File, EngineError> {
        let absolute = if target_config.is_absolute() {
            target_config.to_path_buf()
        } else {
            cwd.join(target_config)
        };
        let locks_dir = self.paths.cache_dir.join("locks");
        fs::create_dir_all(&locks_dir).map_err(|source| EngineError::IoPath {
            path: locks_dir.clone(),
            source,
        })?;
        let key = blake3::hash(absolute.as_os_str().as_encoded_bytes())
            .to_hex()
            .to_string();
        let lock_path = locks_dir.join(format!("{key}.lock"));
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| EngineError::IoPath {
                path: lock_path.clone(),
                source,
            })?;
        file.lock().map_err(|source| EngineError::IoPath {
            path: lock_path,
            source,
        })?;
        Ok(file)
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper bundling lock sync state"
)]
fn resolve_section(
    registry: &BackendRegistry,
    specs: &BTreeMap<String, ResolvedToolSpec>,
    kind: PackageKind,
    merged_lock: &mut Lockfile,
    mode: SyncMode,
    update_filter: &[String],
    lockfile_updated: &mut bool,
    active_packages: &mut Vec<LockedPackage>,
) -> Result<(), EngineError> {
    for (name, spec) in specs {
        let should_refresh = mode == SyncMode::ForceUpdate
            && (update_filter.is_empty() || update_filter.iter().any(|n| n == name));

        let existing = merged_lock.get(kind, name).cloned();
        let reusable = existing.filter(|locked| {
            !should_refresh
                && locked.name == *name
                && locked.kind == kind
                && locked.backend == spec.backend
                && locked.requested == spec.version.to_string()
                && spec.version.matches(&locked.resolved_version)
        });

        let locked = if let Some(pkg) = reusable {
            pkg
        } else {
            let backend = registry.get(&spec.backend)?;
            let ctx = ResolveContext {
                existing_lock: Some(merged_lock),
            };
            let resolved = backend.resolve(name, kind, &spec.version, &ctx)?;
            merged_lock.insert(resolved.clone());
            *lockfile_updated = true;
            resolved
        };

        active_packages.push(locked);
    }
    Ok(())
}

fn revert_to_clean(
    shell: Shell,
    current_env: &BTreeMap<String, String>,
    active_hash: Option<&str>,
    next_hash: Option<&str>,
) -> HookOutput {
    if active_hash == next_hash && !current_env.contains_key(ENV_DIFF_VAR) {
        return HookOutput {
            script: String::new(),
            notice: None,
        };
    }
    let prev_state = decode_prev_state(current_env);
    let (mutations, _) = compute_transition(current_env, prev_state.as_ref(), None);
    let script = render_mutations(shell, &mutations, next_hash, None);
    HookOutput {
        script,
        notice: None,
    }
}

fn decode_prev_state(current_env: &BTreeMap<String, String>) -> Option<EnvState> {
    let encoded = current_env.get(ENV_DIFF_VAR)?;
    match EnvState::decode(encoded) {
        Ok(state) => Some(state),
        Err(err) => {
            warn!(error = %err, "failed to decode {ENV_DIFF_VAR}, ignoring corrupted diff state");
            None
        }
    }
}

fn build_apply_output(
    shell: Shell,
    current_env: &BTreeMap<String, String>,
    prev_state: Option<&EnvState>,
    patch: &EnvPatch,
    env_key: &str,
) -> Result<HookOutput, EngineError> {
    let (mutations, next_state) = compute_transition(current_env, prev_state, Some(patch));
    let diff_b64 = match next_state {
        Some(ref st) => Some(st.encode()?),
        None => None,
    };
    let script = render_mutations(shell, &mutations, Some(env_key), diff_b64.as_deref());
    Ok(HookOutput {
        script,
        notice: None,
    })
}

fn config_parent_dir(target_config: &Path, cwd: &Path) -> PathBuf {
    let abs = if target_config.is_absolute() {
        target_config.to_path_buf()
    } else {
        cwd.join(target_config)
    };
    abs.parent()
        .map_or_else(|| cwd.to_path_buf(), Path::to_path_buf)
}

fn resolve_write_target(path: &Path) -> Result<PathBuf, EngineError> {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(source) => {
                return Err(EngineError::IoPath {
                    path: current,
                    source,
                });
            }
        };
        if !meta.file_type().is_symlink() {
            return Ok(current);
        }
        let link = fs::read_link(&current).map_err(|source| EngineError::IoPath {
            path: current.clone(),
            source,
        })?;
        current = if link.is_absolute() {
            link
        } else {
            current
                .parent()
                .map_or_else(|| link.clone(), |parent| parent.join(&link))
        };
    }
    Err(EngineError::IoPath {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, "too many symlink levels"),
    })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    let target = resolve_write_target(path)?;
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|source| EngineError::IoPath {
        path: parent.to_path_buf(),
        source,
    })?;
    let existing_permissions = fs::metadata(&target).ok().map(|meta| meta.permissions());
    let mut tmp = NamedTempFile::new_in(parent).map_err(|source| EngineError::IoPath {
        path: parent.to_path_buf(),
        source,
    })?;
    tmp.write_all(bytes).map_err(|source| EngineError::IoPath {
        path: tmp.path().to_path_buf(),
        source,
    })?;
    if let Some(permissions) = existing_permissions {
        fs::set_permissions(tmp.path(), permissions).map_err(|source| EngineError::IoPath {
            path: tmp.path().to_path_buf(),
            source,
        })?;
    }
    tmp.persist(&target).map_err(|err| EngineError::IoPath {
        path: target.clone(),
        source: err.error,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use malm_backend::{
        Backend, BackendError, BackendRegistry, RealizeRequest, RealizedEnv, ResolveContext,
        SearchResult,
    };
    use malm_core::env::{ENV_DIFF_VAR, ENV_HASH_VAR, EnvPatch};
    use malm_core::lockfile::{LockedPackage, PackageKind};
    use malm_core::shell::Shell;
    use malm_core::version::{PackageSpec, VersionReq};
    use tempfile::TempDir;

    use super::{ConfigTarget, Engine, MISS_HASH_PREFIX};
    use crate::paths::MalmPaths;

    struct MockBackend {
        realize_calls: AtomicUsize,
        fail_realize: bool,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                realize_calls: AtomicUsize::new(0),
                fail_realize: false,
            }
        }

        fn failing() -> Self {
            Self {
                realize_calls: AtomicUsize::new(0),
                fail_realize: true,
            }
        }
    }

    impl Backend for MockBackend {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn resolve(
            &self,
            name: &str,
            kind: PackageKind,
            req: &VersionReq,
            _ctx: &ResolveContext<'_>,
        ) -> Result<LockedPackage, BackendError> {
            let versions = vec!["1.0.0".to_owned(), "1.2.3".to_owned(), "1.2.5".to_owned()];
            let best =
                req.select_best(&versions)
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
            self.realize_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_realize {
                return Err(BackendError::Realize("mock realization failure".to_owned()));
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

    #[test]
    fn hook_env_respects_auto_build_default_false_warns_once_and_caches_after_install() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("malm.toml"),
            r#"
[settings]
default_backend = "mock"

[tools]
demo = "1.2"

[env]
HELLO = "world"
"#,
        )
        .unwrap();

        let paths = MalmPaths {
            config_dir: tmp.path().join("config"),
            cache_dir: tmp.path().join("cache"),
        };
        let mut registry = BackendRegistry::new();
        registry.register(Box::new(MockBackend::new()));
        let engine = Engine::new(paths, registry);

        let base_env = BTreeMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]);

        // Unbuilt + auto_build = false -> prints notice once and sets miss:<hash>.
        let unbuilt = engine.hook_env(&project, Shell::Zsh, &base_env).unwrap();
        assert!(unbuilt.notice.is_some());
        assert!(unbuilt.script.contains(MISS_HASH_PREFIX));

        // Second prompt with miss:<hash> active does not spam the notice again.
        let miss_line = unbuilt
            .script
            .lines()
            .find(|l| l.starts_with("export __MALM_HASH="))
            .unwrap();
        let miss_val = miss_line
            .trim_start_matches("export __MALM_HASH='")
            .trim_end_matches('\'');
        let env_with_miss = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            (ENV_HASH_VAR.to_owned(), miss_val.to_owned()),
        ]);
        let quiet = engine
            .hook_env(&project, Shell::Zsh, &env_with_miss)
            .unwrap();
        assert_eq!(quiet.script, "");
        assert!(quiet.notice.is_none());

        // Install realizes and writes malm.lock + cache.
        let summary = engine.install(&project).unwrap();
        assert!(summary.lockfile_updated);
        assert_eq!(summary.packages[0].resolved_version, "1.2.5");
        assert!(project.join("malm.lock").is_file());

        // Now hook-env hits cache and emits exports.
        let hit = engine.hook_env(&project, Shell::Zsh, &base_env).unwrap();
        assert!(hit.notice.is_none());
        assert!(hit.script.contains("/mock/demo-1.2.5/bin:/usr/bin"));
        assert!(hit.script.contains("export HELLO='world'"));
        assert!(hit.script.contains(ENV_HASH_VAR));
        assert!(hit.script.contains(ENV_DIFF_VAR));

        // Re-running hook-env with matching __MALM_HASH is a zero-output no-op.
        let active_env = BTreeMap::from([
            (
                "PATH".to_owned(),
                "/mock/demo-1.2.5/bin:/usr/bin".to_owned(),
            ),
            (ENV_HASH_VAR.to_owned(), summary.env_key.clone()),
        ]);
        let noop = engine.hook_env(&project, Shell::Zsh, &active_env).unwrap();
        assert_eq!(noop.script, "");
        assert!(noop.notice.is_none());

        // If the cache entry disappears, the active-hash fast path must not hide it forever.
        let cache_entry = engine
            .paths()
            .cache_dir
            .join("envs")
            .join(format!("{}.json", summary.env_key));
        fs::remove_file(&cache_entry).unwrap();
        let repaired = engine.hook_env(&project, Shell::Zsh, &active_env).unwrap();
        assert!(repaired.notice.is_some());
        assert!(repaired.script.contains(MISS_HASH_PREFIX));

        // Removing the last package deletes malm.lock cleanly.
        let removed = engine
            .remove_packages(
                &project.join("malm.toml"),
                &project,
                ConfigTarget::Project,
                &["demo".to_owned()],
                Some(PackageKind::Tool),
            )
            .unwrap();
        assert_eq!(removed, vec!["demo"]);
        assert!(!project.join("malm.lock").exists());
    }

    #[test]
    fn clean_supports_stale_ignore_repo_and_ephemeral_filters() {
        let tmp = TempDir::new().unwrap();
        let keep_proj = tmp.path().join("keep");
        let drop_proj = tmp.path().join("drop");
        fs::create_dir_all(&keep_proj).unwrap();
        fs::create_dir_all(&drop_proj).unwrap();

        let cfg = "[settings]\ndefault_backend = \"mock\"\n[tools]\ndemo = \"1.2\"\n";
        fs::write(keep_proj.join("malm.toml"), cfg).unwrap();
        fs::write(drop_proj.join("malm.toml"), cfg).unwrap();

        let paths = MalmPaths {
            config_dir: tmp.path().join("config"),
            cache_dir: tmp.path().join("cache"),
        };
        let mut registry = BackendRegistry::new();
        registry.register(Box::new(MockBackend::new()));
        let engine = Engine::new(paths, registry);

        drop(engine.install(&keep_proj).unwrap());
        drop(engine.install(&drop_proj).unwrap());
        drop(
            engine
                .ephemeral_env(
                    &[PackageSpec::parse("mock:demo@1.2").unwrap()],
                    PackageKind::Tool,
                    None,
                )
                .unwrap(),
        );

        // Delete `drop` project so its cache becomes stale.
        fs::remove_dir_all(&drop_proj).unwrap();

        // Dry run detects stale + ephemeral without deleting.
        let opts = crate::cache::CleanOptions {
            dry_run: true,
            stale: true,
            ephemeral: true,
            ignore_repos: vec![keep_proj.clone()],
            ..crate::cache::CleanOptions::default()
        };
        let dry = engine.clean(&opts).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.removed_envs.len(), 2);

        // Actual clean removes stale + ephemeral while preserving ignored `keep_proj`.
        let mut real_opts = opts;
        real_opts.dry_run = false;
        let report = engine.clean(&real_opts).unwrap();
        assert_eq!(report.removed_envs.len(), 2);

        // `keep_proj` is still cached and valid.
        let doc = engine.doctor(&keep_proj, &BTreeMap::new());
        assert!(doc.cached);
    }

    #[test]
    fn failed_realization_does_not_commit_lockfile() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("malm.toml"),
            "[settings]\ndefault_backend = \"mock\"\n\n[tools]\ndemo = \"1.2\"\n",
        )
        .unwrap();
        let paths = MalmPaths {
            config_dir: tmp.path().join("config"),
            cache_dir: tmp.path().join("cache"),
        };
        let mut registry = BackendRegistry::new();
        registry.register(Box::new(MockBackend::failing()));
        let engine = Engine::new(paths, registry);

        assert!(engine.install(&project).is_err());
        assert!(!project.join("malm.lock").exists());
    }

    #[test]
    fn failed_use_rolls_back_config_file() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let config_path = project.join("malm.toml");
        let original =
            "[settings]\ndefault_backend = \"mock\"\n\n[tools]\nexisting = \"1.2\"\n".to_owned();
        fs::write(&config_path, &original).unwrap();
        let paths = MalmPaths {
            config_dir: tmp.path().join("config"),
            cache_dir: tmp.path().join("cache"),
        };
        let mut registry = BackendRegistry::new();
        registry.register(Box::new(MockBackend::failing()));
        let engine = Engine::new(paths, registry);
        let spec = PackageSpec::parse("added@1.2").unwrap();

        assert!(
            engine
                .use_packages(
                    &config_path,
                    &project,
                    ConfigTarget::Project,
                    &[spec],
                    PackageKind::Tool,
                    None,
                )
                .is_err()
        );
        assert_eq!(fs::read_to_string(&config_path).unwrap(), original);
    }
}
