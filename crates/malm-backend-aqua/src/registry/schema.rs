//! Aqua registry YAML schema types.

use std::collections::BTreeMap;

use malm_backend::artifact::ChecksumAlgo;
use serde::Deserialize;

/// Top-level `registry.yaml` document.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AquaRegistryFile {
    #[serde(default)]
    pub(crate) packages: Vec<AquaPackage>,
}

/// Alias entry inside an Aqua package definition.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AquaAlias {
    pub(crate) name: String,
}

/// Single package definition inside Aqua's `registry.yaml`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AquaPackage {
    #[serde(rename = "type", default)]
    pub(crate) pkg_type: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) repo_owner: Option<String>,
    #[serde(default)]
    pub(crate) repo_name: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) asset: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) format: Option<String>,
    #[serde(default)]
    pub(crate) version_prefix: Option<String>,
    #[serde(default)]
    pub(crate) version_source: Option<String>,
    #[serde(default)]
    pub(crate) version_constraint: Option<String>,
    #[serde(default)]
    pub(crate) replacements: BTreeMap<String, String>,
    #[serde(default, alias = "format_overrides")]
    pub(crate) overrides: Vec<AquaOverride>,
    #[serde(default)]
    pub(crate) files: Vec<AquaFile>,
    #[serde(default)]
    pub(crate) checksum: Option<AquaChecksum>,
    #[serde(default)]
    pub(crate) aliases: Vec<AquaAlias>,
    #[serde(default)]
    pub(crate) version_overrides: Vec<VersionOverride>,
}

/// Per-platform override entry (`overrides:` in `registry.yaml`).
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct AquaOverride {
    #[serde(default)]
    pub(crate) goos: Option<String>,
    #[serde(default)]
    pub(crate) goarch: Option<String>,
    #[serde(rename = "type", default)]
    pub(crate) pkg_type: Option<String>,
    #[serde(default)]
    pub(crate) asset: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) format: Option<String>,
    #[serde(default)]
    pub(crate) replacements: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) files: Option<Vec<AquaFile>>,
    #[serde(default)]
    pub(crate) checksum: Option<AquaChecksum>,
    #[serde(default)]
    pub(crate) no_asset: Option<bool>,
    #[serde(default)]
    pub(crate) version_prefix: Option<String>,
}

/// Binary file mapping inside an extracted archive.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AquaFile {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) src: Option<String>,
}

/// Upstream checksum file declaration in Aqua.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AquaChecksum {
    #[serde(rename = "type", default)]
    pub(crate) checksum_type: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) asset: Option<String>,
    #[serde(default)]
    pub(crate) algorithm: Option<String>,
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
}

/// Version-specific override in Aqua's `registry.yaml`.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct VersionOverride {
    #[serde(default)]
    pub(crate) version_constraint: Option<String>,
    #[serde(rename = "type", default)]
    pub(crate) pkg_type: Option<String>,
    #[serde(default)]
    pub(crate) no_asset: Option<bool>,
    #[serde(default)]
    pub(crate) asset: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) format: Option<String>,
    #[serde(default)]
    pub(crate) version_prefix: Option<String>,
    #[serde(default)]
    pub(crate) replacements: Option<BTreeMap<String, String>>,
    #[serde(default, alias = "format_overrides")]
    pub(crate) overrides: Option<Vec<AquaOverride>>,
    #[serde(default)]
    pub(crate) files: Option<Vec<AquaFile>>,
    #[serde(default)]
    pub(crate) checksum: Option<AquaChecksum>,
}

impl AquaPackage {
    /// Canonical package name (`name` field or `{repo_owner}/{repo_name}`).
    pub(crate) fn canonical_name(&self) -> String {
        if let Some(name) = &self.name
            && !name.is_empty()
        {
            return name.clone();
        }
        match (&self.repo_owner, &self.repo_name) {
            (Some(owner), Some(repo)) => format!("{owner}/{repo}"),
            (_, Some(repo)) => repo.clone(),
            _ => String::new(),
        }
    }

    /// Short binary/repo name (e.g. `"ripgrep"` for `"BurntSushi/ripgrep"`).
    pub(crate) fn short_name(&self) -> &str {
        if let Some(repo) = &self.repo_name
            && !repo.is_empty()
        {
            return repo.as_str();
        }
        if let Some(name) = &self.name {
            return name.rsplit('/').next().unwrap_or(name.as_str());
        }
        ""
    }
}

/// Resolved asset URL, archive format, optional checksum URL/algo, and binary mappings.
#[derive(Debug, Clone)]
pub(crate) struct RenderedAsset {
    pub(crate) url: String,
    pub(crate) asset_name: String,
    pub(crate) format: String,
    pub(crate) checksum_url: Option<String>,
    pub(crate) checksum_algo: ChecksumAlgo,
    pub(crate) files: Vec<(String, Option<String>)>,
}

/// Cache freshness mode for [`super::load_registry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistryFreshness {
    /// Use cached `registry.yaml` if within TTL.
    UseCache,
    /// Force a fresh HTTPS download of `registry.yaml`.
    Refresh,
}
