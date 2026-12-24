//! Pluggable backend traits, registry, and shared supply-chain verification helpers for `malm`.

#![forbid(unsafe_code)]

pub mod artifact;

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
    /// Optional explicit Nix flake reference (e.g. `"nixpkgs#nixfmt"`, `".#dev-rust"`).
    pub flake_ref: Option<&'a str>,
    /// Directory containing the config file that declared this package (for relative flake refs).
    pub config_dir: Option<&'a Path>,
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
    /// Optional fallback project directory (used to resolve portable relative local flake refs).
    pub project_dir: Option<&'a Path>,
    /// Per-package declaring config directory (so inherited parent relative flakes resolve against
    /// their declaring `malm.toml`'s directory).
    pub package_dirs: BTreeMap<(PackageKind, String), PathBuf>,
}

/// Request passed to [`Backend::realize_flake_dev_shell`] to realize a Nix flake `devShell`.
#[derive(Debug)]
pub struct FlakeDevShellRequest<'a> {
    /// Deterministic `blake3` environment key.
    pub env_key: &'a str,
    /// Flake devShell reference (e.g. `".#default"`, `"."`, `"github:org/repo#dev"`).
    pub dev_shell: &'a str,
    /// Root cache directory (e.g. `~/.cache/malm`).
    pub cache_dir: &'a Path,
    /// Directory containing the config file (or cwd) for resolving relative flake refs.
    pub project_dir: Option<&'a Path>,
    /// Whether to evaluate `shellHook` once at build time and capture its exported env diff.
    pub run_shell_hook: bool,
}

/// Result of realizing a backend's packages into the local machine.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealizedEnv {
    /// Environment mutations to apply when activating this environment.
    pub patch: EnvPatch,
    /// Local paths (such as Nix GC root symlinks) checked by `hook-env` to verify cache validity.
    pub gc_roots: Vec<PathBuf>,
}

/// Severity of a validation diagnostic returned by a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    /// Hard incompatibility or broken integrity check that prevents realization.
    Error,
    /// Non-fatal advisory (e.g., TOFU checksum or optional host helper missing).
    Warning,
}

/// Validation diagnostic reported by a backend during `malm validate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendDiagnostic {
    /// Error or warning severity.
    pub severity: DiagnosticSeverity,
    /// Short machine-readable diagnostic code (e.g. `"missing_checksum"`, `"unsupported_kind"`).
    pub code: String,
    /// Human-readable explanation and suggested fix.
    pub message: String,
}

impl BackendDiagnostic {
    /// Constructs an error diagnostic.
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: DiagnosticSeverity::Error,
            code: code.into(),
            message: message.into(),
        }
    }

    /// Constructs a warning diagnostic.
    pub fn warning(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: DiagnosticSeverity::Warning,
            code: code.into(),
            message: message.into(),
        }
    }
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

    /// Realizes a Nix flake `devShell` (e.g. `.#default`) locally and returns its [`RealizedEnv`].
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if this backend does not support flake devShells or realization
    /// fails.
    fn realize_flake_dev_shell(
        &self,
        _req: &FlakeDevShellRequest<'_>,
    ) -> Result<RealizedEnv, BackendError> {
        Err(BackendError::Realize(format!(
            "backend `{}` does not support flake devShells",
            self.name()
        )))
    }

    /// Returns whether this backend supports the given package kind (`Tool` or `Library`).
    fn supports_kind(&self, _kind: PackageKind) -> bool {
        true
    }

    /// Checks whether the current host can realize packages from this backend.
    fn check_host(&self) -> Vec<BackendDiagnostic> {
        Vec::new()
    }

    /// Validates a locked package entry's backend metadata (e.g., required checksums/URLs).
    fn validate_locked(&self, _pkg: &LockedPackage) -> Vec<BackendDiagnostic> {
        Vec::new()
    }

    /// Returns `true` if `pkg` already contains locked metadata for the current host platform.
    ///
    /// When `false`, `malm install` re-invokes [`Backend::resolve`] so the backend can resolve
    /// and merge the current host's platform entry into the existing lock without clobbering
    /// other platforms.
    fn has_host_platform(&self, _pkg: &LockedPackage) -> bool {
        true
    }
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
