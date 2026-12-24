//! Filesystem helpers and advisory file locking for [`crate::Engine`].

use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use log::warn;
use malm_core::config::LOCKFILE_FILENAME;
use tempfile::NamedTempFile;

use crate::Engine;
use crate::cache::create_private_dir;
use crate::error::EngineError;

impl Engine {
    pub(crate) fn open_lock(&self, name: &str) -> Result<File, EngineError> {
        let dir = self.paths.locks_dir();
        let path = dir.join(format!("{name}.lock"));
        create_private_dir(&dir)
            .and_then(|()| {
                File::options()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&path)
            })
            .map_err(|source| EngineError::IoPath { path, source })
    }

    /// Keeps `malm clean` from deleting GC roots of a build that hasn't been cached yet.
    pub(crate) fn lock_gc_shared(&self) -> Result<File, EngineError> {
        let lock = self.open_lock("gc")?;
        ignore_unsupported(lock.lock_shared())?;
        Ok(lock)
    }

    /// Returns the lockfile path paired with `config_path`.
    pub(crate) fn lock_path_for(&self, config_path: &Path) -> PathBuf {
        if config_path == self.paths.global_config_file() {
            self.paths.global_lock_file()
        } else {
            config_path.with_file_name(LOCKFILE_FILENAME)
        }
    }

    /// Serializes processes that read, build, and rewrite the same config and lockfile.
    ///
    /// Hashes the paired lockfile path so `malm.toml` and `malm.luau` in the same directory
    /// coordinate on the exact same lock.
    pub(crate) fn lock_config(&self, config_path: &Path) -> Result<(File, File), EngineError> {
        let lock_path = self.lock_path_for(config_path);
        let id = blake3::hash(lock_path.as_os_str().as_encoded_bytes()).to_hex();
        let lock = self.open_lock(id.as_str())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                warn!("waiting for another malm process in this project");
                ignore_unsupported(lock.lock())?;
            }
            Err(TryLockError::Error(err)) => ignore_unsupported(Err(err))?,
        }
        Ok((lock, self.lock_gc_shared()?))
    }
}

pub(crate) fn parent_bucket_name(parent: &Path) -> String {
    let raw_label = parent
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("root");
    let label: String = raw_label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let hash = blake3::hash(parent.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string();
    let short = hash.get(..8).unwrap_or(hash.as_str());
    let trimmed = label.trim_matches('-');
    if trimmed.is_empty() {
        short.to_owned()
    } else {
        format!("{trimmed}-{short}")
    }
}

/// Some network filesystems can't lock. Running unlocked there beats not running.
pub(crate) fn ignore_unsupported(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(err) if err.kind() == ErrorKind::Unsupported => Ok(()),
        other => other,
    }
}

pub(crate) fn config_parent_dir(target_config: &Path) -> PathBuf {
    match target_config.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

pub(crate) fn write_file(path: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    write_atomic(path, bytes).map_err(|source| EngineError::IoPath {
        path: path.to_path_buf(),
        source,
    })
}

/// Replaces `path` atomically, writing through symlinks and keeping existing permissions.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let target = resolve_symlinks(path)?;
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;
    let mut tmp = new_temp_file(parent)?;
    tmp.write_all(bytes)?;
    if let Ok(meta) = fs::metadata(&target) {
        fs::set_permissions(tmp.path(), meta.permissions())?;
    }
    tmp.persist(&target).map_err(|err| err.error)?;
    Ok(())
}

/// Temp files default to mode 0600, which would stick to new configs and lockfiles.
fn new_temp_file(dir: &Path) -> std::io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    builder.tempfile_in(dir)
}

/// Follows `path` while it is a symlink, including to a file that doesn't exist yet.
fn resolve_symlinks(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    // Same limit Linux uses before reporting a symlink loop.
    for _ in 0..40 {
        match fs::read_link(&current) {
            Ok(next) => current = current.parent().unwrap_or(Path::new("")).join(next),
            Err(_) => return Ok(current),
        }
    }
    Err(std::io::Error::other(format!(
        "too many levels of symlinks at `{}`",
        path.display()
    )))
}
