//! Homebrew Bottle backend for `malm` (verified OCI bottle pouring from Homebrew Formulae API).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use log::debug;
use malm_backend::artifact::{
    ChecksumAlgo, build_http_agent, download_and_verify, ensure_https_url, extract_tar_gz,
    is_valid_hex_digest,
};
use malm_backend::{
    Backend, BackendDiagnostic, BackendError, RealizeRequest, RealizedEnv, ResolveContext,
    SearchResult,
};
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::version::VersionReq;
use serde::Deserialize;
use tempfile::TempDir;
use ureq::Agent;

/// Homebrew Formulae full index endpoint (cached locally for `malm search`).
const BREW_INDEX_URL: &str = "https://formulae.brew.sh/api/formula.json";

/// Homebrew Formulae single-formula endpoint prefix.
const BREW_FORMULA_BASE: &str = "https://formulae.brew.sh/api/formula";

/// Local cache TTL for the full Homebrew formula index (24 hours).
const INDEX_TTL: Duration = Duration::from_hours(24);

/// Standard Linuxbrew prefix hardcoded in some bottle scripts.
const LINUXBREW_PREFIX: &str = "/home/linuxbrew/.linuxbrew";

/// Marker written inside an extracted bottle after successful relocation.
const RELOCATION_MARKER: &str = ".malm-relocated-v2";

/// Maximum file size treated as text during placeholder rewriting (8 MiB).
const MAX_RELOCATE_TEXT_BYTES: u64 = 8 * 1024 * 1024;

/// Homebrew bottle backend (`backend = "brew"`).
///
/// Resolves versions and SHA-256 bottle digests from the official Homebrew Formulae JSON API
/// and pours verified bottles from `ghcr.io` into an isolated `~/.cache/malm/brew/<sha256>`
/// prefix without requiring the `brew` CLI on the host.
pub struct BrewBackend {
    cache_dir: PathBuf,
    agent: Agent,
}

impl fmt::Debug for BrewBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrewBackend")
            .field("cache_dir", &self.cache_dir)
            .finish_non_exhaustive()
    }
}

impl BrewBackend {
    /// Creates a new Homebrew bottle backend caching index and bottles under `cache_dir`.
    pub fn new(cache_dir: PathBuf) -> Self {
        Self {
            cache_dir,
            agent: build_http_agent(),
        }
    }

    fn fetch_formula(&self, name: &str) -> Result<BrewFormula, BackendError> {
        let encoded = encode_formula_name(name);
        let url = format!("{BREW_FORMULA_BASE}/{encoded}.json");
        let mut resp = self.agent.get(&url).call().map_err(|err| {
            if err.to_string().contains("404") {
                BackendError::PackageNotFound {
                    backend: self.name().to_owned(),
                    name: name.to_owned(),
                }
            } else {
                BackendError::Index(format!("Homebrew API request failed for `{name}`: {err}"))
            }
        })?;
        resp.body_mut()
            .read_json()
            .map_err(|err| BackendError::Index(format!("invalid Homebrew formula JSON: {err}")))
    }

    fn load_search_index(&self) -> Result<Vec<BrewIndexEntry>, BackendError> {
        let index_path = self
            .cache_dir
            .join("index")
            .join("brew")
            .join("formula.json");
        let raw = if is_fresh(&index_path) {
            fs::read_to_string(&index_path)?
        } else {
            let mut resp = self.agent.get(BREW_INDEX_URL).call().map_err(|err| {
                BackendError::Index(format!("failed to fetch Homebrew formula index: {err}"))
            })?;
            let text = resp
                .body_mut()
                .with_config()
                .limit(64 * 1024 * 1024)
                .read_to_string()
                .map_err(|err| {
                    BackendError::Index(format!("failed to read Homebrew formula index: {err}"))
                })?;
            if let Some(parent) = index_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let _ignored = fs::write(&index_path, &text);
            text
        };

        serde_json::from_str(&raw)
            .map_err(|err| BackendError::Index(format!("invalid Homebrew index JSON: {err}")))
    }

    fn fetch_ghcr_token(&self, bottle_url: &str, formula: &str) -> Result<String, BackendError> {
        // Extract OCI repository path from `https://ghcr.io/v2/<repo>/blobs/sha256:...`
        let repo = bottle_url
            .strip_prefix("https://ghcr.io/v2/")
            .and_then(|rest| rest.split("/blobs/").next())
            .map_or_else(|| format!("homebrew/core/{formula}"), ToOwned::to_owned);
        let token_url =
            format!("https://ghcr.io/token?service=ghcr.io&scope=repository:{repo}:pull");
        let mut resp = self.agent.get(&token_url).call().map_err(|err| {
            BackendError::Realize(format!("failed to obtain ghcr.io pull token: {err}"))
        })?;
        let parsed: GhcrToken = resp.body_mut().read_json().map_err(|err| {
            BackendError::Realize(format!("invalid ghcr.io token response: {err}"))
        })?;
        Ok(parsed.token)
    }

    fn resolve_dependency_bottle(
        formula: &BrewFormula,
        requested_name: &str,
    ) -> Result<(BottleSpec, String), BackendError> {
        let stable =
            formula
                .versions
                .stable
                .as_deref()
                .ok_or_else(|| BackendError::NoMatchingVersion {
                    name: requested_name.to_owned(),
                    requested: "latest".to_owned(),
                    available: "<no stable version>".to_owned(),
                })?;
        let stable_bottle =
            formula
                .bottle
                .stable
                .as_ref()
                .ok_or_else(|| BackendError::UnsupportedPlatform {
                    name: requested_name.to_owned(),
                    version: stable.to_owned(),
                    system: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                })?;
        let (tag, bottle_file) = select_bottle(&stable_bottle.files).ok_or_else(|| {
            BackendError::UnsupportedPlatform {
                name: requested_name.to_owned(),
                version: stable.to_owned(),
                system: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            }
        })?;
        ensure_https_url(&bottle_file.url)?;
        if !is_valid_hex_digest(ChecksumAlgo::Sha256, &bottle_file.sha256) {
            return Err(BackendError::Index(format!(
                "Homebrew API returned invalid sha256 `{}` for `{requested_name}`",
                bottle_file.sha256
            )));
        }

        let spec = BottleSpec {
            formula: formula.name.clone(),
            version_dir: Some(bottle_version_dir(stable, formula.revision)),
            bottle_tag: Some(tag.to_owned()),
            url: bottle_file.url.clone(),
            sha256: bottle_file.sha256.to_ascii_lowercase(),
        };
        Ok((spec, tag.to_owned()))
    }

