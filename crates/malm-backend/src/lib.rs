//! Pluggable backend traits and registry for `malm`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, Lockfile, PackageKind};
use malm_core::version::VersionReq;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned by backend resolution, search, or realization.
#[derive(Debug, Error)]
pub enum BackendError {
    /// Requested backend name is not registered.
    #[error("unknown backend `{0}`")]
    UnknownBackend(String),
    /// Package was not found in the backend index.
    #[error("package `{name}` not found in backend `{backend}`")]
    PackageNotFound {
        /// Backend name.
        backend: String,
        /// Package name.
        name: String,
    },
    /// No release matched the requested version requirement.
    #[error("no version of `{name}` matches `{requested}` (available: {available})")]
    NoMatchingVersion {
        /// Package name.
        name: String,
        /// Requested version string.
        requested: String,
        /// Sample of available versions.
        available: String,
    },
    /// Package is unavailable for the current platform/system.
    #[error("package `{name}@{version}` is not available for system `{system}`")]
    UnsupportedPlatform {
        /// Package name.
        name: String,
        /// Resolved version.
        version: String,
        /// Current system tuple (e.g. `x86_64-linux`).
        system: String,
    },
    /// Network or remote index query failed.
    #[error("index request failed: {0}")]
    Index(String),
    /// Local realization / build subprocess failed.
    #[error("realization failed: {0}")]
    Realize(String),
    /// Local filesystem I/O error.
    #[error("backend I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Summary row returned by `malm search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Package name.
    pub name: String,
    /// Short one-line description.
    pub summary: String,
}

/// Contextual hints passed to [`Backend::resolve`].
#[derive(Debug, Default)]
pub struct ResolveContext<'a> {
    /// Existing lockfile, if any, allowing backends to reuse already-pinned commits/sources.
    pub existing_lock: Option<&'a Lockfile>,
    /// Skip cached index data, because the user explicitly asked for an update.
    pub refresh: bool,
}

/// Request passed to [`Backend::realize`] for a batch of locked packages belonging to one backend.
#[derive(Debug)]
pub struct RealizeRequest<'a> {
    /// Deterministic `blake3` environment key.
    pub env_key: &'a str,
    /// Locked packages owned by this backend.
    pub packages: &'a [LockedPackage],
    /// Root cache directory (e.g. `~/.cache/malm`).
    pub cache_dir: &'a Path,
}

/// Result of realizing a backend's packages into the local machine.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealizedEnv {
    /// Environment mutations to apply when activating this environment.
    pub patch: EnvPatch,
    /// Local paths (such as Nix GC root symlinks) checked by `hook-env` to verify cache validity.
    pub gc_roots: Vec<PathBuf>,
}

/// Pluggable package backend (e.g. Nix, Cargo, GitHub releases).
pub trait Backend: Send + Sync {
    /// Unique lowercase identifier for this backend (e.g. `"nix"`).
    fn name(&self) -> &'static str;

    /// Resolves a `(name, kind, version_req)` into a pinned [`LockedPackage`].
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if the package or matching version cannot be resolved.
    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError>;

    /// Lists available versions for `name` (newest first when possible).
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if the package is not found or the index fails.
    fn list_versions(&self, name: &str) -> Result<Vec<String>, BackendError>;

    /// Searches the backend's package index.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if the index query fails.
    fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError>;

    /// Realizes a batch of locked packages locally and returns the resulting [`RealizedEnv`].
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if building or fetching packages fails.
    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError>;
}

/// Registry mapping backend names to concrete [`Backend`] implementations.
#[derive(Default)]
pub struct BackendRegistry {
    backends: BTreeMap<String, Box<dyn Backend>>,
}

impl fmt::Debug for BackendRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackendRegistry")
            .field("backends", &self.backends.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl BackendRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a backend under its [`Backend::name`].
    pub fn register(&mut self, backend: Box<dyn Backend>) {
        self.backends.insert(backend.name().to_owned(), backend);
    }

    /// Looks up a backend by name.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::UnknownBackend`] if no backend is registered under `name`.
    pub fn get(&self, name: &str) -> Result<&dyn Backend, BackendError> {
        self.backends
            .get(name)
            .map(AsRef::as_ref)
            .ok_or_else(|| BackendError::UnknownBackend(name.to_owned()))
    }

    /// Returns all registered backend names in sorted order.
    pub fn names(&self) -> Vec<&str> {
        self.backends.keys().map(String::as_str).collect()
    }
}
