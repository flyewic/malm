//! Hierarchical discovery of `malm.toml` and `malm.lock` files.

use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::OnceLock;

use log::warn;
use malm_core::config::{
    CONFIG_FILENAME, ConfigFile, FLAKE_FILENAME, FLAKE_LOCK_FILENAME, LOCKFILE_FILENAME,
    ResolvedConfig, SCRIPT_FILENAME,
};
use malm_core::lockfile::{Lockfile, PackageKind};
use malm_script::{HostContext, eval_malm_luau};

use crate::EngineError;
use crate::paths::MalmPaths;

/// Maximum accepted size for a config or lockfile (protects the shell hot path).
const MAX_CONFIG_BYTES: usize = 1024 * 1024;

/// Raw unparsed config + lockfile bytes collected during fast-path discovery.
#[derive(Debug, Clone)]
pub struct RawLayer {
    /// Path to `malm.toml`, `malm.luau`, global `config.toml`, or auto-detected `flake.nix`.
    pub config_path: PathBuf,
    /// Raw bytes of the config file (or synthetic TOML for auto-detected `flake.nix`).
    pub config_bytes: Vec<u8>,
    /// Expected path to the paired `malm.lock`.
    pub lock_path: PathBuf,
    /// Raw bytes of `malm.lock` if it exists.
    pub lock_bytes: Option<Vec<u8>>,
    /// Sibling files (e.g. `flake.nix`, `flake.lock`) hashed into `env_key` for cache invalidation.
    pub extra_files: Vec<(PathBuf, Vec<u8>)>,
    /// Whether this is the user's global config.
    pub is_global: bool,
    /// Whether this layer was synthesized from a bare `flake.nix` via global `auto_flake = true`.
    pub is_auto_flake: bool,
}

/// Fast-path discovery result that hashes raw bytes without parsing TOML.
#[derive(Debug, Clone)]
pub struct RawDiscovered {
    /// Ordered raw layers from lowest precedence (global) to highest (closest project).
    pub layers: Vec<RawLayer>,
    /// Deterministic `blake3` key covering all active config and lockfile contents + host target.
    pub env_key: String,
}

impl RawDiscovered {
    /// Wraps `layers` and computes their key.
    pub fn new(layers: Vec<RawLayer>) -> Self {
        let env_key = hash_layers(layers.iter().map(|l| {
            (
                &l.config_path,
                &l.config_bytes,
                &l.lock_path,
                &l.lock_bytes,
                &l.extra_files,
            )
        }));
        Self { layers, env_key }
    }

    /// Parses all discovered TOML configs and lockfiles into a [`DiscoveredEnv`].
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if any file is invalid UTF-8 or malformed TOML.
    pub fn parse(self) -> Result<DiscoveredEnv, EngineError> {
        let mut parsed_layers = Vec::with_capacity(self.layers.len());
        let mut resolved = ResolvedConfig::default();

        for raw in self.layers {
            let config_str = std::str::from_utf8(&raw.config_bytes).map_err(|source| {
                EngineError::InvalidUtf8 {
                    path: raw.config_path.clone(),
                    source,
                }
            })?;
            let is_luau = raw
                .config_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == SCRIPT_FILENAME);
            let config = if is_luau {
                let filename = raw.config_path.display().to_string();
                eval_malm_luau(config_str, &filename, &HostContext::default()).map_err(
                    |source| EngineError::ScriptIn {
                        path: raw.config_path.clone(),
                        source,
                    },
                )?
            } else {
                ConfigFile::from_toml_str(config_str).map_err(|source| EngineError::ConfigIn {
                    path: raw.config_path.clone(),
                    source,
                })?
            };
            let apply_res = if raw.is_global {
                resolved.apply_global_layer(&config)
            } else {
                resolved.apply_project_layer(&config)
            };
            apply_res.map_err(|source| EngineError::ConfigIn {
                path: raw.config_path.clone(),
                source,
            })?;

            let lockfile = match raw.lock_bytes {
                Some(ref bytes) => {
                    let lock_str =
                        std::str::from_utf8(bytes).map_err(|source| EngineError::InvalidUtf8 {
                            path: raw.lock_path.clone(),
                            source,
                        })?;
                    Some(Lockfile::from_toml_str(lock_str).map_err(|source| {
                        EngineError::LockfileIn {
                            path: raw.lock_path.clone(),
                            source,
                        }
                    })?)
                }
                None => None,
            };

            parsed_layers.push(DiscoveredLayer {
                config_path: raw.config_path,
                config_bytes: raw.config_bytes,
                config,
                lock_path: raw.lock_path,
                lock_bytes: raw.lock_bytes,
                lockfile,
                extra_files: raw.extra_files,
                is_global: raw.is_global,
                is_auto_flake: raw.is_auto_flake,
            });
        }

