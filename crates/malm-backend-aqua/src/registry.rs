//! Aqua registry YAML schema, local index caching, and Go-template asset rendering.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use malm_backend::BackendError;
use malm_backend::artifact::ChecksumAlgo;
use serde::Deserialize;
use ureq::Agent;

/// Upstream single-file Aqua registry index URL.
const AQUA_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/aquaproj/aqua-registry/main/registry.yaml";

/// Default local TTL for the cached Aqua `registry.yaml` (24 hours).
const INDEX_TTL: Duration = Duration::from_hours(24);

/// Top-level `registry.yaml` document.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AquaRegistryFile {
    #[serde(default)]
    pub(crate) packages: Vec<AquaPackage>,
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
    pub(crate) replacements: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) format_overrides: Vec<FormatOverride>,
    #[serde(default)]
    pub(crate) files: Vec<AquaFile>,
    #[serde(default)]
    pub(crate) checksum: Option<AquaChecksum>,
    #[serde(default)]
    pub(crate) version_overrides: Vec<VersionOverride>,
}

/// Per-OS archive format override (e.g. `zip` on Windows, `tar.gz` on Linux).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct FormatOverride {
    pub(crate) goos: String,
    pub(crate) format: String,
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
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct VersionOverride {
    #[serde(default)]
    pub(crate) version_constraint: Option<String>,
    #[serde(default)]
    pub(crate) asset: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) format: Option<String>,
    #[serde(default)]
    pub(crate) replacements: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) format_overrides: Option<Vec<FormatOverride>>,
    #[serde(default)]
    pub(crate) files: Option<Vec<AquaFile>>,
    #[serde(default)]
    pub(crate) checksum: Option<AquaChecksum>,
}

impl AquaPackage {
    /// Canonical package name (`name` field or `{repo_owner}/{repo_name}`).
    pub(crate) fn canonical_name(&self) -> String {
        if let Some(ref name) = self.name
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
        if let Some(ref repo) = self.repo_name
            && !repo.is_empty()
        {
            return repo.as_str();
        }
        if let Some(ref name) = self.name {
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
    let raw = if freshness == RegistryFreshness::UseCache && is_fresh(&index_path) {
        fs::read_to_string(&index_path)?
    } else {
        let fetched = fetch_registry_yaml(agent)?;
        if let Some(parent) = index_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ignored = fs::write(&index_path, &fetched);
        fetched
    };

    let parsed: AquaRegistryFile = serde_yaml_ng::from_str(&raw)
        .map_err(|err| BackendError::Index(format!("failed to parse Aqua registry.yaml: {err}")))?;
    Ok(parsed.packages)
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
        .read_to_string()
        .map_err(|err| BackendError::Index(format!("failed to read Aqua registry body: {err}")))
}

/// Looks up a package by canonical name (`owner/repo`) or short name (`ripgrep`, `jq`, `fd`).
pub(crate) fn find_package<'a>(
    packages: &'a [AquaPackage],
    query: &str,
) -> Option<&'a AquaPackage> {
    let q = query.trim();
    // 1. Exact canonical name match (case-insensitive)
    if let Some(pkg) = packages
        .iter()
        .find(|p| p.canonical_name().eq_ignore_ascii_case(q))
    {
        return Some(pkg);
    }
    // 2. Exact file binary name match (e.g. `rg`, `gh`, `kubectl`)
    if let Some(pkg) = packages.iter().find(|p| {
        p.short_name().eq_ignore_ascii_case(q)
            || p.files.iter().any(|f| f.name.eq_ignore_ascii_case(q))
    }) {
        return Some(pkg);
    }
    None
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

struct EffectiveSpec {
    asset_tpl: Option<String>,
    url_tpl: Option<String>,
    format: Option<String>,
    replacements: BTreeMap<String, String>,
    format_overrides: Vec<FormatOverride>,
    files: Vec<AquaFile>,
    checksum: Option<AquaChecksum>,
}

fn resolve_effective_spec(pkg: &AquaPackage) -> EffectiveSpec {
    let mut spec = EffectiveSpec {
        asset_tpl: pkg.asset.clone(),
        url_tpl: pkg.url.clone(),
        format: pkg.format.clone(),
        replacements: pkg.replacements.clone(),
        format_overrides: pkg.format_overrides.clone(),
        files: pkg.files.clone(),
        checksum: pkg.checksum.clone(),
    };
    if spec.asset_tpl.is_none()
        && spec.url_tpl.is_none()
        && let Some(ov) = pkg
            .version_overrides
            .iter()
            .find(|o| o.version_constraint.as_deref() == Some("true"))
    {
        if ov.asset.is_some() {
            spec.asset_tpl.clone_from(&ov.asset);
        }
        if ov.url.is_some() {
            spec.url_tpl.clone_from(&ov.url);
        }
        if ov.format.is_some() {
            spec.format.clone_from(&ov.format);
        }
        if let Some(ref rep) = ov.replacements {
            spec.replacements.clone_from(rep);
        }
        if let Some(ref fo) = ov.format_overrides {
            spec.format_overrides.clone_from(fo);
        }
        if let Some(ref fs) = ov.files {
            spec.files.clone_from(fs);
        }
        if ov.checksum.is_some() {
            spec.checksum.clone_from(&ov.checksum);
        }
    }
    spec
}

/// Renders an Aqua package's download URL, format, checksum URL, and files for a release tag.
pub(crate) fn render_asset(
    pkg: &AquaPackage,
    tag: &str,
    goos: &str,
    goarch: &str,
) -> Result<RenderedAsset, BackendError> {
    let spec = resolve_effective_spec(pkg);
    let mut effective_format = spec.format.as_deref().unwrap_or("raw").to_owned();
    for fo in &spec.format_overrides {
        if fo.goos == goos {
            effective_format.clone_from(&fo.format);
        }
    }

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

    let semver = pkg
        .version_prefix
        .as_deref()
        .and_then(|pfx| tag.strip_prefix(pfx))
        .unwrap_or(tag);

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
    };