    fn resolve_transitive_dependencies(
        &self,
        root_formula: &BrewFormula,
        root_tag: &str,
    ) -> Result<Vec<BottleSpec>, BackendError> {
        let mut queue: Vec<String> = declared_dependencies(root_formula, root_tag);
        let mut seen = BTreeSet::new();
        seen.insert(root_formula.name.clone());
        let mut out = Vec::new();
        let mut cursor = 0usize;

        while let Some(dep_name) = queue.get(cursor).cloned() {
            cursor = cursor.saturating_add(1);
            if !seen.insert(dep_name.clone()) {
                continue;
            }
            let formula = self.fetch_formula(&dep_name).map_err(|err| {
                if matches!(err, BackendError::PackageNotFound { .. }) {
                    BackendError::Index(format!(
                        "Homebrew dependency `{dep_name}` of `{}` was not found in the API",
                        root_formula.name
                    ))
                } else {
                    err
                }
            })?;
            let (spec, tag) = Self::resolve_dependency_bottle(&formula, &dep_name)?;
            for child in declared_dependencies(&formula, &tag) {
                if !seen.contains(&child) {
                    queue.push(child);
                }
            }
            debug!(
                "brew: pinned transitive dependency `{}@{}` ({tag}) for `{}`",
                spec.formula,
                spec.version_dir.as_deref().unwrap_or("?"),
                root_formula.name
            );
            out.push(spec);
        }

        Ok(out)
    }
}

#[derive(Debug, Deserialize)]
struct GhcrToken {
    token: String,
}

#[derive(Debug, Deserialize)]
struct BrewIndexEntry {
    name: String,
    #[serde(default)]
    desc: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BrewFormula {
    name: String,
    #[serde(default)]
    revision: u32,
    versions: BrewVersions,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    uses_from_macos: Vec<serde_json::Value>,
    #[serde(default)]
    variations: BTreeMap<String, BrewVariation>,
    #[serde(default)]
    bottle: BrewBottleRoot,
}

#[derive(Debug, Default, Deserialize)]
struct BrewVariation {
    #[serde(default)]
    dependencies: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct BrewVersions {
    #[serde(default)]
    stable: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct BrewBottleRoot {
    #[serde(default)]
    stable: Option<BrewBottleStable>,
}

#[derive(Debug, Deserialize)]
struct BrewBottleStable {
    #[serde(default)]
    files: BTreeMap<String, BrewBottleFile>,
}

#[derive(Debug, Deserialize)]
struct BrewBottleFile {
    url: String,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BottleSpec {
    formula: String,
    version_dir: Option<String>,
    bottle_tag: Option<String>,
    url: String,
    sha256: String,
}

#[derive(Debug, Clone)]
struct PrefixInfo {
    version_dir: String,
    pkg_dir: PathBuf,
    prefix: PathBuf,
}

type PrefixMap = BTreeMap<String, PrefixInfo>;
type PrefixBySha = BTreeMap<String, PrefixInfo>;

impl Backend for BrewBackend {
    fn name(&self) -> &'static str {
        "brew"
    }

    fn supports_kind(&self, _kind: PackageKind) -> bool {
        true
    }

    fn check_host(&self) -> Vec<BackendDiagnostic> {
        if preferred_bottle_tags().is_empty() {
            return vec![BackendDiagnostic::error(
                "unsupported_platform",
                format!(
                    "Homebrew bottles are not supported on `{}-{}`",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ),
            )];
        }
        #[cfg(target_os = "linux")]
        {
            let has_patchelf = std::process::Command::new("patchelf")
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success());
            if !has_patchelf {
                return vec![BackendDiagnostic::warning(
                    "missing_patchelf",
                    "`patchelf` not found on PATH; Linux Homebrew bottles require `patchelf` to relocate ELF interpreters and RPATHs",
                )];
            }
        }
        Vec::new()
    }

    fn validate_locked(&self, pkg: &LockedPackage) -> Vec<BackendDiagnostic> {
        let mut diags = Vec::new();
        let formula = pkg
            .backend_data
            .get("formula")
            .and_then(toml::Value::as_str)
            .unwrap_or(&pkg.name);
        if !is_safe_path_component(formula) {
            diags.push(BackendDiagnostic::error(
                "invalid_formula_name",
                format!(
                    "`{}` has unsafe formula name `{formula}` in malm.lock",
                    pkg.name
                ),
            ));
        }
        if let Some(version) = pkg
            .backend_data
            .get("formula_version")
            .and_then(toml::Value::as_str)
            && !is_safe_path_component(version)
        {
            diags.push(BackendDiagnostic::error(
                "invalid_version",
                format!(
                    "`{}` has unsafe formula version `{version}` in malm.lock",
                    pkg.name
                ),
            ));
        }

        let url = pkg.backend_data.get("url").and_then(toml::Value::as_str);
        match url {
            Some(u) if u.starts_with("https://") => {}
            Some(u) => diags.push(BackendDiagnostic::error(
                "insecure_url",
                format!("`{}` has non-HTTPS locked bottle URL `{u}`", pkg.name),
            )),
            None => diags.push(BackendDiagnostic::error(
                "missing_url",
                format!("`{}` is missing locked bottle `url` in malm.lock", pkg.name),
            )),
        }

        let sha256 = pkg.backend_data.get("sha256").and_then(toml::Value::as_str);
        match sha256 {
            Some(hex) if is_valid_hex_digest(ChecksumAlgo::Sha256, hex) => {}
            Some(bad) => diags.push(BackendDiagnostic::error(
                "invalid_checksum",
                format!("`{}` has invalid sha256 digest `{bad}` in malm.lock", pkg.name),
            )),
            None => diags.push(BackendDiagnostic::error(
                "missing_checksum",
                format!(
                    "`{}` is missing a pinned sha256 bottle digest in malm.lock (run `malm update {}`)",
                    pkg.name, pkg.name
                ),
            )),
        }

        match pkg.backend_data.get("dependencies") {
            None => diags.push(BackendDiagnostic::warning(
                "missing_dependency_pins",
                format!(
                    "`{}` has no transitive dependency pins in malm.lock (run `malm update {}` to pin them)",
                    pkg.name, pkg.name
                ),
            )),
            Some(toml::Value::Array(items)) => {
                for item in items {
                    let Some(table) = item.as_table() else {
                        diags.push(BackendDiagnostic::error(
                            "invalid_dependency",
                            format!(
                                "`{}` has a malformed dependency pin in malm.lock (expected table)",
                                pkg.name
                            ),
                        ));
                        continue;
                    };
                    validate_dependency_pin(&pkg.name, table, &mut diags);
                }
            }
            Some(_) => diags.push(BackendDiagnostic::error(
                "invalid_dependencies",
                format!(
                    "`{}` has malformed `dependencies` metadata in malm.lock (expected array)",
                    pkg.name
                ),
            )),
        }

        diags
    }

    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        _ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        let formula = self.fetch_formula(name)?;
        let stable_ver =
            formula
                .versions
                .stable
                .as_deref()
                .ok_or_else(|| BackendError::NoMatchingVersion {
                    name: name.to_owned(),
                    requested: req.to_string(),
                    available: "<no stable version>".to_owned(),
                })?;

        if !req.matches(stable_ver) {
            return Err(BackendError::NoMatchingVersion {
                name: name.to_owned(),
                requested: req.to_string(),
                available: format!(
                    "{stable_ver} (Homebrew is rolling; try `latest` or a versioned formula like `{name}@<major>`)"
                ),
            });
        }

        let stable_bottle =
            formula
                .bottle
                .stable
                .as_ref()
                .ok_or_else(|| BackendError::UnsupportedPlatform {
                    name: name.to_owned(),
                    version: stable_ver.to_owned(),
                    system: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                })?;

        let (tag, bottle_file) = select_bottle(&stable_bottle.files).ok_or_else(|| {
            BackendError::UnsupportedPlatform {
                name: name.to_owned(),
                version: stable_ver.to_owned(),
                system: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            }
        })?;

        ensure_https_url(&bottle_file.url)?;
        if !is_valid_hex_digest(ChecksumAlgo::Sha256, &bottle_file.sha256) {
            return Err(BackendError::Index(format!(
                "Homebrew API returned invalid sha256 `{}` for `{name}`",
                bottle_file.sha256
            )));
        }

        let dependencies = self.resolve_transitive_dependencies(&formula, tag)?;

        debug!("brew: resolved `{name}@{stable_ver}` bottle `{tag}`");

        let mut backend_data = toml::Table::new();
        backend_data.insert("formula".to_owned(), toml::Value::String(formula.name));
        backend_data.insert(
            "formula_version".to_owned(),
            toml::Value::String(bottle_version_dir(stable_ver, formula.revision)),
        );
        backend_data.insert("bottle_tag".to_owned(), toml::Value::String(tag.to_owned()));
        backend_data.insert(
            "url".to_owned(),
            toml::Value::String(bottle_file.url.clone()),
        );
        backend_data.insert(
            "sha256".to_owned(),
            toml::Value::String(bottle_file.sha256.to_ascii_lowercase()),
        );
        backend_data.insert(
            "checksum_source".to_owned(),
            toml::Value::String("homebrew-api".to_owned()),
        );
        backend_data.insert(
            "dependencies".to_owned(),
            toml::Value::Array(dependencies.iter().map(bottle_spec_to_toml).collect()),
        );

        Ok(LockedPackage {
            name: name.to_owned(),
            kind,
            backend: self.name().to_owned(),
            requested: req.to_string(),
            resolved_version: stable_ver.to_owned(),
            backend_data,
        })
    }

