//! Hierarchical discovery of `malm.toml` and `malm.lock` files.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use malm_core::config::{CONFIG_FILENAME, ConfigFile, LOCKFILE_FILENAME, ResolvedConfig};
use malm_core::lockfile::Lockfile;
use tracing::warn;

use crate::EngineError;
use crate::paths::MalmPaths;

/// Maximum accepted size for a config or lockfile (protects the shell hot path).
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Raw unparsed config + lockfile bytes collected during fast-path discovery.
#[derive(Debug, Clone)]
pub struct RawLayer {
    /// Whether this layer is the user's global `~/.config/malm/config.toml`.
    pub is_global: bool,
    /// Path to `malm.toml` (or global `config.toml`).
    pub config_path: PathBuf,
    /// Raw bytes of the config file.
    pub config_bytes: Vec<u8>,
    /// Expected path to the paired `malm.lock`.
    pub lock_path: PathBuf,
    /// Raw bytes of `malm.lock` if it exists.
    pub lock_bytes: Option<Vec<u8>>,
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
    /// Parses all discovered TOML configs and lockfiles into a [`DiscoveredEnv`].
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if any file is invalid UTF-8 or malformed TOML.
    pub fn parse(self) -> Result<DiscoveredEnv, EngineError> {
        let mut parsed_layers = Vec::with_capacity(self.layers.len());
        for raw in self.layers {
            let config_str = std::str::from_utf8(&raw.config_bytes).map_err(|source| {
                EngineError::InvalidUtf8 {
                    path: raw.config_path.clone(),
                    source,
                }
            })?;
            let config = ConfigFile::from_toml_str(config_str)?;

            let lockfile = match raw.lock_bytes {
                Some(ref bytes) => {
                    let lock_str =
                        std::str::from_utf8(bytes).map_err(|source| EngineError::InvalidUtf8 {
                            path: raw.lock_path.clone(),
                            source,
                        })?;
                    Some(Lockfile::from_toml_str(lock_str)?)
                }
                None => None,
            };

            parsed_layers.push(DiscoveredLayer {
                is_global: raw.is_global,
                config_path: raw.config_path,
                config_bytes: raw.config_bytes,
                config,
                lock_path: raw.lock_path,
                lock_bytes: raw.lock_bytes,
                lockfile,
            });
        }

        let global_cfg = parsed_layers
            .iter()
            .find(|l| l.is_global)
            .map(|l| &l.config);
        let project_cfgs: Vec<ConfigFile> = parsed_layers
            .iter()
            .filter(|l| !l.is_global)
            .map(|l| l.config.clone())
            .collect();
        let resolved = ResolvedConfig::merge(global_cfg, &project_cfgs)?;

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
    /// Whether this layer is the user's global `~/.config/malm/config.toml`.
    pub is_global: bool,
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
        self.env_key = hash_parsed_layers(&self.layers);
    }
}

/// Finds the nearest trusted `malm.toml` in `cwd` or any ancestor directory.
pub fn find_nearest_config(cwd: &Path) -> Option<PathBuf> {
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        if is_trusted_dir(dir) {
            let candidate = dir.join(CONFIG_FILENAME);
            if candidate.is_file() && is_trusted_file(&candidate) {
                return Some(candidate);
            }
        }
        cursor = dir.parent();
    }
    None
}

/// Discovers global and ancestor `malm.toml` files without parsing TOML (for the `hook-env` fast path).
///
/// Skips configs in world-writable directories (such as `/tmp/malm.toml`) or owned by another user.
///
/// # Errors
///
/// Returns [`EngineError`] if an existing trusted file cannot be read.
pub fn discover_raw(paths: &MalmPaths, cwd: &Path) -> Result<RawDiscovered, EngineError> {
    let mut raw_layers = Vec::new();

    // 1. Global config (lowest precedence).
    let global_cfg = paths.global_config_file();
    if let Some(config_bytes) = read_if_exists(&global_cfg)? {
        let lock_path = paths.global_lock_file();
        let lock_bytes = read_if_exists(&lock_path)?;
        raw_layers.push(RawLayer {
            is_global: true,
            config_path: global_cfg,
            config_bytes,
            lock_path,
            lock_bytes,
        });
    }

    // 2. Walk up from `cwd` to filesystem root, then reverse so root -> cwd order.
    let mut ancestors = Vec::new();
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        if !is_trusted_dir(dir) {
            cursor = dir.parent();
            continue;
        }
        let candidate = dir.join(CONFIG_FILENAME);
        if is_trusted_file(&candidate)
            && let Some(config_bytes) = read_if_exists(&candidate)?
        {
            let lock_path = dir.join(LOCKFILE_FILENAME);
            let lock_bytes = if is_trusted_file(&lock_path) {
                read_if_exists(&lock_path)?
            } else {
                None
            };
            ancestors.push(RawLayer {
                is_global: false,
                config_path: candidate,
                config_bytes,
                lock_path,
                lock_bytes,
            });
        }
        cursor = dir.parent();
    }
    ancestors.reverse();
    raw_layers.extend(ancestors);

    let env_key = hash_raw_layers(&raw_layers);
    Ok(RawDiscovered {
        layers: raw_layers,
        env_key,
    })
}