    let (url, asset_name) = render_download_url(pkg, &spec, &vars, owner, repo, tag)?;

    let inferred_format = infer_format(&effective_format, &asset_name);
    let ext_suffix = format!(".{inferred_format}");
    let asset_without_ext = asset_name
        .strip_suffix(&ext_suffix)
        .unwrap_or(&asset_name)
        .to_owned();

    let vars_with_asset = TemplateVars {
        asset: &asset_name,
        asset_without_ext: &asset_without_ext,
        ..vars
    };

    let (checksum_url, checksum_algo) =
        render_checksum_spec(spec.checksum.as_ref(), &vars_with_asset, owner, repo, tag);

    let rendered_files = spec
        .files
        .into_iter()
        .map(|f| {
            let src = f.src.map(|s| render_template(&s, &vars_with_asset));
            (f.name, src)
        })
        .collect();

    Ok(RenderedAsset {
        url,
        asset_name,
        format: inferred_format,
        checksum_url,
        checksum_algo,
        files: rendered_files,
    })
}

fn render_download_url(
    pkg: &AquaPackage,
    spec: &EffectiveSpec,
    vars: &TemplateVars<'_>,
    owner: &str,
    repo: &str,
    tag: &str,
) -> Result<(String, String), BackendError> {
    match pkg.pkg_type.as_str() {
        "github_release" => {
            let tpl = spec.asset_tpl.as_deref().ok_or_else(|| {
                BackendError::Realize(format!(
                    "Aqua package `{}` has no asset template for `{tag}`",
                    pkg.canonical_name()
                ))
            })?;
            let asset_name = render_template(tpl, vars);
            let url =
                format!("https://github.com/{owner}/{repo}/releases/download/{tag}/{asset_name}");
            Ok((url, asset_name))
        }
        "http" => {
            let tpl = spec.url_tpl.as_deref().ok_or_else(|| {
                BackendError::Realize(format!(
                    "Aqua HTTP package `{}` has no URL template",
                    pkg.canonical_name()
                ))
            })?;
            let url = render_template(tpl, vars);
            let asset_name = url
                .rsplit('/')
                .next()
                .unwrap_or(pkg.short_name())
                .to_owned();
            Ok((url, asset_name))
        }
        other => Err(BackendError::Realize(format!(
            "unsupported Aqua package type `{other}` for `{}`",
            pkg.canonical_name()
        ))),
    }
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
) -> (Option<String>, ChecksumAlgo) {
    let Some(cs) = spec else {
        return (None, ChecksumAlgo::Sha256);
    };
    if cs.enabled == Some(false) {
        return (None, ChecksumAlgo::Sha256);
    }
    let algo = match cs.algorithm.as_deref() {
        Some("sha512") => ChecksumAlgo::Sha512,
        _ => ChecksumAlgo::Sha256,
    };
    let url = match cs.checksum_type.as_deref() {
        Some("github_release") => cs.asset.as_deref().map(|tpl| {
            let name = render_template(tpl, vars);
            format!("https://github.com/{owner}/{repo}/releases/download/{tag}/{name}")
        }),
        Some("http") => cs.url.as_deref().map(|tpl| render_template(tpl, vars)),
        _ => None,
    };
    (url, algo)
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
}

