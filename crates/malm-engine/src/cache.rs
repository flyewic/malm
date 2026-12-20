//! Precomputed environment cache and garbage collection.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use malm_core::env::EnvPatch;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

/// Current on-disk cache schema version.
pub const CACHE_SCHEMA_VERSION: u32 = 1;

/// Minimum age before `gc()` removes unreferenced temp files or GC root directories,
/// protecting concurrent in-flight builds.
const GC_GRACE_PERIOD: Duration = Duration::from_secs(60);

/// A cached realized environment stored under `<cache_dir>/envs/<env_key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedEnv {
    /// Cache schema version (mismatch invalidates the entry).
    #[serde(default)]
    pub version: u32,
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

    /// Loads a cached environment if it exists, matches the current schema, and all GC roots resolve.
    pub fn read_valid(&self, env_key: &str) -> Option<CachedEnv> {
        let path = self.entry_path(env_key);
        let bytes = fs::read(path).ok()?;
        let cached: CachedEnv = serde_json::from_slice(&bytes).ok()?;
        if cached.version != CACHE_SCHEMA_VERSION || cached.env_key != env_key {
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

    /// Atomically writes a [`CachedEnv`] to disk using `O_CREAT | O_EXCL` temp files.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if writing or persisting fails.
    pub fn write(&self, cached: &CachedEnv) -> std::io::Result<()> {
        fs::create_dir_all(&self.envs_dir)?;
        let target = self.entry_path(&cached.env_key);
        let bytes = serde_json::to_vec(cached)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut tmp = NamedTempFile::new_in(&self.envs_dir)?;
        tmp.write_all(&bytes)?;
        tmp.persist(&target).map_err(|e| e.error)?;
        Ok(())
    }

    /// Removes broken env cache entries, aged `.tmp` files, and orphaned GC root directories.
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
                let ext = path.extension().and_then(|e| e.to_str());
                if ext == Some("tmp") {
                    if is_older_than(&path, GC_GRACE_PERIOD) && fs::remove_file(&path).is_ok() {
                        report.removed_envs += 1;
                    }
                    continue;
                }
                if ext != Some("json") {
                    continue;
                }
                let expected_key = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if is_entry_valid(&path, expected_key) {
                    live_keys.insert(expected_key.to_owned());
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
                if !keep && is_older_than(&path, GC_GRACE_PERIOD) && remove_path(&path).is_ok() {
                    report.removed_gcroots += 1;
                }
            }
        }

        Ok(report)
    }
}

fn is_older_than(path: &Path, grace: Duration) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age >= grace)
}

fn is_entry_valid(path: &Path, expected_key: &str) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let Ok(cached) = serde_json::from_slice::<CachedEnv>(&bytes) else {
        return false;
    };
    cached.version == CACHE_SCHEMA_VERSION
        && cached.env_key == expected_key
        && cached
            .gc_roots
            .iter()
            .all(|root| fs::metadata(root).is_ok())
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}
