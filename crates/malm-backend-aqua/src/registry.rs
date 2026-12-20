//! Aqua registry YAML schema, local index caching, and Go-template asset rendering.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use malm_backend::BackendError;
use malm_backend::artifact::ChecksumAlgo;
use malm_core::version::ParsedVersion;
use serde::Deserialize;
use tempfile::NamedTempFile;
use ureq::Agent;

/// Upstream single-file Aqua registry index URL.
const AQUA_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/aquaproj/aqua-registry/main/registry.yaml";

/// Default local TTL for the cached Aqua `registry.yaml` (24 hours).
const INDEX_TTL: Duration = Duration::from_hours(24);

/// Maximum registry YAML body size accepted from the network.
const MAX_REGISTRY_BODY_BYTES: u64 = 64 * 1024 * 1024;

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

/// Cache freshness mode for [`load_registry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistryFreshness {
    /// Use cached `registry.yaml` if within TTL.
    UseCache,
    /// Force a fresh HTTPS download of `registry.yaml`.
    Refresh,
}

/// Loads the Aqua registry YAML from local cache or fetches it over HTTPS.
pub(crate) fn load_registry(
    agent: &Agent,
    cache_dir: &Path,
    freshness: RegistryFreshness,
) -> Result<Vec<AquaPackage>, BackendError> {
    let index_path = registry_cache_path(cache_dir);
    let (raw, should_store) = if freshness == RegistryFreshness::UseCache && is_fresh(&index_path) {
        (fs::read_to_string(&index_path)?, false)
    } else {
        (fetch_registry_yaml(agent)?, true)
    };

    let parsed: AquaRegistryFile = serde_yaml_ng::from_str(&raw)
        .map_err(|err| BackendError::Index(format!("failed to parse Aqua registry.yaml: {err}")))?;
    if should_store {
        write_cache_atomically(&index_path, raw.as_bytes())?;
    }
    Ok(parsed.packages)
}

fn write_cache_atomically(index_path: &Path, bytes: &[u8]) -> Result<(), BackendError> {
    let Some(parent) = index_path.parent() else {
        return Err(BackendError::Index(format!(
            "invalid Aqua registry cache path `{}`",
            index_path.display()
        )));
    };
    fs::create_dir_all(parent)?;
    let tmp = NamedTempFile::new_in(parent)?;
    fs::write(tmp.path(), bytes)?;
    tmp.persist(index_path)
        .map_err(|err| BackendError::Io(err.error))?;
    Ok(())
}

fn registry_cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("index").join("aqua").join("registry.yaml")
}

fn is_fresh(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age < INDEX_TTL)
}

fn fetch_registry_yaml(agent: &Agent) -> Result<String, BackendError> {
    let mut resp = agent
        .get(AQUA_REGISTRY_URL)
        .call()
        .map_err(|err| BackendError::Index(format!("failed to fetch Aqua registry: {err}")))?;
    resp.body_mut()
        .with_config()
        .limit(MAX_REGISTRY_BODY_BYTES)
        .read_to_string()
        .map_err(|err| BackendError::Index(format!("failed to read Aqua registry body: {err}")))
}

/// Looks up a package by canonical name (`owner/repo`), alias, or short/binary name.
pub(crate) fn find_package<'a>(
    packages: &'a [AquaPackage],
    query: &str,
) -> Option<&'a AquaPackage> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    // 1. Exact canonical name or alias match (case-insensitive).
    if let Some(pkg) = packages.iter().find(|pkg| {
        pkg.canonical_name().eq_ignore_ascii_case(q)
            || pkg
                .aliases
                .iter()
                .any(|alias| alias.name.eq_ignore_ascii_case(q))
    }) {
        return Some(pkg);
    }
    // 2. Exact file binary name or short repo name match (case-insensitive).
    packages.iter().find(|pkg| {
        pkg.short_name().eq_ignore_ascii_case(q)
            || pkg
                .files
                .iter()
                .any(|file| file.name.eq_ignore_ascii_case(q))
            || pkg.version_overrides.iter().any(|ov| {
                ov.files
                    .as_ref()
                    .is_some_and(|files| files.iter().any(|file| file.name.eq_ignore_ascii_case(q)))
                    || ov.overrides.as_ref().is_some_and(|overrides| {
                        overrides.iter().any(|entry| {
                            entry.files.as_ref().is_some_and(|files| {
                                files.iter().any(|file| file.name.eq_ignore_ascii_case(q))
                            })
                        })
                    })
            })
            || pkg.overrides.iter().any(|entry| {
                entry
                    .files
                    .as_ref()
                    .is_some_and(|files| files.iter().any(|file| file.name.eq_ignore_ascii_case(q)))
            })
    })
}

/// Maps Rust's `std::env::consts::{OS, ARCH}` to Go's `GOOS` / `GOARCH` used by Aqua.
pub(crate) fn current_go_os_arch() -> (&'static str, &'static str) {
    let goos = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let goarch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    (goos, goarch)
}

#[derive(Debug, Clone)]
struct EffectiveSpec {
    pkg_type: String,
    asset_tpl: Option<String>,
    url_tpl: Option<String>,
    format: Option<String>,
    version_prefix: Option<String>,
    replacements: BTreeMap<String, String>,
    overrides: Vec<AquaOverride>,
    files: Vec<AquaFile>,
    checksum: Option<AquaChecksum>,
    no_asset: bool,
}

