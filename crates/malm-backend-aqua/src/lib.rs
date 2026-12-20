//! Aqua Registry backend for `malm` (zero-prerequisite CLI tool installation with checksum verification).

#![forbid(unsafe_code)]

mod registry;

use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use log::{debug, warn};
use malm_backend::artifact::{
    ChecksumAlgo, build_http_agent, download_and_verify, ensure_https_url, extract_tar_gz,
    extract_zip, is_valid_hex_digest, make_executable, parse_checksum_file, safe_join,
};
use malm_backend::{
    Backend, BackendDiagnostic, BackendError, RealizeRequest, RealizedEnv, ResolveContext,
    SearchResult,
};
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::version::{ParsedVersion, VersionReq};
use serde::Deserialize;
use tempfile::TempDir;
use ureq::Agent;

use crate::registry::{
    AquaPackage, RegistryFreshness, current_go_os_arch, find_package, load_registry, render_asset,
};

/// Maximum GitHub API JSON response size (16 MiB).
const MAX_GITHUB_BODY_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum upstream checksum file size (2 MiB).
const MAX_CHECKSUM_BODY_BYTES: u64 = 2 * 1024 * 1024;

/// Aqua Registry backend (`backend = "aqua"`).
///
/// Supports `[tools]` only (precompiled binaries from GitHub Releases / HTTPS),
/// pinning cryptographic checksums in `malm.lock` and verifying every download before extraction.
pub struct AquaBackend {
    cache_dir: PathBuf,
    agent: Agent,
}

impl fmt::Debug for AquaBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AquaBackend")
            .field("cache_dir", &self.cache_dir)
            .finish_non_exhaustive()
    }
}

impl AquaBackend {
    /// Creates a new Aqua backend storing cached index and verified binaries under `cache_dir`.
    pub fn new(cache_dir: PathBuf) -> Self {
        Self {
            cache_dir,
            agent: build_http_agent(),
        }
    }

    fn github_get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        label: &str,
    ) -> Result<T, BackendError> {
        let mut req = self
            .agent
            .get(url)
            .header("Accept", "application/vnd.github+json");
        if let Ok(token) = env::var("GITHUB_TOKEN")
            && !token.is_empty()
        {
            req = req.header("Authorization", &format!("Bearer {token}"));
        }
        let mut resp = req.call().map_err(|err| {
            BackendError::Index(format!(
                "GitHub {label} lookup failed (set GITHUB_TOKEN if rate-limited): {err}"
            ))
        })?;
        let body = resp
            .body_mut()
            .with_config()
            .limit(MAX_GITHUB_BODY_BYTES)
            .read_to_string()
            .map_err(|err| {
                BackendError::Index(format!("failed to read GitHub {label} body: {err}"))
            })?;
        serde_json::from_str(&body)
            .map_err(|err| BackendError::Index(format!("invalid GitHub {label} JSON: {err}")))
    }

    fn fetch_github_versions(
        &self,
        owner: &str,
        repo: &str,
        version_source: Option<&str>,
    ) -> Result<Vec<String>, BackendError> {
        let use_tags = version_source == Some("github_tag");
        let mut tags = Vec::new();
        for page in 1..=10_u32 {
            let path = if use_tags { "tags" } else { "releases" };
            let url = format!(
                "https://api.github.com/repos/{owner}/{repo}/{path}?per_page=100&page={page}"
            );
            let (raw_count, mut page_tags) = if use_tags {
                let entries: Vec<GhTag> =
                    self.github_get_json(&url, &format!("tags for `{owner}/{repo}`"))?;
                let raw = entries.len();
                (
                    raw,
                    entries.into_iter().map(|tag| tag.name).collect::<Vec<_>>(),
                )
            } else {
                let releases: Vec<GhRelease> =
                    self.github_get_json(&url, &format!("releases for `{owner}/{repo}`"))?;
                let raw = releases.len();
                let filtered = releases
                    .into_iter()
                    .filter(|release| !release.draft && !release.prerelease)
                    .map(|release| release.tag_name)
                    .collect::<Vec<_>>();
                (raw, filtered)
            };
            tags.append(&mut page_tags);
            if raw_count < 100 {
                break;
            }
        }
        Ok(tags)
    }

    fn fetch_upstream_checksum(
        &self,
        url: &str,
        asset_name: &str,
        algo: ChecksumAlgo,
    ) -> Result<Option<String>, BackendError> {
        ensure_https_url(url)?;
        let mut resp = self.agent.get(url).call().map_err(|err| {
            BackendError::Index(format!("checksum download failed for `{url}`: {err}"))
        })?;
        let body = resp
            .body_mut()
            .with_config()
            .limit(MAX_CHECKSUM_BODY_BYTES)
            .read_to_string()
            .map_err(|err| BackendError::Index(format!("failed to read checksum file: {err}")))?;
        Ok(parse_checksum_file(&body, asset_name, algo))
    }
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Debug, Deserialize)]
struct GhTag {
    name: String,
}