    fn list_versions(&self, name: &str) -> Result<Vec<String>, BackendError> {
        let formula = self.fetch_formula(name)?;
        Ok(formula.versions.stable.into_iter().collect())
    }

    fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError> {
        let entries = self.load_search_index()?;
        let needle = query.to_ascii_lowercase();
        let mut hits = Vec::new();
        for entry in entries {
            let desc = entry.desc.unwrap_or_default();
            if entry.name.to_ascii_lowercase().contains(&needle)
                || desc.to_ascii_lowercase().contains(&needle)
            {
                hits.push(SearchResult {
                    name: entry.name,
                    summary: desc,
                });
            }
        }
        Ok(hits)
    }

    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        let brew_root = req.cache_dir.join("brew");
        fs::create_dir_all(&brew_root)?;

        let mut root_plans = Vec::with_capacity(req.packages.len());
        for pkg in req.packages {
            let spec = root_bottle_spec(pkg)?;
            let deps = parse_dependency_specs(pkg)?;
            root_plans.push(RootPlan {
                kind: pkg.kind,
                spec,
                deps,
            });
        }

        let all_specs = collect_bottle_specs(&root_plans);
        for spec in &all_specs {
            self.ensure_bottle_poured(&brew_root, spec)?;
        }

        let (prefix_map, prefix_by_sha) = build_prefix_maps(&brew_root, &all_specs)?;
        for spec in &all_specs {
            if let Some(info) = prefix_by_sha.get(&spec.sha256) {
                relocate_bottle_once(info, &prefix_map)?;
            }
        }

        Ok(build_realized_env(&brew_root, &root_plans, &prefix_by_sha))
    }
}

impl BrewBackend {
    fn ensure_bottle_poured(
        &self,
        brew_root: &Path,
        spec: &BottleSpec,
    ) -> Result<(), BackendError> {
        let pkg_dir = brew_root.join(&spec.sha256);
        if pkg_dir.is_dir() {
            return Ok(());
        }

        let token = if spec.url.starts_with("https://ghcr.io/") {
            Some(self.fetch_ghcr_token(&spec.url, &spec.formula)?)
        } else {
            None
        };

        let tmp_dl_dir = brew_root.join(".tmp");
        let (archive_tmp, _verified) = download_and_verify(
            &self.agent,
            &spec.url,
            token.as_deref(),
            ChecksumAlgo::Sha256,
            Some(&spec.sha256),
            &tmp_dl_dir,
        )?;

        let stage = TempDir::new_in(brew_root)?;
        extract_tar_gz(archive_tmp.path(), stage.path())?;

        let staged_path = stage.keep();
        if let Err(err) = fs::rename(&staged_path, &pkg_dir) {
            if !pkg_dir.is_dir() {
                let _ignored = fs::remove_dir_all(&staged_path);
                return Err(BackendError::Io(err));
            }
            let _ignored = fs::remove_dir_all(&staged_path);
        }
        Ok(())
    }
}

struct RootPlan {
    kind: PackageKind,
    spec: BottleSpec,
    deps: Vec<BottleSpec>,
}

fn collect_bottle_specs(root_plans: &[RootPlan]) -> Vec<BottleSpec> {
    let mut all_specs = Vec::new();
    let mut seen_sha = BTreeSet::new();
    for plan in root_plans {
        for spec in std::iter::once(&plan.spec).chain(plan.deps.iter()) {
            if seen_sha.insert(spec.sha256.clone()) {
                all_specs.push(spec.clone());
            }
        }
    }
    all_specs
}

