//! Store-path realization, `nix build` / `nix print-dev-env` execution, and env-patch assembly.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use log::debug;
use malm_backend::{BackendError, RealizedEnv};
use malm_core::env::EnvPatch;
use malm_core::lockfile::PackageKind;

use crate::nix_expr::{NixPlatformRef, validate_store_path};
use crate::nixhub::{OutputRecord, PlatformRecord, ReleaseRecord};

/// Drops search-path entries for directories a package doesn't actually ship.
pub(crate) fn retain_existing_dirs(patch: &mut EnvPatch) {
    patch.path_prepend.retain(|dir| Path::new(dir).is_dir());
    for entries in patch.env_prepend.values_mut() {
        entries.retain(|dir| Path::new(dir).is_dir());
    }
    patch.env_prepend.retain(|_, entries| !entries.is_empty());
}

pub(crate) fn select_outputs(
    plat: &PlatformRecord,
    kind: PackageKind,
) -> (Vec<String>, Vec<String>) {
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

pub(crate) enum DirectRealize {
    Ready(RealizedEnv),
    NeedsMkShell { hook_path: String },
}

pub(crate) fn realize_store_paths(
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
pub(crate) fn has_library_setup_hook(expanded: &[(String, PackageKind)]) -> Option<&str> {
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

pub(crate) fn build_direct_env_patch(system: &str, expanded: &[(String, PackageKind)]) -> EnvPatch {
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
pub(crate) fn with_propagated_libraries(
    paths: &[(&str, PackageKind)],
) -> Vec<(String, PackageKind)> {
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

pub(crate) fn collect_platform_refs(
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

pub(crate) fn resolve_executable(name: &str) -> PathBuf {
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

pub(crate) fn run_nix_build_expr(expr: &str, out_link: &Path) -> Result<(), BackendError> {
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

pub(crate) fn run_nix_print_dev_env(
    expr: &str,
    profile_link: &Path,
) -> Result<Vec<u8>, BackendError> {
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
