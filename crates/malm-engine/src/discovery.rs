//! Hierarchical discovery of `malm.toml` and `malm.lock` files.

use std::fs;
use std::path::{Path, PathBuf};

use malm_core::config::{CONFIG_FILENAME, ConfigFile, LOCKFILE_FILENAME, ResolvedConfig};
use malm_core::hash::compute_env_key;
use malm_core::lockfile::Lockfile;

use crate::EngineError;
use crate::paths::MalmPaths;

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
        self.env_key = hash_layers(&self.layers);
    }
}

/// Discovers global and ancestor `malm.toml` files starting from `cwd`.
///
/// # Errors
///
/// Returns [`EngineError`] if a discovered config or lockfile cannot be read or parsed.
pub fn discover(paths: &MalmPaths, cwd: &Path) -> Result<DiscoveredEnv, EngineError> {
    let mut config_files: Vec<(PathBuf, PathBuf)> = Vec::new();

    // 1. Global config (lowest precedence).
    let global_cfg = paths.global_config_file();
    if global_cfg.is_file() {
        config_files.push((global_cfg, paths.global_lock_file()));
    }

    // 2. Walk up from `cwd` to filesystem root, then reverse so root -> cwd order.
    let mut ancestors = Vec::new();
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        let candidate = dir.join(CONFIG_FILENAME);
        if candidate.is_file() {
            ancestors.push((candidate, dir.join(LOCKFILE_FILENAME)));
        }
        cursor = dir.parent();
    }
    ancestors.reverse();
    config_files.extend(ancestors);

    let mut layers = Vec::with_capacity(config_files.len());
    for (config_path, lock_path) in config_files {
        let config_bytes = fs::read(&config_path)?;
        let config_str =
            std::str::from_utf8(&config_bytes).map_err(|source| EngineError::InvalidUtf8 {
                path: config_path.clone(),
                source,
            })?;
        let config = ConfigFile::from_toml_str(config_str)?;

        let (lock_bytes, lockfile) = if lock_path.is_file() {
            let bytes = fs::read(&lock_path)?;
            let lock_str =
                std::str::from_utf8(&bytes).map_err(|source| EngineError::InvalidUtf8 {
                    path: lock_path.clone(),
                    source,
                })?;
            let parsed = Lockfile::from_toml_str(lock_str)?;
            (Some(bytes), Some(parsed))
        } else {
            (None, None)
        };

        layers.push(DiscoveredLayer {
            config_path,
            config_bytes,
            config,
            lock_path,
            lock_bytes,
            lockfile,
        });
    }

    let configs: Vec<ConfigFile> = layers.iter().map(|l| l.config.clone()).collect();
    let resolved = ResolvedConfig::merge(&configs)?;
    let env_key = hash_layers(&layers);

    Ok(DiscoveredEnv {
        layers,
        resolved,
        env_key,
    })
}

fn hash_layers(layers: &[DiscoveredLayer]) -> String {
    let mut owned_labels: Vec<(String, &[u8])> = Vec::with_capacity(layers.len() * 2);
    for layer in layers {
        owned_labels.push((
            layer.config_path.display().to_string(),
            layer.config_bytes.as_slice(),
        ));
        if let Some(ref lock_bytes) = layer.lock_bytes {
            owned_labels.push((layer.lock_path.display().to_string(), lock_bytes.as_slice()));
        }
    }
    let refs: Vec<(&str, &[u8])> = owned_labels
        .iter()
        .map(|(label, bytes)| (label.as_str(), *bytes))
        .collect();
    compute_env_key(&refs)
}
