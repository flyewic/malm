//! Aqua Registry backend for `malm` (zero-prerequisite CLI tool installation with checksum verification).

#![forbid(unsafe_code)]

mod extract;
mod platform;
mod registry;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs;
use std::path::PathBuf;

use log::{debug, warn};
use malm_backend::artifact::{
    ChecksumAlgo, build_http_agent, download_and_verify, ensure_https_url, is_valid_hex_digest,
    parse_checksum_file,
};
use malm_backend::{
    Backend, BackendDiagnostic, BackendError, RealizeRequest, RealizedEnv, ResolveContext,
    SearchResult,
};
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::version::VersionReq;
use serde::Deserialize;
use ureq::Agent;

use crate::extract::{
    stage_archive_to_cache, validate_bin_name, validate_file_mappings, validate_relative_path,
};
use crate::platform::{
    aqua_cache_slot_key, build_platform_table, extract_platform_table, is_safe_reuse_tag,
    is_supported_format, match_release_tag, preserve_existing_platforms, require_repo,
    validate_locked_package,
};
use crate::registry::{
    RegistryFreshness, current_go_os_arch, find_package, load_registry, render_asset,
};

/// Maximum GitHub API JSON response size (16 MiB).
const MAX_GITHUB_BODY_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum upstream checksum file size (2 MiB).
const MAX_CHECKSUM_BODY_BYTES: u64 = 2 * 1024 * 1024;