        resolved.validate_default_task().map_err(|source| {
            let path = parsed_layers
                .iter()
                .rev()
                .find(|layer| {
                    layer.config.settings.default_task.as_deref()
                        == resolved.default_task.as_deref()
                })
                .map_or_else(
                    || PathBuf::from(CONFIG_FILENAME),
                    |layer| layer.config_path.clone(),
                );
            EngineError::ConfigIn { path, source }
        })?;

        Ok(DiscoveredEnv {
            layers: parsed_layers,
            resolved,
            env_key: self.env_key,
        })
    }
}

/// A single discovered config file layer and its optional paired lockfile.
#[derive(Debug, Clone)]
pub struct DiscoveredLayer {
    /// Path to `malm.toml` (or global `config.toml`).
    pub config_path: PathBuf,
    /// Raw bytes of the config file (used for fast `blake3` hashing).
    pub config_bytes: Vec<u8>,
    /// Parsed config file.
    pub config: ConfigFile,
    /// Expected path to the paired `malm.lock`.
    pub lock_path: PathBuf,
    /// Raw bytes of `malm.lock` if it exists.
    pub lock_bytes: Option<Vec<u8>>,
    /// Parsed lockfile if it exists.
    pub lockfile: Option<Lockfile>,
    /// Sibling files (e.g. `flake.nix`, `flake.lock`) hashed into `env_key`.
    pub extra_files: Vec<(PathBuf, Vec<u8>)>,
    /// Whether this is the user's global config.
    pub is_global: bool,
    /// Whether this layer was synthesized from a bare `flake.nix` via global `auto_flake = true`.
    pub is_auto_flake: bool,
}

impl DiscoveredLayer {
    /// Returns `true` if this layer itself declares the package, rather than inheriting it.
    pub fn declares(&self, kind: PackageKind, name: &str) -> bool {
        match kind {
            PackageKind::Tool => self.config.tools.contains_key(name),
            PackageKind::Library => self.config.libraries.contains_key(name),
        }
    }
}

/// Complete discovered configuration stack for a working directory.
#[derive(Debug, Clone)]
pub struct DiscoveredEnv {
    /// Ordered layers from lowest precedence (global) to highest (closest project).
    pub layers: Vec<DiscoveredLayer>,
    /// Merged configuration across all layers.
    pub resolved: ResolvedConfig,
    /// Deterministic `blake3` key covering all active config and lockfile contents.
    pub env_key: String,
}

impl DiscoveredEnv {
    /// Returns the closest (highest-precedence) layer, if any.
    pub fn primary_layer(&self) -> Option<&DiscoveredLayer> {
        self.layers.last()
    }

    /// Recomputes `env_key` from the current layer bytes (e.g. after updating a lockfile).
    pub fn recompute_key(&mut self) {
        self.env_key = hash_layers(self.layers.iter().map(|l| {
            (
                &l.config_path,
                &l.config_bytes,
                &l.lock_path,
                &l.lock_bytes,
                &l.extra_files,
            )
        }));
    }
}

/// Finds the nearest trusted `malm.toml` in `cwd` or any ancestor directory.
pub fn find_nearest_config(cwd: &Path) -> Option<PathBuf> {
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        let candidate = dir.join(CONFIG_FILENAME);
        if is_trusted_file(&candidate) && is_trusted_dir(dir) {
            return Some(candidate);
        }
        cursor = dir.parent();
    }
    None
}

/// Finds the nearest trusted `malm.luau` or `malm.toml` in `cwd` or any ancestor directory.
///
/// When a directory contains both files, returns `malm.luau` (the highest-precedence layer).
pub fn find_nearest_project_config(cwd: &Path) -> Option<PathBuf> {
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        if is_trusted_dir(dir) {
            let script = dir.join(SCRIPT_FILENAME);
            if is_trusted_file(&script) {
                return Some(script);
            }
            let toml = dir.join(CONFIG_FILENAME);
            if is_trusted_file(&toml) {
                return Some(toml);
            }
        }
        cursor = dir.parent();
    }
    None
}

