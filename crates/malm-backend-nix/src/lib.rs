//! Nix backend implementation for `malm`.

#![forbid(unsafe_code)]

mod fallback;
mod flake;
pub mod nix_expr;
pub mod nixhub;
mod realize;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs;
use std::path::Path;
use std::process::Command;

use log::{debug, warn};
use malm_backend::{
    Backend, BackendDiagnostic, BackendError, FlakeDevShellRequest, RealizeRequest, RealizedEnv,
    ResolveContext, SearchResult,
};
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::version::VersionReq;

pub use fallback::{LocalNixpkgsFallback, NixpkgsFallback};
pub use flake::{
    FlakeDevShellRunner, FlakeResolver, LocalFlakeDevShellRunner, LocalFlakeResolver,
    ResolvedFlakePkg,
};

use crate::flake::parse_flake_ref;
use crate::nix_expr::{
    NixLockedRef, NixPlatformRef, extract_dev_env_patch, extract_flake_dev_shell_patch,
    generate_mk_shell_expr, generate_symlink_join_expr, is_relative_flake_url, nix_attr_access,
    output_ref, validate_store_path,
};
use crate::nixhub::{Freshness, NixhubClient, PackageRecord, PlatformRecord, VersionIndex};
use crate::realize::{
    DirectRealize, capture_shell_hook_diff, collect_platform_refs, realize_store_paths,
    retain_existing_dirs, run_nix_build_expr, run_nix_print_dev_env, select_outputs,
};

/// Nix backend backed by a [`VersionIndex`] (default: Nixhub v2 + local cache) with an optional
/// local nixpkgs flake fallback and explicit flake resolver.
pub struct NixBackend {
    system: String,
    index: Box<dyn VersionIndex>,
    fallback: Option<Box<dyn NixpkgsFallback>>,
    flake_resolver: Option<Box<dyn FlakeResolver>>,
    dev_shell_runner: Option<Box<dyn FlakeDevShellRunner>>,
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
            dev_shell_runner: Some(Box::new(LocalFlakeDevShellRunner)),
        })
    }

    /// Creates a [`NixBackend`] with a custom system tuple and [`VersionIndex`] (for testing).
    pub fn new(system: String, index: Box<dyn VersionIndex>) -> Self {
        Self {
            system,
            index,
            fallback: None,
            flake_resolver: None,
            dev_shell_runner: None,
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

    /// Attaches a custom [`FlakeDevShellRunner`] (for testing).
    #[must_use]
    pub fn with_dev_shell_runner(mut self, runner: Box<dyn FlakeDevShellRunner>) -> Self {
        self.dev_shell_runner = Some(runner);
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

    fn realize_flake_dev_shell(
        &self,
        req: &FlakeDevShellRequest<'_>,
    ) -> Result<RealizedEnv, BackendError> {
        let runner = self.dev_shell_runner.as_deref().ok_or_else(|| {
            BackendError::Realize(format!(
                "flake devShell runner unavailable for `{}`",
                req.dev_shell
            ))
        })?;
        let parsed = parse_flake_ref(req.dev_shell, req.project_dir)?;
        let raw_trimmed = req.dev_shell.trim();
        let has_fragment = raw_trimmed.contains('#');
        let (installable, runner_cwd) =
            if parsed.is_local && is_relative_flake_url(&parsed.lock_uri) {
                let inst = if has_fragment {
                    format!("{}#{}", parsed.lock_uri, parsed.attr)
                } else {
                    parsed.lock_uri
                };
                (inst, req.project_dir)
            } else if has_fragment {
                (format!("{}#{}", parsed.eval_uri, parsed.attr), None)
            } else {
                (parsed.eval_uri, None)
            };

        let gcroot_dir = req.cache_dir.join("gcroots").join(req.env_key);
        fs::create_dir_all(&gcroot_dir)?;
        let profile_link = gcroot_dir.join("dev-shell");

        let json_bytes = runner.print_dev_env(&installable, &profile_link, runner_cwd)?;
        let (mut patch, shell_hook) = extract_flake_dev_shell_patch(&json_bytes)?;
        if self.system.ends_with("-darwin") {
            patch.env_prepend.remove("LD_RUN_PATH");
        }

        if req.run_shell_hook
            && let Some(hook) = shell_hook
        {
            capture_shell_hook_diff(&hook, &mut patch, req.project_dir)?;
        }

        let gc_roots = if fs::symlink_metadata(&profile_link).is_ok() {
            vec![profile_link]
        } else {
            Vec::new()
        };
        Ok(RealizedEnv { patch, gc_roots })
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