impl EffectiveSpec {
    fn from_package(pkg: &AquaPackage) -> Self {
        Self {
            pkg_type: pkg.pkg_type.clone(),
            asset_tpl: pkg.asset.clone(),
            url_tpl: pkg.url.clone(),
            format: pkg.format.clone(),
            version_prefix: pkg.version_prefix.clone(),
            replacements: pkg.replacements.clone(),
            overrides: pkg.overrides.clone(),
            files: pkg.files.clone(),
            checksum: pkg.checksum.clone(),
            no_asset: false,
        }
    }

    fn apply_version_override(&mut self, ov: &VersionOverride) {
        if let Some(pkg_type) = &ov.pkg_type {
            self.pkg_type.clone_from(pkg_type);
        }
        if let Some(no_asset) = ov.no_asset {
            self.no_asset = no_asset;
        }
        if let Some(url) = &ov.url {
            self.url_tpl = Some(url.clone());
        }
        if let Some(asset) = &ov.asset {
            self.asset_tpl = Some(asset.clone());
            self.no_asset = false;
        }
        if let Some(format) = &ov.format {
            self.format = Some(format.clone());
        }
        if let Some(prefix) = &ov.version_prefix {
            self.version_prefix = Some(prefix.clone());
        }
        if let Some(replacements) = &ov.replacements {
            self.replacements = replacements.clone();
        }
        if let Some(overrides) = &ov.overrides {
            self.overrides.clone_from(overrides);
        }
        if let Some(files) = &ov.files {
            self.files.clone_from(files);
        }
        if let Some(checksum) = &ov.checksum {
            merge_checksum(&mut self.checksum, checksum);
        }
    }

    fn apply_platform_override(&mut self, ov: &AquaOverride) {
        if let Some(pkg_type) = &ov.pkg_type {
            self.pkg_type.clone_from(pkg_type);
        }
        if let Some(no_asset) = ov.no_asset {
            self.no_asset = no_asset;
        }
        if let Some(url) = &ov.url {
            self.url_tpl = Some(url.clone());
        }
        if let Some(asset) = &ov.asset {
            self.asset_tpl = Some(asset.clone());
            self.no_asset = false;
        }
        if let Some(format) = &ov.format {
            self.format = Some(format.clone());
        }
        if let Some(prefix) = &ov.version_prefix {
            self.version_prefix = Some(prefix.clone());
        }
        if let Some(replacements) = &ov.replacements {
            for (key, value) in replacements {
                self.replacements.insert(key.clone(), value.clone());
            }
        }
        if let Some(files) = &ov.files {
            self.files.clone_from(files);
        }
        if let Some(checksum) = &ov.checksum {
            merge_checksum(&mut self.checksum, checksum);
        }
    }
}

fn merge_checksum(target: &mut Option<AquaChecksum>, patch: &AquaChecksum) {
    match target {
        Some(existing) => {
            if patch.checksum_type.is_some() {
                existing.checksum_type.clone_from(&patch.checksum_type);
            }
            if patch.url.is_some() {
                existing.url.clone_from(&patch.url);
            }
            if patch.asset.is_some() {
                existing.asset.clone_from(&patch.asset);
            }
            if patch.algorithm.is_some() {
                existing.algorithm.clone_from(&patch.algorithm);
            }
            if patch.enabled.is_some() {
                existing.enabled = patch.enabled;
            }
        }
        None => *target = Some(patch.clone()),
    }
}

