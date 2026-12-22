//! Nix backend implementation for `malm`.

#![forbid(unsafe_code)]

pub mod nix_expr;
pub mod nixhub;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use log::{debug, warn};
use malm_backend::{
    Backend, BackendDiagnostic, BackendError, RealizeRequest, RealizedEnv, ResolveContext,
    SearchResult,
};
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::version::VersionReq;

use crate::nix_expr::{
    NixLockedRef, NixPlatformRef, escape_nix_string, extract_dev_env_patch, generate_mk_shell_expr,
    generate_symlink_join_expr, is_relative_flake_url, nix_attr_access, output_ref,
    validate_commit, validate_flake_url, validate_store_path, validate_system,
};
use crate::nixhub::{
    Freshness, NixhubClient, OutputRecord, PackageRecord, PlatformRecord, ReleaseRecord,
    VersionIndex,
};

/// Fallback resolver used when Nixhub is unreachable or missing a nixpkgs attribute.
pub trait NixpkgsFallback: Send + Sync {
    /// Resolves `name` for `system` against a local nixpkgs flake.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if `nix` is unavailable or `name` cannot be evaluated.
    fn fetch_package(&self, name: &str, system: &str) -> Result<PackageRecord, BackendError>;
}

/// Default [`NixpkgsFallback`] that evaluates `builtins.getFlake "nixpkgs"` via `nix eval`.
#[derive(Debug, Default)]
pub struct LocalNixpkgsFallback;

#[derive(Debug, serde::Deserialize)]
struct LocalEvalRecord {
    #[serde(default)]
    rev: Option<String>,
    #[serde(default)]
    flake_out_path: Option<String>,
    #[serde(default)]
    version: String,
    #[serde(default)]
    outputs: Vec<OutputRecord>,
}

impl NixpkgsFallback for LocalNixpkgsFallback {
    fn fetch_package(&self, name: &str, system: &str) -> Result<PackageRecord, BackendError> {
        validate_system(system)?;
        let attr_expr = nix_attr_access(&format!("f.legacyPackages.\"{system}\""), name)?;
        let expr = format!(
            "let f = builtins.getFlake \"nixpkgs\"; p = {attr_expr}; in {{ \
             rev = f.rev or null; \
             flake_out_path = if f ? outPath then builtins.unsafeDiscardStringContext f.outPath else null; \
             version = p.version or (builtins.parseDrvName (p.name or \"\")).version; \
             outputs = map (o: {{ name = o; path = builtins.unsafeDiscardStringContext p.${{o}}.outPath; default = o == (p.outputName or \"out\"); }}) (p.outputs or [\"out\"]); \
             }}"
        );
        let nix_bin = resolve_executable("nix");
        let output = Command::new(&nix_bin)
            .args([
                "eval",
                "--extra-experimental-features",
                "nix-command flakes",
                "--impure",
                "--json",
                "--expr",
                &expr,
            ])
            .output()
            .map_err(|e| BackendError::Index(format!("failed to spawn nix eval: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(BackendError::Index(format!(
                "local nixpkgs fallback failed for `{name}`: {}",
                stderr.trim()
            )));
        }
        let parsed: LocalEvalRecord = serde_json::from_slice(&output.stdout).map_err(|e| {
            BackendError::Index(format!("failed parsing local nixpkgs eval JSON: {e}"))
        })?;
        let (commit_hash, flake_url) = match parsed.rev {
            Some(rev) if validate_commit(&rev).is_ok() => (rev, None),
            _ => {
                let out_path = parsed.flake_out_path.ok_or_else(|| {
                    BackendError::Index(
                        "local nixpkgs flake has neither `rev` nor `outPath`".to_owned(),
                    )
                })?;
                validate_store_path(&out_path)?;
                let url = format!("path:{out_path}");
                validate_flake_url(&url)?;
                (String::new(), Some(url))
            }
        };
        let version = if parsed.version.is_empty() {
            "0".to_owned()
        } else {
            parsed.version
        };
        Ok(PackageRecord {
            name: name.to_owned(),
            summary: String::new(),
            releases: vec![ReleaseRecord {
                version,
                platforms: vec![PlatformRecord {
                    system: system.to_owned(),
                    attribute_path: name.to_owned(),
                    commit_hash,
                    flake_url,
                    outputs: parsed.outputs,
                }],
            }],
        })
    }
}

/// Resolved output of a Nix flake reference (`nixpkgs#nixfmt`, `.#dev-rust`, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFlakePkg {
    /// Immutable locked flake URL (or `path:<dir>` for local flakes).
    pub flake_url: String,
    /// Resolved attribute path inside `packages.<system>` or `legacyPackages.<system>`.
    pub attr: String,
    /// Flake output namespace (`"packages"` or `"legacyPackages"`).
    pub attr_root: String,
    /// Resolved package version string.
    pub version: String,
    /// Output records (`name`, `path`, `default`).
    pub outputs: Vec<OutputRecord>,
}

/// Pluggable resolver for explicit `{ flake = "..." }` specs in `malm.toml`.
pub trait FlakeResolver: Send + Sync {
    /// Evaluates and locks `flake_ref` for `system`, resolving relative paths against `config_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if `flake_ref` is invalid or Nix evaluation fails.
    fn resolve_flake(
        &self,
        flake_ref: &str,
        system: &str,
        config_dir: Option<&Path>,
    ) -> Result<ResolvedFlakePkg, BackendError>;
}

/// Default [`FlakeResolver`] backed by `nix flake metadata` and `nix eval`.
#[derive(Debug, Default)]
pub struct LocalFlakeResolver;

#[derive(Debug, PartialEq, Eq)]
struct ParsedFlakeRef {
    /// URL passed to `nix eval` / `nix flake metadata` (resolved `path:<abs>` for local flakes).
    eval_uri: String,
    /// Portable URL persisted in `malm.lock` (`.` or `./sub` for local flakes).
    lock_uri: String,
    attr: String,
    is_local: bool,
}