/// Discovers global and ancestor `malm.toml` files without parsing TOML.
///
/// Skips configs in world-writable directories (such as `/tmp/malm.toml`) or owned by another user.
///
/// # Errors
///
/// Returns [`EngineError`] if an existing file cannot be read.
pub fn discover_raw(paths: &MalmPaths, cwd: &Path) -> Result<RawDiscovered, EngineError> {
    let global = global_layer(paths)?;
    discover_raw_with_global(global, cwd)
}

/// Synthetic TOML used when global `auto_flake = true` discovers a bare `flake.nix` directory.
const AUTO_FLAKE_CONFIG_TOML: &[u8] = b"[flake]\ndev_shell = \".#default\"\n";

/// Finds the nearest trusted project config (`malm.luau` > `malm.toml`) or bare `flake.nix`
/// (preferring project configs in the same directory or closer to `cwd`).
///
/// Mirrors the precedence of [`discover_raw_with_global`] when `auto_flake = true`.
pub fn find_nearest_project_or_flake(cwd: &Path) -> Option<PathBuf> {
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        if is_trusted_dir(dir) {
            let script = dir.join(SCRIPT_FILENAME);
            if is_trusted_file(&script) {
                return Some(script);
            }
            let toml = dir.join(CONFIG_FILENAME);
            if is_trusted_file(&toml) {
                return Some(toml);
            }
            let flake = dir.join(FLAKE_FILENAME);
            if is_trusted_file(&flake) {
                return Some(flake);
            }
        }
        cursor = dir.parent();
    }
    None
}

fn global_auto_flake_enabled(global: Option<&RawLayer>) -> bool {
    let Some(layer) = global else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&layer.config_bytes) else {
        return false;
    };
    let Ok(cfg) = ConfigFile::from_toml_str(text) else {
        return false;
    };
    cfg.settings.auto_flake.unwrap_or(false)
}

fn read_sibling_flake_files(dir: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>, EngineError> {
    let mut files = Vec::new();
    for name in [FLAKE_FILENAME, FLAKE_LOCK_FILENAME] {
        let path = dir.join(name);
        if let Some(bytes) = read_trusted_in_dir(&path, dir)? {
            files.push((path, bytes));
        }
    }
    Ok(files)
}

pub(crate) fn discover_raw_with_global(
    global: Option<RawLayer>,
    cwd: &Path,
) -> Result<RawDiscovered, EngineError> {
    let auto_flake = global_auto_flake_enabled(global.as_ref());
    let mut layers = Vec::new();
    if let Some(layer) = global {
        layers.push(layer);
    }

    // Walk up from `cwd` to the filesystem root, then reverse so root -> cwd order.
    // Within a single directory, push `malm.luau` before `malm.toml` so after reversing,
    // `malm.toml` applies first and `malm.luau` overlays on top.
    let mut ancestors = Vec::new();
    let mut found_project_config = false;
    let mut found_auto_flake = false;
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        let lock_path = dir.join(LOCKFILE_FILENAME);
        let script_path = dir.join(SCRIPT_FILENAME);
        let toml_path = dir.join(CONFIG_FILENAME);
        let script_bytes = read_trusted_in_dir(&script_path, dir)?;
        let toml_bytes = read_trusted_in_dir(&toml_path, dir)?;

        if script_bytes.is_some() || toml_bytes.is_some() {
            found_project_config = true;
            let lock_bytes = read_trusted_file(&lock_path)?;
            let extra_files = read_sibling_flake_files(dir)?;
            if let Some(config_bytes) = script_bytes {
                ancestors.push(RawLayer {
                    config_path: script_path,
                    config_bytes,
                    lock_path: lock_path.clone(),
                    lock_bytes: lock_bytes.clone(),
                    extra_files: extra_files.clone(),
                    is_global: false,
                    is_auto_flake: false,
                });
            }
            if let Some(config_bytes) = toml_bytes {
                ancestors.push(RawLayer {
                    config_path: toml_path,
                    config_bytes,
                    lock_path,
                    lock_bytes,
                    extra_files,
                    is_global: false,
                    is_auto_flake: false,
                });
            }
        } else if auto_flake && !found_project_config && !found_auto_flake {
            let flake_path = dir.join(FLAKE_FILENAME);
            if let Some(flake_bytes) = read_trusted_in_dir(&flake_path, dir)? {
                found_auto_flake = true;
                let mut extra_files = vec![(flake_path.clone(), flake_bytes)];
                let flake_lock_path = dir.join(FLAKE_LOCK_FILENAME);
                if let Some(lock_bytes) = read_trusted_in_dir(&flake_lock_path, dir)? {
                    extra_files.push((flake_lock_path, lock_bytes));
                }
                ancestors.push(RawLayer {
                    config_path: flake_path,
                    config_bytes: AUTO_FLAKE_CONFIG_TOML.to_vec(),
                    lock_path,
                    lock_bytes: None,
                    extra_files,
                    is_global: false,
                    is_auto_flake: true,
                });
            }
        }
        cursor = dir.parent();
    }
    ancestors.reverse();
    layers.extend(ancestors);
    Ok(RawDiscovered::new(layers))
}