/// Renders an Aqua package's download URL, format, checksum URL, and files for a release tag.
#[expect(
    clippy::too_many_lines,
    reason = "version/overrides resolution, template variables, checksum, and file mappings belong together"
)]
pub(crate) fn render_asset(
    pkg: &AquaPackage,
    tag: &str,
    goos: &str,
    goarch: &str,
) -> Result<RenderedAsset, BackendError> {
    let base_prefix = pkg.version_prefix.as_deref().unwrap_or("");
    let stripped = tag.strip_prefix(base_prefix).unwrap_or(tag);
    let ctx = ConstraintCtx {
        raw: tag,
        stripped,
        semver: stripped.trim_start_matches('v'),
    };

    let mut spec = EffectiveSpec::from_package(pkg);
    let base_matches = match pkg.version_constraint.as_deref() {
        Some(constraint) => eval_constraint(constraint, &ctx)?,
        None => true,
    };
    if !base_matches {
        let mut matched = false;
        for ov in &pkg.version_overrides {
            let ov_prefix = ov
                .version_prefix
                .as_deref()
                .or(pkg.version_prefix.as_deref())
                .unwrap_or("");
            let ov_stripped = tag.strip_prefix(ov_prefix).unwrap_or(tag);
            let ov_ctx = ConstraintCtx {
                raw: tag,
                stripped: ov_stripped,
                semver: ov_stripped.trim_start_matches('v'),
            };
            let constraint = ov.version_constraint.as_deref().unwrap_or("true");
            if eval_constraint(constraint, &ov_ctx)? {
                spec.apply_version_override(ov);
                matched = true;
                break;
            }
        }
        if !matched {
            return Err(BackendError::Index(format!(
                "no Aqua version override for `{}` matches `{tag}`",
                pkg.canonical_name()
            )));
        }
    }

    let overrides = std::mem::take(&mut spec.overrides);
    for ov in &overrides {
        let goos_matches = ov.goos.as_deref().is_none_or(|value| value == goos);
        let goarch_matches = ov.goarch.as_deref().is_none_or(|value| value == goarch);
        if goos_matches && goarch_matches {
            spec.apply_platform_override(ov);
        }
    }

    if spec.no_asset {
        return Err(BackendError::UnsupportedPlatform {
            name: pkg.canonical_name(),
            version: tag.to_owned(),
            system: format!("{goos}-{goarch}"),
        });
    }

    let effective_prefix = spec.version_prefix.as_deref().unwrap_or("");
    let semver = tag
        .strip_prefix(effective_prefix)
        .unwrap_or(tag)
        .trim_start_matches('v');
    let mut effective_format = spec.format.clone().unwrap_or_else(|| "raw".to_owned());
    let os_val = spec
        .replacements
        .get(goos)
        .map_or(goos, String::as_str)
        .to_owned();
    let arch_val = spec
        .replacements
        .get(goarch)
        .map_or(goarch, String::as_str)
        .to_owned();
    let owner = pkg.repo_owner.as_deref().unwrap_or("");
    let repo = pkg.repo_name.as_deref().unwrap_or("");

    let vars = TemplateVars {
        version: tag,
        semver,
        os: &os_val,
        arch: &arch_val,
        goos,
        goarch,
        format: &effective_format,
        owner,
        repo,
        asset: "",
        asset_without_ext: "",
        file_name: "",
    };

    let (url, asset_name) =
        render_download_url(&spec, &vars, owner, repo, tag, &pkg.canonical_name())?;
    effective_format = infer_format(&effective_format, &asset_name);
    let asset_without_ext = strip_archive_ext(&asset_name, &effective_format);
    let asset_vars = TemplateVars {
        version: tag,
        semver,
        os: &os_val,
        arch: &arch_val,
        goos,
        goarch,
        format: &effective_format,
        owner,
        repo,
        asset: &asset_name,
        asset_without_ext: &asset_without_ext,
        file_name: "",
    };

    let (checksum_url, checksum_algo) = render_checksum_spec(
        spec.checksum.as_ref(),
        &asset_vars,
        owner,
        repo,
        tag,
        &pkg.canonical_name(),
    )?;

    let mut rendered_files = Vec::with_capacity(spec.files.len());
    for file in spec.files {
        let file_vars = TemplateVars {
            file_name: &file.name,
            ..asset_vars
        };
        let src = match file.src {
            Some(template) => Some(render_template(
                &template,
                &file_vars,
                &pkg.canonical_name(),
            )?),
            None => None,
        };
        rendered_files.push((file.name, src));
    }

    Ok(RenderedAsset {
        url,
        asset_name,
        format: effective_format,
        checksum_url,
        checksum_algo,
        files: rendered_files,
    })
}

fn render_download_url(
    spec: &EffectiveSpec,
    vars: &TemplateVars<'_>,
    owner: &str,
    repo: &str,
    tag: &str,
    package_name: &str,
) -> Result<(String, String), BackendError> {
    match spec.pkg_type.as_str() {
        "github_release" => {
            let tpl = spec.asset_tpl.as_deref().ok_or_else(|| {
                BackendError::Realize(format!(
                    "Aqua package `{package_name}` has no asset template for `{tag}`"
                ))
            })?;
            let asset_name = render_template(tpl, vars, package_name)?;
            let url =
                format!("https://github.com/{owner}/{repo}/releases/download/{tag}/{asset_name}");
            Ok((url, asset_name))
        }
        "http" => {
            let tpl = spec.url_tpl.as_deref().ok_or_else(|| {
                BackendError::Realize(format!(
                    "Aqua HTTP package `{package_name}` has no URL template"
                ))
            })?;
            let url = render_template(tpl, vars, package_name)?;
            let asset_name = url
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or(package_name)
                .to_owned();
            Ok((url, asset_name))
        }
        other => Err(BackendError::Realize(format!(
            "unsupported Aqua package type `{other}` for `{package_name}`"
        ))),
    }
}

fn strip_archive_ext(asset_name: &str, effective_format: &str) -> String {
    let lower = asset_name.to_ascii_lowercase();
    if effective_format == "tar.gz" {
        for suffix in [".tar.gz", ".tgz"] {
            if lower.ends_with(suffix)
                && let Some(prefix) = asset_name.get(..asset_name.len() - suffix.len())
            {
                return prefix.to_owned();
            }
        }
    }
    let ext_suffix = format!(".{effective_format}");
    if lower.ends_with(&ext_suffix.to_ascii_lowercase())
        && let Some(prefix) = asset_name.get(..asset_name.len() - ext_suffix.len())
    {
        return prefix.to_owned();
    }
    asset_name.to_owned()
}

