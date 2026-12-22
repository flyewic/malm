//! Aqua Registry backend for `malm` (zero-prerequisite CLI tool installation with checksum verification).

#![forbid(unsafe_code)]

mod registry;

use std::collections::BTreeMap;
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

        let (goos, goarch) = current_go_os_arch();
        let current_sys = format!("{goos}-{goarch}");

        if let Some(platforms_val) = pkg.backend_data.get("platforms") {
            let Some(platforms) = platforms_val.as_table() else {
                diags.push(BackendDiagnostic::error(
                    "invalid_platforms",
                    format!(
                        "`{}` has malformed `platforms` metadata in malm.lock (expected table)",
                        pkg.name
                    ),
                ));
                return diags;
            };
            if !platforms.contains_key(&current_sys) {
                diags.push(BackendDiagnostic::error(
                    "missing_platform",
                    format!(
                        "`{}` has no locked Aqua metadata for current host `{current_sys}` (run `malm install`)",
                        pkg.name
                    ),
                ));
            }
            for (sys, val) in platforms {
                let Some(table) = val.as_table() else {
                    diags.push(BackendDiagnostic::error(
                        "invalid_platforms",
                        format!(
                            "`{}` has malformed platform entry `{sys}` in malm.lock",
                            pkg.name
                        ),
                    ));
                    continue;
                };
                validate_platform_table(&pkg.name, Some(sys), table, &mut diags);
            }
            return diags;
        }

        // Legacy single-platform lockfile format.
        validate_platform_table(&pkg.name, None, &pkg.backend_data, &mut diags);
        match pkg.backend_data.get("system") {
            None => {}
            Some(toml::Value::String(locked_sys)) if locked_sys == &current_sys => {}
            Some(toml::Value::String(locked_sys)) => {
                diags.push(BackendDiagnostic::error(
                    "wrong_platform",
                    format!(
                        "`{}` is locked for `{locked_sys}` but current host is `{current_sys}` (run `malm install`)",
                        pkg.name
                    ),
                ));
            }
            Some(_) => {
                diags.push(BackendDiagnostic::error(
                    "invalid_system",
                    format!(
                        "`{}` has non-string `system` metadata in malm.lock",
                        pkg.name
                    ),
                ));
            }
        }

        diags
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

    #[expect(
        clippy::too_many_lines,
        reason = "validates lock metadata and stages verified archives for every package"
    )]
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
            if !matches!(format, "raw" | "tar.gz" | "tgz" | "zip") {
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
                    install_binaries_from_extract(
                        extract_tmp.path(),
                        &stage_bin,
                        pkg,
                        &declared_files,
                    )?;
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

fn extract_platform_table<'a>(
    pkg: &'a LockedPackage,
    current_sys: &str,
) -> Result<Option<&'a toml::Table>, BackendError> {
    if let Some(platforms_val) = pkg.backend_data.get("platforms") {
        let platforms = platforms_val.as_table().ok_or_else(|| {
            BackendError::Realize(format!(
                "`{}` has malformed `platforms` metadata in malm.lock (expected table)",
                pkg.name
            ))
        })?;
        return match platforms.get(current_sys) {
            Some(toml::Value::Table(table)) => Ok(Some(table)),
            Some(_) => Err(BackendError::Realize(format!(
                "`{}` has malformed platform entry `{current_sys}` in malm.lock",
                pkg.name
            ))),
            None => Ok(None),
        };
    }

    // Legacy single-platform lockfile fallback.
    match pkg.backend_data.get("system") {
        None => Ok(Some(&pkg.backend_data)),
        Some(toml::Value::String(locked_sys)) if locked_sys == current_sys => {
            Ok(Some(&pkg.backend_data))
        }
        Some(toml::Value::String(_)) => Ok(None),
        Some(_) => Err(BackendError::Realize(format!(
            "`{}` has non-string `system` metadata in malm.lock",
            pkg.name
        ))),
    }
}

