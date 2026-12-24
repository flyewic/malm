//! Aqua registry YAML schema, local index caching, and asset rendering.

mod constraint;
mod schema;
mod template;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use malm_backend::BackendError;
use malm_backend::artifact::ChecksumAlgo;
use tempfile::NamedTempFile;
use ureq::Agent;

use self::constraint::{ConstraintCtx, eval_constraint};
pub(crate) use self::schema::{
    AquaChecksum, AquaFile, AquaOverride, AquaPackage, AquaRegistryFile, RegistryFreshness,
    RenderedAsset, VersionOverride,
};
use self::template::{TemplateVars, render_template};

/// Upstream single-file Aqua registry index URL.
const AQUA_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/aquaproj/aqua-registry/main/registry.yaml";

/// Default local TTL for the cached Aqua `registry.yaml` (24 hours).
const INDEX_TTL: Duration = Duration::from_hours(24);

/// Maximum registry YAML body size accepted from the network.
const MAX_REGISTRY_BODY_BYTES: u64 = 64 * 1024 * 1024;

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