fn infer_format(declared: &str, asset_name: &str) -> String {
    if !declared.is_empty() && declared != "raw" {
        return declared.to_owned();
    }
    let lower = asset_name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz")
        || Path::new(asset_name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"))
    {
        "tar.gz".to_owned()
    } else if Path::new(asset_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        "zip".to_owned()
    } else {
        "raw".to_owned()
    }
}

fn render_checksum_spec(
    spec: Option<&AquaChecksum>,
    vars: &TemplateVars<'_>,
    owner: &str,
    repo: &str,
    tag: &str,
    package_name: &str,
) -> Result<(Option<String>, ChecksumAlgo), BackendError> {
    let Some(cs) = spec else {
        return Ok((None, ChecksumAlgo::Sha256));
    };
    if cs.enabled == Some(false) {
        return Ok((None, ChecksumAlgo::Sha256));
    }
    let algo = match cs.algorithm.as_deref() {
        Some("sha512") => ChecksumAlgo::Sha512,
        Some("sha256") | None => ChecksumAlgo::Sha256,
        Some(other) => {
            return Err(BackendError::Index(format!(
                "unsupported Aqua checksum algorithm `{other}` for `{package_name}`"
            )));
        }
    };
    let url = match cs.checksum_type.as_deref() {
        Some("github_release") => {
            let tpl = cs.asset.as_deref().ok_or_else(|| {
                BackendError::Index(format!(
                    "Aqua checksum for `{package_name}` is missing `asset`"
                ))
            })?;
            let name = render_template(tpl, vars, package_name)?;
            Some(format!(
                "https://github.com/{owner}/{repo}/releases/download/{tag}/{name}"
            ))
        }
        Some("http") => {
            let tpl = cs.url.as_deref().ok_or_else(|| {
                BackendError::Index(format!(
                    "Aqua HTTP checksum for `{package_name}` is missing `url`"
                ))
            })?;
            Some(render_template(tpl, vars, package_name)?)
        }
        Some(other) => {
            return Err(BackendError::Index(format!(
                "unsupported Aqua checksum type `{other}` for `{package_name}`"
            )));
        }
        None => {
            return Err(BackendError::Index(format!(
                "Aqua checksum for `{package_name}` is enabled but missing `type`"
            )));
        }
    };
    Ok((url, algo))
}

struct TemplateVars<'a> {
    version: &'a str,
    semver: &'a str,
    os: &'a str,
    arch: &'a str,
    goos: &'a str,
    goarch: &'a str,
    format: &'a str,
    owner: &'a str,
    repo: &'a str,
    asset: &'a str,
    asset_without_ext: &'a str,
    file_name: &'a str,
}

/// Renders the subset of Go `text/template` expressions used across `aquaproj/aqua-registry`.
fn render_template(
    tpl: &str,
    v: &TemplateVars<'_>,
    package_name: &str,
) -> Result<String, BackendError> {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        if let Some(prefix) = rest.get(..start) {
            out.push_str(prefix);
        }
        let after_open = rest.get(start + 2..).unwrap_or("");
        let Some(end) = after_open.find("}}") else {
            return Err(BackendError::Index(format!(
                "unclosed Aqua template expression in `{package_name}`"
            )));
        };
        let expr = after_open.get(..end).unwrap_or("").trim();
        let expanded = eval_template_expr(expr, v).map_err(|message| {
            BackendError::Index(format!(
                "unsupported Aqua template expression `{expr}` in `{package_name}`: {message}"
            ))
        })?;
        out.push_str(&expanded);
        rest = after_open.get(end + 2..).unwrap_or("");
    }
    out.push_str(rest);
    Ok(out)
}

fn eval_template_expr(expr: &str, v: &TemplateVars<'_>) -> Result<String, String> {
    let pipeline_parts = split_pipeline(expr);
    let Some((first, rest)) = pipeline_parts.split_first() else {
        return Err("empty expression".to_owned());
    };
    let mut value = eval_template_function_or_atom(first.trim(), v, None)?;
    for part in rest {
        value = eval_template_function_or_atom(part.trim(), v, Some(&value))?;
    }
    Ok(value)
}