fn parse_flake_ref(
    raw_ref: &str,
    config_dir: Option<&Path>,
) -> Result<ParsedFlakeRef, BackendError> {
    let trimmed = raw_ref.trim();
    let mut parts = trimmed.split('#');
    let raw_uri = parts.next().unwrap_or("");
    let raw_attr = match (parts.next(), parts.next()) {
        (None, _) | (Some(""), None) => "default",
        (Some(a), None) => a,
        (Some(_), Some(_)) => {
            return Err(BackendError::Realize(format!(
                "invalid flake reference `{raw_ref}` (multiple `#` separators)"
            )));
        }
    };
    if raw_uri.is_empty() {
        return Err(BackendError::Realize(format!(
            "empty flake URI in `{raw_ref}`"
        )));
    }
    if raw_uri == ".." || raw_uri.starts_with("../") {
        return Err(BackendError::Realize(format!(
            "relative flake reference `{raw_ref}` cannot traverse above project directory"
        )));
    }
    validate_flake_url(raw_uri)?;
    if raw_uri.starts_with("path:") {
        let _checked = nix_attr_access("root", raw_attr)?;
        return Ok(ParsedFlakeRef {
            eval_uri: raw_uri.to_owned(),
            lock_uri: raw_uri.to_owned(),
            attr: raw_attr.to_owned(),
            is_local: true,
        });
    }
    let (eval_uri, lock_uri, is_local) = if is_relative_flake_url(raw_uri) {
        let base = config_dir.ok_or_else(|| {
            BackendError::Realize(format!(
                "relative flake reference `{raw_ref}` requires a project config directory"
            ))
        })?;
        let canon_base = fs::canonicalize(base).map_err(|err| {
            BackendError::Realize(format!(
                "failed to canonicalize project directory `{}` for `{raw_ref}`: {err}",
                base.display()
            ))
        })?;
        let joined = if raw_uri == "." {
            canon_base.clone()
        } else {
            canon_base.join(raw_uri)
        };
        let canon_target = fs::canonicalize(&joined).map_err(|err| {
            BackendError::Realize(format!(
                "relative flake reference `{raw_ref}` does not exist under `{}`: {err}",
                canon_base.display()
            ))
        })?;
        if !canon_target.starts_with(&canon_base) {
            return Err(BackendError::Realize(format!(
                "relative flake reference `{raw_ref}` escapes project directory"
            )));
        }
        (
            format!("path:{}", canon_target.display()),
            raw_uri.to_owned(),
            true,
        )
    } else {
        (raw_uri.to_owned(), raw_uri.to_owned(), false)
    };
    let _checked = nix_attr_access("root", raw_attr)?;
    Ok(ParsedFlakeRef {
        eval_uri,
        lock_uri,
        attr: raw_attr.to_owned(),
        is_local,
    })
}

#[derive(Debug, serde::Deserialize)]
struct FlakeMetadataJson {
    #[serde(default)]
    url: String,
}

#[derive(Debug, serde::Deserialize)]
struct FlakeEvalJson {
    #[serde(default)]
    root: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    outputs: Vec<OutputRecord>,
}

impl FlakeResolver for LocalFlakeResolver {
    fn resolve_flake(
        &self,
        flake_ref: &str,
        system: &str,
        config_dir: Option<&Path>,
    ) -> Result<ResolvedFlakePkg, BackendError> {
        validate_system(system)?;
        let parsed = parse_flake_ref(flake_ref, config_dir)?;
        let nix_bin = resolve_executable("nix");

        let (eval_url, locked_url) = if parsed.is_local {
            (parsed.eval_uri.clone(), parsed.lock_uri.clone())
        } else {
            let meta_out = Command::new(&nix_bin)
                .args([
                    "flake",
                    "metadata",
                    "--extra-experimental-features",
                    "nix-command flakes",
                    "--json",
                    &parsed.eval_uri,
                ])
                .output()
                .map_err(|e| {
                    BackendError::Realize(format!("failed to spawn nix flake metadata: {e}"))
                })?;
            if !meta_out.status.success() {
                let stderr = String::from_utf8_lossy(&meta_out.stderr);
                return Err(BackendError::Realize(format!(
                    "nix flake metadata failed for `{}`: {}",
                    parsed.eval_uri,
                    stderr.trim()
                )));
            }
            let meta: FlakeMetadataJson =
                serde_json::from_slice(&meta_out.stdout).map_err(|e| {
                    BackendError::Realize(format!("failed parsing nix flake metadata JSON: {e}"))
                })?;
            let locked = if meta.url.is_empty() {
                parsed.lock_uri.clone()
            } else {
                validate_flake_url(&meta.url)?;
                meta.url
            };
            (locked.clone(), locked)
        };

        let escaped_eval_url = escape_nix_string(&eval_url);
        let path_list: Vec<String> = parsed
            .attr
            .split('.')
            .map(|seg| format!("\"{}\"", escape_nix_string(seg)))
            .collect();
        let nix_path_list = format!("[ {} ]", path_list.join(" "));
        let expr = format!(
            "let \
               f = builtins.getFlake \"{escaped_eval_url}\"; \
               path = {nix_path_list}; \
               lookup = root: builtins.foldl' (acc: k: if acc != null && builtins.isAttrs acc && builtins.hasAttr k acc then acc.${{k}} else null) root path; \
               fromPkgs = lookup (f.packages.\"{system}\" or {{}}); \
               fromLegacy = lookup (f.legacyPackages.\"{system}\" or {{}}); \
               root = if fromPkgs != null then \"packages\" else \"legacyPackages\"; \
               p = if fromPkgs != null then fromPkgs else if fromLegacy != null then fromLegacy else builtins.throw \"flake attribute not found in packages.{system} or legacyPackages.{system}\"; \
             in {{ \
               inherit root; \
               version = p.version or (builtins.parseDrvName (p.name or \"\")).version; \
               outputs = map (o: {{ name = o; path = builtins.unsafeDiscardStringContext p.${{o}}.outPath; default = o == (p.outputName or \"out\"); }}) (p.outputs or [\"out\"]); \
             }}"
        );

        let eval_out = Command::new(&nix_bin)
            .args([
                "eval",
                "--extra-experimental-features",
                "nix-command flakes",
                "--impure",
                "--json",
                "--expr",
                &expr,
            ])
            .output()
            .map_err(|e| BackendError::Realize(format!("failed to spawn nix eval: {e}")))?;
        if !eval_out.status.success() {
            let stderr = String::from_utf8_lossy(&eval_out.stderr);
            return Err(BackendError::Realize(format!(
                "nix eval failed for flake `{flake_ref}`: {}",
                stderr.trim()
            )));
        }
        let evaluated: FlakeEvalJson = serde_json::from_slice(&eval_out.stdout).map_err(|e| {
            BackendError::Realize(format!("failed parsing nix flake eval JSON: {e}"))
        })?;
        let attr_root = if evaluated.root == "packages" {
            "packages".to_owned()
        } else {
            "legacyPackages".to_owned()
        };
        let version = if evaluated.version.is_empty() {
            "0".to_owned()
        } else {
            evaluated.version
        };

        Ok(ResolvedFlakePkg {
            flake_url: locked_url,
            attr: parsed.attr,
            attr_root,
            version,
            outputs: evaluated.outputs,
        })
    }
}

/// Nix backend backed by a [`VersionIndex`] (default: Nixhub v2 + local cache) with an optional
/// local nixpkgs flake fallback and explicit flake resolver.
pub struct NixBackend {
    system: String,
    index: Box<dyn VersionIndex>,
    fallback: Option<Box<dyn NixpkgsFallback>>,
    flake_resolver: Option<Box<dyn FlakeResolver>>,
}

