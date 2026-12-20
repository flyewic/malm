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
    NixLockedRef, NixPlatformRef, extract_dev_env_patch, generate_mk_shell_expr,
    generate_symlink_join_expr, validate_store_path,
};
use crate::nixhub::{Freshness, NixhubClient, OutputRecord, PlatformRecord, VersionIndex};

/// Nix backend backed by a [`VersionIndex`] (default: Nixhub v2 + local cache).
pub struct NixBackend {
    system: String,
    index: Box<dyn VersionIndex>,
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
        let system = detect_nix_system()?.to_owned();
        Ok(Self {
            system,
            index: Box::new(NixhubClient::new(cache_dir)),
        })
    }

    /// Creates a [`NixBackend`] with a custom system tuple and [`VersionIndex`] (for testing).
    pub fn new(system: String, index: Box<dyn VersionIndex>) -> Self {
        Self { system, index }
    }

    /// Returns the Nix system tuple used by this backend (e.g. `x86_64-linux`).
    pub fn system(&self) -> &str {
        &self.system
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

    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        let freshness = if ctx.refresh {
            Freshness::Refresh
        } else {
            Freshness::AllowCached
        };
        let record = self.index.fetch_package(name, freshness)?;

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

        let platforms = collect_platform_refs(
            &record.releases,
            chosen_version,
            chosen_release,
            &self.system,
            kind,
        );

        let locked_ref = NixLockedRef {
            name: name.to_owned(),
            kind,
            commit: host_platform.commit_hash.clone(),
            attr: host_platform.attribute_path.clone(),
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
            match realize_store_paths(&items, &gcroot_dir) {
                Ok(realized) => return Ok(realized),
                Err(err) => {
                    warn!("direct store-path realization failed, falling back to nix build: {err}");
                }
            }
        }

        let has_libraries = refs.iter().any(|r| r.kind == PackageKind::Library);

        if !has_libraries {
            let expr = generate_symlink_join_expr(&self.system, &refs)?;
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
        let shell_expr = generate_mk_shell_expr(&self.system, &refs)?;
        let profile_link = gcroot_dir.join("dev-profile");
        let dev_env_json = run_nix_print_dev_env(&shell_expr, &profile_link)?;
        let mut patch = extract_dev_env_patch(&dev_env_json)?;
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
                "`nix` binary not found on PATH; install Nix or switch `default_backend` to `aqua` (tools) or `brew`",
            )]
        }
    }

    fn validate_locked(&self, pkg: &LockedPackage) -> Vec<BackendDiagnostic> {
        let mut diags = Vec::new();
        match NixLockedRef::from_locked(pkg) {
            Ok(locked) => match locked.commit_and_attr_for(&self.system) {
                Ok((_commit, attr)) => {
                    if attr.trim().is_empty() {
                        diags.push(BackendDiagnostic::error(
                            "invalid_lock_entry",
                            format!(
                                "`{}` has an empty Nix attribute for system `{}`",
                                pkg.name, self.system
                            ),
                        ));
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
                Err(_) => {
                    diags.push(BackendDiagnostic::error(
                        "missing_platform",
                        format!(
                            "`{}` has no locked Nix metadata for current system `{}`",
                            pkg.name, self.system
                        ),
                    ));
                }
            },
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

fn realize_store_paths(
    items: &[(PackageKind, String)],
    gcroot_dir: &Path,
) -> Result<RealizedEnv, BackendError> {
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
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BackendError::Realize(format!(
            "nix-store --realise failed: {}",
            stderr.trim()
        )));
    }

    let mut patch = EnvPatch::default();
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

    for (store_path, kind) in with_propagated_libraries(&unique_paths) {
        let base = Path::new(&store_path);
        let bin_dir = base.join("bin");
        if bin_dir.is_dir() {
            push_unique(&mut patch.path_prepend, bin_dir.display().to_string());
        }

        if kind == PackageKind::Library {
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
                // `ld` uses this as the rpath when none is passed, so linked binaries start. Setting
                // LD_LIBRARY_PATH instead would also swap libraries under every host program.
                push_prepend(&mut patch, "LD_RUN_PATH", &lib_dir);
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

    Ok(RealizedEnv { patch, gc_roots })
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
    releases: &[nixhub::ReleaseRecord],
    chosen_version: &str,
    chosen_release: &nixhub::ReleaseRecord,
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
                        attr: plat.attribute_path.clone(),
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

    use super::NixBackend;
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
}