fn build_prefix_maps(
    brew_root: &Path,
    all_specs: &[BottleSpec],
) -> Result<(PrefixMap, PrefixBySha), BackendError> {
    let mut prefix_map = PrefixMap::new();
    let mut prefix_by_sha = PrefixBySha::new();
    for spec in all_specs {
        let pkg_dir = brew_root.join(&spec.sha256);
        let prefix = resolve_extracted_prefix(&pkg_dir, spec)?;
        let version_dir = prefix
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                BackendError::Realize(format!(
                    "invalid Homebrew bottle prefix `{}`",
                    prefix.display()
                ))
            })?;
        let info = PrefixInfo {
            version_dir,
            pkg_dir,
            prefix,
        };
        prefix_map
            .entry(spec.formula.clone())
            .or_insert_with(|| info.clone());
        prefix_by_sha.insert(spec.sha256.clone(), info);
    }
    Ok((prefix_map, prefix_by_sha))
}

fn build_realized_env(
    brew_root: &Path,
    root_plans: &[RootPlan],
    prefix_by_sha: &PrefixBySha,
) -> RealizedEnv {
    let mut patch = EnvPatch::default();
    let mut gc_roots = Vec::new();
    let mut seen_gc_roots = BTreeSet::new();
    let mut seen_path_entries = BTreeSet::new();
    let mut seen_env_entries: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();

    for plan in root_plans {
        let Some(root_info) = prefix_by_sha.get(&plan.spec.sha256) else {
            continue;
        };
        for spec in std::iter::once(&plan.spec).chain(plan.deps.iter()) {
            let dir = brew_root.join(&spec.sha256);
            if seen_gc_roots.insert(dir.clone()) {
                gc_roots.push(dir);
            }
        }

        let bin_dir = root_info.prefix.join("bin");
        if bin_dir.is_dir() && seen_path_entries.insert(bin_dir.clone()) {
            patch.path_prepend.push(bin_dir.display().to_string());
        }

        if plan.kind == PackageKind::Library {
            let mut closure_infos: Vec<&PrefixInfo> = vec![root_info];
            for dep in &plan.deps {
                if let Some(info) = prefix_by_sha.get(&dep.sha256)
                    && !closure_infos
                        .iter()
                        .any(|existing| existing.prefix == info.prefix)
                {
                    closure_infos.push(info);
                }
            }
            for info in closure_infos {
                push_env_prepend_dir(
                    &mut patch,
                    &mut seen_env_entries,
                    "PKG_CONFIG_PATH",
                    &info.prefix.join("lib").join("pkgconfig"),
                );
                push_env_prepend_dir(
                    &mut patch,
                    &mut seen_env_entries,
                    "CPATH",
                    &info.prefix.join("include"),
                );
                push_env_prepend_dir(
                    &mut patch,
                    &mut seen_env_entries,
                    "LIBRARY_PATH",
                    &info.prefix.join("lib"),
                );
            }
        }
    }

    RealizedEnv { patch, gc_roots }
}

fn bottle_version_dir(stable: &str, revision: u32) -> String {
    if revision == 0 {
        stable.to_owned()
    } else {
        format!("{stable}_{revision}")
    }
}

fn is_safe_path_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'+' | b'.' | b'_' | b'-'))
}

fn is_build_only_tag(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(tag) => {
            matches!(tag.as_str(), "build" | "test" | "no_linkage")
        }
        serde_json::Value::Array(tags) => !tags.is_empty() && tags.iter().all(is_build_only_tag),
        serde_json::Value::Bool(enabled) => *enabled,
        serde_json::Value::Null | serde_json::Value::Number(_) | serde_json::Value::Object(_) => {
            false
        }
    }
}

fn declared_dependencies(formula: &BrewFormula, bottle_tag: &str) -> Vec<String> {
    let variation_key = if bottle_tag == "all" {
        preferred_bottle_tags()
            .first()
            .copied()
            .unwrap_or(bottle_tag)
    } else {
        bottle_tag
    };
    let mut deps = formula
        .variations
        .get(variation_key)
        .and_then(|variation| variation.dependencies.clone())
        .unwrap_or_else(|| formula.dependencies.clone());
    if cfg!(target_os = "linux") {
        for entry in &formula.uses_from_macos {
            match entry {
                serde_json::Value::String(name) => deps.push(name.clone()),
                serde_json::Value::Object(map) => {
                    for (name, tags) in map {
                        if !is_build_only_tag(tags) {
                            deps.push(name.clone());
                        }
                    }
                }
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Number(_)
                | serde_json::Value::Array(_) => {}
            }
        }
    }
    deps.sort();
    deps.dedup();
    deps
}

fn bottle_spec_to_toml(spec: &BottleSpec) -> toml::Value {
    let mut table = toml::Table::new();
    table.insert(
        "formula".to_owned(),
        toml::Value::String(spec.formula.clone()),
    );
    if let Some(version) = &spec.version_dir {
        table.insert("version".to_owned(), toml::Value::String(version.clone()));
    }
    if let Some(tag) = &spec.bottle_tag {
        table.insert("bottle_tag".to_owned(), toml::Value::String(tag.clone()));
    }
    table.insert("url".to_owned(), toml::Value::String(spec.url.clone()));
    table.insert(
        "sha256".to_owned(),
        toml::Value::String(spec.sha256.clone()),
    );
    toml::Value::Table(table)
}

fn root_bottle_spec(pkg: &LockedPackage) -> Result<BottleSpec, BackendError> {
    let url = pkg
        .backend_data
        .get("url")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| {
            BackendError::Realize(format!("`{}` missing locked bottle `url`", pkg.name))
        })?;
    let sha256 = pkg
        .backend_data
        .get("sha256")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| {
            BackendError::Realize(format!(
                "`{}` missing pinned `sha256` in malm.lock; refusing unverified bottle",
                pkg.name
            ))
        })?;
    ensure_https_url(url)?;
    if !is_valid_hex_digest(ChecksumAlgo::Sha256, sha256) {
        return Err(BackendError::Realize(format!(
            "`{}` has invalid pinned sha256 digest `{sha256}`",
            pkg.name
        )));
    }
    let formula = pkg
        .backend_data
        .get("formula")
        .and_then(toml::Value::as_str)
        .unwrap_or(&pkg.name);
    if !is_safe_path_component(formula) {
        return Err(BackendError::Realize(format!(
            "`{}` has unsafe Homebrew formula name `{formula}`",
            pkg.name
        )));
    }
    let version_dir = pkg
        .backend_data
        .get("formula_version")
        .and_then(toml::Value::as_str)
        .map(ToOwned::to_owned);
    if let Some(version) = &version_dir
        && !is_safe_path_component(version)
    {
        return Err(BackendError::Realize(format!(
            "`{}` has unsafe Homebrew formula version `{version}`",
            pkg.name
        )));
    }
    Ok(BottleSpec {
        formula: formula.to_owned(),
        version_dir,
        bottle_tag: pkg
            .backend_data
            .get("bottle_tag")
            .and_then(toml::Value::as_str)
            .map(ToOwned::to_owned),
        url: url.to_owned(),
        sha256: sha256.to_ascii_lowercase(),
    })
}