impl fmt::Debug for NixBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NixBackend")
            .field("system", &self.system)
            .finish_non_exhaustive()
    }
}

impl NixBackend {
    /// Creates a [`NixBackend`] using the current host Nix system tuple and Nixhub client.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if the current host arch/OS is not supported by Nix.
    pub fn with_nixhub(cache_dir: &Path) -> Result<Self, BackendError> {
        Self::with_nixhub_url(cache_dir, None)
    }

    /// Creates a [`NixBackend`] with an optional custom Nixhub HTTPS base URL and local nixpkgs
    /// flake fallback.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if the current host arch/OS is not supported by Nix.
    pub fn with_nixhub_url(cache_dir: &Path, base_url: Option<&str>) -> Result<Self, BackendError> {
        let system = detect_nix_system()?.to_owned();
        Ok(Self {
            system,
            index: Box::new(NixhubClient::with_base_url(cache_dir, base_url)),
            fallback: Some(Box::new(LocalNixpkgsFallback)),
            flake_resolver: Some(Box::new(LocalFlakeResolver)),
        })
    }

    /// Creates a [`NixBackend`] with a custom system tuple and [`VersionIndex`] (for testing).
    pub fn new(system: String, index: Box<dyn VersionIndex>) -> Self {
        Self {
            system,
            index,
            fallback: None,
            flake_resolver: None,
        }
    }

    /// Attaches a custom [`NixpkgsFallback`] (for testing).
    #[must_use]
    pub fn with_fallback(mut self, fallback: Box<dyn NixpkgsFallback>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Attaches a custom [`FlakeResolver`] (for testing).
    #[must_use]
    pub fn with_flake_resolver(mut self, resolver: Box<dyn FlakeResolver>) -> Self {
        self.flake_resolver = Some(resolver);
        self
    }

    /// Returns the Nix system tuple used by this backend (e.g. `x86_64-linux`).
    pub fn system(&self) -> &str {
        &self.system
    }
    fn resolve_explicit_flake(
        &self,
        name: &str,
        kind: PackageKind,
        flake_ref: &str,
        ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        let resolver = self.flake_resolver.as_deref().ok_or_else(|| {
            BackendError::Realize(format!(
                "flake resolver unavailable for `{name}` (`{flake_ref}`)"
            ))
        })?;
        let pkg = resolver.resolve_flake(flake_ref, &self.system, ctx.config_dir)?;
        let plat_record = PlatformRecord {
            system: self.system.clone(),
            attribute_path: pkg.attr.clone(),
            commit_hash: String::new(),
            flake_url: Some(pkg.flake_url.clone()),
            outputs: pkg.outputs,
        };
        let (outputs, store_paths) = select_outputs(&plat_record, kind);
        let mut platforms = if !ctx.refresh
            && let Some(existing) = ctx.existing_lock.and_then(|l| l.get(kind, name))
            && existing.backend == "nix"
            && existing.requested == flake_ref
            && let Ok(parsed_existing) = NixLockedRef::from_locked(existing)
        {
            parsed_existing.platforms
        } else {
            BTreeMap::new()
        };
        platforms.insert(
            self.system.clone(),
            NixPlatformRef {
                commit: String::new(),
                flake_url: Some(pkg.flake_url.clone()),
                attr: pkg.attr.clone(),
                attr_root: Some(pkg.attr_root.clone()),
                store_paths,
                outputs,
            },
        );
        let locked_ref = NixLockedRef {
            name: name.to_owned(),
            kind,
            commit: String::new(),
            flake_url: Some(pkg.flake_url),
            attr: pkg.attr,
            attr_root: Some(pkg.attr_root),
            explicit_flake: true,
            platforms,
        };
        Ok(LockedPackage {
            name: name.to_owned(),
            kind,
            backend: "nix".to_owned(),
            requested: flake_ref.to_owned(),
            resolved_version: pkg.version,
            backend_data: locked_ref.to_backend_data(),
        })
    }

    fn fetch_package_with_fallback(
        &self,
        name: &str,
        freshness: Freshness,
    ) -> Result<PackageRecord, BackendError> {
        match self.index.fetch_package(name, freshness) {
            Ok(record) => Ok(record),
            Err(nixhub_err @ (BackendError::Index(_) | BackendError::PackageNotFound { .. })) => {
                if let Some(ref fallback) = self.fallback {
                    match fallback.fetch_package(name, &self.system) {
                        Ok(rec) => {
                            warn!(
                                "nixhub lookup failed for `{name}` ({nixhub_err}), resolved from local nixpkgs flake"
                            );
                            Ok(rec)
                        }
                        Err(fb_err) => {
                            debug!("local nixpkgs fallback also failed for `{name}`: {fb_err}");
                            Err(nixhub_err)
                        }
                    }
                } else {
                    Err(nixhub_err)
                }
            }
            Err(err) => Err(err),
        }
    }
}

/// Detects the current Nix system tuple (e.g. `x86_64-linux`, `aarch64-darwin`).
///
/// # Errors
///
/// Returns [`BackendError::Realize`] for unsupported arch/OS combinations.
pub fn detect_nix_system() -> Result<&'static str, BackendError> {
    match (env::consts::ARCH, env::consts::OS) {
        ("x86_64", "linux") => Ok("x86_64-linux"),
        ("aarch64", "linux") => Ok("aarch64-linux"),
        ("x86_64", "macos") => Ok("x86_64-darwin"),
        ("aarch64", "macos") => Ok("aarch64-darwin"),
        (arch, os) => Err(BackendError::Realize(format!(
            "unsupported host platform `{arch}-{os}` for Nix backend"
        ))),
    }
}

