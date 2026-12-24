//! Package lifecycle operations: install, update, use, remove, ephemeral shells, and queries.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use log::warn;
use malm_backend::{FlakeDevShellRequest, ResolveContext, SearchResult};
use malm_core::config::{
    ConfigError, ConfigFile, FLAKE_FILENAME, FLAKE_LOCK_FILENAME, LOCKFILE_FILENAME, ToolSpec,
    is_safe_flake_ref,
};
use malm_core::edit;
use malm_core::env::EnvPatch;
use malm_core::hash::compute_env_key;
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::version::PackageSpec;

use crate::Engine;
use crate::cache::{CACHE_SCHEMA_VERSION, CachedEnv, EnvSource, watch_file_digest};
use crate::discovery::{RawDiscovered, RawLayer, discover_global, discover_raw};
use crate::error::EngineError;
use crate::fs::config_parent_dir;
use crate::sync::{
    BuildOrigin, ConfigWrite, SyncMode, edit_layer_at, is_locked_reusable, set_layer_lock,
    write_layer,
};
use crate::types::{ConfigTarget, InstallSummary, PackageInfo, RemoveSummary, ShellHookMode};

impl Engine {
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
        let (_, summary) = self.commit(
            discovered,
            SyncMode::LockMissing,
            &[],
            ConfigWrite::Keep,
            BuildOrigin::Explicit,
        )?;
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
            BuildOrigin::Explicit,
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
            BuildOrigin::Explicit,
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
            BuildOrigin::Explicit,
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
            None,
            None,
            ShellHookMode::Skip,
            &locked,
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            &BTreeMap::new(),
        )?;
        let patch_hash = CachedEnv::compute_patch_hash(&env_key, &patch);
        let cached = CachedEnv {
            version: CACHE_SCHEMA_VERSION,
            env_key,
            patch_hash,
            source: EnvSource::Ephemeral {
                packages: locked
                    .iter()
                    .map(|p| format!("{}@{}", p.name, p.resolved_version))
                    .collect(),
            },
            patch: patch.clone(),
            gc_roots,
            watch_digests: Vec::new(),
        };
        self.cache.write(&cached)?;
        drop(gc_lock);
        self.maybe_auto_gc(None);
        Ok(patch)
    }

    /// Realizes an ephemeral Nix flake `devShell` (for `malm shell --flake` / `malm x --flake`)
    /// without creating or modifying any `malm.toml` or `malm.lock`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if the flake reference is invalid or Nix realization fails.
    pub fn ephemeral_flake_env(
        &self,
        cwd: &Path,
        dev_shell: &str,
        shell_hook: ShellHookMode,
    ) -> Result<EnvPatch, EngineError> {
        let trimmed = dev_shell.trim();
        if !is_safe_flake_ref(trimmed) {
            return Err(EngineError::Config(ConfigError::InvalidFlake(format!(
                "invalid Nix flake reference `{dev_shell}`"
            ))));
        }

        let gc_lock = self.lock_gc_shared()?;
        let run_shell_hook = shell_hook == ShellHookMode::Capture;

        let mut key_parts: Vec<(&str, Vec<u8>)> = vec![
            ("ephemeral-flake", trimmed.as_bytes().to_vec()),
            ("shell_hook", vec![u8::from(run_shell_hook)]),
        ];
        let uri = trimmed.split('#').next().unwrap_or("");
        if let Some(target_dir) = resolve_local_flake_dir(cwd, uri)? {
            key_parts.push(("dir", target_dir.as_os_str().as_encoded_bytes().to_vec()));
            for name in [FLAKE_FILENAME, FLAKE_LOCK_FILENAME] {
                let digest = watch_file_digest(&target_dir.join(name));
                key_parts.push((name, digest.into_bytes()));
            }
        }
        let borrowed: Vec<(&str, &[u8])> =
            key_parts.iter().map(|(k, v)| (*k, v.as_slice())).collect();
        let env_key = compute_env_key(&borrowed);

        if let Some(cached) = self.cache.read_valid(&env_key) {
            return Ok(cached.patch);
        }

        let realized =
            self.registry()
                .get("nix")?
                .realize_flake_dev_shell(&FlakeDevShellRequest {
                    env_key: &env_key,
                    dev_shell: trimmed,
                    cache_dir: &self.paths.cache_dir,
                    project_dir: Some(cwd),
                    run_shell_hook,
                })?;
        let patch_hash = CachedEnv::compute_patch_hash(&env_key, &realized.patch);
        let cached = CachedEnv {
            version: CACHE_SCHEMA_VERSION,
            env_key,
            patch_hash,
            source: EnvSource::Ephemeral {
                packages: vec![format!("flake:{trimmed}")],
            },
            patch: realized.patch.clone(),
            gc_roots: realized.gc_roots,
            watch_digests: Vec::new(),
        };
        self.cache.write(&cached)?;
        drop(gc_lock);
        self.maybe_auto_gc(None);
        Ok(realized.patch)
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
            extra_files: Vec::new(),
            is_global,
            is_auto_flake: false,
        }
    }
}

/// Resolves a local flake URI (`.`, `./...`, `/...`, or `path:...`) to its canonical directory
/// for cache-key hashing, rejecting `..` traversal and symlink escapes for relative URIs.
fn resolve_local_flake_dir(cwd: &Path, uri: &str) -> Result<Option<PathBuf>, EngineError> {
    if uri == ".." || uri.starts_with("../") || uri.split('/').any(|seg| seg == "..") {
        return Err(EngineError::Config(ConfigError::InvalidFlake(format!(
            "flake URI `{uri}` cannot contain `..` traversal"
        ))));
    }
    let (raw_path, check_containment) = if let Some(rest) = uri.strip_prefix("path:") {
        let p = Path::new(rest);
        if p.is_absolute() {
            (p.to_path_buf(), false)
        } else {
            (cwd.join(p), true)
        }
    } else if uri == "." {
        (cwd.to_path_buf(), true)
    } else if uri.starts_with("./") {
        (cwd.join(uri), true)
    } else if uri.starts_with('/') {
        (PathBuf::from(uri), false)
    } else {
        return Ok(None);
    };

    let Ok(canon_target) = fs::canonicalize(&raw_path) else {
        return Ok(Some(raw_path));
    };
    if check_containment {
        let canon_cwd = fs::canonicalize(cwd).map_err(|source| EngineError::IoPath {
            path: cwd.to_path_buf(),
            source,
        })?;
        if !canon_target.starts_with(&canon_cwd) {
            return Err(EngineError::Config(ConfigError::InvalidFlake(format!(
                "relative flake URI `{uri}` escapes working directory"
            ))));
        }
    }
    Ok(Some(canon_target))
}