fn split_pipeline(expr: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut quote = false;
    let mut escape = false;
    let mut depth = 0i32;
    let mut idx = 0usize;
    while let Some(slice) = expr.get(idx..) {
        let Some(ch) = slice.chars().next() else {
            break;
        };
        if escape {
            escape = false;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if quote {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                quote = false;
            }
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '"' {
            quote = true;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
        if ch == '|' && depth == 0 {
            if let Some(part) = expr.get(start..idx)
                && !part.trim().is_empty()
            {
                parts.push(part.trim());
            }
            start = idx.saturating_add(1);
        }
        idx = idx.saturating_add(ch.len_utf8());
    }
    if let Some(last) = expr.get(start..)
        && !last.trim().is_empty()
    {
        parts.push(last.trim());
    }
    if parts.is_empty() { vec![expr] } else { parts }
}

fn eval_template_function_or_atom(
    expr: &str,
    v: &TemplateVars<'_>,
    piped: Option<&str>,
) -> Result<String, String> {
    let expr = expr.trim();
    match expr {
        ".Version" => Ok(v.version.to_owned()),
        "trimV .Version" => Ok(v.version.strip_prefix('v').unwrap_or(v.version).to_owned()),
        ".SemVer" => Ok(v.semver.to_owned()),
        "trimV .SemVer" => Ok(v.semver.strip_prefix('v').unwrap_or(v.semver).to_owned()),
        ".OS" => Ok(v.os.to_owned()),
        ".Arch" => Ok(v.arch.to_owned()),
        ".GOOS" => Ok(v.goos.to_owned()),
        ".GOARCH" => Ok(v.goarch.to_owned()),
        ".Format" => Ok(v.format.to_owned()),
        ".RepoOwner" => Ok(v.owner.to_owned()),
        ".RepoName" => Ok(v.repo.to_owned()),
        ".Asset" => Ok(v.asset.to_owned()),
        ".AssetWithoutExt" => Ok(v.asset_without_ext.to_owned()),
        ".FileName" => Ok(v.file_name.to_owned()),
        _ => eval_template_call(expr, v, piped),
    }
}

fn eval_template_call(
    expr: &str,
    v: &TemplateVars<'_>,
    piped: Option<&str>,
) -> Result<String, String> {
    let expr = expr.trim();
    if let Some(inner) = expr.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return eval_template_expr(inner, v);
    }
    let tokens = split_go_args(expr);
    let Some((raw_name, rest)) = tokens.split_first() else {
        return Err("empty function call".to_owned());
    };
    let (name, arg_tokens): (&str, Vec<&str>) = if rest.is_empty()
        && let Some(open) = raw_name.find('(')
        && let Some(inner) = raw_name.get(open + 1..).and_then(|s| s.strip_suffix(')'))
    {
        (
            raw_name.get(..open).unwrap_or("").trim(),
            split_go_args(inner),
        )
    } else {
        (*raw_name, rest.to_vec())
    };
    let mut values: Vec<String> = arg_tokens
        .iter()
        .map(|arg| resolve_template_arg(arg, v))
        .collect::<Result<_, _>>()?;
    if let Some(piped) = piped {
        values.push(piped.to_owned());
    }
    match name.trim() {
        "trimV" => {
            let Some(value) = values.first() else {
                return Err("trimV expects one argument".to_owned());
            };
            Ok(value.strip_prefix('v').unwrap_or(value).to_owned())
        }
        "trimPrefix" => {
            let (Some(prefix), Some(value)) = (values.first(), values.get(1)) else {
                return Err("trimPrefix expects two arguments".to_owned());
            };
            Ok(value
                .strip_prefix(prefix.as_str())
                .unwrap_or(value.as_str())
                .to_owned())
        }
        "trimSuffix" => {
            let (Some(suffix), Some(value)) = (values.first(), values.get(1)) else {
                return Err("trimSuffix expects two arguments".to_owned());
            };
            Ok(value
                .strip_suffix(suffix.as_str())
                .unwrap_or(value.as_str())
                .to_owned())
        }
        "replace" => {
            let (Some(old), Some(new), Some(value)) =
                (values.first(), values.get(1), values.get(2))
            else {
                return Err("replace expects three arguments".to_owned());
            };
            Ok(value.replace(old.as_str(), new.as_str()))
        }
        "title" => {
            let Some(value) = values.first() else {
                return Err("title expects one argument".to_owned());
            };
            let mut chars = value.chars();
            let Some(first) = chars.next() else {
                return Ok(String::new());
            };
            let mut out = first.to_uppercase().collect::<String>();
            out.push_str(&chars.as_str().to_ascii_lowercase());
            Ok(out)
        }
        other => Err(format!("unsupported function `{other}`")),
    }
}

fn split_go_args(inner: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote = false;
    let mut escape = false;
    let mut idx = 0usize;
    while let Some(slice) = inner.get(idx..) {
        let Some(ch) = slice.chars().next() else {
            break;
        };
        if escape {
            escape = false;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if quote {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                quote = false;
            }
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '"' {
            quote = true;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
        }
        if ch.is_whitespace()
            && depth == 0
            && let Some(part) = inner.get(start..idx)
            && !part.trim().is_empty()
        {
            args.push(part.trim());
        }
        if ch.is_whitespace() && depth == 0 {
            start = idx.saturating_add(ch.len_utf8());
        }
        idx = idx.saturating_add(ch.len_utf8());
    }
    if let Some(part) = inner.get(start..)
        && !part.trim().is_empty()
    {
        args.push(part.trim());
    }
    args
}

fn resolve_template_arg(arg: &str, v: &TemplateVars<'_>) -> Result<String, String> {
    let arg = arg.trim();
    if let Some(inner) = arg.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return eval_template_expr(inner, v);
    }
    if arg.starts_with('"') {
        return parse_quoted(arg).ok_or_else(|| "invalid string literal".to_owned());
    }
    eval_template_function_or_atom(arg, v, None)
}

struct ConstraintCtx<'a> {
    raw: &'a str,
    stripped: &'a str,
    semver: &'a str,
}

