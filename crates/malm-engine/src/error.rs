//! Error types returned by [`crate::Engine`] operations.

use std::path::PathBuf;

use malm_backend::BackendError;
use malm_core::config::{CONFIG_FILENAME, ConfigError, SCRIPT_FILENAME};
use malm_core::env::EnvStateError;
use malm_core::lockfile::LockfileError;
use malm_core::task::TaskError;
use malm_script::ScriptError;
use thiserror::Error;

/// Errors returned by [`crate::Engine`] operations.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Config parsing or validation failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Lockfile parsing or serialization failed.
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    /// A specific config file failed to parse or validate.
    #[error("`{}`: {source}", path.display())]
    ConfigIn {
        /// Path to the invalid config.
        path: PathBuf,
        /// Underlying config error.
        #[source]
        source: ConfigError,
    },
    /// A `malm.luau` script failed to typecheck, compile, or execute.
    #[error("`{}`: {source}", path.display())]
    ScriptIn {
        /// Path to the failing `malm.luau`.
        path: PathBuf,
        /// Underlying Luau error.
        #[source]
        source: ScriptError,
    },
    /// Task validation, dependency resolution, or argument binding failed.
    #[error(transparent)]
    Task(#[from] TaskError),
    /// A specific lockfile failed to parse or validate.
    #[error("`{}`: {source}", path.display())]
    LockfileIn {
        /// Path to the invalid lockfile.
        path: PathBuf,
        /// Underlying lockfile error.
        #[source]
        source: LockfileError,
    },
    /// Backend resolution or realization failed.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Shell env state encoding/decoding failed.
    #[error(transparent)]
    EnvState(#[from] EnvStateError),
    /// No `malm.toml` or `malm.luau` found when an explicit project config was required.
    #[error(
        "no `{CONFIG_FILENAME}` or `{SCRIPT_FILENAME}` found in `{}` or parent directories",
        .0.display()
    )]
    NoConfigFound(PathBuf),
    /// Global config file was not found when requested explicitly.
    #[error("global config `{}` does not exist", .0.display())]
    GlobalConfigNotFound(PathBuf),
    /// Requested package name in `malm update` is not declared in config.
    #[error("package `{0}` is not declared in `malm.toml`")]
    UnknownPackage(String),
    /// Requested package is inherited, so its pin lives in another lockfile.
    #[error("package `{name}` is declared in `{}`, run `malm update` there", path.display())]
    InheritedPackage {
        /// Requested package name.
        name: String,
        /// Config that declares it.
        path: PathBuf,
    },
    /// Config or lockfile exceeded the safe size limit.
    #[error("file `{}` is larger than {limit} bytes", path.display())]
    ConfigTooLarge {
        /// Path to the oversized file.
        path: PathBuf,
        /// Largest accepted size in bytes.
        limit: usize,
    },
    /// Config or lockfile contained invalid UTF-8.
    #[error("file `{}` is not valid UTF-8: {source}", path.display())]
    InvalidUtf8 {
        /// Path to the invalid file.
        path: PathBuf,
        /// Underlying UTF-8 error.
        #[source]
        source: std::str::Utf8Error,
    },
    /// Filesystem I/O error with associated path.
    #[error("I/O error on `{}`: {source}", path.display())]
    IoPath {
        /// Path involved in the failed I/O operation.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Generic filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