fn parse_dependency_specs(pkg: &LockedPackage) -> Result<Vec<BottleSpec>, BackendError> {
    let Some(value) = pkg.backend_data.get("dependencies") else {
        return Ok(Vec::new());
    };
    let toml::Value::Array(items) = value else {
        return Err(BackendError::Realize(format!(
            "`{}` has malformed `dependencies` metadata in malm.lock (expected array)",
            pkg.name
        )));
    };
    let mut specs = Vec::with_capacity(items.len());
    for item in items {
        let toml::Value::Table(table) = item else {
            return Err(BackendError::Realize(format!(
                "`{}` has a malformed dependency pin in malm.lock (expected table)",
                pkg.name
            )));
        };
        let formula = required_dep_str(pkg, table, "formula")?.to_owned();
        let version = required_dep_str(pkg, table, "version")?.to_owned();
        let url = required_dep_str(pkg, table, "url")?.to_owned();
        let sha256 = required_dep_str(pkg, table, "sha256")?.to_owned();
        ensure_https_url(&url)?;
        if !is_valid_hex_digest(ChecksumAlgo::Sha256, &sha256) {
            return Err(BackendError::Realize(format!(
                "`{}` dependency `{formula}` has invalid sha256 digest `{sha256}`",
                pkg.name
            )));
        }
        if !is_safe_path_component(&formula) || !is_safe_path_component(&version) {
            return Err(BackendError::Realize(format!(
                "`{}` dependency `{formula}` has unsafe formula name or version",
                pkg.name
            )));
        }
        specs.push(BottleSpec {
            formula,
            version_dir: Some(version),
            bottle_tag: table
                .get("bottle_tag")
                .and_then(toml::Value::as_str)
                .map(ToOwned::to_owned),
            url,
            sha256: sha256.to_ascii_lowercase(),
        });
    }
    Ok(specs)
}

fn required_dep_str<'a>(
    pkg: &LockedPackage,
    table: &'a toml::Table,
    key: &str,
) -> Result<&'a str, BackendError> {
    table.get(key).and_then(toml::Value::as_str).ok_or_else(|| {
        BackendError::Realize(format!(
            "`{}` dependency pin is missing `{key}` in malm.lock",
            pkg.name
        ))
    })
}

fn validate_dependency_pin(owner: &str, table: &toml::Table, diags: &mut Vec<BackendDiagnostic>) {
    let formula = table.get("formula").and_then(toml::Value::as_str);
    let version = table.get("version").and_then(toml::Value::as_str);
    match formula {
        Some(name) if is_safe_path_component(name) => {}
        Some(name) => diags.push(BackendDiagnostic::error(
            "invalid_formula_name",
            format!("`{owner}` dependency has unsafe formula name `{name}` in malm.lock"),
        )),
        None => diags.push(BackendDiagnostic::error(
            "invalid_dependency",
            format!("`{owner}` dependency pin is missing `formula` in malm.lock"),
        )),
    }
    match version {
        Some(value) if is_safe_path_component(value) => {}
        Some(value) => diags.push(BackendDiagnostic::error(
            "invalid_version",
            format!("`{owner}` dependency has unsafe version `{value}` in malm.lock"),
        )),
        None => diags.push(BackendDiagnostic::error(
            "invalid_dependency",
            format!("`{owner}` dependency pin is missing `version` in malm.lock"),
        )),
    }
    let label = formula.unwrap_or("<unknown>");
    match table.get("url").and_then(toml::Value::as_str) {
        Some(url) if url.starts_with("https://") => {}
        Some(url) => diags.push(BackendDiagnostic::error(
            "insecure_url",
            format!("dependency `{label}` of `{owner}` has non-HTTPS URL `{url}`"),
        )),
        None => diags.push(BackendDiagnostic::error(
            "missing_url",
            format!("dependency `{label}` of `{owner}` is missing `url` in malm.lock"),
        )),
    }
    match table.get("sha256").and_then(toml::Value::as_str) {
        Some(hex) if is_valid_hex_digest(ChecksumAlgo::Sha256, hex) => {}
        Some(bad) => diags.push(BackendDiagnostic::error(
            "invalid_checksum",
            format!("dependency `{label}` of `{owner}` has invalid sha256 digest `{bad}`"),
        )),
        None => diags.push(BackendDiagnostic::error(
            "missing_checksum",
            format!("dependency `{label}` of `{owner}` is missing pinned sha256 in malm.lock"),
        )),
    }
}

fn resolve_extracted_prefix(pkg_dir: &Path, spec: &BottleSpec) -> Result<PathBuf, BackendError> {
    if !is_safe_path_component(&spec.formula) {
        return Err(BackendError::Realize(format!(
            "unsafe Homebrew formula name `{}`",
            spec.formula
        )));
    }
    if let Some(version) = &spec.version_dir {
        if !is_safe_path_component(version) {
            return Err(BackendError::Realize(format!(
                "unsafe Homebrew formula version `{version}`"
            )));
        }
        let candidate = pkg_dir.join(&spec.formula).join(version);
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }
    locate_bottle_prefix(pkg_dir, &spec.formula).ok_or_else(|| {
        BackendError::Realize(format!(
            "Homebrew bottle for `{}` did not contain a `{}` prefix",
            spec.formula, spec.formula
        ))
    })
}

fn relocate_bottle_once(
    info: &PrefixInfo,
    prefixes: &BTreeMap<String, PrefixInfo>,
) -> Result<(), BackendError> {
    let marker = info.pkg_dir.join(RELOCATION_MARKER);
    if marker.is_file() {
        return Ok(());
    }
    relocate_tree(&info.prefix, info, prefixes)?;
    let _ignored = fs::write(&marker, b"v2\n");
    Ok(())
}