fn eval_constraint(expr: &str, ctx: &ConstraintCtx<'_>) -> Result<bool, BackendError> {
    let expr = strip_outer_parens(expr.trim());
    if expr.is_empty() {
        return Err(BackendError::Index(
            "empty Aqua version constraint".to_owned(),
        ));
    }
    if let Some(parts) = split_top_level(expr, &[" or ", "||"]) {
        for part in parts {
            if eval_constraint(part, ctx)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(parts) = split_top_level(expr, &[" and ", "&&"]) {
        for part in parts {
            if !eval_constraint(part, ctx)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if let Some(rest) = expr.strip_prefix("not ") {
        return Ok(!eval_constraint(rest, ctx)?);
    }
    if expr == "true" {
        return Ok(true);
    }
    if expr == "false" {
        return Ok(false);
    }
    eval_constraint_atom(expr, ctx)
}

fn strip_outer_parens(mut expr: &str) -> &str {
    loop {
        let trimmed = expr.trim();
        if trimmed.len() < 2 || !trimmed.starts_with('(') || !trimmed.ends_with(')') {
            return trimmed;
        }
        let Some(body) = trimmed.get(1..trimmed.len().saturating_sub(1)) else {
            return trimmed;
        };
        if balanced_parens(body) {
            expr = body;
        } else {
            return trimmed;
        }
    }
}

fn balanced_parens(expr: &str) -> bool {
    let mut depth = 0i32;
    let mut quote = false;
    let mut escape = false;
    for ch in expr.chars() {
        if escape {
            escape = false;
            continue;
        }
        if quote {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                quote = false;
            }
            continue;
        }
        match ch {
            '"' => quote = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0 && !quote
}

fn split_top_level<'a>(expr: &'a str, ops: &[&str]) -> Option<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote = false;
    let mut escape = false;
    let mut idx = 0usize;
    let mut found = false;
    'scan: while let Some(slice) = expr.get(idx..) {
        let Some(ch) = slice.chars().next() else {
            break;
        };
        if escape {
            escape = false;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if quote {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                quote = false;
            }
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '"' {
            quote = true;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '(' || ch == '[' {
            depth += 1;
        } else if ch == ')' || ch == ']' {
            depth -= 1;
        }
        if depth == 0 {
            for op in ops {
                if slice.starts_with(op) {
                    if let Some(part) = expr.get(start..idx) {
                        parts.push(part.trim());
                    }
                    idx = idx.saturating_add(op.len());
                    start = idx;
                    found = true;
                    continue 'scan;
                }
            }
        }
        idx = idx.saturating_add(ch.len_utf8());
    }
    if !found {
        return None;
    }
    if let Some(part) = expr.get(start..) {
        parts.push(part.trim());
    }
    Some(parts)
}

fn eval_constraint_atom(expr: &str, ctx: &ConstraintCtx<'_>) -> Result<bool, BackendError> {
    let expr = expr.trim();
    if let Some(inner) = expr
        .strip_prefix("semver(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let comparator = parse_quoted(inner).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua semver constraint `{expr}`"))
        })?;
        return compare_semver(ctx.semver, &comparator);
    }
    if let Some(inner) = expr
        .strip_prefix("semverWithVersion(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts = split_top_level(inner, &[","]).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua semverWithVersion `{expr}`"))
        })?;
        let (Some(comparator_raw), Some(version_expr)) = (parts.first(), parts.get(1)) else {
            return Err(BackendError::Index(format!(
                "invalid Aqua semverWithVersion `{expr}`"
            )));
        };
        let comparator = parse_quoted(comparator_raw).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua semverWithVersion `{expr}`"))
        })?;
        let version = eval_string_expr(version_expr, ctx)?;
        return compare_semver(&version, &comparator);
    }
    if let Some(rest) = expr.strip_prefix("SemVer") {
        let rest = rest.trim_start();
        if let Some(arg) = rest.strip_prefix("==") {
            let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                BackendError::Index(format!("invalid Aqua SemVer comparison `{expr}`"))
            })?;
            return Ok(ctx.semver == rhs || ctx.stripped == rhs || ctx.raw == rhs);
        }
        if let Some(arg) = rest.strip_prefix("!=") {
            let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                BackendError::Index(format!("invalid Aqua SemVer comparison `{expr}`"))
            })?;
            return Ok(ctx.semver != rhs && ctx.stripped != rhs && ctx.raw != rhs);
        }
        return Err(BackendError::Index(format!(
            "unsupported Aqua SemVer constraint `{expr}`"
        )));
    }
    if let Some(rest) = expr.strip_prefix("Version") {
        let rest = rest.trim_start();
        if let Some(arg) = rest.strip_prefix("in") {
            let arg = arg.trim();
            let Some(inner) = arg.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
                return Err(BackendError::Index(format!(
                    "invalid Aqua Version membership constraint `{expr}`"
                )));
            };
            let items = split_top_level(inner, &[","]).unwrap_or_else(|| vec![inner]);
            for item in items {
                let rhs = parse_quoted(item).ok_or_else(|| {
                    BackendError::Index(format!(
                        "invalid Aqua Version membership constraint `{expr}`"
                    ))
                })?;
                if version_matches(ctx, &rhs) {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        for (op, negate) in [("==", false), ("!=", true)] {
            if let Some(arg) = rest.strip_prefix(op) {
                let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                    BackendError::Index(format!("invalid Aqua Version comparison `{expr}`"))
                })?;
                let matched = version_matches(ctx, &rhs);
                return Ok(if negate { !matched } else { matched });
            }
        }
        for op in ["startsWith", "contains", "matches"] {
            if let Some(arg) = rest.strip_prefix(op) {
                let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                    BackendError::Index(format!("invalid Aqua Version comparison `{expr}`"))
                })?;
                return match op {
                    "startsWith" => Ok(ctx.raw.starts_with(&rhs) || ctx.stripped.starts_with(&rhs)),
                    "contains" => Ok(ctx.raw.contains(&rhs) || ctx.stripped.contains(&rhs)),
                    _ => Err(BackendError::Index(format!(
                        "unsupported Aqua regex constraint `{expr}`"
                    ))),
                };
            }
        }
        return Err(BackendError::Index(format!(
            "unsupported Aqua Version constraint `{expr}`"
        )));
    }
    Err(BackendError::Index(format!(
        "unsupported Aqua version constraint `{expr}`"
    )))
}