impl Backend for AquaBackend {
    fn name(&self) -> &'static str {
        "aqua"
    }

    fn supports_kind(&self, kind: PackageKind) -> bool {
        kind == PackageKind::Tool
    }

    #[expect(
        clippy::too_many_lines,
        reason = "validates URL, checksum, files, and kind diagnostics together"
    )]
    fn validate_locked(&self, pkg: &LockedPackage) -> Vec<BackendDiagnostic> {
        let mut diags = Vec::new();
        if pkg.kind != PackageKind::Tool {
            diags.push(BackendDiagnostic::error(
                "unsupported_kind",
                format!(
                    "`{}` is a library, but backend `aqua` only supports `[tools]`",
                    pkg.name
                ),
            ));
        }
        let url = pkg.backend_data.get("url").and_then(toml::Value::as_str);
        match url {
            Some(u) if u.starts_with("https://") => {}
            Some(u) => diags.push(BackendDiagnostic::error(
                "insecure_url",
                format!("`{}` has non-HTTPS locked URL `{u}`", pkg.name),
            )),
            None => diags.push(BackendDiagnostic::error(
                "missing_url",
                format!("`{}` is missing locked `url` in malm.lock", pkg.name),
            )),
        }

        let algo = match pkg.backend_data.get("algo").and_then(toml::Value::as_str) {
            Some("sha512") => ChecksumAlgo::Sha512,
            Some("sha256") | None => ChecksumAlgo::Sha256,
            Some(other) => {
                diags.push(BackendDiagnostic::error(
                    "invalid_algo",
                    format!(
                        "`{}` has unsupported checksum algorithm `{other}` in malm.lock",
                        pkg.name
                    ),
                ));
                ChecksumAlgo::Sha256
            }
        };
        let checksum = pkg
            .backend_data
            .get("checksum")
            .and_then(toml::Value::as_str);
        match checksum {
            Some(hex) if is_valid_hex_digest(algo, hex) => {}
            Some(bad) => diags.push(BackendDiagnostic::error(
                "invalid_checksum",
                format!(
                    "`{}` has invalid {} digest `{bad}` in malm.lock",
                    pkg.name,
                    algo.as_str()
                ),
            )),
            None => diags.push(BackendDiagnostic::error(
                "missing_checksum",
                format!(
                    "`{}` is missing a pinned checksum in malm.lock (run `malm update {}`)",
                    pkg.name, pkg.name
                ),
            )),
        }

        if pkg
            .backend_data
            .get("checksum_source")
            .and_then(toml::Value::as_str)
            == Some("tofu")
        {
            diags.push(BackendDiagnostic::warning(
                "tofu_checksum",
                format!(
                    "`{}` has no upstream checksum file; digest was pinned via trust-on-first-use (TOFU)",
                    pkg.name
                ),
            ));
        }

        match pkg.backend_data.get("files") {
            None => {}
            Some(toml::Value::Array(items)) => {
                for item in items {
                    let Some(table) = item.as_table() else {
                        diags.push(BackendDiagnostic::error(
                            "invalid_files",
                            format!("`{}` has a malformed `files` entry in malm.lock", pkg.name),
                        ));
                        continue;
                    };
                    match table.get("name").and_then(toml::Value::as_str) {
                        Some(name) if validate_bin_name(name).is_ok() => {}
                        Some(name) => diags.push(BackendDiagnostic::error(
                            "invalid_file_name",
                            format!(
                                "`{}` has unsafe binary name `{name}` in malm.lock",
                                pkg.name
                            ),
                        )),
                        None => diags.push(BackendDiagnostic::error(
                            "invalid_files",
                            format!("`{}` file mapping is missing `name` in malm.lock", pkg.name),
                        )),
                    }
                    if let Some(src) = table.get("src").and_then(toml::Value::as_str)
                        && validate_relative_path(src).is_err()
                    {
                        diags.push(BackendDiagnostic::error(
                            "invalid_file_src",
                            format!(
                                "`{}` has unsafe file `src` path `{src}` in malm.lock",
                                pkg.name
                            ),
                        ));
                    }
                }
            }
            Some(_) => diags.push(BackendDiagnostic::error(
                "invalid_files",
                format!(
                    "`{}` has malformed `files` metadata in malm.lock (expected array)",
                    pkg.name
                ),
            )),
        }

        let (goos, goarch) = current_go_os_arch();
        let current_sys = format!("{goos}-{goarch}");
        if let Some(locked_sys) = pkg.backend_data.get("system").and_then(toml::Value::as_str)
            && locked_sys != current_sys
        {
            diags.push(BackendDiagnostic::error(
                "wrong_platform",
                format!(
                    "`{}` is locked for `{locked_sys}` but current host is `{current_sys}` (run `malm update {}`)",
                    pkg.name, pkg.name
                ),
            ));
        }

        diags
    }

    #[expect(
        clippy::too_many_lines,
        reason = "resolves tags, checksums, and lock metadata in one transaction"
    )]
    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        if kind != PackageKind::Tool {
            return Err(BackendError::Realize(format!(
                "backend `aqua` only supports `[tools]`, not `[libraries]` (for `{name}`, use `backend = \"nix\"` or `\"brew\"`)"
            )));
        }

        let freshness = if ctx.refresh {
            RegistryFreshness::Refresh
        } else {
            RegistryFreshness::UseCache
        };
        let packages = load_registry(&self.agent, &self.cache_dir, freshness)?;
        let pkg = find_package(&packages, name).ok_or_else(|| BackendError::PackageNotFound {
            backend: self.name().to_owned(),
            name: name.to_owned(),
        })?;

        let (owner, repo) = require_repo(pkg, name)?;
        let tags = self.fetch_github_versions(owner, repo, pkg.version_source.as_deref())?;
        let (matched_tag, resolved_version) = match_release_tag(&tags, pkg, req, name)?;

        let (goos, goarch) = current_go_os_arch();
        let rendered = render_asset(pkg, &matched_tag, goos, goarch)?;
        ensure_https_url(&rendered.url)?;
        for (file_name, src) in &rendered.files {
            validate_bin_name(file_name)?;
            if let Some(src) = src {
                validate_relative_path(src)?;
            }
        }

        // Declared upstream checksums are fail-closed; TOFU is only used when no checksum is declared.
        let (algo, checksum, checksum_source) = if let Some(ref cs_url) = rendered.checksum_url {
            let upstream_hex = self
                .fetch_upstream_checksum(cs_url, &rendered.asset_name, rendered.checksum_algo)?
                .ok_or_else(|| {
                    BackendError::Index(format!(
                        "upstream checksum file `{cs_url}` for `{name}` did not contain `{}`",
                        rendered.asset_name
                    ))
                })?;
            debug!(
                "aqua: verified upstream {} for `{name}`",
                rendered.checksum_algo.as_str()
            );
            (rendered.checksum_algo, upstream_hex, "upstream")
        } else {
            warn!(
                "aqua: no upstream checksum found for `{name}@{resolved_version}`; computing TOFU sha256"
            );
            let tmp_dir = self.cache_dir.join("aqua").join(".tmp");
            let (_tmp, tofu_hex) = download_and_verify(
                &self.agent,
                &rendered.url,
                None,
                ChecksumAlgo::Sha256,
                None,
                &tmp_dir,
            )?;
            (ChecksumAlgo::Sha256, tofu_hex, "tofu")
        };

        let mut backend_data = toml::Table::new();
        backend_data.insert(
            "package".to_owned(),
            toml::Value::String(pkg.canonical_name()),
        );
        backend_data.insert("tag".to_owned(), toml::Value::String(matched_tag));
        backend_data.insert("url".to_owned(), toml::Value::String(rendered.url));
        backend_data.insert("asset".to_owned(), toml::Value::String(rendered.asset_name));
        backend_data.insert("format".to_owned(), toml::Value::String(rendered.format));
        backend_data.insert(
            "algo".to_owned(),
            toml::Value::String(algo.as_str().to_owned()),
        );
        backend_data.insert("checksum".to_owned(), toml::Value::String(checksum));
        backend_data.insert(
            "checksum_source".to_owned(),
            toml::Value::String(checksum_source.to_owned()),
        );
        backend_data.insert(
            "system".to_owned(),
            toml::Value::String(format!("{goos}-{goarch}")),
        );
        if !rendered.files.is_empty() {
            let file_arr: Vec<toml::Value> = rendered
                .files
                .into_iter()
                .map(|(fname, src)| {
                    let mut tbl = toml::Table::new();
                    tbl.insert("name".to_owned(), toml::Value::String(fname));
                    if let Some(s) = src {
                        tbl.insert("src".to_owned(), toml::Value::String(s));
                    }
                    toml::Value::Table(tbl)
                })
                .collect();
            backend_data.insert("files".to_owned(), toml::Value::Array(file_arr));
        }

        Ok(LockedPackage {
            name: name.to_owned(),
            kind,
            backend: self.name().to_owned(),
            requested: req.to_string(),
            resolved_version,
            backend_data,
        })
    }

    fn list_versions(&self, name: &str) -> Result<Vec<String>, BackendError> {
        let packages = load_registry(&self.agent, &self.cache_dir, RegistryFreshness::UseCache)?;
        let pkg = find_package(&packages, name).ok_or_else(|| BackendError::PackageNotFound {
            backend: self.name().to_owned(),
            name: name.to_owned(),
        })?;
        let (owner, repo) = require_repo(pkg, name)?;
        let tags = self.fetch_github_versions(owner, repo, pkg.version_source.as_deref())?;
        let prefix = pkg.version_prefix.as_deref().unwrap_or("");
        Ok(tags
            .into_iter()
            .map(|t| {
                t.strip_prefix(prefix)
                    .unwrap_or(&t)
                    .trim_start_matches('v')
                    .to_owned()
            })
            .collect())
    }

    fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError> {
        let packages = load_registry(&self.agent, &self.cache_dir, RegistryFreshness::UseCache)?;
        let needle = query.to_ascii_lowercase();
        let mut hits = Vec::new();
        for pkg in &packages {
            let cname = pkg.canonical_name();
            let desc = pkg.description.as_deref().unwrap_or("");
            if cname.to_ascii_lowercase().contains(&needle)
                || pkg.short_name().to_ascii_lowercase().contains(&needle)
                || desc.to_ascii_lowercase().contains(&needle)
            {
                hits.push(SearchResult {
                    name: cname,
                    summary: desc.to_owned(),
                });
            }
        }
        Ok(hits)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "validates lock metadata and stages verified archives for every package"
    )]
    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        let mut patch = EnvPatch::default();
        let mut gc_roots = Vec::new();
        let aqua_root = req.cache_dir.join("aqua");
        fs::create_dir_all(&aqua_root)?;

        for pkg in req.packages {
            let url = pkg
                .backend_data
                .get("url")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| {
                    BackendError::Realize(format!("`{}` missing locked `url`", pkg.name))
                })?;
            ensure_https_url(url)?;
            let algo = match pkg.backend_data.get("algo").and_then(toml::Value::as_str) {
                Some("sha512") => ChecksumAlgo::Sha512,
                Some("sha256") | None => ChecksumAlgo::Sha256,
                Some(other) => {
                    return Err(BackendError::Realize(format!(
                        "`{}` has unsupported checksum algorithm `{other}`",
                        pkg.name
                    )));
                }
            };
            let checksum = pkg
                .backend_data
                .get("checksum")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| {
                    BackendError::Realize(format!(
                        "`{}` missing pinned checksum in malm.lock; refusing unverified download",
                        pkg.name
                    ))
                })?;
            if !is_valid_hex_digest(algo, checksum) {
                return Err(BackendError::Realize(format!(
                    "`{}` has invalid pinned checksum `{checksum}` in malm.lock",
                    pkg.name
                )));
            }
            let checksum = checksum.to_ascii_lowercase();
            let format = pkg
                .backend_data
                .get("format")
                .and_then(toml::Value::as_str)
                .unwrap_or("raw");
            if !matches!(format, "raw" | "tar.gz" | "tgz" | "zip") {
                return Err(BackendError::Realize(format!(
                    "unsupported archive format `{format}` for `{}`",
                    pkg.name
                )));
            }
            let (goos, goarch) = current_go_os_arch();
            let current_sys = format!("{goos}-{goarch}");
            if let Some(locked_sys) = pkg.backend_data.get("system").and_then(toml::Value::as_str)
                && locked_sys != current_sys
            {
                return Err(BackendError::UnsupportedPlatform {
                    name: pkg.name.clone(),
                    version: pkg.resolved_version.clone(),
                    system: format!("{current_sys} (locked for {locked_sys})"),
                });
            }
            let declared_files = validate_file_mappings(pkg)?;
            let slot_key = aqua_cache_slot_key(algo, &checksum, format, &declared_files, pkg)?;
            let pkg_dir = aqua_root.join(&slot_key);
            let bin_dir = pkg_dir.join("bin");

            if !bin_dir.is_dir() {
                let tmp_dl_dir = aqua_root.join(".tmp");
                let (archive_tmp, _verified) = download_and_verify(
                    &self.agent,
                    url,
                    None,
                    algo,
                    Some(&checksum),
                    &tmp_dl_dir,
                )?;

                let stage = TempDir::new_in(&aqua_root)?;
                let extract_tmp = TempDir::new_in(&aqua_root)?;
                let stage_bin = stage.path().join("bin");
                fs::create_dir_all(&stage_bin)?;

                match format {
                    "tar.gz" | "tgz" => extract_tar_gz(archive_tmp.path(), extract_tmp.path())?,
                    "zip" => extract_zip(archive_tmp.path(), extract_tmp.path())?,
                    "raw" => {
                        let names = if declared_files.is_empty() {
                            vec![default_binary_name(pkg)?]
                        } else {
                            declared_files
                                .iter()
                                .map(|(name, _)| name.clone())
                                .collect()
                        };
                        for bin_name in names {
                            let dest = stage_bin.join(&bin_name);
                            fs::copy(archive_tmp.path(), &dest)?;
                            make_executable(&dest)?;
                        }
                    }
                    other => {
                        return Err(BackendError::Realize(format!(
                            "unsupported archive format `{other}` for `{}`",
                            pkg.name
                        )));
                    }
                }

                if format != "raw" {
                    install_binaries_from_extract(extract_tmp.path(), &stage_bin, pkg)?;
                }
                drop(extract_tmp);

                // Atomic move into content-addressed cache slot.
                let staged_path = stage.keep();
                if let Err(err) = fs::rename(&staged_path, &pkg_dir) {
                    if !bin_dir.is_dir() {
                        let _ignored = fs::remove_dir_all(&staged_path);
                        return Err(BackendError::Io(err));
                    }
                    let _ignored = fs::remove_dir_all(&staged_path);
                }
            }

            patch.path_prepend.push(bin_dir.display().to_string());
            gc_roots.push(pkg_dir);
        }

        Ok(RealizedEnv { patch, gc_roots })
    }
}

