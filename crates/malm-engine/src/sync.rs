//! Lockfile syncing, package resolution, backend realization, and atomic layer writes.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use malm_backend::{BackendRegistry, FlakeDevShellRequest, RealizeRequest, ResolveContext};
use malm_core::cache::{CargoTargetMode, ResolvedCacheConfig};
use malm_core::config::{ConfigError, ResolvedFlakeConfig, ResolvedToolSpec};
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, Lockfile, PackageKind};

use crate::Engine;
use crate::cache::{self, CACHE_SCHEMA_VERSION, CachedEnv, EnvSource, watch_file_digest};
use crate::discovery::{DiscoveredEnv, DiscoveredLayer, RawDiscovered};
use crate::error::EngineError;
use crate::fs::{parent_bucket_name, write_file};
use crate::types::{InstallSummary, ShellHookMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncMode {
    LockMissing,
    ForceUpdate,
}

/// Distinguishes explicit CLI invocations (`malm install`, etc.) from automatic `cd` builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildOrigin {
    Explicit,
    AutoBuild,
}

/// Whether [`Engine::commit`] also rewrites the config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigWrite<'a> {
    Keep,
    Replace(&'a Path),
}

impl Engine {
    /// Resolves, builds, and caches `discovered`, then writes the files that changed.
    ///
    /// Nothing in the project changes unless the build succeeds.
    #[expect(
        clippy::too_many_lines,
        reason = "coordinates lockfile sync, flake devShell base, backend realization, and atomic writes"
    )]
    pub(crate) fn commit(
        &self,
        mut discovered: DiscoveredEnv,
        mode: SyncMode,
        update_filter: &[String],
        config_write: ConfigWrite<'_>,
        build_origin: BuildOrigin,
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
        let flake_dir = discovered
            .layers
            .iter()
            .rev()
            .find(|layer| !layer.config.flake.is_empty())
            .and_then(|layer| layer.config_path.parent())
            .or(project_dir);
        let shell_hook = if discovered.resolved.flake.as_ref().is_some_and(|flake| {
            flake.shell_hook
                && (build_origin == BuildOrigin::Explicit || discovered.resolved.allow_shell_hook)
        }) {
            ShellHookMode::Capture
        } else {
            ShellHookMode::Skip
        };
        let watch_digests = collect_watch_digests(discovered.resolved.flake.as_ref(), flake_dir);
        let cache_env = self.resolve_cache_env(&discovered.resolved.cache, project_dir);
        let (patch, gc_roots) = self.realize_locked(
            &discovered.env_key,
            discovered.resolved.flake.as_ref(),
            flake_dir,
            shell_hook,
            &active_packages,
            &cache_env,
            &discovered.resolved.env,
            project_dir,
            &package_dirs,
        )?;

        let patch_hash = CachedEnv::compute_patch_hash(&discovered.env_key, &patch);
        let cached = CachedEnv {
            version: CACHE_SCHEMA_VERSION,
            env_key: discovered.env_key.clone(),
            patch_hash,
            source: EnvSource::Project {
                config_paths: discovered
                    .layers
                    .iter()
                    .map(|layer| layer.config_path.clone())
                    .collect(),
            },
            patch,
            gc_roots,
            watch_digests,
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

    #[expect(
        clippy::too_many_arguments,
        reason = "combines optional flake devShell base with backend packages, cache env, and project env"
    )]
    pub(crate) fn realize_locked(
        &self,
        env_key: &str,
        flake: Option<&ResolvedFlakeConfig>,
        flake_dir: Option<&Path>,
        shell_hook: ShellHookMode,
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

        if let Some(flake_cfg) = flake {
            let realized =
                self.registry()
                    .get("nix")?
                    .realize_flake_dev_shell(&FlakeDevShellRequest {
                        env_key,
                        dev_shell: &flake_cfg.dev_shell,
                        cache_dir: &self.paths.cache_dir,
                        project_dir: flake_dir,
                        run_shell_hook: shell_hook == ShellHookMode::Capture,
                    })?;
            merged_patch.merge(realized.patch);
            all_gc_roots.extend(realized.gc_roots);
        }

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
            merge_backend_patch(&mut merged_patch, realized.patch);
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

/// Merges a backend's realized patch onto `base`, combining space-separated Nix compiler/linker
/// flag variables (`NIX_CFLAGS_COMPILE`, `NIX_LDFLAGS`) additively instead of clobbering a
/// flake `devShell`'s flags.
fn merge_backend_patch(base: &mut EnvPatch, mut other: EnvPatch) {
    for key in ["NIX_CFLAGS_COMPILE", "NIX_LDFLAGS"] {
        if let (Some(base_val), Some(other_val)) = (base.env_set.get(key), other.env_set.get(key)) {
            let combined = format!("{base_val} {other_val}");
            other.env_set.insert(key.to_owned(), combined);
        }
    }
    base.merge(other);
}

fn collect_watch_digests(
    flake: Option<&ResolvedFlakeConfig>,
    flake_dir: Option<&Path>,
) -> Vec<(PathBuf, String)> {
    let (Some(flake_cfg), Some(dir)) = (flake, flake_dir) else {
        return Vec::new();
    };
    let canon_dir = fs::canonicalize(dir).ok();
    flake_cfg
        .watch
        .iter()
        .map(|rel| {
            let full = dir.join(rel);
            let contained = match (&canon_dir, fs::canonicalize(&full)) {
                (Some(base), Ok(target)) => target.starts_with(base),
                (_, Err(_)) => true,
                (None, Ok(_)) => false,
            };
            let digest = if contained {
                watch_file_digest(&full)
            } else {
                "invalid".to_owned()
            };
            (full, digest)
        })
        .collect()
}

pub(crate) fn is_locked_reusable(locked: &LockedPackage, spec: &ResolvedToolSpec) -> bool {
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
pub(crate) fn write_layer(
    layer: &DiscoveredLayer,
    config_write: ConfigWrite<'_>,
) -> Result<(), EngineError> {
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
pub(crate) fn set_layer_lock(
    layer: &mut DiscoveredLayer,
    lock: Lockfile,
) -> Result<(), EngineError> {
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
pub(crate) fn edit_layer_at(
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