fn version_matches(ctx: &ConstraintCtx<'_>, rhs: &str) -> bool {
    ctx.raw == rhs
        || ctx.stripped == rhs
        || ctx.semver == rhs
        || format!("v{}", ctx.semver) == rhs
        || ctx.raw.trim_start_matches('v') == rhs.trim_start_matches('v')
}

fn compare_semver(version: &str, comparator: &str) -> Result<bool, BackendError> {
    let clauses: Vec<&str> = comparator
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if clauses.is_empty() {
        return Err(BackendError::Index(format!(
            "invalid Aqua semver comparator `{comparator}`"
        )));
    }
    let candidate = ParsedVersion::parse(version.trim().trim_start_matches('v'));
    for clause in clauses {
        if !compare_semver_clause(&candidate, clause)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn compare_semver_clause(
    candidate: &ParsedVersion,
    comparator: &str,
) -> Result<bool, BackendError> {
    let (op, bound) = if let Some(rest) = comparator.strip_prefix("<=") {
        ("<=", rest)
    } else if let Some(rest) = comparator.strip_prefix(">=") {
        (">=", rest)
    } else if let Some(rest) = comparator.strip_prefix("==") {
        ("==", rest)
    } else if let Some(rest) = comparator.strip_prefix("!=") {
        ("!=", rest)
    } else if let Some(rest) = comparator.strip_prefix('=') {
        ("==", rest)
    } else if let Some(rest) = comparator.strip_prefix('<') {
        ("<", rest)
    } else if let Some(rest) = comparator.strip_prefix('>') {
        (">", rest)
    } else {
        ("==", comparator)
    };
    let bound = bound.trim().trim_start_matches('v');
    if bound.is_empty() {
        return Err(BackendError::Index(format!(
            "invalid Aqua semver comparator `{comparator}`"
        )));
    }
    let target = ParsedVersion::parse(bound);
    let ord = cmp_semver_normalized(candidate, &target);
    let matches = match op {
        "<=" => ord.is_le(),
        ">=" => ord.is_ge(),
        "<" => ord.is_lt(),
        ">" => ord.is_gt(),
        "==" => ord.is_eq(),
        "!=" => ord.is_ne(),
        _ => false,
    };
    Ok(matches)
}

/// Compares two parsed versions semantically (zero-padded numeric tuples + prerelease/patch)
/// without `ParsedVersion`'s raw-string tie-breaker.
fn cmp_semver_normalized(a: &ParsedVersion, b: &ParsedVersion) -> std::cmp::Ordering {
    let max_len = a.numbers.len().max(b.numbers.len());
    for idx in 0..max_len {
        let lhs = a.numbers.get(idx).copied().unwrap_or(0);
        let rhs = b.numbers.get(idx).copied().unwrap_or(0);
        let ord = lhs.cmp(&rhs);
        if ord.is_ne() {
            return ord;
        }
    }
    match (&a.prerelease, &b.prerelease) {
        (None, None) => a.patch.cmp(&b.patch),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(lhs), Some(rhs)) => lhs.cmp(rhs),
    }
}

fn eval_string_expr(expr: &str, ctx: &ConstraintCtx<'_>) -> Result<String, BackendError> {
    let expr = expr.trim();
    if expr.starts_with('"') {
        return parse_quoted(expr)
            .ok_or_else(|| BackendError::Index(format!("invalid Aqua string literal `{expr}`")));
    }
    match expr {
        "Version" => return Ok(ctx.raw.to_owned()),
        "SemVer" => return Ok(ctx.semver.to_owned()),
        _ => {}
    }
    if let Some(inner) = expr
        .strip_prefix("trimPrefix(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts = split_top_level(inner, &[","])
            .ok_or_else(|| BackendError::Index(format!("invalid Aqua trimPrefix call `{expr}`")))?;
        let (Some(value_expr), Some(prefix_raw)) = (parts.first(), parts.get(1)) else {
            return Err(BackendError::Index(format!(
                "invalid Aqua trimPrefix call `{expr}`"
            )));
        };
        let value = eval_string_expr(value_expr, ctx)?;
        let prefix = parse_quoted(prefix_raw).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua trimPrefix prefix in `{expr}`"))
        })?;
        return Ok(value.strip_prefix(&prefix).unwrap_or(&value).to_owned());
    }
    if let Some(inner) = expr
        .strip_prefix("trimSuffix(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts = split_top_level(inner, &[","])
            .ok_or_else(|| BackendError::Index(format!("invalid Aqua trimSuffix call `{expr}`")))?;
        let (Some(value_expr), Some(suffix_raw)) = (parts.first(), parts.get(1)) else {
            return Err(BackendError::Index(format!(
                "invalid Aqua trimSuffix call `{expr}`"
            )));
        };
        let value = eval_string_expr(value_expr, ctx)?;
        let suffix = parse_quoted(suffix_raw).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua trimSuffix suffix in `{expr}`"))
        })?;
        return Ok(value.strip_suffix(&suffix).unwrap_or(&value).to_owned());
    }
    if let Some(rest) = expr.strip_prefix("trimV ") {
        let value = eval_string_expr(rest, ctx)?;
        return Ok(value.strip_prefix('v').unwrap_or(&value).to_owned());
    }
    Err(BackendError::Index(format!(
        "unsupported Aqua string expression `{expr}`"
    )))
}