fn relocate_tree(
    dir: &Path,
    own: &PrefixInfo,
    prefixes: &BTreeMap<String, PrefixInfo>,
) -> Result<(), BackendError> {
    let entries = fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            relocate_tree(&path, own, prefixes)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }

        let mut magic = [0u8; 4];
        let mut file = fs::File::open(&path)?;
        let n = file.read(&mut magic)?;
        drop(file);
        if n == 4 && magic == *b"\x7fELF" {
            patch_elf_file(&path, own, prefixes)?;
        } else if meta.len() <= MAX_RELOCATE_TEXT_BYTES {
            let bytes = fs::read(&path)?;
            if let Ok(text) = String::from_utf8(bytes)
                && (text.contains("@@HOMEBREW") || text.contains(LINUXBREW_PREFIX))
            {
                let rewritten = rewrite_placeholders(&text, own, prefixes);
                if rewritten != text {
                    write_preserving_mode(&path, rewritten.as_bytes())?;
                }
            }
        }
    }
    Ok(())
}

fn rewrite_placeholders(
    text: &str,
    own: &PrefixInfo,
    prefixes: &BTreeMap<String, PrefixInfo>,
) -> String {
    let mut out = text.to_owned();
    for (formula, info) in prefixes {
        let prefix_str = info.prefix.display().to_string();
        let version = &info.version_dir;
        let formula_dir = info
            .prefix
            .parent()
            .map_or_else(|| prefix_str.clone(), |p| p.display().to_string());
        let patterns = [
            (
                format!("@@HOMEBREW_PREFIX@@/opt/{formula}"),
                prefix_str.clone(),
            ),
            (
                format!("@@HOMEBREW_PREFIX@@/Cellar/{formula}/{version}"),
                prefix_str.clone(),
            ),
            (
                format!("@@HOMEBREW_PREFIX@@/Cellar/{formula}"),
                formula_dir.clone(),
            ),
            (
                format!("@@HOMEBREW_CELLAR@@/{formula}/{version}"),
                prefix_str.clone(),
            ),
            (
                format!("@@HOMEBREW_CELLAR@@/{formula}"),
                formula_dir.clone(),
            ),
            (
                format!("{LINUXBREW_PREFIX}/opt/{formula}"),
                prefix_str.clone(),
            ),
            (
                format!("{LINUXBREW_PREFIX}/Cellar/{formula}/{version}"),
                prefix_str,
            ),
            (format!("{LINUXBREW_PREFIX}/Cellar/{formula}"), formula_dir),
        ];
        for (needle, replacement) in patterns {
            out = replace_token_prefix(&out, &needle, &replacement);
        }
    }
    let own_prefix = own.prefix.display().to_string();
    let own_pkg_dir = own.pkg_dir.display().to_string();
    out = out.replace("@@HOMEBREW_PREFIX@@", &own_prefix);
    out = out.replace("@@HOMEBREW_CELLAR@@", &own_pkg_dir);
    out = out.replace("@@HOMEBREW_REPOSITORY@@", &own_prefix);
    out.replace(LINUXBREW_PREFIX, &own_prefix)
}

fn is_path_boundary(value: char) -> bool {
    matches!(
        value,
        '/' | ':' | '"' | '\'' | ' ' | '\t' | '\n' | '\r' | ';' | ',' | '=' | ')' | ']' | '}'
    )
}

fn replace_token_prefix(haystack: &str, needle: &str, replacement: &str) -> String {
    if !haystack.contains(needle) {
        return haystack.to_owned();
    }
    let mut out = String::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some((before, after)) = rest.split_once(needle) {
        out.push_str(before);
        let boundary = after.is_empty() || after.chars().next().is_some_and(is_path_boundary);
        if boundary {
            out.push_str(replacement);
        } else {
            out.push_str(needle);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn rewrite_rpath(rpath: &str, own: &PrefixInfo, prefixes: &BTreeMap<String, PrefixInfo>) -> String {
    rpath
        .split(':')
        .filter(|part| !part.is_empty())
        .map(|part| rewrite_placeholders(part, own, prefixes))
        .collect::<Vec<_>>()
        .join(":")
}

fn augment_rpath(rpath: &str, own: &PrefixInfo, prefixes: &BTreeMap<String, PrefixInfo>) -> String {
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for part in rpath.split(':').filter(|part| !part.is_empty()) {
        if seen.insert(part.to_owned()) {
            entries.push(part.to_owned());
        }
    }
    let mut add_lib_dir = |info: &PrefixInfo| {
        let lib_dir = info.prefix.join("lib");
        if lib_dir.is_dir() {
            let rendered = lib_dir.display().to_string();
            if seen.insert(rendered.clone()) {
                entries.push(rendered);
            }
        }
    };
    add_lib_dir(own);
    for info in prefixes.values() {
        add_lib_dir(info);
    }
    entries.join(":")
}

#[cfg(target_os = "linux")]
fn patch_elf_file(
    path: &Path,
    own: &PrefixInfo,
    prefixes: &BTreeMap<String, PrefixInfo>,
) -> Result<(), BackendError> {
    use std::os::unix::fs::PermissionsExt as _;

    let meta = fs::metadata(path)?;
    let mode = meta.permissions().mode();
    if mode & 0o200 == 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200))?;
    }
    let result = patch_elf_file_inner(path, own, prefixes);
    let _ignored = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    result
}

