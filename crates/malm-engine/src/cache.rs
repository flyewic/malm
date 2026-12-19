//! Precomputed environment cache and garbage collection.

use std::fs;
use std::path::{Path, PathBuf};

use malm_core::env::EnvPatch;
use serde::{Deserialize, Serialize};

/// A cached realized environment stored under `<cache_dir>/envs/<env_key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedEnv {
    /// Deterministic `blake3` environment key.
    pub env_key: String,
    /// Complete merged [`EnvPatch`] (all backends + `[env]` vars).
    pub patch: EnvPatch,
    /// GC root symlinks or paths that must still resolve for this cache entry to be valid.
    #[serde(default)]
    pub gc_roots: Vec<PathBuf>,
}

/// Statistics returned by [`EnvCache::gc`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    /// Number of stale or broken environment cache entries removed.
    pub removed_envs: usize,
    /// Number of orphaned GC root directories removed.
    pub removed_gcroots: usize,
}

/// Disk-backed cache for realized environments.
#[derive(Debug, Clone)]
pub struct EnvCache {
    envs_dir: PathBuf,
    gcroots_dir: PathBuf,
}

impl EnvCache {
    /// Creates an [`EnvCache`] rooted at `envs_dir` and `gcroots_dir`.
    pub fn new(envs_dir: PathBuf, gcroots_dir: PathBuf) -> Self {
        Self {
            envs_dir,
            gcroots_dir,
        }
    }

    /// Returns the file path for a given `env_key`.
    pub fn entry_path(&self, env_key: &str) -> PathBuf {
        self.envs_dir.join(format!("{env_key}.json"))
    }

    /// Loads a cached environment if it exists and all recorded GC roots still resolve.
    pub fn read_valid(&self, env_key: &str) -> Option<CachedEnv> {
        let path = self.entry_path(env_key);
        let bytes = fs::read(path).ok()?;
        let cached: CachedEnv = serde_json::from_slice(&bytes).ok()?;
        if cached.env_key != env_key {
            return None;
        }
        for root in &cached.gc_roots {
            // `fs::metadata` follows symlinks, so a dangling GC root returns Err.
            if fs::metadata(root).is_err() {
                return None;
            }
        }
        Some(cached)
    }

    /// Atomically writes a [`CachedEnv`] to disk.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if writing or renaming fails.
    pub fn write(&self, cached: &CachedEnv) -> std::io::Result<()> {
        fs::create_dir_all(&self.envs_dir)?;
        let target = self.entry_path(&cached.env_key);
        let tmp = self.envs_dir.join(format!(".{}.tmp", cached.env_key));
        let bytes = serde_json::to_vec(cached)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, &target)?;
        Ok(())
    }

    /// Removes broken env cache entries and orphaned GC root directories.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if directory traversal fails.
    pub fn gc(&self) -> std::io::Result<GcReport> {
        let mut report = GcReport::default();
        let mut live_keys = std::collections::BTreeSet::new();

        if self.envs_dir.is_dir() {
            for entry in fs::read_dir(&self.envs_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if is_entry_valid(&path) {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        live_keys.insert(stem.to_owned());
                    }
                } else if fs::remove_file(&path).is_ok() {
                    report.removed_envs += 1;
                }
            }
        }

        if self.gcroots_dir.is_dir() {
            for entry in fs::read_dir(&self.gcroots_dir)? {
                let entry = entry?;
                let path = entry.path();
                let keep = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| live_keys.contains(name));
                if !keep && remove_path(&path).is_ok() {
                    report.removed_gcroots += 1;
                }
            }
        }

        Ok(report)
    }
}

fn is_entry_valid(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let Ok(cached) = serde_json::from_slice::<CachedEnv>(&bytes) else {
        return false;
    };
    cached
        .gc_roots
        .iter()
        .all(|root| fs::metadata(root).is_ok())
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}