fn parse_quoted(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let inner = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{AquaPackage, render_asset};

    fn parse_package(yaml: &str) -> AquaPackage {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    #[test]
    fn renders_github_release_with_platform_override_and_checksum_templates() {
        let pkg = parse_package(
            r#"
type: github_release
repo_owner: BurntSushi
repo_name: ripgrep
description: fast grep
version_constraint: "false"
version_overrides:
  - version_constraint: semver("<= 0.1.1")
    no_asset: true
  - version_constraint: "true"
    asset: ripgrep-{{.Version}}-{{.Arch}}-{{.OS}}.{{.Format}}
    format: tar.gz
    files:
      - name: rg
        src: ripgrep-{{.Version}}-{{.Arch}}-{{.OS}}/rg
    replacements:
      amd64: x86_64
      arm64: aarch64
      darwin: apple-darwin
      windows: pc-windows-msvc
    checksum:
      type: github_release
      asset: "{{.Asset}}.sha256"
      algorithm: sha256
    overrides:
      - goos: linux
        goarch: amd64
        replacements:
          linux: unknown-linux-musl
      - goos: windows
        format: zip
        checksum:
          enabled: false
"#,
        );

        let rendered = render_asset(&pkg, "14.1.0", "linux", "amd64").unwrap();
        assert_eq!(
            rendered.url,
            "https://github.com/BurntSushi/ripgrep/releases/download/14.1.0/ripgrep-14.1.0-x86_64-unknown-linux-musl.tar.gz"
        );
        assert_eq!(
            rendered.checksum_url.as_deref(),
            Some(
                "https://github.com/BurntSushi/ripgrep/releases/download/14.1.0/ripgrep-14.1.0-x86_64-unknown-linux-musl.tar.gz.sha256"
            )
        );
        assert_eq!(
            rendered.files,
            vec![(
                "rg".to_owned(),
                Some("ripgrep-14.1.0-x86_64-unknown-linux-musl/rg".to_owned())
            )]
        );

        let windows = render_asset(&pkg, "14.1.0", "windows", "amd64").unwrap();
        assert_eq!(windows.format, "zip");
        assert!(windows.checksum_url.is_none());
    }

    #[test]
    fn evaluates_semver_and_version_constraints_and_templates() {
        let pkg = parse_package(
            r#"
type: github_release
repo_owner: jqlang
repo_name: jq
version_prefix: jq-
version_constraint: "false"
version_overrides:
  - version_constraint: semver("<= 1.2")
    no_asset: true
  - version_constraint: Version == "jq-1.5rc1"
    asset: jq-{{.OS}}-{{.Arch}}-static
    format: raw
    replacements:
      amd64: x86_64
  - version_constraint: "true"
    asset: jq-{{.OS}}-{{.Arch}}
    format: raw
    replacements:
      darwin: macos
    checksum:
      type: github_release
      asset: sha256sum.txt
      algorithm: sha256
"#,
        );

        assert!(matches!(
            render_asset(&pkg, "jq-1.2", "linux", "amd64"),
            Err(malm_backend::BackendError::UnsupportedPlatform { .. })
        ));

        let rc = render_asset(&pkg, "jq-1.5rc1", "linux", "amd64").unwrap();
        assert_eq!(rc.format, "raw");
        assert!(rc.asset_name.ends_with("-static"));

        let latest = render_asset(&pkg, "jq-1.8.2", "darwin", "arm64").unwrap();
        assert_eq!(latest.asset_name, "jq-macos-arm64");
        assert_eq!(
            latest.checksum_url.as_deref(),
            Some("https://github.com/jqlang/jq/releases/download/jq-1.8.2/sha256sum.txt")
        );
    }

    #[test]
    fn renders_filename_in_file_sources_and_templates_with_functions() {
        let pkg = parse_package(
            r#"
type: github_release
repo_owner: example
repo_name: demo
asset: demo_{{trimV .Version}}_{{title .OS}}.tar.gz
format: tar.gz
files:
  - name: demo
    src: "bin/{{.FileName}}"
"#,
        );
        let rendered = render_asset(&pkg, "v1.2.3", "linux", "amd64").unwrap();
        assert_eq!(rendered.asset_name, "demo_1.2.3_Linux.tar.gz");
        assert_eq!(
            rendered.files,
            vec![("demo".to_owned(), Some("bin/demo".to_owned()))]
        );
    }

    #[test]
    fn rejects_unknown_template_expressions() {
        let pkg = parse_package(
            r"
type: github_release
repo_owner: example
repo_name: demo
asset: demo_{{unknownFunc .Version}}.tar.gz
format: tar.gz
",
        );
        assert!(render_asset(&pkg, "1.0.0", "linux", "amd64").is_err());
    }
}