fn require_repo<'a>(pkg: &'a AquaPackage, name: &str) -> Result<(&'a str, &'a str), BackendError> {
    let owner = pkg.repo_owner.as_deref().ok_or_else(|| {
        BackendError::Realize(format!("Aqua package `{name}` has no `repo_owner`"))
    })?;
    let repo = pkg.repo_name.as_deref().ok_or_else(|| {
        BackendError::Realize(format!("Aqua package `{name}` has no `repo_name`"))
    })?;
    Ok((owner, repo))
}

fn match_release_tag(
    tags: &[String],
    pkg: &AquaPackage,
    req: &VersionReq,
    name: &str,
) -> Result<(String, String), BackendError> {
    let mut prefixes: Vec<&str> = Vec::new();
    if let Some(ref p) = pkg.version_prefix {
        prefixes.push(p.as_str());
    }
    for ov in &pkg.version_overrides {
        if let Some(ref p) = ov.version_prefix
            && !prefixes.contains(&p.as_str())
        {
            prefixes.push(p.as_str());
        }
    }
    if prefixes.is_empty() {
        prefixes.push("");
    }

    let mut best_stable: Option<(ParsedVersion, String, String)> = None;
    let mut best_any: Option<(ParsedVersion, String, String)> = None;

    for tag in tags {
        let matched_prefix = prefixes
            .iter()
            .copied()
            .find(|p| p.is_empty() || tag.starts_with(p));
        let Some(prefix) = matched_prefix else {
            continue;
        };
        let stripped = tag
            .strip_prefix(prefix)
            .unwrap_or(tag)
            .trim_start_matches('v');
        if !req.matches(stripped) {
            continue;
        }
        let parsed = ParsedVersion::parse(stripped);
        let is_prerelease = parsed.prerelease.is_some();
        if !is_prerelease && best_stable.as_ref().is_none_or(|(cur, _, _)| parsed > *cur) {
            best_stable = Some((parsed.clone(), tag.clone(), stripped.to_owned()));
        }
        if best_any.as_ref().is_none_or(|(cur, _, _)| parsed > *cur) {
            best_any = Some((parsed, tag.clone(), stripped.to_owned()));
        }
    }

    let chosen = if matches!(req, VersionReq::Exact { .. }) {
        best_any
    } else {
        best_stable.or(best_any)
    };

    if let Some((_, tag, ver)) = chosen {
        Ok((tag, ver))
    } else {
        let sample: Vec<&str> = tags.iter().take(5).map(String::as_str).collect();
        Err(BackendError::NoMatchingVersion {
            name: name.to_owned(),
            requested: req.to_string(),
            available: sample.join(", "),
        })
    }
}