#[cfg(not(target_os = "linux"))]
fn patch_elf_file(
    _path: &Path,
    _own: &PrefixInfo,
    _prefixes: &BTreeMap<String, PrefixInfo>,
) -> Result<(), BackendError> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn patch_elf_file_inner(
    path: &Path,
    own: &PrefixInfo,
    prefixes: &BTreeMap<String, PrefixInfo>,
) -> Result<(), BackendError> {
    let mut header = [0u8; 18];
    let mut file = fs::File::open(path)?;
    if file.read_exact(&mut header).is_err() {
        return Ok(());
    }
    drop(file);
    let (Some(&hi), Some(&lo)) = (header.get(16), header.get(17)) else {
        return Ok(());
    };
    let e_type = u16::from_le_bytes([hi, lo]);
    if !matches!(e_type, 2 | 3) {
        return Ok(());
    }

    let rpath_out = run_patchelf(path, &["--print-rpath"])?;
    if rpath_out.status.success() {
        let raw = String::from_utf8_lossy(&rpath_out.stdout).trim().to_owned();
        if raw.contains("@@HOMEBREW") || raw.contains(LINUXBREW_PREFIX) {
            let rewritten = rewrite_rpath(&raw, own, prefixes);
            let final_rpath = augment_rpath(&rewritten, own, prefixes);
            let set_out = run_patchelf(path, &["--force-rpath", "--set-rpath", &final_rpath])?;
            if !set_out.status.success() {
                return Err(BackendError::Realize(format!(
                    "`patchelf` failed to set RPATH on `{}`: {}",
                    path.display(),
                    String::from_utf8_lossy(&set_out.stderr).trim()
                )));
            }
        }
    }

    let interp_out = run_patchelf(path, &["--print-interpreter"])?;
    if interp_out.status.success() {
        let raw_interp = String::from_utf8_lossy(&interp_out.stdout);
        let interp = raw_interp.trim();
        if interp.contains("@@HOMEBREW") || interp.contains(LINUXBREW_PREFIX) {
            let host_interp = detect_host_linux_interp().ok_or_else(|| {
                BackendError::Realize(format!(
                    "could not detect a host dynamic linker for `{}`",
                    path.display()
                ))
            })?;
            let set_out = run_patchelf(path, &["--set-interpreter", &host_interp])?;
            if !set_out.status.success() {
                return Err(BackendError::Realize(format!(
                    "`patchelf` failed to set interpreter on `{}`: {}",
                    path.display(),
                    String::from_utf8_lossy(&set_out.stderr).trim()
                )));
            }
        }
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn run_patchelf(path: &Path, args: &[&str]) -> Result<std::process::Output, BackendError> {
    let mut cmd = std::process::Command::new("patchelf");
    cmd.args(args).arg(path);
    cmd.output().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            BackendError::Realize(
                "`patchelf` is required to relocate Linux Homebrew bottles (install it on PATH, e.g. `nix shell nixpkgs#patchelf`)".to_owned(),
            )
        } else {
            BackendError::Io(err)
        }
    })
}

fn write_preserving_mode(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = fs::metadata(path)?;
        let mode = meta.permissions().mode();
        if mode & 0o200 == 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200))?;
        }
        let result = fs::write(path, bytes);
        let _ignored = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        result
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)
    }
}

fn preferred_bottle_tags() -> &'static [&'static str] {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => &["x86_64_linux", "all"],
        ("linux", "aarch64") => &["arm64_linux", "all"],
        ("macos", "aarch64") => &[
            "arm64_sequoia",
            "arm64_sonoma",
            "arm64_ventura",
            "arm64_monterey",
            "all",
        ],
        ("macos", "x86_64") => &["sequoia", "sonoma", "ventura", "monterey", "all"],
        _ => &[],
    }
}

fn select_bottle(
    files: &BTreeMap<String, BrewBottleFile>,
) -> Option<(&'static str, &BrewBottleFile)> {
    for &tag in preferred_bottle_tags() {
        if let Some(file) = files.get(tag) {
            return Some((tag, file));
        }
    }
    None
}

/// Homebrew bottles unpack to `<formula>/<version>/...`.
fn locate_bottle_prefix(root: &Path, formula: &str) -> Option<PathBuf> {
    let formula_dir = root.join(formula);
    if !formula_dir.is_dir() {
        return None;
    }
    let mut entries = fs::read_dir(&formula_dir).ok()?;
    while let Some(Ok(entry)) = entries.next() {
        let p = entry.path();
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

fn push_env_prepend_dir(
    env_patch: &mut EnvPatch,
    seen: &mut BTreeMap<String, BTreeSet<PathBuf>>,
    key: &str,
    path: &Path,
) {
    if !path.is_dir() {
        return;
    }
    if seen
        .entry(key.to_owned())
        .or_default()
        .insert(path.to_path_buf())
    {
        env_patch
            .env_prepend
            .entry(key.to_owned())
            .or_default()
            .push(path.display().to_string());
    }
}

#[cfg(target_os = "linux")]
fn detect_host_linux_interp() -> Option<String> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(interp) = elf_interpreter(&exe)
        && Path::new(&interp).exists()
    {
        return Some(interp);
    }
    for candidate in [
        "/lib64/ld-linux-x86-64.so.2",
        "/lib/ld-linux-aarch64.so.1",
        "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
    ] {
        if Path::new(candidate).exists() {
            return Some(candidate.to_owned());
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn elf_interpreter(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    if !bytes.starts_with(b"\x7fELF") {
        return None;
    }
    let class = *bytes.get(4)?;
    let (phoff, phentsize, phnum) = match class {
        2 => (
            usize::try_from(read_le_u64(&bytes, 32)?).ok()?,
            usize::from(read_le_u16(&bytes, 54)?),
            usize::from(read_le_u16(&bytes, 56)?),
        ),
        1 => (
            usize::try_from(read_le_u32(&bytes, 28)?).ok()?,
            usize::from(read_le_u16(&bytes, 42)?),
            usize::from(read_le_u16(&bytes, 44)?),
        ),
        _ => return None,
    };
    for index in 0..phnum {
        let off = phoff.checked_add(index.checked_mul(phentsize)?)?;
        if read_le_u32(&bytes, off)? != 3 {
            continue;
        }
        let (p_offset, p_filesz) = if class == 2 {
            (
                usize::try_from(read_le_u64(&bytes, off.checked_add(8)?)?).ok()?,
                usize::try_from(read_le_u64(&bytes, off.checked_add(32)?)?).ok()?,
            )
        } else {
            (
                usize::try_from(read_le_u32(&bytes, off.checked_add(4)?)?).ok()?,
                usize::try_from(read_le_u32(&bytes, off.checked_add(16)?)?).ok()?,
            )
        };
        let end = p_offset.checked_add(p_filesz)?;
        let raw = bytes.get(p_offset..end)?;
        let len = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
        let trimmed = raw.get(..len)?;
        return Some(String::from_utf8_lossy(trimmed).into_owned());
    }
    None
}

#[cfg(target_os = "linux")]
fn read_le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let raw = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([*raw.first()?, *raw.get(1)?]))
}

#[cfg(target_os = "linux")]
fn read_le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([
        *raw.first()?,
        *raw.get(1)?,
        *raw.get(2)?,
        *raw.get(3)?,
    ]))
}

#[cfg(target_os = "linux")]
fn read_le_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let raw = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        *raw.first()?,
        *raw.get(1)?,
        *raw.get(2)?,
        *raw.get(3)?,
        *raw.get(4)?,
        *raw.get(5)?,
        *raw.get(6)?,
        *raw.get(7)?,
    ]))
}