/// Renders the subset of Go `text/template` expressions used across `aquaproj/aqua-registry`.
fn render_template(tpl: &str, v: &TemplateVars<'_>) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        if let Some(prefix) = rest.get(..start) {
            out.push_str(prefix);
        }
        let after_open = rest.get(start + 2..).unwrap_or("");
        let Some(end) = after_open.find("}}") else {
            out.push_str("{{");
            out.push_str(after_open);
            return out;
        };
        let expr = after_open.get(..end).unwrap_or("").trim();
        let expanded = eval_expr(expr, v);
        out.push_str(&expanded);
        rest = after_open.get(end + 2..).unwrap_or("");
    }
    out.push_str(rest);
    out
}

fn eval_expr(expr: &str, v: &TemplateVars<'_>) -> String {
    match expr {
        ".Version" => v.version.to_owned(),
        "trimV .Version" => v.version.strip_prefix('v').unwrap_or(v.version).to_owned(),
        ".SemVer" => v.semver.to_owned(),
        "trimV .SemVer" => v.semver.strip_prefix('v').unwrap_or(v.semver).to_owned(),
        ".OS" => v.os.to_owned(),
        ".Arch" => v.arch.to_owned(),
        ".GOOS" => v.goos.to_owned(),
        ".GOARCH" => v.goarch.to_owned(),
        ".Format" => v.format.to_owned(),
        ".RepoOwner" => v.owner.to_owned(),
        ".RepoName" => v.repo.to_owned(),
        ".Asset" => v.asset.to_owned(),
        ".AssetWithoutExt" => v.asset_without_ext.to_owned(),
        other => format!("{{{{{other}}}}}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{AquaChecksum, AquaPackage, render_asset};

    #[test]
    fn renders_github_release_and_checksum_templates() {
        let mut replacements = BTreeMap::new();
        replacements.insert("amd64".to_owned(), "x86_64".to_owned());
        replacements.insert("linux".to_owned(), "unknown-linux-musl".to_owned());
        let pkg = AquaPackage {
            pkg_type: "github_release".to_owned(),
            name: Some("BurntSushi/ripgrep".to_owned()),
            repo_owner: Some("BurntSushi".to_owned()),
            repo_name: Some("ripgrep".to_owned()),
            description: Some("fast grep".to_owned()),
            asset: Some("ripgrep-{{.Version}}-{{.Arch}}-{{.OS}}.{{.Format}}".to_owned()),
            url: None,
            format: Some("tar.gz".to_owned()),
            version_prefix: None,
            replacements,
            format_overrides: Vec::new(),
            files: Vec::new(),
            checksum: Some(AquaChecksum {
                checksum_type: Some("github_release".to_owned()),
                url: None,
                asset: Some("{{.Asset}}.sha256".to_owned()),
                algorithm: Some("sha256".to_owned()),
                enabled: Some(true),
            }),
            version_overrides: Vec::new(),
        };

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
    }
}