fn aqua_cache_slot_key(
    algo: ChecksumAlgo,
    checksum: &str,
    format: &str,
    declared_files: &[(String, Option<String>)],
    pkg: &LockedPackage,
) -> Result<String, BackendError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(algo.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(checksum.as_bytes());
    hasher.update(b"\0");
    hasher.update(format.as_bytes());
    hasher.update(b"\0");
    if declared_files.is_empty() {
        hasher.update(default_binary_name(pkg)?.as_bytes());
    } else {
        for (fname, src) in declared_files {
            hasher.update(fname.as_bytes());
            hasher.update(b"=");
            if let Some(s) = src {
                hasher.update(s.as_bytes());
            }
            hasher.update(b"\0");
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn validate_bin_name(name: &str) -> Result<(), BackendError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(BackendError::Realize(format!(
            "invalid binary file name `{name}`"
        )));
    }
    Ok(())
}

fn validate_relative_path(value: &str) -> Result<(), BackendError> {
    if value.is_empty() || value.contains('\0') {
        return Err(BackendError::Realize(format!(
            "invalid archive path `{value}`"
        )));
    }
    let mut has_component = false;
    for component in Path::new(value).components() {
        match component {
            std::path::Component::Normal(_) => has_component = true,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(BackendError::Realize(format!(
                    "archive path `{value}` escapes extraction directory"
                )));
            }
        }
    }
    if !has_component {
        return Err(BackendError::Realize(format!(
            "invalid archive path `{value}`"
        )));
    }
    Ok(())
}