/// Discovers only the global config layer (used by `malm use -g`).
///
/// # Errors
///
/// Returns [`EngineError`] if the global config or lockfile cannot be read.
pub fn discover_global(paths: &MalmPaths) -> Result<RawDiscovered, EngineError> {
    Ok(RawDiscovered::new(
        global_layer(paths)?.into_iter().collect(),
    ))
}

pub(crate) fn global_layer(paths: &MalmPaths) -> Result<Option<RawLayer>, EngineError> {
    let layer = read_layer(paths.global_config_file(), paths.global_lock_file())?;
    Ok(layer.map(|layer| RawLayer {
        is_global: true,
        ..layer
    }))
}

fn read_layer(config_path: PathBuf, lock_path: PathBuf) -> Result<Option<RawLayer>, EngineError> {
    let Some(config_bytes) = read_if_exists(&config_path)? else {
        return Ok(None);
    };
    let lock_bytes = read_if_exists(&lock_path)?;
    Ok(Some(RawLayer {
        config_path,
        config_bytes,
        lock_path,
        lock_bytes,
        extra_files: Vec::new(),
        is_global: false,
        is_auto_flake: false,
    }))
}

/// Verifies `path` is a trusted regular file in a trusted `dir` BEFORE opening it
/// (so a malicious FIFO in `/tmp/malm.toml` cannot block `open`), then reads its bytes.
fn read_trusted_in_dir(path: &Path, dir: &Path) -> Result<Option<Vec<u8>>, EngineError> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(None);
    };
    if !is_trusted_file_meta(path, &meta) || !is_trusted_dir(dir) {
        return Ok(None);
    }
    let Some(file) = open_if_exists(path)? else {
        return Ok(None);
    };
    let Ok(open_meta) = file.metadata() else {
        return Ok(None);
    };
    if !is_trusted_file_meta(path, &open_meta) {
        return Ok(None);
    }
    read_open_limited(path, file, &open_meta).map(Some)
}

/// Verifies `path` is a trusted regular file BEFORE opening it, then reads its bytes.
fn read_trusted_file(path: &Path) -> Result<Option<Vec<u8>>, EngineError> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(None);
    };
    if !is_trusted_file_meta(path, &meta) {
        return Ok(None);
    }
    let Some(file) = open_if_exists(path)? else {
        return Ok(None);
    };
    let Ok(open_meta) = file.metadata() else {
        return Ok(None);
    };
    if !is_trusted_file_meta(path, &open_meta) {
        return Ok(None);
    }
    read_open_limited(path, file, &open_meta).map(Some)
}

#[cfg(unix)]
fn is_trusted_dir(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = fs::metadata(dir) else {
        return false;
    };
    // Reject directories other users can write to (e.g. `/tmp` itself) and directories not owned by
    // the current user so another local user cannot plant a config file.
    if is_writable_by_others(&meta) {
        return false;
    }
    if let Some(my_uid) = current_uid()
        && meta.uid() != my_uid
    {
        return false;
    }
    true
}

#[cfg(not(unix))]
fn is_trusted_dir(_dir: &Path) -> bool {
    true
}

#[cfg(unix)]
fn is_trusted_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    is_trusted_file_meta(path, &meta)
}

#[cfg(not(unix))]
fn is_trusted_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(unix)]
fn is_trusted_file_meta(path: &Path, meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    if !meta.is_file() {
        return false;
    }
    if is_writable_by_others(meta) {
        warn!(
            "ignoring config file that other users can write to: {}",
            path.display()
        );
        return false;
    }
    if let Some(my_uid) = current_uid()
        && meta.uid() != my_uid
    {
        warn!(
            "ignoring malm.toml owned by another user: {}",
            path.display()
        );
        return false;
    }
    true
}

#[cfg(not(unix))]
fn is_trusted_file_meta(_path: &Path, meta: &fs::Metadata) -> bool {
    meta.is_file()
}

/// Group-writable is fine for the user's own group, since a umask of 002 is the default on distros
/// that give every user a private group.
#[cfg(unix)]
fn is_writable_by_others(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let world = (meta.mode() & 0o002) != 0;
    let group = (meta.mode() & 0o020) != 0;
    world || (group && current_gid() != Some(meta.gid()))
}

