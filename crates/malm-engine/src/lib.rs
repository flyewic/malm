//! Core orchestration engine for `malm`: discovery, lockfile sync, caching, and `hook-env`.

#![forbid(unsafe_code)]

pub mod cache;
pub mod discovery;
pub mod paths;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use malm_backend::{BackendError, BackendRegistry, RealizeRequest, ResolveContext, SearchResult};
use malm_core::config::{
    CONFIG_FILENAME, ConfigError, ConfigFile, LOCKFILE_FILENAME, ResolvedToolSpec, ToolSpec,
};
use malm_core::env::{
    ENV_DIFF_VAR, ENV_HASH_VAR, EnvPatch, EnvState, EnvStateError, compute_transition,
};
use malm_core::hash::compute_env_key;
use malm_core::lockfile::{LockedPackage, Lockfile, LockfileError, PackageKind};
use malm_core::shell::{Shell, render_mutations};
use malm_core::version::PackageSpec;
use thiserror::Error;
use tracing::debug;

use crate::cache::{CachedEnv, EnvCache, GcReport};
use crate::discovery::{DiscoveredEnv, discover};
use crate::paths::MalmPaths;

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
    /// Config or lockfile contained invalid UTF-8.
    #[error("file `{}` is not valid UTF-8: {source}", path.display())]
    InvalidUtf8 {
        /// Path to the invalid file.
        path: PathBuf,
        /// Underlying UTF-8 error.
        #[source]
        source: std::str::Utf8Error,
    },
    /// Filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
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
    /// Whether `malm.lock` was updated.
    pub lockfile_updated: bool,
}

/// Diagnostic snapshot returned by [`Engine::doctor`].
#[derive(Debug, Clone)]
pub struct DoctorReport {
    /// Discovered config file paths (in precedence order).
    pub config_files: Vec<PathBuf>,
    /// Current deterministic environment key (if any config was found).
    pub env_key: Option<String>,
    /// Active hash currently exported in the shell (`__MALM_HASH`).
    pub active_hash: Option<String>,
    /// Whether the current environment is cached and its GC roots are intact.
    pub cached: bool,
    /// Whether `auto_build` is enabled in the merged config.
    pub auto_build: bool,
    /// Registered backend names.
    pub backends: Vec<String>,
}

/// Coordinates config discovery, lockfile syncing, backend realization, and env caching.
#[derive(Debug)]
pub struct Engine {
    paths: MalmPaths,
    cache: EnvCache,
    registry: BackendRegistry,
}

impl Engine {
    /// Creates an [`Engine`] with explicit paths and backend registry.
    pub fn new(paths: MalmPaths, registry: BackendRegistry) -> Self {
        let cache = EnvCache::new(paths.envs_dir(), paths.gcroots_dir());
        Self {
            paths,
            cache,
            registry,
        }
    }

    /// Returns the configured [`MalmPaths`].
    pub fn paths(&self) -> &MalmPaths {
        &self.paths
    }

    /// Hot-path directory hook invoked by the shell on `cd` / prompt.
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
        let discovered = discover(&self.paths, cwd)?;
        let active_hash = current_env.get(ENV_HASH_VAR).map(String::as_str);

        // No active config or completely empty config: revert any previous malm env.
        if discovered.layers.is_empty() || discovered.resolved.is_empty() {
            if active_hash.is_none() && !current_env.contains_key(ENV_DIFF_VAR) {
                return Ok(HookOutput {
                    script: String::new(),
                    notice: None,
                });
            }
            let prev_state = decode_prev_state(current_env);
            let (mutations, _) = compute_transition(current_env, prev_state.as_ref(), None);
            let script = render_mutations(shell, &mutations, None, None);
            return Ok(HookOutput {
                script,
                notice: None,
            });
        }

        // Fast path: hash unchanged and still active in this shell.
        if active_hash == Some(discovered.env_key.as_str()) {
            return Ok(HookOutput {
                script: String::new(),
                notice: None,
            });
        }

        let prev_state = decode_prev_state(current_env);

        // Check env cache (verifies GC roots via `stat`).
        if let Some(cached) = self.cache.read_valid(&discovered.env_key) {
            debug!(env_key = %discovered.env_key, "hook-env cache hit");
            return build_apply_output(
                shell,
                current_env,
                prev_state.as_ref(),
                &cached.patch,
                &cached.env_key,
            );
        }

        // Cache miss: either auto-build or revert previous env + print short notice.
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