fn validate_file_mappings(
    pkg: &LockedPackage,
) -> Result<Vec<(String, Option<String>)>, BackendError> {
    let Some(value) = pkg.backend_data.get("files") else {
        return Ok(Vec::new());
    };
    let toml::Value::Array(items) = value else {
        return Err(BackendError::Realize(format!(
            "`{}` has malformed `files` metadata in malm.lock (expected array)",
            pkg.name
        )));
    };
    let mut mappings = Vec::with_capacity(items.len());
    for item in items {
        let toml::Value::Table(table) = item else {
            return Err(BackendError::Realize(format!(
                "`{}` has a malformed `files` entry in malm.lock",
                pkg.name
            )));
        };
        let name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                BackendError::Realize(format!(
                    "`{}` file mapping is missing `name` in malm.lock",
                    pkg.name
                ))
            })?;
        validate_bin_name(name)?;
        let src = table
            .get("src")
            .and_then(toml::Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(ref src) = src {
            validate_relative_path(src)?;
        }
        mappings.push((name.to_owned(), src));
    }
    Ok(mappings)
}

fn default_binary_name(pkg: &LockedPackage) -> Result<String, BackendError> {
    let name = pkg
        .name
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| BackendError::Realize(format!("invalid package name `{}`", pkg.name)))?;
    validate_bin_name(name)?;
    Ok(name.to_owned())
}

