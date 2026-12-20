//! Configuration schema (`malm.toml` and global `config.toml`) and hierarchical merging.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cache::{CacheConfig, ResolvedCacheConfig, SizeError};
use crate::gc::{DurationError, GcConfig, GcConfigError, ResolvedGcConfig};
use crate::shell::{is_reserved_env_name, is_valid_shell_ident};
use crate::task::{TaskError, TaskSpec};
use crate::version::{VersionError, VersionReq};

/// Default backend name when none is configured.
pub const DEFAULT_BACKEND: &str = "nix";

/// Project config filename discovered when walking parent directories.
pub const CONFIG_FILENAME: &str = "malm.toml";

/// Optional programmable project script filename discovered alongside `malm.toml`.
pub const SCRIPT_FILENAME: &str = "malm.luau";

/// Project lockfile filename paired with `malm.toml` / `malm.luau`.
pub const LOCKFILE_FILENAME: &str = "malm.lock";

/// Errors returned when parsing or validating a config file.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to parse TOML syntax or schema.
    #[error("failed to parse config TOML: {0}")]
    TomlParse(#[from] toml::de::Error),
    /// Failed to serialize config TOML.
    #[error("failed to serialize config TOML: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    /// Invalid version requirement inside `[tools]` or `[libraries]`.
    #[error("invalid version for `{package}`: {source}")]
    InvalidVersion {
        /// Package name in the config file.
        package: String,
        /// Underlying parse error.
        #[source]
        source: VersionError,
    },
    /// Invalid shell variable name inside `[env]`.
    #[error("invalid environment variable name `{0}` in [env]")]
    InvalidEnvKey(String),
    /// Variable name inside `[env]` that a shell or malm reserves.
    #[error("environment variable `{0}` in [env] is reserved by the shell or malm")]
    ReservedEnvKey(String),
    /// Failed to parse a config file for in-place editing.
    #[error("failed to parse config TOML: {0}")]
    TomlEdit(#[from] toml_edit::TomlError),
    /// `[tools]` or `[libraries]` exists but is not a table.
    #[error("`{0}` in the config is not a table")]
    NotATable(&'static str),
    /// Disallowed high-risk environment variable inside `[env]`.
    #[error("environment variable `{0}` is blocked in [env] for security")]
    BlockedEnvKey(String),
    /// Invalid duration string in `[gc]`.
    #[error("invalid [gc] duration: {0}")]
    InvalidGcDuration(#[from] DurationError),
    /// Invalid `[gc]` policy setting.
    #[error(transparent)]
    InvalidGc(#[from] GcConfigError),
    /// Invalid byte size string in `[cache]` or `[gc]`.
    #[error("invalid byte size: {0}")]
    InvalidSize(#[from] SizeError),
    /// Invalid task definition in `[tasks]` or `malm.luau`.
    #[error(transparent)]
    Task(#[from] TaskError),
    /// `[settings].default_task` references a task that is not declared.
    #[error("default task `{0}` is not declared in `[tasks]` or `malm.luau`")]
    UnknownDefaultTask(String),
}

/// Environment variables that cannot be set via `[env]` in `malm.toml` to prevent
/// loader/shell/Nix hijacking on `cd`.
const BLOCKED_ENV_KEYS: &[&str] = &[
    "PATH",
    "LD_PRELOAD",
    "LD_AUDIT",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "PYTHONSTARTUP",
    "NODE_OPTIONS",
    "PERL5OPT",
    "RUBYOPT",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "GIT_EXEC_PATH",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_PROXY_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "LESSOPEN",
    "LESSCLOSE",
    "OPENSSL_CONF",
    "GCONV_PATH",
    "HOSTALIASES",
    "LOCALDOMAIN",
    "RES_OPTIONS",
    "CDPATH",
    "PROMPT_COMMAND",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "FPATH",
    "IFS",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "NIX_CONFIG",
    "NIX_CONF_DIR",
    "NIX_USER_CONF_FILES",
    "__MALM_HASH",
    "__MALM_DIFF",
];

/// Returns `true` if `key` is blocked from being set in `[env]`.
pub fn is_blocked_env_key(key: &str) -> bool {
    BLOCKED_ENV_KEYS.contains(&key)
}

/// Optional settings block in `malm.toml` or `~/.config/malm/config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Default backend used for packages without an explicit backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_backend: Option<String>,
    /// Whether `hook-env` should automatically build uncached environments on `cd`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_build: Option<bool>,
    /// Task run when `malm run` is invoked without a task name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_task: Option<String>,
}

/// A tool or library entry in `malm.toml`.
///
/// Accepts either a short version string (`"20.11"`) or a detailed table
/// (`{ version = "20.11", backend = "nix" }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolSpec {
    /// Shorthand version string using the default backend.
    Simple(String),
    /// Full table with optional per-tool backend override.
    Detailed(DetailedToolSpec),
}

/// Table form of a tool or library entry with strict unknown-field checking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetailedToolSpec {
    /// Version requirement string.
    pub version: String,
    /// Optional backend override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

impl ToolSpec {
    /// Builds a detailed table entry with an explicit backend override.
    pub fn detailed(version: String, backend: Option<String>) -> Self {
        Self::Detailed(DetailedToolSpec { version, backend })
    }

    /// Returns the raw version requirement string.
    pub fn version_str(&self) -> &str {
        match self {
            Self::Simple(v) => v.as_str(),
            Self::Detailed(d) => d.version.as_str(),
        }
    }

    /// Returns the explicit backend override, if any.
    pub fn backend(&self) -> Option<&str> {
        match self {
            Self::Simple(_) => None,
            Self::Detailed(d) => d.backend.as_deref(),
        }
    }
}

/// Raw representation of a single `malm.toml` or global `config.toml` file.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigFile {
    /// Global or project settings.
    #[serde(skip_serializing_if = "is_default_settings")]
    pub settings: Settings,
    /// CLI binaries and toolchains exposed on `PATH`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolSpec>,
    /// Native libraries exposed via `pkg-config`, headers, and linker env vars.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub libraries: BTreeMap<String, ToolSpec>,
    /// Extra environment variables exported when the environment is active.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Named tasks runnable via `malm run <task>`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tasks: BTreeMap<String, TaskSpec>,
    /// Automatic cleanup policy (global `config.toml` only; ignored in project `malm.toml`).
    #[serde(skip_serializing_if = "GcConfig::is_empty")]
    pub gc: GcConfig,
    /// Shared build-cache configuration (global `config.toml` only; ignored in project `malm.toml`).
    #[serde(skip_serializing_if = "CacheConfig::is_empty")]
    pub cache: CacheConfig,
}

fn is_default_settings(settings: &Settings) -> bool {
    settings.default_backend.is_none()
        && settings.auto_build.is_none()
        && settings.default_task.is_none()
}

impl ConfigFile {
    /// Parses a `malm.toml` string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::TomlParse`] if the TOML is invalid or contains unknown fields.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }

    /// Serializes this config to a pretty TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::TomlSerialize`] if serialization fails.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }
}

/// A validated tool or library specification after merging config layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedToolSpec {
    /// Concrete backend name (resolved from explicit override or layer `default_backend`).
    pub backend: String,
    /// Parsed version requirement.
    pub version: VersionReq,
}

/// Merged, validated configuration produced from global + parent + project configs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConfig {
    /// Active default backend.
    pub default_backend: String,
    /// Whether `hook-env` should auto-build uncached environments on `cd`.
    pub auto_build: bool,
    /// Merged CLI tools.
    pub tools: BTreeMap<String, ResolvedToolSpec>,
    /// Merged native libraries.
    pub libraries: BTreeMap<String, ResolvedToolSpec>,
    /// Merged environment variables.
    pub env: BTreeMap<String, String>,
    /// Merged project tasks.
    pub tasks: BTreeMap<String, TaskSpec>,
    /// Default task selected via `[settings].default_task`.
    pub default_task: Option<String>,
    /// Resolved automatic cleanup policy (from global config only).
    pub gc: ResolvedGcConfig,
    /// Resolved shared build-cache configuration (from global config only).
    pub cache: ResolvedCacheConfig,
}

impl Default for ResolvedConfig {
    fn default() -> Self {
        Self {
            default_backend: DEFAULT_BACKEND.to_owned(),
            auto_build: false,
            tools: BTreeMap::new(),
            libraries: BTreeMap::new(),
            env: BTreeMap::new(),
            tasks: BTreeMap::new(),
            default_task: None,
            gc: ResolvedGcConfig::default(),
            cache: ResolvedCacheConfig::default(),
        }
    }
}

impl ResolvedConfig {
    /// Applies the user's global config layer on top of `self` (honoring `auto_build`, `[gc]`, and
    /// `[cache]`).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any version string, env variable name, `[gc]` duration, or size
    /// string is invalid or blocked.
    pub fn apply_global_layer(&mut self, layer: &ConfigFile) -> Result<(), ConfigError> {
        if let Some(auto_build) = layer.settings.auto_build {
            self.auto_build = auto_build;
        }
        self.gc = ResolvedGcConfig::resolve(&layer.gc).map_err(|err| match err {
            GcConfigError::Duration(d) => ConfigError::InvalidGcDuration(d),
            GcConfigError::Size(s) => ConfigError::InvalidSize(s),
            other @ (GcConfigError::InvalidArtifactDir(_) | GcConfigError::EmptyScanDir) => {
                ConfigError::InvalidGc(other)
            }
        })?;
        self.cache = ResolvedCacheConfig::resolve(&layer.cache)?;
        self.apply_project_layer(layer)
    }

    /// Applies a project config layer on top of `self`.
    ///
    /// Security: `auto_build`, `[gc]`, and `[cache]` are ignored so an untrusted project
    /// `malm.toml` cannot force automatic builds, GC, or compiler wrapper redirects on `cd`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any version string or env variable name is invalid or blocked.
    pub fn apply_project_layer(&mut self, layer: &ConfigFile) -> Result<(), ConfigError> {
        if let Some(ref backend) = layer.settings.default_backend {
            self.default_backend.clone_from(backend);
        }
        for (name, spec) in &layer.tools {
            self.tools.insert(
                name.clone(),
                resolve_one(name, spec, &self.default_backend)?,
            );
        }
        for (name, spec) in &layer.libraries {
            self.libraries.insert(
                name.clone(),
                resolve_one(name, spec, &self.default_backend)?,
            );
        }
        for (k, v) in &layer.env {
            if !is_valid_shell_ident(k) {
                return Err(ConfigError::InvalidEnvKey(k.clone()));
            }
            if is_reserved_env_name(k) {
                return Err(ConfigError::ReservedEnvKey(k.clone()));
            }
            if is_blocked_env_key(k) {
                return Err(ConfigError::BlockedEnvKey(k.clone()));
            }
            self.env.insert(k.clone(), v.clone());
        }
        for (name, task) in &layer.tasks {
            task.validate(name)?;
            self.tasks.insert(name.clone(), task.clone());
        }
        if let Some(default_task) = &layer.settings.default_task {
            self.default_task = Some(default_task.clone());
        }
        Ok(())
    }

    /// Verifies that the configured `default_task` exists in the merged task map.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::UnknownDefaultTask`] if `default_task` is empty or undeclared.
    pub fn validate_default_task(&self) -> Result<(), ConfigError> {
        if let Some(name) = &self.default_task
            && (name.is_empty() || !self.tasks.contains_key(name))
        {
            return Err(ConfigError::UnknownDefaultTask(name.clone()));
        }
        Ok(())
    }

    /// Merges an optional global config and project layers (lowest to highest precedence).
    ///
    /// Security: `auto_build` is honored ONLY from `global` so an untrusted project `malm.toml`
    /// cannot force automatic builds or code execution on `cd`.
    /// Each layer's shorthand specs bind to that layer's active `default_backend`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any version string or env variable name is invalid or blocked.
    pub fn merge(
        global: Option<&ConfigFile>,
        project_layers: &[ConfigFile],
    ) -> Result<Self, ConfigError> {
        let mut resolved = Self::default();
        if let Some(g) = global {
            resolved.apply_global_layer(g)?;
        }
        for layer in project_layers {
            resolved.apply_project_layer(layer)?;
        }
        resolved.validate_default_task()?;
        Ok(resolved)
    }

    /// Returns `true` if the resolved config declares no tools, libraries, env vars, or shared
    /// caches.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
            && self.libraries.is_empty()
            && self.env.is_empty()
            && !self.cache.is_enabled()
    }
}