/// Target platforms resolved into cross-platform `malm.lock` entries for Aqua packages.
const TARGET_PLATFORMS: &[(&str, &str)] = &[
    ("linux", "amd64"),
    ("linux", "arm64"),
    ("darwin", "amd64"),
    ("darwin", "arm64"),
];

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

    fn fetch_checksum_body(
        &self,
        url: &str,
        cache: &mut BTreeMap<String, Result<String, String>>,
    ) -> Result<String, BackendError> {
        if let Some(cached) = cache.get(url) {
            return cached.clone().map_err(BackendError::Index);
        }
        ensure_https_url(url)?;
        let fetched = self
            .agent
            .get(url)
            .call()
            .map_err(|err| format!("checksum download failed for `{url}`: {err}"))
            .and_then(|mut resp| {
                resp.body_mut()
                    .with_config()
                    .limit(MAX_CHECKSUM_BODY_BYTES)
                    .read_to_string()
                    .map_err(|err| format!("failed to read checksum file: {err}"))
            });
        cache.insert(url.to_owned(), fetched.clone());
        fetched.map_err(BackendError::Index)
    }

    fn fetch_upstream_checksum(
        &self,
        url: &str,
        asset_name: &str,
        algo: ChecksumAlgo,
        cache: &mut BTreeMap<String, Result<String, String>>,
    ) -> Result<Option<String>, BackendError> {
        let body = self.fetch_checksum_body(url, cache)?;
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

    fn has_host_platform(&self, pkg: &LockedPackage) -> bool {
        let (goos, goarch) = current_go_os_arch();
        let current_sys = format!("{goos}-{goarch}");
        matches!(extract_platform_table(pkg, &current_sys), Ok(Some(_)))
    }

    fn validate_locked(&self, pkg: &LockedPackage) -> Vec<BackendDiagnostic> {
        validate_locked_package(pkg)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "resolves tags, multi-platform assets, checksums, and lock metadata in one transaction"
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
                "backend `aqua` only supports `[tools]`, not `[libraries]` (for `{name}`, use `backend = \"nix\"`)"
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
        let canonical = pkg.canonical_name();

        let existing_entry = ctx.existing_lock.and_then(|lock| {
            lock.get(kind, name).filter(|entry| {
                entry.backend == self.name()
                    && entry
                        .backend_data
                        .get("package")
                        .and_then(toml::Value::as_str)
                        == Some(canonical.as_str())
            })
        });

        let (matched_tag, resolved_version) = if !ctx.refresh
            && let Some(existing) = existing_entry
            && existing.requested == req.to_string()
            && req.matches(&existing.resolved_version)
            && let Some(tag) = existing
                .backend_data
                .get("tag")
                .and_then(toml::Value::as_str)
            && is_safe_reuse_tag(tag, pkg, &existing.resolved_version)
        {
            (tag.to_owned(), existing.resolved_version.clone())
        } else {
            let (owner, repo) = require_repo(pkg, name)?;
            let tags = self.fetch_github_versions(owner, repo, pkg.version_source.as_deref())?;
            match_release_tag(&tags, pkg, req, name)?
        };

        let existing_platforms = if ctx.refresh {
            toml::Table::new()
        } else {
            preserve_existing_platforms(name, existing_entry, &matched_tag)
        };
        let mut platforms = toml::Table::new();
        let (host_goos, host_goarch) = current_go_os_arch();
        let host_sys = format!("{host_goos}-{host_goarch}");
        let mut checksum_cache: BTreeMap<String, Result<String, String>> = BTreeMap::new();

        let mut targets: Vec<(&str, &str)> = TARGET_PLATFORMS.to_vec();
        if !targets.contains(&(host_goos, host_goarch)) {
            targets.push((host_goos, host_goarch));
        }

        let mut target_keys = Vec::with_capacity(targets.len());
        for (goos, goarch) in targets {
            let sys = format!("{goos}-{goarch}");
            target_keys.push(sys.clone());
            let is_host = sys == host_sys;
            let rendered = match render_asset(pkg, &matched_tag, goos, goarch) {
                Ok(rendered) => rendered,
                Err(err) if is_host => return Err(err),
                Err(err) => {
                    debug!("aqua: skipping `{name}` on `{sys}`: {err}");
                    continue;
                }
            };
            if !is_supported_format(&rendered.format) {
                if is_host {
                    return Err(BackendError::Realize(format!(
                        "unsupported archive format `{}` for `{name}`",
                        rendered.format
                    )));
                }
                debug!(
                    "aqua: skipping `{name}` on `{sys}` (unsupported format `{}`)",
                    rendered.format
                );
                continue;
            }
            if let Err(err) = ensure_https_url(&rendered.url) {
                if is_host {
                    return Err(err);
                }
                debug!("aqua: skipping `{name}` on `{sys}` (non-HTTPS URL): {err}");
                continue;
            }
            let mut files_valid = true;
            for (file_name, src) in &rendered.files {
                if let Err(err) = validate_bin_name(file_name) {
                    if is_host {
                        return Err(err);
                    }
                    files_valid = false;
                    break;
                }
                if let Some(src) = src
                    && let Err(err) = validate_relative_path(src)
                {
                    if is_host {
                        return Err(err);
                    }
                    files_valid = false;
                    break;
                }
            }
            if !files_valid {
                continue;
            }

            // Declared upstream checksums are fail-closed for the host; TOFU only hashes the host
            // binary so we don't download every platform's tarball on resolve.
            let (algo, checksum, checksum_source) = if let Some(ref cs_url) = rendered.checksum_url
            {
                let upstream = self.fetch_upstream_checksum(
                    cs_url,
                    &rendered.asset_name,
                    rendered.checksum_algo,
                    &mut checksum_cache,
                );
                match upstream {
                    Ok(Some(hex)) => {
                        debug!(
                            "aqua: verified upstream {} for `{name}` ({sys})",
                            rendered.checksum_algo.as_str()
                        );
                        (rendered.checksum_algo, hex, "upstream")
                    }
                    Ok(None) if is_host => {
                        return Err(BackendError::Index(format!(
                            "upstream checksum file `{cs_url}` for `{name}` did not contain `{}`",
                            rendered.asset_name
                        )));
                    }
                    Ok(None) => {
                        debug!(
                            "aqua: upstream checksum file `{cs_url}` for `{name}` omitted `{}` ({sys})",
                            rendered.asset_name
                        );
                        continue;
                    }
                    Err(err) if is_host => return Err(err),
                    Err(err) => {
                        debug!("aqua: checksum fetch failed for `{name}` on `{sys}`: {err}");
                        if let Some(existing_val) = existing_platforms.get(&sys)
                            && existing_val
                                .as_table()
                                .and_then(|t| t.get("url"))
                                .and_then(toml::Value::as_str)
                                == Some(rendered.url.as_str())
                        {
                            platforms.insert(sys, existing_val.clone());
                        }
                        continue;
                    }
                }
            } else if is_host {
                warn!(
                    "aqua: no upstream checksum found for `{name}@{resolved_version}`; computing TOFU sha256"
                );
                let tmp_dir = self.cache_dir.join("aqua").join(".tmp");
                let (_tmp, tofu_hex) = download_and_verify(
                    &self.agent,
                    &rendered.url,
                    ChecksumAlgo::Sha256,
                    None,
                    &tmp_dir,
                )?;
                (ChecksumAlgo::Sha256, tofu_hex, "tofu")
            } else {
                // Non-host platform with no upstream checksum: keep an existing valid TOFU pin
                // only if its locked URL still matches the rendered asset URL.
                if let Some(existing_val) = existing_platforms.get(&sys)
                    && existing_val
                        .as_table()
                        .and_then(|t| t.get("url"))
                        .and_then(toml::Value::as_str)
                        == Some(rendered.url.as_str())
                {
                    platforms.insert(sys, existing_val.clone());
                }
                continue;
            };

            let plat_table = build_platform_table(
                &rendered.url,
                &rendered.asset_name,
                &rendered.format,
                algo,
                &checksum,
                checksum_source,
                &rendered.files,
            );
            platforms.insert(sys, toml::Value::Table(plat_table));
        }

        // Preserve any valid non-target platforms (e.g. windows-amd64, freebsd-amd64) when not refreshing.
        if !ctx.refresh {
            for (sys, val) in existing_platforms {
                if !target_keys.contains(&sys) && !platforms.contains_key(&sys) {
                    platforms.insert(sys, val);
                }
            }
        }

        let mut backend_data = toml::Table::new();
        backend_data.insert("package".to_owned(), toml::Value::String(canonical));
        backend_data.insert("tag".to_owned(), toml::Value::String(matched_tag));
        backend_data.insert("platforms".to_owned(), toml::Value::Table(platforms));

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

    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        let mut patch = EnvPatch::default();
        let mut gc_roots = Vec::new();
        let aqua_root = req.cache_dir.join("aqua");
        fs::create_dir_all(&aqua_root)?;

        let (goos, goarch) = current_go_os_arch();
        let current_sys = format!("{goos}-{goarch}");

        for pkg in req.packages {
            let plat_table = extract_platform_table(pkg, &current_sys)?.ok_or_else(|| {
                BackendError::UnsupportedPlatform {
                    name: pkg.name.clone(),
                    version: pkg.resolved_version.clone(),
                    system: current_sys.clone(),
                }
            })?;
            let url = plat_table
                .get("url")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| {
                    BackendError::Realize(format!("`{}` missing locked `url`", pkg.name))
                })?;
            ensure_https_url(url)?;
            let algo = match plat_table.get("algo").and_then(toml::Value::as_str) {
                Some("sha512") => ChecksumAlgo::Sha512,
                Some("sha256") | None => ChecksumAlgo::Sha256,
                Some(other) => {
                    return Err(BackendError::Realize(format!(
                        "`{}` has unsupported checksum algorithm `{other}`",
                        pkg.name
                    )));
                }
            };
            let checksum = plat_table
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
            let format = plat_table
                .get("format")
                .and_then(toml::Value::as_str)
                .unwrap_or("raw");
            if !is_supported_format(format) {
                return Err(BackendError::Realize(format!(
                    "unsupported archive format `{format}` for `{}`",
                    pkg.name
                )));
            }
            let declared_files = validate_file_mappings(&pkg.name, plat_table)?;
            let slot_key = aqua_cache_slot_key(algo, &checksum, format, &declared_files, pkg)?;
            let pkg_dir = aqua_root.join(&slot_key);
            let bin_dir = pkg_dir.join("bin");

            if !bin_dir.is_dir() {
                let tmp_dl_dir = aqua_root.join(".tmp");
                let (archive_tmp, _verified) =
                    download_and_verify(&self.agent, url, algo, Some(&checksum), &tmp_dl_dir)?;
                stage_archive_to_cache(
                    &aqua_root,
                    archive_tmp.path(),
                    format,
                    pkg,
                    &declared_files,
                    &pkg_dir,
                    &bin_dir,
                )?;
            }

            patch.path_prepend.push(bin_dir.display().to_string());
            gc_roots.push(pkg_dir);
        }

        Ok(RealizedEnv { patch, gc_roots })
    }
}