fn is_valid_platform_table(pkg_name: &str, sys: &str, table: &toml::Table) -> bool {
    let mut diags = Vec::new();
    validate_platform_table(pkg_name, Some(sys), table, &mut diags);
    diags
        .iter()
        .all(|d| d.severity != malm_backend::DiagnosticSeverity::Error)
}

fn preserve_existing_platforms(
    pkg_name: &str,
    existing: Option<&LockedPackage>,
    matched_tag: &str,
) -> toml::Table {
    let Some(entry) = existing else {
        return toml::Table::new();
    };
    if entry.backend_data.get("tag").and_then(toml::Value::as_str) != Some(matched_tag) {
        return toml::Table::new();
    }
    if let Some(platforms) = entry
        .backend_data
        .get("platforms")
        .and_then(toml::Value::as_table)
    {
        let mut valid = toml::Table::new();
        for (sys, val) in platforms {
            if let Some(tbl) = val.as_table()
                && is_valid_platform_table(pkg_name, sys, tbl)
            {
                valid.insert(sys.clone(), toml::Value::Table(tbl.clone()));
            }
        }
        return valid;
    }
    // Migrate a legacy single-platform lock entry for the same tag into `platforms.<system>`.
    if let Some(sys) = entry
        .backend_data
        .get("system")
        .and_then(toml::Value::as_str)
    {
        let mut migrated = toml::Table::new();
        for key in [
            "url",
            "asset",
            "format",
            "algo",
            "checksum",
            "checksum_source",
            "files",
        ] {
            if let Some(val) = entry.backend_data.get(key) {
                migrated.insert(key.to_owned(), val.clone());
            }
        }
        if is_valid_platform_table(pkg_name, sys, &migrated) {
            let mut out = toml::Table::new();
            out.insert(sys.to_owned(), toml::Value::Table(migrated));
            return out;
        }
    }
    toml::Table::new()
}

fn build_platform_table(
    url: &str,
    asset: &str,
    format: &str,
    algo: ChecksumAlgo,
    checksum: &str,
    checksum_source: &str,
    files: &[(String, Option<String>)],
) -> toml::Table {
    let mut table = toml::Table::new();
    table.insert("url".to_owned(), toml::Value::String(url.to_owned()));
    table.insert("asset".to_owned(), toml::Value::String(asset.to_owned()));
    table.insert("format".to_owned(), toml::Value::String(format.to_owned()));
    table.insert(
        "algo".to_owned(),
        toml::Value::String(algo.as_str().to_owned()),
    );
    table.insert(
        "checksum".to_owned(),
        toml::Value::String(checksum.to_owned()),
    );
    table.insert(
        "checksum_source".to_owned(),
        toml::Value::String(checksum_source.to_owned()),
    );
    if !files.is_empty() {
        let file_arr: Vec<toml::Value> = files
            .iter()
            .map(|(fname, src)| {
                let mut tbl = toml::Table::new();
                tbl.insert("name".to_owned(), toml::Value::String(fname.clone()));
                if let Some(s) = src {
                    tbl.insert("src".to_owned(), toml::Value::String(s.clone()));
                }
                toml::Value::Table(tbl)
            })
            .collect();
        table.insert("files".to_owned(), toml::Value::Array(file_arr));
    }
    table
}

fn is_supported_format(format: &str) -> bool {
    matches!(format, "raw" | "tar.gz" | "tgz" | "zip")
}