fn resolve_one(
    name: &str,
    spec: &ToolSpec,
    default_backend: &str,
) -> Result<ResolvedToolSpec, ConfigError> {
    let version =
        VersionReq::parse(spec.version_str()).map_err(|source| ConfigError::InvalidVersion {
            package: name.to_owned(),
            source,
        })?;
    let backend = spec.backend().unwrap_or(default_backend).to_owned();
    Ok(ResolvedToolSpec { backend, version })
}

#[cfg(test)]
mod tests {
    use super::{ConfigFile, ResolvedConfig};
    use crate::version::VersionReq;

    #[test]
    fn merges_layers_without_retroactively_rebinding_parent_backends() {
        let global = ConfigFile::from_toml_str(
            r#"
[settings]
default_backend = "nix"
auto_build = false

[tools]
ripgrep = "14.1"
fd = "latest"

[env]
EDITOR = "nvim"
FOO = "global"
"#,
        )
        .unwrap();

        let project = ConfigFile::from_toml_str(
            r#"
[settings]
default_backend = "custom"
auto_build = true

[cache.sccache]
enabled = true

[tools]
ripgrep = "15.2.0"

[libraries]
openssl = "3.6"

[env]
FOO = "project"
"#,
        )
        .unwrap();

        let merged = ResolvedConfig::merge(Some(&global), &[project]).unwrap();
        // Project `auto_build = true` and `[cache]` cannot override global settings.
        assert!(!merged.auto_build);
        assert!(!merged.cache.is_enabled());
        assert_eq!(merged.default_backend, "custom");
        assert_eq!(merged.tools["ripgrep"].backend, "custom");
        assert_eq!(
            merged.tools["ripgrep"].version,
            VersionReq::Exact {
                version: "15.2.0".to_owned()
            }
        );
        // Inherited from global: keeps "nix" instead of being rebound to "custom".
        assert_eq!(merged.tools["fd"].backend, "nix");
        assert_eq!(merged.libraries["openssl"].backend, "custom");
        assert_eq!(merged.env["EDITOR"], "nvim");
        assert_eq!(merged.env["FOO"], "project");
    }