/// Discovers only the global config layer (used by `malm use -g`).
///
/// # Errors
///
/// Returns [`EngineError`] if the global config or lockfile cannot be read or parsed.
pub fn discover_global(paths: &MalmPaths) -> Result<DiscoveredEnv, EngineError> {
    let mut raw_layers = Vec::new();
    let global_cfg = paths.global_config_file();
    if let Some(config_bytes) = read_if_exists(&global_cfg)? {
        let lock_path = paths.global_lock_file();
        let lock_bytes = read_if_exists(&lock_path)?;
        raw_layers.push(RawLayer {
            is_global: true,
            config_path: global_cfg,
            config_bytes,
            lock_path,
            lock_bytes,
        });
    }
    let env_key = hash_raw_layers(&raw_layers);
    RawDiscovered {
        layers: raw_layers,
        env_key,
    }
    .parse()
}

/// Discovers and parses global and ancestor `malm.toml` files starting from `cwd`.
///
/// # Errors
///
/// Returns [`EngineError`] if a discovered config or lockfile cannot be read or parsed.
pub fn discover(paths: &MalmPaths, cwd: &Path) -> Result<DiscoveredEnv, EngineError> {
    discover_raw(paths, cwd)?.parse()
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
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if is_writable_by_others(&meta) {
        warn!(path = %path.display(), "ignoring config file that other users can write to");
        return false;
    }
    if let Some(my_uid) = current_uid()
        && meta.uid() != my_uid
    {
        warn!(path = %path.display(), "ignoring malm.toml owned by another user");
        return false;
    }
    true
}

#[cfg(not(unix))]
fn is_trusted_file(_path: &Path) -> bool {
    true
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
fn current_gid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    fs::metadata("/proc/self")
        .ok()
        .or_else(|| dirs::home_dir().and_then(|home| fs::metadata(home).ok()))
        .map(|meta| meta.gid())
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    if let Ok(meta) = fs::metadata("/proc/self") {
        return Some(meta.uid());
    }
    dirs::home_dir()
        .and_then(|h| fs::metadata(h).ok())
        .map(|m| m.uid())
}

fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>, EngineError> {
    match fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_CONFIG_BYTES => {
            return Err(EngineError::ConfigTooLarge {
                path: path.to_path_buf(),
                size: meta.len(),
            });
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(EngineError::IoPath {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    match fs::read(path) {
        Ok(bytes) if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_CONFIG_BYTES => {
            Err(EngineError::ConfigTooLarge {
                path: path.to_path_buf(),
                size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            })
        }
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(EngineError::IoPath {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn hash_raw_layers(layers: &[RawLayer]) -> String {
    let mut hasher = blake3::Hasher::new();
    feed_host_header(&mut hasher);
    for layer in layers {
        feed_file(&mut hasher, &layer.config_path, &layer.config_bytes);
        if let Some(ref lock_bytes) = layer.lock_bytes {
            feed_file(&mut hasher, &layer.lock_path, lock_bytes);
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn hash_parsed_layers(layers: &[DiscoveredLayer]) -> String {
    let mut hasher = blake3::Hasher::new();
    feed_host_header(&mut hasher);
    for layer in layers {
        feed_file(&mut hasher, &layer.config_path, &layer.config_bytes);
        if let Some(ref lock_bytes) = layer.lock_bytes {
            feed_file(&mut hasher, &layer.lock_path, lock_bytes);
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