/// Validates a locked release `tag` before reusing it on another platform to prevent URL path
/// traversal (e.g. `../../attacker/repo`) or silent version downgrade.
fn is_safe_reuse_tag(tag: &str, pkg: &AquaPackage, expected_version: &str) -> bool {
    if tag.is_empty()
        || tag.contains("..")
        || tag.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%')
        })
    {
        return false;
    }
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
    prefixes.into_iter().any(|prefix| {
        (prefix.is_empty() || tag.starts_with(prefix))
            && tag
                .strip_prefix(prefix)
                .unwrap_or(tag)
                .trim_start_matches('v')
                == expected_version
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "validates format, URL, checksum, TOFU warning, and files for one Aqua platform entry"
)]
fn validate_platform_table(
    pkg_name: &str,
    platform: Option<&str>,
    table: &toml::Table,
    diags: &mut Vec<BackendDiagnostic>,
) {
    let scope = match platform {
        Some(sys) => format!("`{pkg_name}` ({sys})"),
        None => format!("`{pkg_name}`"),
    };
    if let Some(fmt_val) = table.get("format") {
        match fmt_val.as_str() {
            Some(fmt) if is_supported_format(fmt) => {}
            Some(bad) => diags.push(BackendDiagnostic::error(
                "unsupported_format",
                format!("{scope} has unsupported archive format `{bad}` in malm.lock"),
            )),
            None => diags.push(BackendDiagnostic::error(
                "unsupported_format",
                format!("{scope} has non-string `format` metadata in malm.lock"),
            )),
        }
    }
    let url = table.get("url").and_then(toml::Value::as_str);
    match url {
        Some(u) if u.starts_with("https://") => {}
        Some(u) => diags.push(BackendDiagnostic::error(
            "insecure_url",
            format!("{scope} has non-HTTPS locked URL `{u}`"),
        )),
        None => diags.push(BackendDiagnostic::error(
            "missing_url",
            format!("{scope} is missing locked `url` in malm.lock"),
        )),
    }

    let algo = match table.get("algo").and_then(toml::Value::as_str) {
        Some("sha512") => ChecksumAlgo::Sha512,
        Some("sha256") | None => ChecksumAlgo::Sha256,
        Some(other) => {
            diags.push(BackendDiagnostic::error(
                "invalid_algo",
                format!("{scope} has unsupported checksum algorithm `{other}` in malm.lock"),
            ));
            ChecksumAlgo::Sha256
        }
    };
    let checksum = table.get("checksum").and_then(toml::Value::as_str);
    match checksum {
        Some(hex) if is_valid_hex_digest(algo, hex) => {}
        Some(bad) => diags.push(BackendDiagnostic::error(
            "invalid_checksum",
            format!(
                "{scope} has invalid {} digest `{bad}` in malm.lock",
                algo.as_str()
            ),
        )),
        None => diags.push(BackendDiagnostic::error(
            "missing_checksum",
            format!(
                "{scope} is missing a pinned checksum in malm.lock (run `malm update {pkg_name}`)"
            ),
        )),
    }

    if table.get("checksum_source").and_then(toml::Value::as_str) == Some("tofu") {
        diags.push(BackendDiagnostic::warning(
            "tofu_checksum",
            format!(
                "{scope} has no upstream checksum file; digest was pinned via trust-on-first-use (TOFU)"
            ),
        ));
    }

    match table.get("files") {
        None => {}
        Some(toml::Value::Array(items)) => {
            for item in items {
                let Some(entry) = item.as_table() else {
                    diags.push(BackendDiagnostic::error(
                        "invalid_files",
                        format!("{scope} has a malformed `files` entry in malm.lock"),
                    ));
                    continue;
                };
                match entry.get("name").and_then(toml::Value::as_str) {
                    Some(name) if validate_bin_name(name).is_ok() => {}
                    Some(name) => diags.push(BackendDiagnostic::error(
                        "invalid_file_name",
                        format!("{scope} has unsafe binary name `{name}` in malm.lock"),
                    )),
                    None => diags.push(BackendDiagnostic::error(
                        "invalid_files",
                        format!("{scope} file mapping is missing `name` in malm.lock"),
                    )),
                }
                if let Some(src) = entry.get("src").and_then(toml::Value::as_str)
                    && validate_relative_path(src).is_err()
                {
                    diags.push(BackendDiagnostic::error(
                        "invalid_file_src",
                        format!("{scope} has unsafe file `src` path `{src}` in malm.lock"),
                    ));
                }
            }
        }
        Some(_) => diags.push(BackendDiagnostic::error(
            "invalid_files",
            format!("{scope} has malformed `files` metadata in malm.lock (expected array)"),
        )),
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
    pkg_name: &str,
    table: &toml::Table,
) -> Result<Vec<(String, Option<String>)>, BackendError> {
    let Some(value) = table.get("files") else {
        return Ok(Vec::new());
    };
    let toml::Value::Array(items) = value else {
        return Err(BackendError::Realize(format!(
            "`{pkg_name}` has malformed `files` metadata in malm.lock (expected array)"
        )));
    };
    let mut mappings = Vec::with_capacity(items.len());
    for item in items {
        let toml::Value::Table(entry) = item else {
            return Err(BackendError::Realize(format!(
                "`{pkg_name}` has a malformed `files` entry in malm.lock"
            )));
        };
        let name = entry
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                BackendError::Realize(format!(
                    "`{pkg_name}` file mapping is missing `name` in malm.lock"
                ))
            })?;
        validate_bin_name(name)?;
        let src = entry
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
    declared_files: &[(String, Option<String>)],
) -> Result<(), BackendError> {
    if !declared_files.is_empty() {
        for (bin_name, src_hint) in declared_files {
            let source = if let Some(src) = src_hint {
                let joined = safe_join(extract_dir, Path::new(src))?;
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
                find_file_recursive(extract_dir, bin_name)
            };
            let Some(src_path) = source else {
                return Err(BackendError::Realize(format!(
                    "binary `{bin_name}` not found inside archive for `{}`",
                    pkg.name
                )));
            };
            let dst = stage_bin.join(bin_name);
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

#[cfg(test)]
mod tests {
    use malm_backend::Backend as _;
    use malm_backend::artifact::ChecksumAlgo;
    use malm_core::lockfile::{LockedPackage, PackageKind};

    use super::{
        AquaBackend, build_platform_table, extract_platform_table, preserve_existing_platforms,
    };
    use crate::registry::current_go_os_arch;

    const SHA256_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA256_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn validates_and_extracts_multi_platform_aqua_locks() {
        let (goos, goarch) = current_go_os_arch();
        let host_sys = format!("{goos}-{goarch}");
        let other_sys = if host_sys == "linux-amd64" {
            "darwin-arm64"
        } else {
            "linux-amd64"
        };

        let mut platforms = toml::Table::new();
        platforms.insert(
            host_sys.clone(),
            toml::Value::Table(build_platform_table(
                "https://example.com/tool-host.tar.gz",
                "tool-host.tar.gz",
                "tar.gz",
                ChecksumAlgo::Sha256,
                SHA256_A,
                "upstream",
                &[("rg".to_owned(), Some("bin/rg".to_owned()))],
            )),
        );
        platforms.insert(
            other_sys.to_owned(),
            toml::Value::Table(build_platform_table(
                "https://example.com/tool-other.tar.gz",
                "tool-other.tar.gz",
                "tar.gz",
                ChecksumAlgo::Sha256,
                SHA256_B,
                "upstream",
                &[],
            )),
        );

        let mut backend_data = toml::Table::new();
        backend_data.insert(
            "package".to_owned(),
            toml::Value::String("BurntSushi/ripgrep".to_owned()),
        );
        backend_data.insert("tag".to_owned(), toml::Value::String("14.1.0".to_owned()));
        backend_data.insert("platforms".to_owned(), toml::Value::Table(platforms));

        let pkg = LockedPackage {
            name: "ripgrep".to_owned(),
            kind: PackageKind::Tool,
            backend: "aqua".to_owned(),
            requested: "14.1".to_owned(),
            resolved_version: "14.1.0".to_owned(),
            backend_data,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let backend = AquaBackend::new(tmp.path().to_path_buf());
        assert!(backend.has_host_platform(&pkg));
        assert_eq!(backend.validate_locked(&pkg), []);

        let host_tbl = extract_platform_table(&pkg, &host_sys).unwrap().unwrap();
        assert_eq!(host_tbl["checksum"].as_str(), Some(SHA256_A));
        let other_tbl = extract_platform_table(&pkg, other_sys).unwrap().unwrap();
        assert_eq!(other_tbl["checksum"].as_str(), Some(SHA256_B));

        // Preserves existing platforms for matching tag, drops on tag change.
        let preserved = preserve_existing_platforms("ripgrep", Some(&pkg), "14.1.0");
        assert!(preserved.contains_key(&host_sys));
        assert!(preserved.contains_key(other_sys));
        assert!(preserve_existing_platforms("ripgrep", Some(&pkg), "15.0.0").is_empty());

        // Drops tampered/invalid preserved entries (e.g. non-HTTPS URL).
        let mut tampered = pkg.clone();
        tampered.backend_data["platforms"]
            .as_table_mut()
            .unwrap()
            .get_mut(other_sys)
            .unwrap()
            .as_table_mut()
            .unwrap()
            .insert(
                "url".to_owned(),
                toml::Value::String("http://evil.example/bin".to_owned()),
            );
        let cleaned = preserve_existing_platforms("ripgrep", Some(&tampered), "14.1.0");
        assert!(cleaned.contains_key(&host_sys));
        assert!(!cleaned.contains_key(other_sys));
    }

    #[test]
    fn flags_missing_host_platform_and_migrates_legacy_single_platform_lock() {
        let (goos, goarch) = current_go_os_arch();
        let host_sys = format!("{goos}-{goarch}");
        let other_sys = if host_sys == "linux-amd64" {
            "darwin-arm64"
        } else {
            "linux-amd64"
        };

        let mut legacy_data = build_platform_table(
            "https://example.com/tool-other.tar.gz",
            "tool-other.tar.gz",
            "tar.gz",
            ChecksumAlgo::Sha256,
            SHA256_B,
            "tofu",
            &[],
        );
        legacy_data.insert("tag".to_owned(), toml::Value::String("1.0.0".to_owned()));
        legacy_data.insert(
            "system".to_owned(),
            toml::Value::String(other_sys.to_owned()),
        );
        let legacy_pkg = LockedPackage {
            name: "mytool".to_owned(),
            kind: PackageKind::Tool,
            backend: "aqua".to_owned(),
            requested: "1.0".to_owned(),
            resolved_version: "1.0.0".to_owned(),
            backend_data: legacy_data,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let backend = AquaBackend::new(tmp.path().to_path_buf());
        assert!(!backend.has_host_platform(&legacy_pkg));
        let diags = backend.validate_locked(&legacy_pkg);
        assert!(diags.iter().any(|d| d.code == "wrong_platform"));

        // Migrating a legacy entry for the same tag preserves the other platform under `platforms`.
        let migrated = preserve_existing_platforms("mytool", Some(&legacy_pkg), "1.0.0");
        assert!(migrated.contains_key(other_sys));
        assert_eq!(migrated[other_sys]["checksum"].as_str(), Some(SHA256_B));

        // Non-string legacy `system` is rejected rather than silently accepted.
        let mut bad_sys = legacy_pkg;
        bad_sys
            .backend_data
            .insert("system".to_owned(), toml::Value::Integer(42));
        assert!(!backend.has_host_platform(&bad_sys));
        assert!(
            backend
                .validate_locked(&bad_sys)
                .iter()
                .any(|d| d.code == "invalid_system")
        );

        // Multi-platform entry missing host platform + unsupported format + TOFU warning.
        let mut bad_plats = toml::Table::new();
        bad_plats.insert(
            other_sys.to_owned(),
            toml::Value::Table(build_platform_table(
                "https://example.com/tool.tar.xz",
                "tool.tar.xz",
                "tar.xz",
                ChecksumAlgo::Sha256,
                SHA256_B,
                "tofu",
                &[],
            )),
        );
        let mut mp_data = toml::Table::new();
        mp_data.insert("platforms".to_owned(), toml::Value::Table(bad_plats));
        let mp_pkg = LockedPackage {
            name: "mytool".to_owned(),
            kind: PackageKind::Tool,
            backend: "aqua".to_owned(),
            requested: "1.0".to_owned(),
            resolved_version: "1.0.0".to_owned(),
            backend_data: mp_data,
        };
        assert!(!backend.has_host_platform(&mp_pkg));
        let mp_diags = backend.validate_locked(&mp_pkg);
        assert!(mp_diags.iter().any(|d| d.code == "missing_platform"));
        assert!(mp_diags.iter().any(|d| d.code == "unsupported_format"));
        assert!(mp_diags.iter().any(|d| d.code == "tofu_checksum"));

        // Safe reuse tag rejects traversal and version downgrade.
        let dummy_pkg: crate::registry::AquaPackage =
            serde_yaml_ng::from_str("type: github_release\nrepo_owner: a\nrepo_name: b\n").unwrap();
        assert!(super::is_safe_reuse_tag("v1.2.3", &dummy_pkg, "1.2.3"));
        assert!(!super::is_safe_reuse_tag(
            "../../../../evil/repo/releases/download/v1",
            &dummy_pkg,
            "1.2.3"
        ));
        assert!(!super::is_safe_reuse_tag("v0.1.0", &dummy_pkg, "1.2.3"));
        assert!(!super::is_safe_reuse_tag(
            "v1.2.3?evil=1",
            &dummy_pkg,
            "1.2.3"
        ));
        assert!(!super::is_safe_reuse_tag("v1.2.3%2f", &dummy_pkg, "1.2.3"));
    }

    #[test]
    fn rejects_malformed_platforms_and_non_table_entries() {
        let (goos, goarch) = current_go_os_arch();
        let host_sys = format!("{goos}-{goarch}");
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = AquaBackend::new(tmp.path().to_path_buf());

        let mut bad_plats_data = toml::Table::new();
        bad_plats_data.insert("platforms".to_owned(), toml::Value::Integer(7));
        let bad_plats_pkg = LockedPackage {
            name: "mytool".to_owned(),
            kind: PackageKind::Tool,
            backend: "aqua".to_owned(),
            requested: "1.0".to_owned(),
            resolved_version: "1.0.0".to_owned(),
            backend_data: bad_plats_data,
        };
        assert!(!backend.has_host_platform(&bad_plats_pkg));
        assert!(extract_platform_table(&bad_plats_pkg, &host_sys).is_err());
        assert!(
            backend
                .validate_locked(&bad_plats_pkg)
                .iter()
                .any(|d| d.code == "invalid_platforms")
        );

        let mut bad_entry_plats = toml::Table::new();
        bad_entry_plats.insert(host_sys.clone(), toml::Value::String("oops".to_owned()));
        let mut bad_entry_data = toml::Table::new();
        bad_entry_data.insert("platforms".to_owned(), toml::Value::Table(bad_entry_plats));
        let bad_entry_pkg = LockedPackage {
            name: "mytool".to_owned(),
            kind: PackageKind::Tool,
            backend: "aqua".to_owned(),
            requested: "1.0".to_owned(),
            resolved_version: "1.0.0".to_owned(),
            backend_data: bad_entry_data,
        };
        assert!(!backend.has_host_platform(&bad_entry_pkg));
        assert!(extract_platform_table(&bad_entry_pkg, &host_sys).is_err());
        assert!(
            backend
                .validate_locked(&bad_entry_pkg)
                .iter()
                .any(|d| d.code == "invalid_platforms")
        );
    }
}