fn encode_formula_name(name: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'@' | b'+' => {
                out.push(char::from(byte));
            }
            _ => {
                let hi = HEX.get(usize::from(byte >> 4)).copied().unwrap_or(b'0');
                let lo = HEX.get(usize::from(byte & 0x0f)).copied().unwrap_or(b'0');
                out.push('%');
                out.push(char::from(hi));
                out.push(char::from(lo));
            }
        }
    }
    out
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use tempfile::TempDir;

    use super::{
        BottleSpec, BrewFormula, LINUXBREW_PREFIX, PrefixInfo, bottle_spec_to_toml,
        declared_dependencies, parse_dependency_specs, replace_token_prefix, rewrite_placeholders,
        select_bottle,
    };
    use crate::BrewBottleFile;
    use malm_core::lockfile::{LockedPackage, PackageKind};

    fn sample_formula() -> BrewFormula {
        serde_json::from_str(
            r#"{
                "name": "pcre2",
                "revision": 1,
                "versions": { "stable": "10.50" },
                "dependencies": [],
                "uses_from_macos": ["bzip2", { "perl": "build" }, { "llvm": ["build", "test"] }],
                "variations": {
                    "x86_64_linux": { "dependencies": ["zlib-ng-compat"] }
                },
                "bottle": { "stable": { "files": {} } }
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn selects_matching_or_all_bottle_tag() {
        let mut files = BTreeMap::new();
        files.insert(
            "all".to_owned(),
            BrewBottleFile {
                url: "https://ghcr.io/v2/homebrew/core/foo/blobs/sha256:0000".to_owned(),
                sha256: "a".repeat(64),
            },
        );
        let selected = select_bottle(&files);
        assert!(selected.is_some());
        if let Some((tag, _)) = selected {
            assert_eq!(tag, "all");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn merges_variation_and_runtime_macos_dependencies() {
        let formula = sample_formula();
        let deps = declared_dependencies(&formula, "x86_64_linux");
        assert_eq!(deps, vec!["bzip2", "zlib-ng-compat"]);
    }

    #[test]
    fn rewrites_placeholders_for_own_and_dependency_prefixes() {
        let prefixes = BTreeMap::from([
            (
                "pcre2".to_owned(),
                PrefixInfo {
                    version_dir: "10.50".to_owned(),
                    pkg_dir: "/cache/sha-pcre2".into(),
                    prefix: "/cache/sha-pcre2/pcre2/10.50".into(),
                },
            ),
            (
                "zlib-ng-compat".to_owned(),
                PrefixInfo {
                    version_dir: "2.2.5".to_owned(),
                    pkg_dir: "/cache/sha-zlib".into(),
                    prefix: "/cache/sha-zlib/zlib-ng-compat/2.2.5".into(),
                },
            ),
        ]);
        let own = prefixes.get("pcre2").unwrap();
        let pc = "prefix=@@HOMEBREW_CELLAR@@/pcre2/10.50\nlibdir=@@HOMEBREW_PREFIX@@/opt/zlib-ng-compat/lib\n";
        let rewritten = rewrite_placeholders(pc, own, &prefixes);
        assert!(rewritten.contains("prefix=/cache/sha-pcre2/pcre2/10.50"));
        assert!(rewritten.contains("libdir=/cache/sha-zlib/zlib-ng-compat/2.2.5/lib"));

        let script = format!("{LINUXBREW_PREFIX}/Cellar/pcre2/10.50/bin/pcre2-config");
        let script_rewritten = rewrite_placeholders(&script, own, &prefixes);
        assert_eq!(
            script_rewritten,
            "/cache/sha-pcre2/pcre2/10.50/bin/pcre2-config"
        );

        // Boundary-safe token replacement must not match longer formula names.
        let text = "@@HOMEBREW_PREFIX@@/opt/openssl@4/lib @@HOMEBREW_PREFIX@@/opt/openssl";
        assert_eq!(
            replace_token_prefix(text, "@@HOMEBREW_PREFIX@@/opt/openssl", "/x"),
            "@@HOMEBREW_PREFIX@@/opt/openssl@4/lib /x"
        );
    }

    #[test]
    fn roundtrips_dependency_pins_and_rejects_unsafe_metadata() {
        let spec = BottleSpec {
            formula: "pcre2".to_owned(),
            version_dir: Some("10.50_1".to_owned()),
            bottle_tag: Some("x86_64_linux".to_owned()),
            url: "https://ghcr.io/v2/homebrew/core/pcre2/blobs/sha256:abc".to_owned(),
            sha256: "a".repeat(64),
        };
        let mut backend_data = toml::Table::new();
        backend_data.insert(
            "dependencies".to_owned(),
            toml::Value::Array(vec![bottle_spec_to_toml(&spec)]),
        );
        let pkg = LockedPackage {
            name: "ripgrep".to_owned(),
            kind: PackageKind::Tool,
            backend: "brew".to_owned(),
            requested: "latest".to_owned(),
            resolved_version: "16.0.0".to_owned(),
            backend_data,
        };
        let parsed = parse_dependency_specs(&pkg).unwrap();
        assert_eq!(parsed, vec![spec]);

        let mut bad = pkg;
        let mut table = toml::Table::new();
        table.insert(
            "formula".to_owned(),
            toml::Value::String("../escape".to_owned()),
        );
        table.insert("version".to_owned(), toml::Value::String("1".to_owned()));
        table.insert(
            "url".to_owned(),
            toml::Value::String("http://insecure".to_owned()),
        );
        table.insert("sha256".to_owned(), toml::Value::String("zz".to_owned()));
        bad.backend_data.insert(
            "dependencies".to_owned(),
            toml::Value::Array(vec![toml::Value::Table(table)]),
        );
        assert!(parse_dependency_specs(&bad).is_err());
    }

    #[test]
    fn rewrites_text_files_in_extracted_prefix() {
        let tmp = TempDir::new().unwrap();
        let prefix = tmp.path().join("pcre2").join("10.50");
        fs::create_dir_all(prefix.join("lib").join("pkgconfig")).unwrap();
        let pc = prefix.join("lib").join("pkgconfig").join("libpcre2-8.pc");
        fs::write(&pc, "prefix=@@HOMEBREW_CELLAR@@/pcre2/10.50\n").unwrap();
        let pkg_dir = tmp.path().join("slot");
        fs::create_dir_all(&pkg_dir).unwrap();
        let own = PrefixInfo {
            version_dir: "10.50".to_owned(),
            pkg_dir,
            prefix: prefix.clone(),
        };
        let prefixes = BTreeMap::from([("pcre2".to_owned(), own.clone())]);
        super::relocate_bottle_once(&own, &prefixes).unwrap();
        let content = fs::read_to_string(&pc).unwrap();
        assert!(content.contains(&prefix.display().to_string()));
        assert!(own.pkg_dir.join(super::RELOCATION_MARKER).is_file());
    }
}
