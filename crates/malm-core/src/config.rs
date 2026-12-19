//! Configuration schema (`malm.toml` and global `config.toml`) and hierarchical merging.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::version::{VersionError, VersionReq};

/// Default backend name when none is configured.
pub const DEFAULT_BACKEND: &str = "nix";

/// Project config filename discovered when walking parent directories.
pub const CONFIG_FILENAME: &str = "malm.toml";

/// Project lockfile filename paired with `malm.toml`.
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
}

/// Optional settings block in `malm.toml` or `~/.config/malm/config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Default backend used for packages without an explicit backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_backend: Option<String>,
    /// Whether `hook-env` should automatically build uncached environments on `cd`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_build: Option<bool>,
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
    Detailed {
        /// Version requirement string.
        version: String,
        /// Optional backend override.
        #[serde(skip_serializing_if = "Option::is_none")]
        backend: Option<String>,
    },
}

impl ToolSpec {
    /// Returns the raw version requirement string.
    pub fn version_str(&self) -> &str {
        match self {
            Self::Simple(v) => v.as_str(),
            Self::Detailed { version, .. } => version.as_str(),
        }
    }

    /// Returns the explicit backend override, if any.
    pub fn backend(&self) -> Option<&str> {
        match self {
            Self::Simple(_) => None,
            Self::Detailed { backend, .. } => backend.as_deref(),
        }
    }
}

/// Raw representation of a single `malm.toml` or global `config.toml` file.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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
}

fn is_default_settings(settings: &Settings) -> bool {
    settings.default_backend.is_none() && settings.auto_build.is_none()
}

impl ConfigFile {
    /// Parses a `malm.toml` string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::TomlParse`] if the TOML is invalid.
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
    /// Concrete backend name (resolved from explicit override or `default_backend`).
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
}

impl ResolvedConfig {
    /// Merges config layers in order from lowest precedence (global) to highest (closest project).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidVersion`] if any version string is malformed.
    pub fn merge(layers: &[ConfigFile]) -> Result<Self, ConfigError> {
        let mut default_backend = DEFAULT_BACKEND.to_owned();
        let mut auto_build = false;
        let mut raw_tools: BTreeMap<String, ToolSpec> = BTreeMap::new();
        let mut raw_libraries: BTreeMap<String, ToolSpec> = BTreeMap::new();
        let mut env: BTreeMap<String, String> = BTreeMap::new();

        for layer in layers {
            if let Some(ref backend) = layer.settings.default_backend {
                default_backend.clone_from(backend);
            }
            if let Some(ab) = layer.settings.auto_build {
                auto_build = ab;
            }
            for (name, spec) in &layer.tools {
                raw_tools.insert(name.clone(), spec.clone());
            }
            for (name, spec) in &layer.libraries {
                raw_libraries.insert(name.clone(), spec.clone());
            }
            for (k, v) in &layer.env {
                env.insert(k.clone(), v.clone());
            }
        }

        let tools = resolve_tool_map(&raw_tools, &default_backend)?;
        let libraries = resolve_tool_map(&raw_libraries, &default_backend)?;

        Ok(Self {
            default_backend,
            auto_build,
            tools,
            libraries,
            env,
        })
    }

    /// Returns `true` if the resolved config declares no tools, libraries, or env vars.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty() && self.libraries.is_empty() && self.env.is_empty()
    }
}

fn resolve_tool_map(
    raw: &BTreeMap<String, ToolSpec>,
    default_backend: &str,
) -> Result<BTreeMap<String, ResolvedToolSpec>, ConfigError> {
    let mut out = BTreeMap::new();
    for (name, spec) in raw {
        let version = VersionReq::parse(spec.version_str()).map_err(|source| {
            ConfigError::InvalidVersion {
                package: name.clone(),
                source,
            }
        })?;
        let backend = spec.backend().unwrap_or(default_backend).to_owned();
        out.insert(name.clone(), ResolvedToolSpec { backend, version });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{ConfigFile, ResolvedConfig};
    use crate::version::VersionReq;

    #[test]
    fn merges_layers_with_closest_winning() {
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
auto_build = true

[tools]
ripgrep = { version = "15.2.0", backend = "custom" }

[libraries]
openssl = "3.6"

[env]
FOO = "project"
"#,
        )
        .unwrap();

        let merged = ResolvedConfig::merge(&[global, project]).unwrap();
        assert!(merged.auto_build);
        assert_eq!(merged.default_backend, "nix");
        assert_eq!(merged.tools["ripgrep"].backend, "custom");
        assert_eq!(
            merged.tools["ripgrep"].version,
            VersionReq::Exact {
                version: "15.2.0".to_owned()
            }
        );
        assert_eq!(merged.tools["fd"].backend, "nix");
        assert_eq!(merged.libraries["openssl"].backend, "nix");
        assert_eq!(merged.env["EDITOR"], "nvim");
        assert_eq!(merged.env["FOO"], "project");
    }
}