        let script = if prev_state.is_some() || active_hash.is_some() {
            let (mutations, _) = compute_transition(current_env, prev_state.as_ref(), None);
            render_mutations(shell, &mutations, None, None)
        } else {
            String::new()
        };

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
        Ok(summary)
    }

    /// Re-resolves `packages` (or all packages when empty) against backend indexes and rebuilds.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found or resolution/realization fails.
    pub fn update(&self, cwd: &Path, packages: &[String]) -> Result<InstallSummary, EngineError> {
        let discovered = discover(&self.paths, cwd)?;
        if discovered.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let (_, summary) = self.sync_and_realize(discovered, SyncMode::ForceUpdate, packages)?;
        Ok(summary)
    }

    /// Adds or updates `specs` in `target_config`, updates `malm.lock`, and realizes the env.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if reading/writing the config or realizing fails.
    pub fn use_packages(
        &self,
        target_config: &Path,
        cwd: &Path,
        specs: &[PackageSpec],
        kind: PackageKind,
        backend_override: Option<&str>,
    ) -> Result<InstallSummary, EngineError> {
        let mut cfg = if target_config.is_file() {
            let raw = fs::read_to_string(target_config)?;
            ConfigFile::from_toml_str(&raw)?
        } else {
            ConfigFile::default()
        };

        for spec in specs {
            let backend = spec
                .backend
                .as_deref()
                .or(backend_override)
                .map(ToOwned::to_owned);
            let entry = match backend {
                Some(b) => ToolSpec::Detailed {
                    version: spec.version.to_string(),
                    backend: Some(b),
                },
                None => ToolSpec::Simple(spec.version.to_string()),
            };
            match kind {
                PackageKind::Tool => {
                    cfg.tools.insert(spec.name.clone(), entry);
                }
                PackageKind::Library => {
                    cfg.libraries.insert(spec.name.clone(), entry);
                }
            }
        }

        write_atomic(target_config, cfg.to_toml_string()?.as_bytes())?;

        let discover_dir = target_config.parent().unwrap_or(cwd);
        let discovered = discover(&self.paths, discover_dir)?;
        let (_, summary) = self.sync_and_realize(discovered, SyncMode::LockMissing, &[])?;
        Ok(summary)
    }

    /// Removes `names` from `[tools]` and `[libraries]` in `target_config` and its paired lockfile.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if reading or writing files fails.
    pub fn remove_packages(
        target_config: &Path,
        names: &[String],
    ) -> Result<Vec<String>, EngineError> {
        if !target_config.is_file() {
            return Err(EngineError::NoConfigFound(target_config.to_path_buf()));
        }
        let raw = fs::read_to_string(target_config)?;
        let mut cfg = ConfigFile::from_toml_str(&raw)?;
        let mut removed = Vec::new();

        for name in names {
            let mut hit = false;
            if cfg.tools.remove(name).is_some() {
                hit = true;
            }
            if cfg.libraries.remove(name).is_some() {
                hit = true;
            }
            if hit {
                removed.push(name.clone());
            }
        }

        if !removed.is_empty() {
            write_atomic(target_config, cfg.to_toml_string()?.as_bytes())?;

            let lock_path = target_config.parent().map_or_else(
                || PathBuf::from(LOCKFILE_FILENAME),
                |p| p.join(LOCKFILE_FILENAME),
            );
            if lock_path.is_file() {
                let lock_raw = fs::read_to_string(&lock_path)?;
                let mut lock = Lockfile::from_toml_str(&lock_raw)?;
                for name in &removed {
                    lock.remove(PackageKind::Tool, name);
                    lock.remove(PackageKind::Library, name);
                }
                write_atomic(&lock_path, lock.to_toml_string()?.as_bytes())?;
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
            let backend = self.registry.get(backend_name)?;
            let pkg = backend.resolve(&spec.name, kind, &spec.version, &ctx)?;
            locked.push(pkg);
        }

        let key_payload = serde_json::to_vec(&locked)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let env_key = compute_env_key(&[("ephemeral", &key_payload)]);

        if let Some(cached) = self.cache.read_valid(&env_key) {
            return Ok(cached.patch);
        }

        let (patch, gc_roots) = self.realize_locked(&env_key, &locked, &BTreeMap::new())?;
        let cached = CachedEnv {
            env_key,
            patch: patch.clone(),
            gc_roots,
        };
        self.cache.write(&cached)?;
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
        Ok(self.registry.get(&name)?.search(query)?)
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
        Ok(self.registry.get(&name)?.list_versions(package)?)
    }

    /// Inspects the active environment state for `malm doctor`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery fails.
    pub fn doctor(
        &self,
        cwd: &Path,
        current_env: &BTreeMap<String, String>,
    ) -> Result<DoctorReport, EngineError> {
        let discovered = discover(&self.paths, cwd)?;
        let has_config = !discovered.layers.is_empty();
        let cached = has_config && self.cache.read_valid(&discovered.env_key).is_some();
        Ok(DoctorReport {
            config_files: discovered
                .layers
                .iter()
                .map(|l| l.config_path.clone())
                .collect(),
            env_key: has_config.then_some(discovered.env_key),
            active_hash: current_env.get(ENV_HASH_VAR).cloned(),
            cached,
            auto_build: discovered.resolved.auto_build,
            backends: self
                .registry
                .names()
                .into_iter()
                .map(ToOwned::to_owned)
                .collect(),
        })
    }

    /// Prunes stale cache entries and orphaned GC roots.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::Io`] if cache cleanup fails.
    pub fn cache_gc(&self) -> Result<GcReport, EngineError> {
        Ok(self.cache.gc()?)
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

    fn sync_and_realize(
        &self,
        mut discovered: DiscoveredEnv,
        mode: SyncMode,
        update_filter: &[String],
    ) -> Result<(CachedEnv, InstallSummary), EngineError> {
        // Merge existing lockfiles across layers (closest wins).
        let mut merged_lock = Lockfile::default();
        for layer in &discovered.layers {
            if let Some(ref lock) = layer.lockfile {
                for (k, v) in &lock.packages {
                    merged_lock.packages.insert(k.clone(), v.clone());
                }
            }
        }

        let mut lockfile_updated = false;
        let mut active_packages = Vec::new();

        resolve_section(
            &self.registry,
            &discovered.resolved.tools,
            PackageKind::Tool,
            &mut merged_lock,
            mode,
            update_filter,
            &mut lockfile_updated,
            &mut active_packages,
        )?;

        resolve_section(
            &self.registry,
            &discovered.resolved.libraries,
            PackageKind::Library,
            &mut merged_lock,
            mode,
            update_filter,
            &mut lockfile_updated,
            &mut active_packages,
        )?;

        // Write updated lockfile to the closest layer if anything changed (or no lockfile existed).
        if let Some(primary) = discovered.layers.last_mut()
            && (lockfile_updated || primary.lockfile.is_none())
            && !active_packages.is_empty()
        {
            let mut primary_lock = Lockfile::default();
            for pkg in &active_packages {
                primary_lock.insert(pkg.clone());
            }
            let serialized = primary_lock.to_toml_string()?;
            write_atomic(&primary.lock_path, serialized.as_bytes())?;
            primary.lock_bytes = Some(serialized.into_bytes());
            primary.lockfile = Some(primary_lock);
            lockfile_updated = true;
            discovered.recompute_key();
        }

        let (patch, gc_roots) = self.realize_locked(
            &discovered.env_key,
            &active_packages,
            &discovered.resolved.env,
        )?;

        let cached = CachedEnv {
            env_key: discovered.env_key.clone(),
            patch,
            gc_roots,
        };
        self.cache.write(&cached)?;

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
        // Group packages by backend name so each backend batches its realization.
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
            let backend = self.registry.get(backend_name)?;
            let req = RealizeRequest {
                env_key,
                packages: &pkgs,
                cache_dir: &self.paths.cache_dir,
            };
            let realized = backend.realize(&req)?;
            merged_patch.merge(realized.patch);
            all_gc_roots.extend(realized.gc_roots);
        }

        // Apply explicit `[env]` vars from `malm.toml` last so user overrides win.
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
                && locked.backend == spec.backend
                && locked.requested == spec.version.to_string()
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

fn decode_prev_state(current_env: &BTreeMap<String, String>) -> Option<EnvState> {
    let encoded = current_env.get(ENV_DIFF_VAR)?;
    EnvState::decode(encoded).ok()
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

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("malm");
    let tmp = path.with_file_name(format!(".{file_name}.tmp"));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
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
    use malm_core::version::VersionReq;
    use tempfile::TempDir;

    use super::Engine;
    use crate::paths::MalmPaths;

    struct MockBackend {
        realize_calls: AtomicUsize,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                realize_calls: AtomicUsize::new(0),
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
    fn hook_env_respects_auto_build_default_false_and_caches_after_install() {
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

        // Unbuilt + auto_build = false -> prints notice, does not block or mutate.
        let unbuilt = engine.hook_env(&project, Shell::Zsh, &base_env).unwrap();
        assert_eq!(unbuilt.script, "");
        assert!(unbuilt.notice.is_some());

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
            (ENV_HASH_VAR.to_owned(), summary.env_key),
        ]);
        let noop = engine.hook_env(&project, Shell::Zsh, &active_env).unwrap();
        assert_eq!(noop.script, "");
        assert!(noop.notice.is_none());
    }
}
