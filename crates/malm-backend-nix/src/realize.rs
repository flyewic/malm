//! Store-path realization, `nix build` / `nix print-dev-env` execution, and env-patch assembly.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use log::debug;
use malm_backend::{BackendError, RealizedEnv};
use malm_core::config::is_blocked_env_key;
use malm_core::env::EnvPatch;
use malm_core::lockfile::PackageKind;
use malm_core::shell::{is_reserved_env_name, is_valid_shell_ident};

use crate::nix_expr::{
    NixPlatformRef, is_devshell_prepend_var, is_ignored_devshell_var, is_safe_store_subpath,
    is_store_only_prepend_var, validate_store_path,
};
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

fn nix_print_dev_env_base_cmd() -> Command {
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
    let mut path_dirs = Vec::new();
    if let Some(git_dir) = resolve_executable("git").parent().filter(|p| p.is_dir()) {
        path_dirs.push(git_dir.to_path_buf());
    }
    path_dirs.push(PathBuf::from("/usr/bin"));
    path_dirs.push(PathBuf::from("/bin"));
    if let Ok(joined) = env::join_paths(path_dirs) {
        cmd.env("PATH", joined);
    } else {
        cmd.env("PATH", "/usr/bin:/bin");
    }
    cmd
}

pub(crate) fn run_nix_print_dev_env(
    expr: &str,
    profile_link: &Path,
) -> Result<Vec<u8>, BackendError> {
    debug!(
        "running nix print-dev-env --json for {}",
        profile_link.display()
    );
    let mut cmd = nix_print_dev_env_base_cmd();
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

pub(crate) fn run_nix_print_dev_env_installable(
    installable: &str,
    profile_link: &Path,
    cwd: Option<&Path>,
) -> Result<Vec<u8>, BackendError> {
    debug!(
        "running nix print-dev-env --json for `{installable}` -> {}",
        profile_link.display()
    );
    let mut cmd = nix_print_dev_env_base_cmd();
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = cmd
        .args([
            "print-dev-env",
            "--extra-experimental-features",
            "nix-command flakes",
            "--json",
            "--profile",
        ])
        .arg(profile_link)
        .arg(installable)
        .output()
        .map_err(|e| BackendError::Realize(format!("failed to spawn nix print-dev-env: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BackendError::Realize(format!(
            "nix print-dev-env failed for `{installable}`: {}",
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

/// Evaluates `shellHook` once at build time in a clean subshell and merges any newly exported
/// environment variables or prepended `PATH` entries into `patch`.
pub(crate) fn capture_shell_hook_diff(
    hook_script: &str,
    patch: &mut EnvPatch,
    project_dir: Option<&Path>,
) -> Result<(), BackendError> {
    let bash_bin = resolve_executable("bash");
    let mut seeded: BTreeMap<String, String> = BTreeMap::new();
    for key in ["HOME", "USER", "TMPDIR"] {
        if let Ok(val) = env::var(key) {
            seeded.insert(key.to_owned(), val);
        }
    }

    let mut path_parts = patch.path_prepend.clone();
    path_parts.push("/usr/bin".to_owned());
    path_parts.push("/bin".to_owned());
    let seeded_path = path_parts.join(":");
    seeded.insert("PATH".to_owned(), seeded_path);

    for (k, entries) in &patch.env_prepend {
        seeded.insert(k.clone(), entries.join(":"));
    }
    for (k, v) in &patch.env_set {
        seeded.insert(k.clone(), v.clone());
    }

    let mut cmd = Command::new(&bash_bin);
    cmd.env_clear();
    for (k, v) in &seeded {
        cmd.env(k, v);
    }
    if let Some(dir) = project_dir {
        cmd.current_dir(dir);
    }
    // Pass `hook_script` as positional `$1` (not an env var) so it cannot leak into captured env,
    // route hook stdout to stderr so fd 1 stays pure, propagate non-zero exit status, and emit
    // NUL-delimited records with pure bash builtins (works on macOS where BSD `env` lacks `-0`).
    let output = cmd
        .args([
            "-c",
            "eval \"$1\" 1>&2 || exit $?; while IFS= read -r __k; do printf '%s=%s\\0' \"$__k\" \"${!__k}\"; done < <(compgen -e)",
            "--",
            hook_script,
        ])
        .output()
        .map_err(|e| BackendError::Realize(format!("failed to execute flake shellHook: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BackendError::Realize(format!(
            "flake shellHook failed: {}",
            stderr.trim()
        )));
    }

    let seeded_path_set: BTreeSet<&str> = seeded
        .get("PATH")
        .map_or_default(|p| p.split(':').collect());

    for record in output.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let Ok(entry) = std::str::from_utf8(record) else {
            continue;
        };
        let Some((k, v)) = entry.split_once('=') else {
            continue;
        };
        if is_ignored_devshell_var(k) || !is_valid_shell_ident(k) || is_reserved_env_name(k) {
            continue;
        }
        if k == "PATH" {
            prepend_new_segments(
                &mut patch.path_prepend,
                v,
                &seeded_path_set,
                SegmentFilter::Any,
            );
            continue;
        }
        if is_devshell_prepend_var(k) {
            let old_set: BTreeSet<&str> = seeded.get(k).map_or_default(|s| s.split(':').collect());
            let slot = patch.env_prepend.entry(k.to_owned()).or_default();
            let filter = if is_store_only_prepend_var(k) {
                SegmentFilter::StoreOnly
            } else {
                SegmentFilter::Any
            };
            prepend_new_segments(slot, v, &old_set, filter);
            continue;
        }
        if is_blocked_env_key(k) {
            continue;
        }
        if seeded.get(k).map(String::as_str) != Some(v) {
            patch.env_set.insert(k.to_owned(), v.to_owned());
        }
    }
    patch.env_prepend.retain(|_, entries| !entries.is_empty());
    Ok(())
}

#[derive(Clone, Copy)]
enum SegmentFilter {
    Any,
    StoreOnly,
}

fn prepend_new_segments(
    slot: &mut Vec<String>,
    value: &str,
    seeded: &BTreeSet<&str>,
    filter: SegmentFilter,
) {
    let mut extra: Vec<String> = Vec::new();
    for seg in value.split(':') {
        let trimmed = seg.trim();
        let allowed = match filter {
            SegmentFilter::StoreOnly => is_safe_store_subpath(trimmed),
            SegmentFilter::Any => !trimmed.is_empty(),
        };
        if allowed
            && !seeded.contains(trimmed)
            && !slot.iter().any(|e| e == trimmed)
            && !extra.iter().any(|e| e == trimmed)
        {
            extra.push(trimmed.to_owned());
        }
    }
    if !extra.is_empty() {
        extra.append(slot);
        *slot = extra;
    }
}