fn install_binaries_from_extract(
    extract_dir: &Path,
    stage_bin: &Path,
    pkg: &LockedPackage,
) -> Result<(), BackendError> {
    let declared_files = validate_file_mappings(pkg)?;

    if !declared_files.is_empty() {
        for (bin_name, src_hint) in declared_files {
            let source = if let Some(src) = src_hint {
                let joined = safe_join(extract_dir, Path::new(&src))?;
                let regular =
                    fs::symlink_metadata(&joined).is_ok_and(|meta| meta.file_type().is_file());
                if !regular {
                    return Err(BackendError::Realize(format!(
                        "declared file `{src}` for binary `{bin_name}` not found inside archive for `{}`",
                        pkg.name
                    )));
                }
                Some(joined)
            } else {
                find_file_recursive(extract_dir, &bin_name)
            };
            let Some(src_path) = source else {
                return Err(BackendError::Realize(format!(
                    "binary `{bin_name}` not found inside archive for `{}`",
                    pkg.name
                )));
            };
            let dst = stage_bin.join(&bin_name);
            fs::copy(&src_path, &dst)?;
            make_executable(&dst)?;
        }
        return Ok(());
    }

    // Fallback: look for an executable matching the short package name.
    let default_name = default_binary_name(pkg)?;
    if let Some(found) = find_file_recursive(extract_dir, &default_name) {
        let dst = stage_bin.join(&default_name);
        fs::copy(&found, &dst)?;
        make_executable(&dst)?;
        return Ok(());
    }

    Err(BackendError::Realize(format!(
        "could not locate executable `{default_name}` inside extracted archive for `{}`",
        pkg.name
    )))
}

fn find_file_recursive(dir: &Path, file_name: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    collect_files_recursive(dir, file_name, 0, &mut candidates);
    candidates.sort();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(exec_path) = candidates
            .iter()
            .find(|p| fs::metadata(p).is_ok_and(|m| (m.permissions().mode() & 0o111) != 0))
        {
            return Some(exec_path.clone());
        }
    }
    candidates.into_iter().next()
}

fn collect_files_recursive(dir: &Path, file_name: &str, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 64 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_file() && entry.file_name().to_str() == Some(file_name) {
            out.push(entry.path());
        } else if file_type.is_dir() {
            collect_files_recursive(&entry.path(), file_name, depth + 1, out);
        }
    }
}
