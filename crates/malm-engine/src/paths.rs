//! XDG path resolution for `malm` config and cache directories.

use std::env;
use std::path::PathBuf;

/// Root directories used by `malm` for global config and local caches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalmPaths {
    /// Directory containing global `config.toml` (e.g. `~/.config/malm`).
    pub config_dir: PathBuf,
    /// Directory containing env caches, index caches, and GC roots (e.g. `~/.cache/malm`).
    pub cache_dir: PathBuf,
}

impl MalmPaths {
    /// Resolves paths from `MALM_CONFIG_DIR` / `MALM_CACHE_DIR` or standard XDG defaults.
    pub fn discover() -> Self {
        let config_dir = non_empty_env_path("MALM_CONFIG_DIR").unwrap_or_else(|| {
            dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from(".config"))
                .join("malm")
        });

        let cache_dir = non_empty_env_path("MALM_CACHE_DIR").unwrap_or_else(|| {
            dirs::cache_dir()
                .unwrap_or_else(|| PathBuf::from(".cache"))
                .join("malm")
        });

        Self {
            config_dir,
            cache_dir,
        }
    }

    /// Path to the global `config.toml` file.
    pub fn global_config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Path to the global `malm.lock` file.
    pub fn global_lock_file(&self) -> PathBuf {
        self.config_dir.join("malm.lock")
    }

    /// Directory storing precomputed environment patch files.
    pub fn envs_dir(&self) -> PathBuf {
        self.cache_dir.join("envs")
    }

    /// Directory storing Nix GC root symlinks.
    pub fn gcroots_dir(&self) -> PathBuf {
        self.cache_dir.join("gcroots")
    }

    /// Directory storing shared cross-repo build caches (e.g. `sccache`, `cargo-target`, `go-build`).
    pub fn shared_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("shared")
    }

    /// Directory storing lock files that serialize concurrent malm processes.
    pub fn locks_dir(&self) -> PathBuf {
        self.cache_dir.join("locks")
    }
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    let val = env::var_os(key)?;
    if val.is_empty() {
        None
    } else {
        Some(PathBuf::from(val))
    }
}