    #[test]
    fn resolves_default_task_and_rejects_unknown() {
        let project = ConfigFile::from_toml_str(
            r#"
[settings]
default_task = "test"

[tasks.test]
run = "echo ok"
"#,
        )
        .unwrap();
        let merged = ResolvedConfig::merge(None, &[project]).unwrap();
        assert_eq!(merged.default_task.as_deref(), Some("test"));

        let only_default = ConfigFile::from_toml_str(
            r#"
[settings]
default_task = "test"

[tasks.test]
run = "echo ok"
"#,
        )
        .unwrap();
        let rendered = only_default.to_toml_string().unwrap();
        assert!(rendered.contains("default_task = \"test\""));
        assert_eq!(ConfigFile::from_toml_str(&rendered).unwrap(), only_default);

        let missing = ConfigFile::from_toml_str("[settings]\ndefault_task = \"nope\"\n").unwrap();
        assert!(matches!(
            ResolvedConfig::merge(None, &[missing]),
            Err(super::ConfigError::UnknownDefaultTask(name)) if name == "nope"
        ));
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_or_blocked_env_keys() {
        assert!(ConfigFile::from_toml_str("[settings]\nautobuild = true\n").is_err());
        let bad_env = ConfigFile::from_toml_str("[env]\n\"FOO;id\" = \"x\"\n").unwrap();
        assert!(ResolvedConfig::merge(None, &[bad_env]).is_err());
        for name in ["path", "UID", "PROMPT_COMMAND", "__MALM_HASH", "LD_PRELOAD"] {
            let blocked = ConfigFile::from_toml_str(&format!("[env]\n{name} = \"x\"\n")).unwrap();
            assert!(ResolvedConfig::merge(None, &[blocked]).is_err(), "{name}");
        }
    }
}