#[cfg(unix)]
fn process_ids() -> (Option<u32>, Option<u32>) {
    static IDS: OnceLock<(Option<u32>, Option<u32>)> = OnceLock::new();
    *IDS.get_or_init(|| {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::metadata("/proc/self")
            .ok()
            .or_else(|| dirs::home_dir().and_then(|home| fs::metadata(home).ok()));
        match meta {
            Some(m) => (Some(m.uid()), Some(m.gid())),
            None => (None, None),
        }
    })
}

#[cfg(unix)]
fn current_gid() -> Option<u32> {
    process_ids().1
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    process_ids().0
}

fn open_if_exists(path: &Path) -> Result<Option<fs::File>, EngineError> {
    match fs::File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound
                    | ErrorKind::PermissionDenied
                    | ErrorKind::IsADirectory
                    | ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(EngineError::IoPath {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Reads `path`, treating anything that isn't a readable regular file there as absent.
///
/// Stats before opening so a FIFO or device file cannot block discovery.
fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>, EngineError> {
    let meta = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Ok(None),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound
                    | ErrorKind::PermissionDenied
                    | ErrorKind::IsADirectory
                    | ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(source) => {
            return Err(EngineError::IoPath {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let Some(file) = open_if_exists(path)? else {
        return Ok(None);
    };
    read_open_limited(path, file, &meta).map(Some)
}

/// Reads at most one byte past [`MAX_CONFIG_BYTES`], so oversized files are never loaded whole.
fn read_open_limited(
    path: &Path,
    file: fs::File,
    meta: &fs::Metadata,
) -> Result<Vec<u8>, EngineError> {
    let limit = u64::try_from(MAX_CONFIG_BYTES).unwrap_or(u64::MAX);
    if meta.len() > limit {
        return Err(EngineError::ConfigTooLarge {
            path: path.to_path_buf(),
            limit: MAX_CONFIG_BYTES,
        });
    }
    let cap = usize::try_from(meta.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    match file.take(limit.saturating_add(1)).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() > MAX_CONFIG_BYTES => Err(EngineError::ConfigTooLarge {
            path: path.to_path_buf(),
            limit: MAX_CONFIG_BYTES,
        }),
        Ok(_) => Ok(bytes),
        Err(source) => Err(EngineError::IoPath {
            path: path.to_path_buf(),
            source,
        }),
    }
}

type LayerBytes<'a> = (
    &'a PathBuf,
    &'a Vec<u8>,
    &'a PathBuf,
    &'a Option<Vec<u8>>,
    &'a Vec<(PathBuf, Vec<u8>)>,
);

fn hash_layers<'a>(layers: impl Iterator<Item = LayerBytes<'a>>) -> String {
    let mut hasher = blake3::Hasher::new();
    feed_host_header(&mut hasher);
    for (config_path, config_bytes, lock_path, lock_bytes, extra_files) in layers {
        feed_file(&mut hasher, config_path, config_bytes);
        if let Some(bytes) = lock_bytes {
            feed_file(&mut hasher, lock_path, bytes);
        }
        for (extra_path, extra_bytes) in extra_files {
            feed_file(&mut hasher, extra_path, extra_bytes);
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn feed_host_header(hasher: &mut blake3::Hasher) {
    hasher.update(std::env::consts::ARCH.as_bytes());
    hasher.update(b"-");
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update(b"\0");
}

fn feed_file(hasher: &mut blake3::Hasher, path: &Path, bytes: &[u8]) {
    let path_bytes = path.as_os_str().as_encoded_bytes();
    let path_len = u64::try_from(path_bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&path_len.to_le_bytes());
    hasher.update(path_bytes);
    let data_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&data_len.to_le_bytes());
    hasher.update(bytes);
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::find_nearest_config;

    #[test]
    fn trusts_own_group_but_not_world_writable_paths() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("malm.toml");
        fs::write(&config, "").unwrap();
        let set_mode =
            |path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();

        set_mode(tmp.path(), 0o775);
        set_mode(config.as_path(), 0o664);
        assert_eq!(find_nearest_config(tmp.path()), Some(config.clone()));

        set_mode(config.as_path(), 0o666);
        assert_eq!(find_nearest_config(tmp.path()), None);
        set_mode(config.as_path(), 0o664);
        set_mode(tmp.path(), 0o777);
        assert_eq!(find_nearest_config(tmp.path()), None);
    }
}