impl Backend for NixBackend {
    fn name(&self) -> &'static str {
        "nix"
    }

    #[expect(
        clippy::too_many_lines,
        reason = "resolves flake refs or Nixhub/nixpkgs versions and merges cross-platform lock pins"
    )]
    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        if let Some(flake_ref) = ctx.flake_ref {
            return self.resolve_explicit_flake(name, kind, flake_ref, ctx);
        }
        let freshness = if ctx.refresh {
            Freshness::Refresh
        } else {
            Freshness::AllowCached
        };
        let record = self.fetch_package_with_fallback(name, freshness)?;

        let existing_commits: BTreeSet<String> = ctx.existing_lock.map_or_default(|lock| {
            lock.packages
                .values()
                .filter(|p| p.backend == "nix")
                .filter_map(|p| p.backend_data.get("commit").and_then(toml::Value::as_str))
                .map(ToOwned::to_owned)
                .collect()
        });

        let host_releases: Vec<_> = record
            .releases
            .iter()
            .filter(|rel| rel.platforms.iter().any(|p| p.system == self.system))
            .collect();

        if host_releases.is_empty() {
            return Err(BackendError::UnsupportedPlatform {
                name: name.to_owned(),
                version: req.to_string(),
                system: self.system.clone(),
            });
        }

        let versions: Vec<String> = host_releases
            .iter()
            .map(|rel| rel.version.clone())
            .collect();

        let Some(chosen_version) = req.select_best(&versions) else {
            let sample = versions
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            return Err(BackendError::NoMatchingVersion {
                name: name.to_owned(),
                requested: req.to_string(),
                available: sample,
            });
        };

        let matching_host_releases: Vec<_> = host_releases
            .into_iter()
            .filter(|r| r.version == chosen_version)
            .collect();

        // Prefer a release whose commit is already pinned in `malm.lock`.
        let chosen_release = matching_host_releases
            .iter()
            .find(|rel| {
                rel.platforms
                    .iter()
                    .any(|p| p.system == self.system && existing_commits.contains(&p.commit_hash))
            })
            .or_else(|| matching_host_releases.first())
            .copied()
            .ok_or_else(|| BackendError::UnsupportedPlatform {
                name: name.to_owned(),
                version: chosen_version.to_owned(),
                system: self.system.clone(),
            })?;

        let host_platform = chosen_release
            .platforms
            .iter()
            .find(|p| p.system == self.system)
            .ok_or_else(|| BackendError::UnsupportedPlatform {
                name: name.to_owned(),
                version: chosen_version.to_owned(),
                system: self.system.clone(),
            })?;

        let mut platforms = collect_platform_refs(
            &record.releases,
            chosen_version,
            chosen_release,
            &self.system,
            kind,
        );
        if !ctx.refresh
            && let Some(existing) = ctx.existing_lock.and_then(|l| l.get(kind, name))
            && existing.backend == "nix"
            && !existing.is_explicit_flake()
            && existing.resolved_version == chosen_version
            && let Ok(parsed_existing) = NixLockedRef::from_locked(existing)
        {
            for (sys, plat) in parsed_existing.platforms {
                platforms.entry(sys).or_insert(plat);
            }
        }

        let locked_ref = NixLockedRef {
            name: name.to_owned(),
            kind,
            commit: host_platform.commit_hash.clone(),
            flake_url: host_platform.flake_url.clone(),
            attr: host_platform.attribute_path.clone(),
            attr_root: None,
            explicit_flake: false,
            platforms,
        };

        Ok(LockedPackage {
            name: name.to_owned(),
            kind,
            backend: "nix".to_owned(),
            requested: req.to_string(),
            resolved_version: chosen_version.to_owned(),
            backend_data: locked_ref.to_backend_data(),
        })
    }

    fn list_versions(&self, name: &str) -> Result<Vec<String>, BackendError> {
        let record = self.index.fetch_package(name, Freshness::AllowCached)?;
        Ok(record
            .releases
            .into_iter()
            .filter(|rel| rel.platforms.iter().any(|p| p.system == self.system))
            .map(|rel| rel.version)
            .collect())
    }

    fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError> {
        self.index.search(query)
    }

    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        if req.packages.is_empty() {
            return Ok(RealizedEnv::default());
        }

        let refs: Vec<NixLockedRef> = req
            .packages
            .iter()
            .map(NixLockedRef::from_locked)
            .collect::<Result<Vec<_>, _>>()?;

        let gcroot_dir = req.cache_dir.join("gcroots").join(req.env_key);
        fs::create_dir_all(&gcroot_dir)?;

        // Fast path for BOTH tools and libraries when precomputed store paths are available:
        // single batched `nix-store --realise --add-root` call, zero nixpkgs eval, zero stdenvNoCC PATH pollution.
        let all_direct: Option<Vec<(PackageKind, String)>> = refs
            .iter()
            .map(|r| {
                r.store_paths_for(&self.system).map(|paths| {
                    paths
                        .iter()
                        .map(|p| (r.kind, p.clone()))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Option<Vec<_>>>()
            .map(|nested| nested.into_iter().flatten().collect());

        if let Some(items) = all_direct
            && !items.is_empty()
        {
            match realize_store_paths(&self.system, &items, &gcroot_dir) {
                Ok(DirectRealize::Ready(realized)) => return Ok(realized),
                Ok(DirectRealize::NeedsMkShell { hook_path }) => {
                    debug!(
                        "library `{hook_path}` ships nix-support/setup-hook; falling back to mkShellNoCC"
                    );
                }
                Err(err) => {
                    warn!("direct store-path realization failed, falling back to nix build: {err}");
                }
            }
        }

        let has_libraries = refs.iter().any(|r| r.kind == PackageKind::Library);

        if !has_libraries {
            let expr = generate_symlink_join_expr(
                &self.system,
                &refs,
                req.project_dir,
                &req.package_dirs,
            )?;
            let out_link = gcroot_dir.join("profile");
            run_nix_build_expr(&expr, &out_link)?;

            let mut patch = EnvPatch::default();
            let bin_dir = out_link.join("bin");
            if bin_dir.is_dir() {
                patch.path_prepend.push(bin_dir.display().to_string());
            }

            return Ok(RealizedEnv {
                patch,
                gc_roots: vec![out_link],
            });
        }

        // Fallback library path when store paths aren't cached: evaluate `mkShellNoCC`.
        let shell_expr =
            generate_mk_shell_expr(&self.system, &refs, req.project_dir, &req.package_dirs)?;
        let profile_link = gcroot_dir.join("dev-profile");
        let dev_env_json = run_nix_print_dev_env(&shell_expr, &profile_link)?;
        let mut patch = extract_dev_env_patch(&dev_env_json)?;
        if self.system.ends_with("-darwin") {
            patch.env_prepend.remove("LD_RUN_PATH");
        }
        retain_existing_dirs(&mut patch);

        Ok(RealizedEnv {
            patch,
            gc_roots: vec![profile_link],
        })
    }

    fn check_host(&self) -> Vec<BackendDiagnostic> {
        let has_nix = Command::new("nix")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success());
        if has_nix {
            Vec::new()
        } else {
            vec![BackendDiagnostic::error(
                "missing_nix",
                "`nix` binary not found on PATH; install Nix or switch `default_backend` to `aqua` (tools)",
            )]
        }
    }

    fn has_host_platform(&self, pkg: &LockedPackage) -> bool {
        NixLockedRef::from_locked(pkg)
            .is_ok_and(|locked| locked.flake_source_and_attr_for(&self.system).is_ok())
    }

    fn validate_locked(&self, pkg: &LockedPackage) -> Vec<BackendDiagnostic> {
        let mut diags = Vec::new();
        match NixLockedRef::from_locked(pkg) {
            Ok(locked) => {
                if !locked.has_platform(&self.system) {
                    diags.push(BackendDiagnostic::error(
                        "missing_platform",
                        format!(
                            "`{}` has no locked Nix metadata for current system `{}`",
                            pkg.name, self.system
                        ),
                    ));
                    return diags;
                }
                match locked.flake_source_and_attr_for(&self.system) {
                    Ok((_source, attr)) => {
                        if let Err(err) = nix_attr_access("root", attr) {
                            diags.push(BackendDiagnostic::error(
                                "invalid_lock_entry",
                                format!(
                                    "`{}` has invalid Nix attribute `{attr}` for system `{}`: {err}",
                                    pkg.name, self.system
                                ),
                            ));
                        }
                        for out_name in locked.outputs_for(&self.system) {
                            if let Err(err) = output_ref("p", out_name) {
                                diags.push(BackendDiagnostic::error(
                                    "invalid_lock_entry",
                                    format!(
                                        "`{}` has invalid Nix output `{out_name}` for system `{}`: {err}",
                                        pkg.name, self.system
                                    ),
                                ));
                            }
                        }
                        if let Some(paths) = locked.store_paths_for(&self.system) {
                            for store_path in paths {
                                if let Err(err) = validate_store_path(store_path) {
                                    diags.push(BackendDiagnostic::error(
                                        "invalid_lock_entry",
                                        format!(
                                            "`{}` has invalid Nix store path `{store_path}`: {err}",
                                            pkg.name
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        diags.push(BackendDiagnostic::error(
                            "invalid_lock_entry",
                            format!("`{}` has invalid Nix lock metadata: {err}", pkg.name),
                        ));
                    }
                }
            }
            Err(err) => {
                diags.push(BackendDiagnostic::error(
                    "invalid_lock_entry",
                    format!("`{}` has invalid Nix lock metadata: {err}", pkg.name),
                ));
            }
        }
        diags
    }
}

/// Drops search-path entries for directories a package doesn't actually ship.
fn retain_existing_dirs(patch: &mut EnvPatch) {
    patch.path_prepend.retain(|dir| Path::new(dir).is_dir());
    for entries in patch.env_prepend.values_mut() {
        entries.retain(|dir| Path::new(dir).is_dir());
    }
    patch.env_prepend.retain(|_, entries| !entries.is_empty());
}

fn select_outputs(plat: &PlatformRecord, kind: PackageKind) -> (Vec<String>, Vec<String>) {
    let mut names = Vec::new();
    let mut paths = Vec::new();
    let preferred: &[&str] = match kind {
        PackageKind::Tool => &["bin", "out"],
        PackageKind::Library => &["dev", "out", "lib", "bin"],
    };

    for &want in preferred {
        for out in &plat.outputs {
            if out.name == want && !out.path.is_empty() && !names.iter().any(|n| n == want) {
                names.push(want.to_owned());
                paths.push(out.path.clone());
            }
        }
    }

    if names.is_empty() {
        for out in &plat.outputs {
            if is_useful_default(out)
                && !out.path.is_empty()
                && !names.contains(&out.name)
                && !paths.contains(&out.path)
            {
                names.push(out.name.clone());
                paths.push(out.path.clone());
            }
        }
    }

    (names, paths)
}

fn is_useful_default(out: &OutputRecord) -> bool {
    out.default && out.name != "man" && out.name != "doc"
}

enum DirectRealize {
    Ready(RealizedEnv),
    NeedsMkShell { hook_path: String },
}

fn realize_store_paths(
    system: &str,
    items: &[(PackageKind, String)],
    gcroot_dir: &Path,
) -> Result<DirectRealize, BackendError> {
    let mut unique_paths: Vec<(&str, PackageKind)> = Vec::new();
    for (kind, path) in items {
        validate_store_path(path)?;
        if let Some(existing) = unique_paths.iter_mut().find(|(p, _)| *p == path.as_str()) {
            // If requested as both Tool and Library, keep Library so lib/header dirs are also exposed.
            if *kind == PackageKind::Library {
                existing.1 = PackageKind::Library;
            }
        } else {
            unique_paths.push((path.as_str(), *kind));
        }
    }

    debug!("realizing {} nix store paths directly", unique_paths.len());

    // Single batched `nix-store --realise --add-root` call (no N+1 spawns, no GC TOCTOU).
    let root_prefix = gcroot_dir.join("item");
    let nix_store_bin = resolve_executable("nix-store");
    let path_args: Vec<&str> = unique_paths.iter().map(|(p, _)| *p).collect();

    let output = Command::new(&nix_store_bin)
        .arg("--realise")
        .arg("--add-root")
        .arg(&root_prefix)
        .args(&path_args)
        .output()
        .map_err(|e| BackendError::Realize(format!("failed to spawn nix-store: {e}")))?;

    if !output.status.success() {
        for idx in 0..unique_paths.len() {
            let root_link = if idx == 0 {
                root_prefix.clone()
            } else {
                gcroot_dir.join(format!("item-{idx}"))
            };
            drop(fs::remove_file(&root_link));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BackendError::Realize(format!(
            "nix-store --realise failed: {}",
            stderr.trim()
        )));
    }

    let mut gc_roots = Vec::with_capacity(unique_paths.len());
    for idx in 0..unique_paths.len() {
        let root_link = if idx == 0 {
            root_prefix.clone()
        } else {
            gcroot_dir.join(format!("item-{idx}"))
        };
        if fs::symlink_metadata(&root_link).is_ok() {
            gc_roots.push(root_link);
        }
    }

    let expanded = with_propagated_libraries(&unique_paths);
    if let Some(hook_path) = has_library_setup_hook(&expanded) {
        let hook_path = hook_path.to_owned();
        for link in &gc_roots {
            drop(fs::remove_file(link));
        }
        return Ok(DirectRealize::NeedsMkShell { hook_path });
    }

    let patch = build_direct_env_patch(system, &expanded);
    Ok(DirectRealize::Ready(RealizedEnv { patch, gc_roots }))
}

/// Returns the first store path that ships `nix-support/setup-hook` when the environment
/// contains any library, since compiler/pkg-config tool wrappers and libraries with setup hooks
/// need `mkShellNoCC` to evaluate wrapper flags and hook exports accurately.
fn has_library_setup_hook(expanded: &[(String, PackageKind)]) -> Option<&str> {
    let has_any_library = expanded
        .iter()
        .any(|(_, kind)| *kind == PackageKind::Library);
    if !has_any_library {
        return None;
    }
    expanded.iter().find_map(|(store_path, _)| {
        Path::new(store_path)
            .join("nix-support/setup-hook")
            .is_file()
            .then_some(store_path.as_str())
    })
}

fn build_direct_env_patch(system: &str, expanded: &[(String, PackageKind)]) -> EnvPatch {
    let is_darwin = system.ends_with("-darwin");
    let mut patch = EnvPatch::default();
    for (store_path, kind) in expanded {
        let base = Path::new(store_path);
        let bin_dir = base.join("bin");
        if bin_dir.is_dir() {
            push_unique(&mut patch.path_prepend, bin_dir.display().to_string());
        }

        if *kind == PackageKind::Library {
            for sub in ["lib/pkgconfig", "share/pkgconfig"] {
                let dir = base.join(sub);
                if dir.is_dir() {
                    push_prepend(&mut patch, "PKG_CONFIG_PATH", &dir);
                }
            }
            let inc = base.join("include");
            if inc.is_dir() {
                push_prepend(&mut patch, "CPATH", &inc);
            }
            let lib_dir = base.join("lib");
            if lib_dir.is_dir() {
                push_prepend(&mut patch, "LIBRARY_PATH", &lib_dir);
                // `ld` on Linux uses `LD_RUN_PATH` as the rpath when none is passed, so linked
                // binaries start without setting `LD_LIBRARY_PATH`. macOS `dyld` ignores it.
                if !is_darwin {
                    push_prepend(&mut patch, "LD_RUN_PATH", &lib_dir);
                }
                if lib_dir.join("cmake").is_dir() {
                    push_prepend(&mut patch, "CMAKE_PREFIX_PATH", base);
                }
            }
            let aclocal = base.join("share/aclocal");
            if aclocal.is_dir() {
                push_prepend(&mut patch, "ACLOCAL_PATH", &aclocal);
            }
        }
    }
    patch
}

/// Appends the libraries that `paths` list as propagated, which their headers and `.pc` files need.
///
/// They are in the closure of `paths`, so they have been realized and rooted along with them.
fn with_propagated_libraries(paths: &[(&str, PackageKind)]) -> Vec<(String, PackageKind)> {
    let mut all: Vec<(String, PackageKind)> = paths
        .iter()
        .map(|(path, kind)| ((*path).to_owned(), *kind))
        .collect();
    let mut seen: BTreeSet<String> = all.iter().map(|(p, _)| p.clone()).collect();
    let mut next = 0;
    while let Some((path, kind)) = all.get(next).cloned() {
        next += 1;
        if kind != PackageKind::Library {
            continue;
        }
        let list = Path::new(&path).join("nix-support/propagated-build-inputs");
        for input in fs::read_to_string(list)
            .unwrap_or_default()
            .split_whitespace()
        {
            if validate_store_path(input).is_ok() && seen.insert(input.to_owned()) {
                all.push((input.to_owned(), PackageKind::Library));
            }
        }
    }
    all
}

fn collect_platform_refs(
    releases: &[ReleaseRecord],
    chosen_version: &str,
    chosen_release: &ReleaseRecord,
    host_system: &str,
    kind: PackageKind,
) -> BTreeMap<String, NixPlatformRef> {
    let mut platforms = BTreeMap::new();
    for rel in releases.iter().filter(|r| r.version == chosen_version) {
        for plat in &rel.platforms {
            let is_host_chosen = std::ptr::eq(rel, chosen_release) && plat.system == host_system;
            if is_host_chosen || !platforms.contains_key(&plat.system) {
                let (outputs, store_paths) = select_outputs(plat, kind);
                platforms.insert(
                    plat.system.clone(),
                    NixPlatformRef {
                        commit: plat.commit_hash.clone(),
                        flake_url: plat.flake_url.clone(),
                        attr: plat.attribute_path.clone(),
                        attr_root: None,
                        store_paths,
                        outputs,
                    },
                );
            }
        }
    }
    platforms
}

fn push_unique(list: &mut Vec<String>, val: String) {
    if !list.contains(&val) {
        list.push(val);
    }
}

fn push_prepend(patch: &mut EnvPatch, var: &str, dir: &Path) {
    let slot = patch.env_prepend.entry(var.to_owned()).or_default();
    push_unique(slot, dir.display().to_string());
}

fn resolve_executable(name: &str) -> PathBuf {
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(name)
}

fn run_nix_build_expr(expr: &str, out_link: &Path) -> Result<(), BackendError> {
    debug!("running nix build for {}", out_link.display());
    let nix_bin = resolve_executable("nix");
    let output = Command::new(&nix_bin)
        .args([
            "build",
            "--extra-experimental-features",
            "nix-command flakes",
            "--impure",
            "--out-link",
        ])
        .arg(out_link)
        .args(["--expr", expr])
        .output()
        .map_err(|e| BackendError::Realize(format!("failed to spawn nix build: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BackendError::Realize(format!(
            "nix build failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

fn run_nix_print_dev_env(expr: &str, profile_link: &Path) -> Result<Vec<u8>, BackendError> {
    debug!(
        "running nix print-dev-env --json for {}",
        profile_link.display()
    );
    // Resolve `nix` from parent PATH before `env_clear()` so NixOS, macOS, and standard Nix installs work.
    let nix_bin = resolve_executable("nix");
    let mut cmd = Command::new(&nix_bin);
    cmd.env_clear();
    for key in [
        "HOME",
        "USER",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "NIX_SSL_CERT_FILE",
        "SSL_CERT_FILE",
        "CURL_CA_BUNDLE",
        "NIX_REMOTE",
        "NIX_CONFIG",
        "NIX_USER_CONF_FILES",
        "NIX_PATH",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "TMPDIR",
    ] {
        if let Some(val) = env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("PATH", "/usr/bin:/bin");

    let output = cmd
        .args([
            "print-dev-env",
            "--extra-experimental-features",
            "nix-command flakes",
            "--impure",
            "--json",
            "--profile",
        ])
        .arg(profile_link)
        .args(["--expr", expr])
        .output()
        .map_err(|e| BackendError::Realize(format!("failed to spawn nix print-dev-env: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BackendError::Realize(format!(
            "nix print-dev-env failed: {}",
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use malm_backend::{Backend as _, BackendError, ResolveContext, SearchResult};
    use malm_core::lockfile::{Lockfile, PackageKind};
    use malm_core::version::VersionReq;

    use super::{
        FlakeResolver, NixBackend, NixpkgsFallback, ResolvedFlakePkg, build_direct_env_patch,
        has_library_setup_hook, parse_flake_ref,
    };
    use crate::nixhub::{
        Freshness, OutputRecord, PackageRecord, PlatformRecord, ReleaseRecord, VersionIndex,
    };

    const COMMIT_1: &str = "1111111111111111111111111111111111111111";
    const COMMIT_2: &str = "2222222222222222222222222222222222222222";
    const COMMIT_DARWIN: &str = "3333333333333333333333333333333333333333";

    struct FakeIndex {
        record: PackageRecord,
    }

    impl VersionIndex for FakeIndex {
        fn fetch_package(
            &self,
            name: &str,
            _freshness: Freshness,
        ) -> Result<PackageRecord, BackendError> {
            if name == self.record.name {
                Ok(self.record.clone())
            } else {
                Err(BackendError::PackageNotFound {
                    backend: "nix".to_owned(),
                    name: name.to_owned(),
                })
            }
        }

        fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
            Ok(vec![SearchResult {
                name: self.record.name.clone(),
                summary: self.record.summary.clone(),
            }])
        }
    }

    #[test]
    fn libraries_bring_their_propagated_inputs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let support = tmp.path().join("nix-support");
        std::fs::create_dir_all(&support).unwrap();
        let dep = "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-dep-dev";
        std::fs::write(
            support.join("propagated-build-inputs"),
            format!("{dep} {dep} /tmp/evil\n"),
        )
        .unwrap();

        let path = tmp.path().to_str().unwrap();
        let expand = |kind| super::with_propagated_libraries(&[(path, kind)]);
        assert_eq!(
            expand(PackageKind::Library)[1..],
            [(dep.to_owned(), PackageKind::Library)]
        );
        assert_eq!(expand(PackageKind::Tool).len(), 1);
    }

    #[test]
    fn resolves_minor_prefix_and_merges_cross_platform_siblings() {
        let index = FakeIndex {
            record: PackageRecord {
                name: "ripgrep".to_owned(),
                summary: "grep".to_owned(),
                releases: vec![
                    ReleaseRecord {
                        version: "15.1.4".to_owned(),
                        platforms: vec![PlatformRecord {
                            system: "aarch64-darwin".to_owned(),
                            attribute_path: "ripgrep".to_owned(),
                            commit_hash: COMMIT_DARWIN.to_owned(),
                            flake_url: None,
                            outputs: vec![OutputRecord {
                                name: "out".to_owned(),
                                path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rg-darwin"
                                    .to_owned(),
                                default: true,
                            }],
                        }],
                    },
                    ReleaseRecord {
                        version: "15.1.0".to_owned(),
                        platforms: vec![PlatformRecord {
                            system: "x86_64-linux".to_owned(),
                            attribute_path: "ripgrep".to_owned(),
                            commit_hash: COMMIT_1.to_owned(),
                            flake_url: None,
                            outputs: vec![OutputRecord {
                                name: "out".to_owned(),
                                path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rg-15.1.0"
                                    .to_owned(),
                                default: true,
                            }],
                        }],
                    },
                    ReleaseRecord {
                        version: "15.1.4".to_owned(),
                        platforms: vec![PlatformRecord {
                            system: "x86_64-linux".to_owned(),
                            attribute_path: "ripgrep".to_owned(),
                            commit_hash: COMMIT_2.to_owned(),
                            flake_url: None,
                            outputs: vec![OutputRecord {
                                name: "out".to_owned(),
                                path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rg-15.1.4"
                                    .to_owned(),
                                default: true,
                            }],
                        }],
                    },
                ],
            },
        };

        let backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(index));
        let locked = backend
            .resolve(
                "ripgrep",
                PackageKind::Tool,
                &VersionReq::parse("15.1").unwrap(),
                &ResolveContext {
                    existing_lock: Some(&Lockfile::default()),
                    refresh: false,
                    flake_ref: None,
                    config_dir: None,
                },
            )
            .unwrap();

        assert_eq!(locked.resolved_version, "15.1.4");
        assert_eq!(locked.backend_data["commit"].as_str(), Some(COMMIT_2));
        let plats = locked.backend_data["platforms"].as_table().unwrap();
        assert!(plats.contains_key("x86_64-linux"));
        assert!(plats.contains_key("aarch64-darwin"));
        assert_eq!(
            plats["aarch64-darwin"]["commit"].as_str(),
            Some(COMMIT_DARWIN)
        );
    }

    #[test]
    fn detects_library_setup_hook_and_omits_ld_run_path_on_darwin() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lib_dir = tmp.path().join("lib");
        let support = tmp.path().join("nix-support");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&support).unwrap();

        let path = tmp.path().to_str().unwrap().to_owned();
        let items = vec![(path.clone(), PackageKind::Library)];
        assert!(has_library_setup_hook(&items).is_none());

        let linux_patch = build_direct_env_patch("x86_64-linux", &items);
        assert!(linux_patch.env_prepend.contains_key("LIBRARY_PATH"));
        assert!(linux_patch.env_prepend.contains_key("LD_RUN_PATH"));

        let darwin_patch = build_direct_env_patch("aarch64-darwin", &items);
        assert!(darwin_patch.env_prepend.contains_key("LIBRARY_PATH"));
        assert!(!darwin_patch.env_prepend.contains_key("LD_RUN_PATH"));

        std::fs::write(support.join("setup-hook"), "addEnvHooks ...").unwrap();
        assert_eq!(has_library_setup_hook(&items), Some(path.as_str()));
        // Pure tool-only env does NOT trigger mkShellNoCC.
        assert!(has_library_setup_hook(&[(path.clone(), PackageKind::Tool)]).is_none());

        // Tool with setup-hook (e.g. gcc/pkg-config) alongside a plain library DOES trigger mkShellNoCC.
        let plain_lib = tempfile::TempDir::new().unwrap();
        let plain_lib_path = plain_lib.path().to_str().unwrap().to_owned();
        assert_eq!(
            has_library_setup_hook(&[
                (path.clone(), PackageKind::Tool),
                (plain_lib_path, PackageKind::Library),
            ]),
            Some(path.as_str())
        );
    }

    struct FailingIndex;

    impl VersionIndex for FailingIndex {
        fn fetch_package(
            &self,
            _name: &str,
            _freshness: Freshness,
        ) -> Result<PackageRecord, BackendError> {
            Err(BackendError::Index("nixhub offline".to_owned()))
        }

        fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
            Ok(Vec::new())
        }
    }

    struct FakeFallback {
        record: PackageRecord,
    }

    impl NixpkgsFallback for FakeFallback {
        fn fetch_package(&self, _name: &str, _system: &str) -> Result<PackageRecord, BackendError> {
            Ok(self.record.clone())
        }
    }

    #[test]
    fn falls_back_to_local_nixpkgs_when_nixhub_is_unreachable() {
        let fallback = FakeFallback {
            record: PackageRecord {
                name: "nixfmt".to_owned(),
                summary: String::new(),
                releases: vec![ReleaseRecord {
                    version: "1.0.0".to_owned(),
                    platforms: vec![PlatformRecord {
                        system: "x86_64-linux".to_owned(),
                        attribute_path: "nixfmt".to_owned(),
                        commit_hash: String::new(),
                        flake_url: Some(
                            "path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-source".to_owned(),
                        ),
                        outputs: vec![OutputRecord {
                            name: "out".to_owned(),
                            path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-nixfmt-1.0.0"
                                .to_owned(),
                            default: true,
                        }],
                    }],
                }],
            },
        };
        let backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(FailingIndex))
            .with_fallback(Box::new(fallback));

        let locked = backend
            .resolve(
                "nixfmt",
                PackageKind::Tool,
                &VersionReq::parse("latest").unwrap(),
                &ResolveContext::default(),
            )
            .unwrap();
        assert_eq!(locked.resolved_version, "1.0.0");
        assert_eq!(backend.validate_locked(&locked), []);
        let nix_ref = crate::nix_expr::NixLockedRef::from_locked(&locked).unwrap();
        let expr = crate::nix_expr::generate_symlink_join_expr(
            "x86_64-linux",
            &[nix_ref],
            None,
            &std::collections::BTreeMap::new(),
        )
        .unwrap();
        assert!(expr.contains(
            "builtins.getFlake \"path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-source\""
        ));
    }

    struct FakeFlakeResolver {
        pkg: ResolvedFlakePkg,
    }

    impl FlakeResolver for FakeFlakeResolver {
        fn resolve_flake(
            &self,
            _flake_ref: &str,
            _system: &str,
            _config_dir: Option<&std::path::Path>,
        ) -> Result<ResolvedFlakePkg, BackendError> {
            Ok(self.pkg.clone())
        }
    }

    #[test]
    fn parses_and_resolves_explicit_flake_refs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rel = parse_flake_ref(".#dev-rust", Some(tmp.path())).unwrap();
        assert!(rel.is_local);
        assert_eq!(rel.attr, "dev-rust");
        assert_eq!(rel.lock_uri, ".");
        assert!(rel.eval_uri.starts_with("path:"));

        let remote = parse_flake_ref("nixpkgs#nixfmt", None).unwrap();
        assert!(!remote.is_local);
        assert_eq!(remote.eval_uri, "nixpkgs");
        assert_eq!(remote.lock_uri, "nixpkgs");
        assert_eq!(remote.attr, "nixfmt");

        let default_attr = parse_flake_ref("github:owner/repo", None).unwrap();
        assert_eq!(default_attr.attr, "default");

        assert!(parse_flake_ref(".#dev-rust", None).is_err());
        assert!(parse_flake_ref("..#dev-rust", Some(tmp.path())).is_err());
        assert!(parse_flake_ref("../other#foo", Some(tmp.path())).is_err());
        assert!(parse_flake_ref("path:/etc#foo", Some(tmp.path())).is_err());
        assert!(parse_flake_ref("foo#bar#baz", None).is_err());
        assert!(parse_flake_ref("--impure#foo", None).is_err());

        // Non-existent relative path and `?` query on relative flake fail closed.
        assert!(parse_flake_ref("./nonexistent#foo", Some(tmp.path())).is_err());
        assert!(parse_flake_ref("./sub?foo=1#bar", Some(tmp.path())).is_err());
        assert!(
            parse_flake_ref(
                "path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-src?bad\"quote#foo",
                None
            )
            .is_err()
        );
    }

    #[test]
    fn explicit_flake_merges_platforms_across_hosts() {
        let resolver = FakeFlakeResolver {
            pkg: ResolvedFlakePkg {
                flake_url: "github:oxalica/rust-overlay/1111111111111111111111111111111111111111"
                    .to_owned(),
                attr: "rust-bin.stable.latest.default".to_owned(),
                attr_root: "legacyPackages".to_owned(),
                version: "1.100.0".to_owned(),
                outputs: vec![OutputRecord {
                    name: "out".to_owned(),
                    path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rust-default-1.100.0"
                        .to_owned(),
                    default: true,
                }],
            },
        };
        let linux_backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(FailingIndex))
            .with_flake_resolver(Box::new(resolver));
        let locked = linux_backend
            .resolve(
                "rust",
                PackageKind::Tool,
                &VersionReq::Latest,
                &ResolveContext {
                    existing_lock: None,
                    refresh: false,
                    flake_ref: Some("github:oxalica/rust-overlay#rust-bin.stable.latest.default"),
                    config_dir: None,
                },
            )
            .unwrap();
        assert_eq!(
            locked.requested,
            "github:oxalica/rust-overlay#rust-bin.stable.latest.default"
        );
        assert_eq!(locked.resolved_version, "1.100.0");
        assert_eq!(linux_backend.validate_locked(&locked), []);
        assert!(linux_backend.has_host_platform(&locked));

        let mut existing_lock = Lockfile::default();
        existing_lock.insert(locked);
        let darwin_resolver = FakeFlakeResolver {
            pkg: ResolvedFlakePkg {
                flake_url: "github:oxalica/rust-overlay/1111111111111111111111111111111111111111"
                    .to_owned(),
                attr: "rust-bin.stable.latest.default".to_owned(),
                attr_root: "legacyPackages".to_owned(),
                version: "1.100.0".to_owned(),
                outputs: vec![OutputRecord {
                    name: "out".to_owned(),
                    path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rust-darwin-1.100.0"
                        .to_owned(),
                    default: true,
                }],
            },
        };
        let darwin_backend = NixBackend::new("aarch64-darwin".to_owned(), Box::new(FailingIndex))
            .with_flake_resolver(Box::new(darwin_resolver));
        assert!(
            !darwin_backend
                .has_host_platform(existing_lock.get(PackageKind::Tool, "rust").unwrap())
        );
        let merged = darwin_backend
            .resolve(
                "rust",
                PackageKind::Tool,
                &VersionReq::Latest,
                &ResolveContext {
                    existing_lock: Some(&existing_lock),
                    refresh: false,
                    flake_ref: Some("github:oxalica/rust-overlay#rust-bin.stable.latest.default"),
                    config_dir: None,
                },
            )
            .unwrap();
        let plats = merged.backend_data["platforms"].as_table().unwrap();
        assert!(plats.contains_key("x86_64-linux"));
        assert!(plats.contains_key("aarch64-darwin"));
    }

    #[test]
    fn validate_locked_catches_invalid_attr_and_outputs() {
        let backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(FailingIndex));
        let bad_ref = crate::nix_expr::NixLockedRef {
            name: "bad".to_owned(),
            kind: PackageKind::Tool,
            commit: COMMIT_1.to_owned(),
            flake_url: None,
            attr: "a..b".to_owned(),
            attr_root: None,
            explicit_flake: false,
            platforms: std::collections::BTreeMap::from([(
                "x86_64-linux".to_owned(),
                crate::nix_expr::NixPlatformRef {
                    commit: COMMIT_1.to_owned(),
                    flake_url: None,
                    attr: "a..b".to_owned(),
                    attr_root: None,
                    store_paths: Vec::new(),
                    outputs: vec!["bad;out".to_owned()],
                },
            )]),
        };
        let pkg = malm_core::lockfile::LockedPackage {
            name: "bad".to_owned(),
            kind: PackageKind::Tool,
            backend: "nix".to_owned(),
            requested: "latest".to_owned(),
            resolved_version: "1.0.0".to_owned(),
            backend_data: bad_ref.to_backend_data(),
        };
        let diags = backend.validate_locked(&pkg);
        assert_eq!(diags.len(), 2);
        assert!(diags.iter().all(|d| d.code == "invalid_lock_entry"));
    }
}
