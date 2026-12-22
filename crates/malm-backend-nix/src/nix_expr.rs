//! Nix expression generation, input validation, and `nix print-dev-env --json` parsing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use malm_backend::BackendError;
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, PackageKind};
use serde::Deserialize;

/// Variables the generated shell computes for malm, mapped to the variables they feed.
///
/// `mkShellNoCC` alone puts all of stdenv (including a non-interactive `bash`) on `PATH` and gives
/// a system compiler no include or link flags, so the expression computes the exact paths instead.
const COMPUTED_PREPENDS: &[(&str, &[&str])] = &[
    ("MALM_INCLUDE_PATH", &["CPATH"]),
    // `ld` uses `LD_RUN_PATH` as the rpath when none is passed, so linked binaries also start.
    ("MALM_LIBRARY_PATH", &["LIBRARY_PATH", "LD_RUN_PATH"]),
    ("MALM_PKG_CONFIG_PATH", &["PKG_CONFIG_PATH"]),
    ("MALM_PREFIX_PATH", &["CMAKE_PREFIX_PATH"]),
];

/// Holds the `bin` directories of the requested packages.
const COMPUTED_BIN_PATH: &str = "MALM_BIN_PATH";

/// Colon-separated environment variables propagated from `nix print-dev-env` for `[libraries]`.
const PREPEND_VARS: &[&str] = &[
    "PKG_CONFIG_PATH",
    "PKG_CONFIG_PATH_FOR_TARGET",
    "LIBRARY_PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "CMAKE_PREFIX_PATH",
    "CMAKE_INCLUDE_PATH",
    "CMAKE_LIBRARY_PATH",
    "NIXPKGS_CMAKE_PREFIX_PATH",
    "ACLOCAL_PATH",
    "GI_TYPELIB_PATH",
];

/// Scalar compiler/linker variables propagated from `nix print-dev-env` for `[libraries]`.
const SCALAR_VARS: &[&str] = &[
    "NIX_CFLAGS_COMPILE",
    "NIX_LDFLAGS",
    "LIBCLANG_PATH",
    "OPENSSL_DIR",
    "OPENSSL_INCLUDE_DIR",
    "OPENSSL_LIB_DIR",
];

/// Prefixes of the role markers that Nix's compiler and pkg-config wrappers need. Without them the
/// wrappers ignore `NIX_CFLAGS_COMPILE`, `NIX_LDFLAGS`, and `PKG_CONFIG_PATH_FOR_TARGET`.
const WRAPPER_VAR_PREFIXES: &[&str] = &[
    "NIX_CC_WRAPPER_TARGET_",
    "NIX_BINTOOLS_WRAPPER_TARGET_",
    "NIX_PKG_CONFIG_WRAPPER_TARGET_",
];

/// Nixbase32 alphabet (`0-9`, `a-z` omitting `e`, `o`, `t`, `u`).
fn is_nixbase32(b: u8) -> bool {
    matches!(
        b,
        b'0'..=b'9'
            | b'a'..=b'd'
            | b'f'..=b'n'
            | b'p'..=b's'
            | b'v'..=b'z'
    )
}

/// Validates that a Nixpkgs commit hash is a full 40-character ASCII hex SHA.
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if `commit` is malformed.
pub fn validate_commit(commit: &str) -> Result<(), BackendError> {
    let valid = commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(BackendError::Realize(format!(
            "invalid nixpkgs commit hash `{commit}` (expected 40-char hex SHA)"
        )));
    }
    Ok(())
}

/// Escapes a string for safe embedding inside a double-quoted Nix string literal.
pub(crate) fn escape_nix_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '$' if chars.peek() == Some(&'{') => {
                out.push_str("\\$");
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Returns `true` if `url` is a portable relative local flake ref (`.` or `./sub`, no `..`, `?`, `#`).
pub(crate) fn is_relative_flake_url(url: &str) -> bool {
    if url == "." {
        return true;
    }
    let Some(rest) = url.strip_prefix("./") else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains(['?', '#'])
        && Path::new(rest)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Validates that a Nix flake URL uses an allowed scheme (`path:/nix/store/...`, relative `.`/`./sub`,
/// `nixpkgs`, `github:`, `gitlab:`, `sourcehut:`, `git+https://`, or `https://`) and contains no
/// injection characters.
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if `url` is empty, starts with `-`, uses a disallowed scheme,
/// or contains unsafe characters.
pub fn validate_flake_url(url: &str) -> Result<(), BackendError> {
    let chars_safe = !url.is_empty()
        && !url.starts_with('-')
        && !url.contains("${")
        && url.bytes().all(|b| {
            !b.is_ascii_control()
                && !b.is_ascii_whitespace()
                && !matches!(b, b'"' | b'\\' | b'\'' | b'`')
        });
    if !chars_safe {
        return Err(BackendError::Realize(format!(
            "invalid Nix flake URL `{url}`"
        )));
    }
    if is_relative_flake_url(url) {
        return Ok(());
    }
    if let Some(store_part) = url.strip_prefix("path:") {
        // Strip optional `?query` suffix (e.g. `?lastModified=0&narHash=...`) before validating store path.
        let store_path = store_part.split('?').next().unwrap_or(store_part);
        return validate_store_path(store_path);
    }
    let allowed_remote = url == "nixpkgs"
        || url.starts_with("github:")
        || url.starts_with("gitlab:")
        || url.starts_with("sourcehut:")
        || url.starts_with("git+https://")
        || url.starts_with("https://");
    if !allowed_remote {
        return Err(BackendError::Realize(format!(
            "disallowed Nix flake URL `{url}` (expected relative `.`, `path:/nix/store/...`, `nixpkgs`, or remote HTTPS/GitHub/GitLab/Sourcehut flake)"
        )));
    }
    Ok(())
}

/// Validates a `flake_url` for a non-flake (versioned nixpkgs) lock entry.
fn validate_nixpkgs_flake_url(url: &str) -> Result<(), BackendError> {
    if let Some(store_part) = url.strip_prefix("path:") {
        let store_path = store_part.split('?').next().unwrap_or(store_part);
        return validate_store_path(store_path);
    }
    Err(BackendError::Realize(format!(
        "non-flake locked package cannot use arbitrary `flake_url` `{url}` (expected `path:/nix/store/...` or a nixpkgs `commit`)"
    )))
}

/// Validates that a Nix system tuple (e.g. `x86_64-linux`) contains only safe characters.
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if `system` is malformed.
pub fn validate_system(system: &str) -> Result<(), BackendError> {
    let valid = !system.is_empty()
        && system
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !valid {
        return Err(BackendError::Realize(format!(
            "invalid Nix system tuple `{system}`"
        )));
    }
    Ok(())
}

/// Validates that a store path from `malm.lock` is a safe `/nix/store/<32-nixbase32>-<name>` path
/// (not a `.drv`, no traversal, no CLI flag injection).
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if `path` is not a valid Nix store output path.
pub fn validate_store_path(path: &str) -> Result<(), BackendError> {
    let rest = path.strip_prefix("/nix/store/").ok_or_else(|| {
        BackendError::Realize(format!(
            "invalid Nix store path `{path}` (must start with `/nix/store/`)"
        ))
    })?;
    if rest.len() < 34
        || rest.contains("..")
        || rest.contains('/')
        || Path::new(rest)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("drv"))
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    {
        return Err(BackendError::Realize(format!(
            "invalid Nix store path `{path}`"
        )));
    }
    let Some((hash, name)) = rest.split_once('-') else {
        return Err(BackendError::Realize(format!(
            "invalid Nix store path `{path}`"
        )));
    };
    if hash.len() != 32 || !hash.bytes().all(is_nixbase32) || name.is_empty() {
        return Err(BackendError::Realize(format!(
            "invalid Nix store path hash in `{path}`"
        )));
    }
    Ok(())
}

/// Validates a path segment extracted from `nix print-dev-env` (`/nix/store/...` with no `..`).
fn is_safe_store_subpath(segment: &str) -> bool {
    segment.starts_with("/nix/store/")
        && !segment.contains("..")
        && !segment.bytes().any(|b| b.is_ascii_control())
}

/// Per-platform Nixpkgs commit (or explicit flake URL), attribute path, and precomputed store paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixPlatformRef {
    /// Pinned 40-char nixpkgs commit SHA (empty when `flake_url` is set instead).
    pub commit: String,
    /// Optional explicit flake URL (e.g. `path:/nix/store/...-source`, `github:oxalica/rust-overlay/...`).
    pub flake_url: Option<String>,
    /// Nixpkgs or flake attribute path (e.g. `ripgrep`, `dev-rust`).
    pub attr: String,
    /// Flake output namespace (`"packages"` or `"legacyPackages"`; defaults to `"legacyPackages"`).
    pub attr_root: Option<String>,
    /// Precomputed `/nix/store/...` output paths.
    pub store_paths: Vec<String>,
    /// Selected Nix output names (e.g. `bin`, `out`, `dev`), aligned with `store_paths`.
    pub outputs: Vec<String>,
}

/// Parsed Nix-specific fields stored inside [`LockedPackage::backend_data`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixLockedRef {
    /// Package name.
    pub name: String,
    /// Tool vs library.
    pub kind: PackageKind,
    /// Fallback commit hash (host platform when locked; empty if `flake_url` is used).
    pub commit: String,
    /// Optional explicit flake URL when `commit` is empty.
    pub flake_url: Option<String>,
    /// Fallback attribute path (host platform when locked).
    pub attr: String,
    /// Optional flake output namespace (`"packages"` or `"legacyPackages"`).
    pub attr_root: Option<String>,
    /// True when this entry came from an explicit `{ flake = "..." }` spec in `malm.toml`.
    pub explicit_flake: bool,
    /// Per-platform Nixpkgs references keyed by system tuple (e.g. `x86_64-linux`).
    pub platforms: BTreeMap<String, NixPlatformRef>,
}

impl NixLockedRef {
    /// Returns `true` if this lock entry has metadata for `system`.
    pub fn has_platform(&self, system: &str) -> bool {
        self.platforms.is_empty() || self.platforms.contains_key(system)
    }

    /// Returns `(flake_url, attr)` for `system`, falling back to legacy top-level fields only
    /// when the lock entry predates per-platform metadata.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if the entry has per-platform metadata but none for
    /// `system`, or if the commit/flake URL is malformed.
    pub fn flake_source_and_attr_for(&self, system: &str) -> Result<(String, &str), BackendError> {
        let (commit, flake_url, attr) = if let Some(plat) = self.platforms.get(system) {
            (
                plat.commit.as_str(),
                plat.flake_url.as_deref(),
                plat.attr.as_str(),
            )
        } else if self.platforms.is_empty() {
            (
                self.commit.as_str(),
                self.flake_url.as_deref(),
                self.attr.as_str(),
            )
        } else {
            return Err(BackendError::Realize(format!(
                "locked package `{}` has no metadata for system `{system}`",
                self.name
            )));
        };
        let source = if let Some(url) = flake_url {
            validate_flake_url(url)?;
            url.to_owned()
        } else {
            validate_commit(commit)?;
            format!("github:NixOS/nixpkgs/{commit}")
        };
        Ok((source, attr))
    }

    /// Returns `(commit, attr)` for `system` (for compatibility and validation).
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if the entry has per-platform metadata but none for
    /// `system`.
    pub fn commit_and_attr_for(&self, system: &str) -> Result<(&str, &str), BackendError> {
        if let Some(plat) = self.platforms.get(system) {
            Ok((&plat.commit, &plat.attr))
        } else if self.platforms.is_empty() {
            Ok((&self.commit, &self.attr))
        } else {
            Err(BackendError::Realize(format!(
                "locked package `{}` has no metadata for system `{system}`",
                self.name
            )))
        }
    }

    /// Returns the flake output namespace (`"packages"` or `"legacyPackages"`) for `system`.
    pub fn attr_root_for(&self, system: &str) -> &str {
        self.platforms
            .get(system)
            .and_then(|plat| plat.attr_root.as_deref())
            .or(self.attr_root.as_deref())
            .unwrap_or("legacyPackages")
    }

    /// Returns selected output names for `system`, or an empty slice for legacy locks.
    pub fn outputs_for(&self, system: &str) -> &[String] {
        self.platforms
            .get(system)
            .map_or(&[], |plat| plat.outputs.as_slice())
    }

    /// Returns precomputed store paths for `system`, if any.
    pub fn store_paths_for(&self, system: &str) -> Option<&[String]> {
        self.platforms
            .get(system)
            .filter(|p| !p.store_paths.is_empty())
            .map(|p| p.store_paths.as_slice())
    }

    /// Extracts a [`NixLockedRef`] from a [`LockedPackage`].
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if required fields (`commit`, `attr`) are missing or invalid.
    #[expect(
        clippy::too_many_lines,
        reason = "parses per-platform lock metadata plus legacy fallback"
    )]
    pub fn from_locked(pkg: &LockedPackage) -> Result<Self, BackendError> {
        let explicit_flake = pkg
            .backend_data
            .get("explicit_flake")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);

        let flake_url = pkg
            .backend_data
            .get("flake_url")
            .and_then(toml::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref url) = flake_url {
            validate_flake_url(url)?;
            if !explicit_flake {
                validate_nixpkgs_flake_url(url)?;
            }
        }

        let commit = pkg
            .backend_data
            .get("commit")
            .and_then(toml::Value::as_str)
            .unwrap_or("")
            .to_owned();
        if commit.is_empty() {
            if flake_url.is_none() {
                return Err(BackendError::Realize(format!(
                    "locked package `{}` is missing `backend_data.commit` (or `flake_url`)",
                    pkg.name
                )));
            }
        } else {
            validate_commit(&commit)?;
        }

        let attr = pkg
            .backend_data
            .get("attr")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                BackendError::Realize(format!(
                    "locked package `{}` is missing `backend_data.attr`",
                    pkg.name
                ))
            })?
            .to_owned();

        let attr_root = parse_attr_root(pkg.backend_data.get("attr_root"), &pkg.name)?;

        let mut platforms = BTreeMap::new();

        // New per-platform table (`backend_data.platforms.<system> = { commit, flake_url, attr, attr_root, store_paths }`).
        if let Some(table) = pkg
            .backend_data
            .get("platforms")
            .and_then(toml::Value::as_table)
        {
            for (sys, val) in table {
                if let Some(pt) = val.as_table() {
                    let raw_p_flake = pt
                        .get("flake_url")
                        .and_then(toml::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let raw_p_commit = pt
                        .get("commit")
                        .and_then(toml::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let (p_commit, p_flake_url) = match (raw_p_commit, raw_p_flake) {
                        (Some(c), f) => (c, f),
                        (None, Some(f)) => (String::new(), Some(f)),
                        (None, None) => (commit.clone(), flake_url.clone()),
                    };
                    if let Some(ref url) = p_flake_url {
                        validate_flake_url(url)?;
                        if !explicit_flake {
                            validate_nixpkgs_flake_url(url)?;
                        }
                    }
                    if p_commit.is_empty() {
                        if p_flake_url.is_none() {
                            return Err(BackendError::Realize(format!(
                                "locked package `{}` platform `{sys}` is missing `commit` (or `flake_url`)",
                                pkg.name
                            )));
                        }
                    } else {
                        validate_commit(&p_commit)?;
                    }
                    let p_attr = pt
                        .get("attr")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(&attr)
                        .to_owned();
                    let p_attr_root = parse_attr_root(pt.get("attr_root"), &pkg.name)?
                        .or_else(|| attr_root.clone());
                    let p_paths: Vec<String> = pt
                        .get("store_paths")
                        .and_then(toml::Value::as_array)
                        .map_or_default(|arr| {
                            arr.iter()
                                .filter_map(toml::Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect()
                        });
                    let p_outputs: Vec<String> = pt
                        .get("outputs")
                        .and_then(toml::Value::as_array)
                        .map_or_default(|arr| {
                            arr.iter()
                                .filter_map(toml::Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect()
                        });
                    platforms.insert(
                        sys.clone(),
                        NixPlatformRef {
                            commit: p_commit,
                            flake_url: p_flake_url,
                            attr: p_attr,
                            attr_root: p_attr_root,
                            store_paths: p_paths,
                            outputs: p_outputs,
                        },
                    );
                }
            }
        }

        // Backward compatibility with v0 `backend_data.store_paths.<system>`.
        if platforms.is_empty()
            && let Some(table) = pkg
                .backend_data
                .get("store_paths")
                .and_then(toml::Value::as_table)
        {
            for (sys, val) in table {
                if let Some(arr) = val.as_array() {
                    let paths: Vec<String> = arr
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    if !paths.is_empty() {
                        platforms.insert(
                            sys.clone(),
                            NixPlatformRef {
                                commit: commit.clone(),
                                flake_url: flake_url.clone(),
                                attr: attr.clone(),
                                attr_root: attr_root.clone(),
                                store_paths: paths,
                                outputs: Vec::new(),
                            },
                        );
                    }
                }
            }
        }

        Ok(Self {
            name: pkg.name.clone(),
            kind: pkg.kind,
            commit,
            flake_url,
            attr,
            attr_root,
            explicit_flake,
            platforms,
        })
    }

    /// Serializes Nix metadata into a `toml::Table` for [`LockedPackage::backend_data`].
    pub fn to_backend_data(&self) -> toml::Table {
        let mut table = toml::Table::new();
        if self.explicit_flake {
            table.insert("explicit_flake".to_owned(), toml::Value::Boolean(true));
        }
        if !self.commit.is_empty() {
            table.insert(
                "commit".to_owned(),
                toml::Value::String(self.commit.clone()),
            );
        }
        if let Some(ref url) = self.flake_url {
            table.insert("flake_url".to_owned(), toml::Value::String(url.clone()));
        }
        table.insert("attr".to_owned(), toml::Value::String(self.attr.clone()));
        if let Some(ref root) = self.attr_root {
            table.insert("attr_root".to_owned(), toml::Value::String(root.clone()));
        }

        if !self.platforms.is_empty() {
            let mut plats_table = toml::Table::new();
            for (sys, plat) in &self.platforms {
                let mut pt = toml::Table::new();
                if !plat.commit.is_empty() {
                    pt.insert(
                        "commit".to_owned(),
                        toml::Value::String(plat.commit.clone()),
                    );
                }
                if let Some(ref url) = plat.flake_url {
                    pt.insert("flake_url".to_owned(), toml::Value::String(url.clone()));
                }
                pt.insert("attr".to_owned(), toml::Value::String(plat.attr.clone()));
                if let Some(ref root) = plat.attr_root {
                    pt.insert("attr_root".to_owned(), toml::Value::String(root.clone()));
                }
                if !plat.store_paths.is_empty() {
                    let arr = plat
                        .store_paths
                        .iter()
                        .map(|p| toml::Value::String(p.clone()))
                        .collect();
                    pt.insert("store_paths".to_owned(), toml::Value::Array(arr));
                }
                if !plat.outputs.is_empty() {
                    let arr = plat
                        .outputs
                        .iter()
                        .map(|name| toml::Value::String(name.clone()))
                        .collect();
                    pt.insert("outputs".to_owned(), toml::Value::Array(arr));
                }
                plats_table.insert(sys.clone(), toml::Value::Table(pt));
            }
            table.insert("platforms".to_owned(), toml::Value::Table(plats_table));
        }

        table
    }
}

/// Generates a Nix expression that combines all packages with `symlinkJoin`.
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if `refs` is empty or any ref contains unsafe Nix syntax.
pub fn generate_symlink_join_expr(
    system: &str,
    refs: &[NixLockedRef],
    project_dir: Option<&Path>,
    package_dirs: &BTreeMap<(PackageKind, String), PathBuf>,
) -> Result<String, BackendError> {
    if refs.is_empty() {
        return Err(BackendError::Realize(
            "cannot generate symlinkJoin expression for empty package set".to_owned(),
        ));
    }
    validate_system(system)?;

    let resolved_refs = resolve_ref_sources(system, refs, project_dir, package_dirs)?;
    let sources = unique_resolved_sources(&resolved_refs);
    let mut expr = String::from("let\n");
    write_flake_bindings(&mut expr, system, &sources, &resolved_refs);

    write_line(&mut expr, format_args!("in\npkgs_sys.symlinkJoin {{"));
    write_line(&mut expr, format_args!("  name = \"malm-env\";"));
    write_line(&mut expr, format_args!("  paths = ["));
    for (r, source) in &resolved_refs {
        emit_ref_outputs(&mut expr, r, source, system, &sources)?;
    }
    write_line(&mut expr, format_args!("  ];"));
    expr.push_str("}\n");
    Ok(expr)
}

/// Generates a `mkShellNoCC` Nix expression for fallback library environments.
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if `refs` is empty or any ref contains unsafe Nix syntax.
pub fn generate_mk_shell_expr(
    system: &str,
    refs: &[NixLockedRef],
    project_dir: Option<&Path>,
    package_dirs: &BTreeMap<(PackageKind, String), PathBuf>,
) -> Result<String, BackendError> {
    if refs.is_empty() {
        return Err(BackendError::Realize(
            "cannot generate mkShellNoCC expression for empty package set".to_owned(),
        ));
    }
    validate_system(system)?;

    let resolved_refs = resolve_ref_sources(system, refs, project_dir, package_dirs)?;
    let sources = unique_resolved_sources(&resolved_refs);
    let mut expr = String::from("let\n");
    write_flake_bindings(&mut expr, system, &sources, &resolved_refs);

    expr.push_str("  lib = pkgs_sys.lib;\n");
    write_package_list(
        &mut expr,
        system,
        "tools",
        PackageKind::Tool,
        &resolved_refs,
        &sources,
    )?;
    write_package_list(
        &mut expr,
        system,
        "libraries",
        PackageKind::Library,
        &resolved_refs,
        &sources,
    )?;
    expr.push_str(MK_SHELL_BODY);
    Ok(expr)
}

/// Compiler wrappers don't ship `ar` and friends themselves, so their `bintools` join `PATH` too.
const MK_SHELL_BODY: &str = r#"  bintoolsOf = p: lib.optional ((p.bintools or null) != null) p.bintools;
in
pkgs_sys.mkShellNoCC {
  packages = tools;
  buildInputs = libraries;
  MALM_BIN_PATH = lib.makeBinPath (tools ++ libraries ++ lib.concatMap bintoolsOf tools);
  MALM_INCLUDE_PATH = lib.makeSearchPathOutput "dev" "include" libraries;
  MALM_LIBRARY_PATH = lib.makeLibraryPath libraries;
  MALM_PKG_CONFIG_PATH = lib.concatStringsSep ":" [
    (lib.makeSearchPathOutput "dev" "lib/pkgconfig" libraries)
    (lib.makeSearchPathOutput "dev" "share/pkgconfig" libraries)
  ];
  MALM_PREFIX_PATH = lib.concatMapStringsSep ":" (p: "${lib.getDev p}:${lib.getLib p}") libraries;
}
"#;

fn write_package_list(
    out: &mut String,
    system: &str,
    binding: &str,
    kind: PackageKind,
    resolved_refs: &[(&NixLockedRef, String)],
    sources: &[String],
) -> Result<(), BackendError> {
    write_line(out, format_args!("  {binding} = ["));
    for (r, source) in resolved_refs.iter().filter(|(r, _)| r.kind == kind) {
        emit_ref_outputs(out, r, source, system, sources)?;
    }
    write_line(out, format_args!("  ];"));
    Ok(())
}

fn resolve_ref_sources<'a>(
    system: &str,
    refs: &'a [NixLockedRef],
    project_dir: Option<&Path>,
    package_dirs: &BTreeMap<(PackageKind, String), PathBuf>,
) -> Result<Vec<(&'a NixLockedRef, String)>, BackendError> {
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        let (raw_source, _) = r.flake_source_and_attr_for(system)?;
        let dir = package_dirs
            .get(&(r.kind, r.name.clone()))
            .map(PathBuf::as_path)
            .or(project_dir);
        let runtime = resolve_runtime_flake_url(&raw_source, dir)?;
        out.push((r, runtime));
    }
    Ok(out)
}

fn unique_resolved_sources(resolved_refs: &[(&NixLockedRef, String)]) -> Vec<String> {
    let mut set = BTreeSet::new();
    let mut ordered = Vec::new();
    for (_, source) in resolved_refs {
        if set.insert(source.clone()) {
            ordered.push(source.clone());
        }
    }
    ordered
}

fn emit_ref_outputs(
    out: &mut String,
    r: &NixLockedRef,
    resolved_source: &str,
    system: &str,
    sources: &[String],
) -> Result<(), BackendError> {
    let (_, attr_name) = r.flake_source_and_attr_for(system)?;
    let idx = source_index(sources, resolved_source);
    let attr_root = r.attr_root_for(system);
    let root = format!("flake_{idx}.\"{attr_root}\".\"{system}\"");
    let attr = nix_attr_access(&root, attr_name)?;
    let outputs = r.outputs_for(system);
    if outputs.is_empty() {
        write_line(out, format_args!("    ({attr})"));
        return Ok(());
    }
    for output in outputs {
        let selected = output_ref(&attr, output)?;
        write_line(out, format_args!("    ({selected})"));
    }
    Ok(())
}

pub(crate) fn output_ref(attr: &str, output: &str) -> Result<String, BackendError> {
    if output.is_empty()
        || !output
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
    {
        return Err(BackendError::Realize(format!(
            "invalid Nix output name `{output}`"
        )));
    }
    Ok(format!("{attr}.\"{output}\""))
}

fn source_index(sources: &[String], source: &str) -> usize {
    sources.iter().position(|s| s == source).unwrap_or(0)
}

fn parse_attr_root(
    val: Option<&toml::Value>,
    pkg_name: &str,
) -> Result<Option<String>, BackendError> {
    match val {
        None => Ok(None),
        Some(toml::Value::String(s)) if matches!(s.as_str(), "packages" | "legacyPackages") => {
            Ok(Some(s.clone()))
        }
        Some(other) => Err(BackendError::Realize(format!(
            "locked package `{pkg_name}` has invalid `attr_root` {other} (expected `packages` or `legacyPackages`)"
        ))),
    }
}

fn resolve_runtime_flake_url(
    source: &str,
    project_dir: Option<&Path>,
) -> Result<String, BackendError> {
    if !is_relative_flake_url(source) {
        return Ok(source.to_owned());
    }
    let base = project_dir.ok_or_else(|| {
        BackendError::Realize(format!(
            "relative flake URL `{source}` requires a project directory"
        ))
    })?;
    let canon_base = std::fs::canonicalize(base).map_err(|err| {
        BackendError::Realize(format!(
            "failed to canonicalize project directory `{}` for relative flake `{source}`: {err}",
            base.display()
        ))
    })?;
    let joined = if source == "." {
        canon_base.clone()
    } else {
        canon_base.join(source)
    };
    let abs = std::fs::canonicalize(&joined).map_err(|err| {
        BackendError::Realize(format!(
            "relative flake URL `{source}` does not exist under `{}`: {err}",
            canon_base.display()
        ))
    })?;
    if !abs.starts_with(&canon_base) {
        return Err(BackendError::Realize(format!(
            "relative flake URL `{source}` escapes project directory"
        )));
    }
    Ok(format!("path:{}", abs.display()))
}

fn write_flake_bindings(
    out: &mut String,
    system: &str,
    sources: &[String],
    resolved_refs: &[(&NixLockedRef, String)],
) {
    for (idx, source) in sources.iter().enumerate() {
        let escaped = escape_nix_string(source);
        write_line(
            out,
            format_args!("  flake_{idx} = builtins.getFlake \"{escaped}\";"),
        );
    }
    // Use the first nixpkgs flake for `symlinkJoin` / `mkShellNoCC` / `lib` when available
    // (including non-explicit NixOS local `path:/nix/store/...` nixpkgs entries), falling back
    // to host `nixpkgs`.
    let sys_idx = sources.iter().enumerate().find_map(|(idx, s)| {
        let is_github_nixpkgs = s.to_ascii_lowercase().starts_with("github:nixos/nixpkgs/");
        let is_local_nixpkgs = s.starts_with("path:/nix/store/")
            && resolved_refs.iter().any(|(r, src)| {
                !r.explicit_flake && src == s && r.attr_root_for(system) == "legacyPackages"
            });
        (is_github_nixpkgs || is_local_nixpkgs).then_some(idx)
    });
    if let Some(idx) = sys_idx {
        write_line(
            out,
            format_args!("  pkgs_sys = flake_{idx}.legacyPackages.\"{system}\";"),
        );
    } else {
        write_line(
            out,
            format_args!(
                "  pkgs_sys = (builtins.getFlake \"nixpkgs\").legacyPackages.\"{system}\";"
            ),
        );
    }
}

fn write_line(out: &mut String, args: std::fmt::Arguments<'_>) {
    if out.write_fmt(args).is_ok() {
        out.push('\n');
    }
}

/// Builds a Nix attribute access expression (`root."seg1"."seg2"`) with safe string escaping.
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if `attr_path` is empty or contains empty/control segments.
pub(crate) fn nix_attr_access(root: &str, attr_path: &str) -> Result<String, BackendError> {
    if attr_path.is_empty() {
        return Err(BackendError::Realize(
            "Nix attribute path cannot be empty".to_owned(),
        ));
    }
    let mut out = root.to_owned();
    for segment in attr_path.split('.') {
        if segment.is_empty() || segment.bytes().any(|b| b.is_ascii_control()) {
            return Err(BackendError::Realize(format!(
                "invalid Nix attribute path `{attr_path}`"
            )));
        }
        out.push_str(".\"");
        let mut chars = segment.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' | '\\' => {
                    out.push('\\');
                    out.push(ch);
                }
                '$' if chars.peek() == Some(&'{') => {
                    out.push_str("\\$");
                }
                _ => out.push(ch),
            }
        }
        out.push('"');
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct DevEnvJson {
    #[serde(default)]
    variables: BTreeMap<String, DevEnvVar>,
}

#[derive(Debug, Deserialize)]
struct DevEnvVar {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    value: serde_json::Value,
}

/// Parses `nix print-dev-env --json` output into a clean [`EnvPatch`].
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if the JSON output cannot be parsed.
pub fn extract_dev_env_patch(json_bytes: &[u8]) -> Result<EnvPatch, BackendError> {
    let parsed: DevEnvJson = serde_json::from_slice(json_bytes).map_err(|e| {
        BackendError::Realize(format!("failed parsing nix print-dev-env JSON: {e}"))
    })?;

    let exported = |name: &str| {
        parsed
            .variables
            .get(name)
            .filter(|var| var.kind == "exported")
            .and_then(|var| var.value.as_str())
    };

    let mut patch = EnvPatch::default();
    push_store_entries(&mut patch.path_prepend, exported(COMPUTED_BIN_PATH));

    for &var_name in PREPEND_VARS {
        let slot = patch.env_prepend.entry(var_name.to_owned()).or_default();
        push_store_entries(slot, exported(var_name));
    }
    for &(source, targets) in COMPUTED_PREPENDS {
        for &target in targets {
            let slot = patch.env_prepend.entry(target.to_owned()).or_default();
            push_store_entries(slot, exported(source));
        }
    }
    patch.env_prepend.retain(|_, entries| !entries.is_empty());

    for &var_name in SCALAR_VARS {
        if let Some(val) = exported(var_name) {
            let cleaned = strip_shell_env_flags(val);
            if !cleaned.is_empty() {
                patch.env_set.insert(var_name.to_owned(), cleaned);
            }
        }
    }

    for name in parsed.variables.keys() {
        if WRAPPER_VAR_PREFIXES.iter().any(|p| name.starts_with(p))
            && let Some(val) = exported(name)
        {
            patch.env_set.insert(name.clone(), val.to_owned());
        }
    }

    Ok(patch)
}

fn push_store_entries(slot: &mut Vec<String>, value: Option<&str>) {
    for entry in value.unwrap_or_default().split(':') {
        if is_safe_store_subpath(entry) && !slot.iter().any(|e| e == entry) {
            slot.push(entry.to_owned());
        }
    }
}

/// Drops flags that only describe the throwaway `nix-shell` derivation itself.
fn strip_shell_env_flags(value: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for flag in value.split_whitespace() {
        if flag.starts_with("-frandom-seed=") {
            continue;
        }
        if flag.ends_with("-nix-shell-env/lib") || flag.ends_with("-nix-shell/lib") {
            if kept.last() == Some(&"-rpath") {
                kept.pop();
            }
            continue;
        }
        kept.push(flag);
    }
    kept.join(" ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use malm_core::lockfile::PackageKind;
    use proptest::prelude::*;

    use super::{
        NixLockedRef, escape_nix_string, extract_dev_env_patch, generate_mk_shell_expr,
        generate_symlink_join_expr, nix_attr_access, validate_commit, validate_store_path,
    };

    const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const COMMIT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn emits_explicit_output_selections_for_multi_output_packages() {
        let refs = vec![NixLockedRef {
            name: "openssl".to_owned(),
            kind: PackageKind::Tool,
            commit: COMMIT_A.to_owned(),
            flake_url: None,
            attr: "openssl".to_owned(),
            attr_root: None,
            explicit_flake: false,
            platforms: BTreeMap::from([(
                "x86_64-linux".to_owned(),
                super::NixPlatformRef {
                    commit: COMMIT_A.to_owned(),
                    flake_url: None,
                    attr: "openssl".to_owned(),
                    attr_root: None,
                    store_paths: Vec::new(),
                    outputs: vec!["bin".to_owned(), "out".to_owned()],
                },
            )]),
        }];
        let join =
            generate_symlink_join_expr("x86_64-linux", &refs, None, &BTreeMap::new()).unwrap();
        assert!(join.contains("flake_0.\"legacyPackages\".\"x86_64-linux\".\"openssl\".\"bin\""));
        // The bare attribute is `openssl.bin`, so `out` has to be spelled out.
        assert!(join.contains("flake_0.\"legacyPackages\".\"x86_64-linux\".\"openssl\".\"out\""));
        let shell = generate_mk_shell_expr("x86_64-linux", &refs, None, &BTreeMap::new()).unwrap();
        assert!(shell.contains("flake_0.\"legacyPackages\".\"x86_64-linux\".\"openssl\".\"bin\""));
    }

    #[test]
    fn rejects_missing_platform_metadata_for_current_system() {
        let refs = vec![NixLockedRef {
            name: "openssl".to_owned(),
            kind: PackageKind::Tool,
            commit: COMMIT_A.to_owned(),
            flake_url: None,
            attr: "openssl".to_owned(),
            attr_root: None,
            explicit_flake: false,
            platforms: BTreeMap::from([(
                "aarch64-darwin".to_owned(),
                super::NixPlatformRef {
                    commit: COMMIT_B.to_owned(),
                    flake_url: None,
                    attr: "openssl".to_owned(),
                    attr_root: None,
                    store_paths: Vec::new(),
                    outputs: Vec::new(),
                },
            )]),
        }];
        assert!(generate_symlink_join_expr("x86_64-linux", &refs, None, &BTreeMap::new()).is_err());
    }

    #[test]
    fn generates_symlink_join_and_mk_shell_expressions() {
        let refs = vec![
            NixLockedRef {
                name: "ripgrep".to_owned(),
                kind: PackageKind::Tool,
                commit: COMMIT_A.to_owned(),
                flake_url: None,
                attr: "ripgrep".to_owned(),
                attr_root: None,
                explicit_flake: false,
                platforms: BTreeMap::new(),
            },
            NixLockedRef {
                name: "openssl".to_owned(),
                kind: PackageKind::Library,
                commit: COMMIT_B.to_owned(),
                flake_url: None,
                attr: "openssl".to_owned(),
                attr_root: None,
                explicit_flake: false,
                platforms: BTreeMap::new(),
            },
        ];

        let join =
            generate_symlink_join_expr("x86_64-linux", &refs, None, &BTreeMap::new()).unwrap();
        assert!(join.contains("pkgs_sys.symlinkJoin"));
        assert!(join.contains("flake_0.\"legacyPackages\".\"x86_64-linux\".\"ripgrep\""));
        assert!(join.contains("flake_1.\"legacyPackages\".\"x86_64-linux\".\"openssl\""));

        let shell = generate_mk_shell_expr("x86_64-linux", &refs, None, &BTreeMap::new()).unwrap();
        assert!(shell.contains("pkgs_sys.mkShellNoCC"));
        assert!(shell.contains(
            "tools = [\n    (flake_0.\"legacyPackages\".\"x86_64-linux\".\"ripgrep\")\n  ];"
        ));
        assert!(shell.contains(
            "libraries = [\n    (flake_1.\"legacyPackages\".\"x86_64-linux\".\"openssl\")\n  ];"
        ));
    }

    #[test]
    fn generates_custom_flake_packages_expr_with_nixpkgs_sys_fallback() {
        let tmp = tempfile::TempDir::new().unwrap();
        let refs = vec![NixLockedRef {
            name: "dev-rust".to_owned(),
            kind: PackageKind::Tool,
            commit: String::new(),
            flake_url: Some(".".to_owned()),
            attr: "dev-rust".to_owned(),
            attr_root: Some("packages".to_owned()),
            explicit_flake: true,
            platforms: BTreeMap::new(),
        }];
        let join =
            generate_symlink_join_expr("x86_64-linux", &refs, Some(tmp.path()), &BTreeMap::new())
                .unwrap();
        assert!(join.contains("flake_0 = builtins.getFlake \"path:"));
        assert!(join.contains(
            "pkgs_sys = (builtins.getFlake \"nixpkgs\").legacyPackages.\"x86_64-linux\";"
        ));
        assert!(join.contains("flake_0.\"packages\".\"x86_64-linux\".\"dev-rust\""));
    }

    #[test]
    fn rejects_injection_in_commit_attr_and_store_paths() {
        assert!(validate_commit("55ba7f49ef2962b42cbd126522b7df5f95037679").is_ok());
        assert!(validate_commit("55ba7f4").is_err());
        assert!(validate_commit("aaaa\"; builtins.readFile /etc/passwd").is_err());

        assert!(super::validate_flake_url("github:NixOS/nixpkgs/nixos-unstable").is_ok());
        assert!(
            super::validate_flake_url("path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-source")
                .is_ok()
        );
        assert!(super::validate_flake_url(".").is_ok());
        assert!(super::validate_flake_url("./sub").is_ok());
        assert!(super::validate_flake_url("./symlink?").is_err());
        assert!(super::validate_flake_url("./symlink?foo=1").is_err());
        assert!(super::validate_flake_url("..").is_err());
        assert!(super::validate_flake_url("path:/etc").is_err());
        assert!(super::validate_flake_url("--impure").is_err());
        assert!(super::validate_flake_url("foo\"bar").is_err());
        assert!(super::validate_flake_url("foo${bar}").is_err());

        let escaped = nix_attr_access("pkgs_0", "foo${bar}").unwrap();
        assert_eq!(escaped, "pkgs_0.\"foo\\${bar}\"");
        assert!(nix_attr_access("pkgs_0", "a..b").is_err());

        assert!(
            validate_store_path("/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-ripgrep-15.2.0")
                .is_ok()
        );
        assert!(
            validate_store_path("/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-ripgrep.drv").is_err()
        );
        assert!(validate_store_path("--option").is_err());
        assert!(validate_store_path("/nix/store/abc-rg:/tmp/evil").is_err());
        assert!(validate_store_path("/nix/store/../etc/passwd").is_err());
    }

    #[test]
    fn extracts_clean_dev_env_patch() {
        let sample = br#"{
            "variables": {
                "PATH": {"type": "exported", "value": "/nix/store/zzz-coreutils/bin:/usr/bin"},
                "MALM_BIN_PATH": {"type": "exported", "value": "/nix/store/aaa-rg/bin:/nix/store/bbb-pkg/bin:/nix/store/../../tmp/evil"},
                "MALM_INCLUDE_PATH": {"type": "exported", "value": "/nix/store/ssl-dev/include"},
                "MALM_LIBRARY_PATH": {"type": "exported", "value": "/nix/store/ssl/lib"},
                "PKG_CONFIG_PATH": {"type": "exported", "value": "/nix/store/ssl-dev/lib/pkgconfig:/usr/lib/pkgconfig"},
                "NIX_CFLAGS_COMPILE": {"type": "exported", "value": " -frandom-seed=abc -isystem /nix/store/ssl-dev/include"},
                "NIX_LDFLAGS": {"type": "exported", "value": "-rpath /nix/store/abc-nix-shell-env/lib "},
                "NIX_CC_WRAPPER_TARGET_HOST_x86_64_unknown_linux_gnu": {"type": "exported", "value": "1"},
                "NIX_BUILD_TOP": {"type": "exported", "value": "/tmp/nix-build-noise"}
            }
        }"#;

        let patch = extract_dev_env_patch(sample).unwrap();
        assert_eq!(
            patch.path_prepend,
            vec!["/nix/store/aaa-rg/bin", "/nix/store/bbb-pkg/bin"]
        );
        assert_eq!(
            patch.env_prepend["PKG_CONFIG_PATH"],
            vec!["/nix/store/ssl-dev/lib/pkgconfig"]
        );
        assert_eq!(
            patch.env_set["NIX_CFLAGS_COMPILE"],
            "-isystem /nix/store/ssl-dev/include"
        );
        assert_eq!(patch.env_prepend["CPATH"], ["/nix/store/ssl-dev/include"]);
        assert_eq!(patch.env_prepend["LIBRARY_PATH"], ["/nix/store/ssl/lib"]);
        assert_eq!(
            patch.env_set["NIX_CC_WRAPPER_TARGET_HOST_x86_64_unknown_linux_gnu"],
            "1"
        );
        assert!(!patch.env_set.contains_key("NIX_LDFLAGS"));
        assert!(!patch.env_set.contains_key("NIX_BUILD_TOP"));
    }

    #[test]
    fn roundtrips_locked_ref_without_top_level_bleed_and_validates_explicit_flake() {
        let locked = NixLockedRef {
            name: "rust".to_owned(),
            kind: PackageKind::Tool,
            commit: String::new(),
            flake_url: Some(".".to_owned()),
            attr: "dev-rust".to_owned(),
            attr_root: Some("packages".to_owned()),
            explicit_flake: true,
            platforms: BTreeMap::from([
                (
                    "x86_64-linux".to_owned(),
                    super::NixPlatformRef {
                        commit: String::new(),
                        flake_url: Some(".".to_owned()),
                        attr: "dev-rust".to_owned(),
                        attr_root: Some("packages".to_owned()),
                        store_paths: vec![
                            "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rust-1.100.0".to_owned(),
                        ],
                        outputs: vec!["out".to_owned()],
                    },
                ),
                (
                    "aarch64-darwin".to_owned(),
                    super::NixPlatformRef {
                        commit: COMMIT_A.to_owned(),
                        flake_url: None,
                        attr: "rustc".to_owned(),
                        attr_root: Some("legacyPackages".to_owned()),
                        store_paths: Vec::new(),
                        outputs: Vec::new(),
                    },
                ),
            ]),
        };

        let pkg = malm_core::lockfile::LockedPackage {
            name: "rust".to_owned(),
            kind: PackageKind::Tool,
            backend: "nix".to_owned(),
            requested: ".#dev-rust".to_owned(),
            resolved_version: "1.100.0".to_owned(),
            backend_data: locked.to_backend_data(),
        };
        let parsed = NixLockedRef::from_locked(&pkg).unwrap();
        assert_eq!(parsed, locked);
        // Platform with commit must NOT inherit top-level `flake_url = "."`.
        assert_eq!(parsed.platforms["aarch64-darwin"].flake_url, None);
        assert_eq!(parsed.platforms["aarch64-darwin"].commit, COMMIT_A);

        // Non-explicit package cannot use arbitrary `flake_url`.
        let mut tampered = pkg.clone();
        tampered.backend_data.remove("explicit_flake");
        assert!(NixLockedRef::from_locked(&tampered).is_err());

        // Invalid `attr_root` is rejected rather than silently ignored.
        let mut bad_root = pkg;
        bad_root.backend_data.insert(
            "attr_root".to_owned(),
            toml::Value::String("devShells".to_owned()),
        );
        assert!(NixLockedRef::from_locked(&bad_root).is_err());
    }

    #[test]
    fn blocks_relative_flake_symlink_escape_and_uses_package_dirs() {
        let parent = tempfile::TempDir::new().unwrap();
        let child = parent.path().join("child");
        std::fs::create_dir_all(&child).unwrap();
        let outside = tempfile::TempDir::new().unwrap();

        #[cfg(unix)]
        {
            let link = parent.path().join("escape");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            let esc_ref = NixLockedRef {
                name: "evil".to_owned(),
                kind: PackageKind::Tool,
                commit: String::new(),
                flake_url: Some("./escape".to_owned()),
                attr: "default".to_owned(),
                attr_root: Some("packages".to_owned()),
                explicit_flake: true,
                platforms: BTreeMap::new(),
            };
            assert!(
                generate_symlink_join_expr(
                    "x86_64-linux",
                    &[esc_ref],
                    Some(parent.path()),
                    &BTreeMap::new(),
                )
                .is_err()
            );
        }

        // Per-package dir overrides child `project_dir`.
        let inherited = NixLockedRef {
            name: "dev-rust".to_owned(),
            kind: PackageKind::Tool,
            commit: String::new(),
            flake_url: Some(".".to_owned()),
            attr: "dev-rust".to_owned(),
            attr_root: Some("packages".to_owned()),
            explicit_flake: true,
            platforms: BTreeMap::new(),
        };
        let pkg_dirs = BTreeMap::from([(
            (PackageKind::Tool, "dev-rust".to_owned()),
            parent.path().to_path_buf(),
        )]);
        let expr =
            generate_symlink_join_expr("x86_64-linux", &[inherited], Some(&child), &pkg_dirs)
                .unwrap();
        let canon_parent = std::fs::canonicalize(parent.path()).unwrap();
        assert!(
            expr.contains(&format!("path:{}", canon_parent.display())),
            "got: {expr}"
        );

        // Explicit store-path flake with legacyPackages must NOT be selected as pkgs_sys.
        let explicit_store = NixLockedRef {
            name: "overlay-pkg".to_owned(),
            kind: PackageKind::Tool,
            commit: String::new(),
            flake_url: Some(
                "path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-custom-overlay".to_owned(),
            ),
            attr: "foo".to_owned(),
            attr_root: Some("legacyPackages".to_owned()),
            explicit_flake: true,
            platforms: BTreeMap::new(),
        };
        let expr2 =
            generate_symlink_join_expr("x86_64-linux", &[explicit_store], None, &BTreeMap::new())
                .unwrap();
        assert!(expr2.contains("pkgs_sys = (builtins.getFlake \"nixpkgs\")"));
    }

    /// Strict Nix double-quoted string unescaper verifying no unescaped `"`, `\`, or `${` survives.
    fn unescape_nix_string(escaped: &str) -> Result<String, String> {
        let mut out = String::new();
        let mut chars = escaped.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => return Err(format!("unescaped quote in {escaped:?}")),
                '$' if chars.peek() == Some(&'{') => {
                    return Err(format!("unescaped interpolation `${{` in {escaped:?}"));
                }
                '\\' => match chars.next() {
                    Some(c @ ('\\' | '"' | '$')) => out.push(c),
                    other => return Err(format!("unexpected escape \\{other:?} in {escaped:?}")),
                },
                _ => out.push(ch),
            }
        }
        Ok(out)
    }

    proptest! {
        #[test]
        fn proptest_escape_nix_string_roundtrips_and_blocks_interpolation(
            s in "\\PC{0,64}",
        ) {
            let escaped = escape_nix_string(&s);
            prop_assert_eq!(unescape_nix_string(&escaped), Ok(s));
        }

        #[test]
        fn proptest_validate_store_path_accepts_valid_and_rejects_unsafe(
            hash in "[0-9a-df-np-sv-z]{32}",
            name in "[A-Za-z0-9_+=-][A-Za-z0-9_+=-]{0,20}",
            raw in "\\PC{0,64}",
        ) {
            let valid = format!("/nix/store/{hash}-{name}");
            let drv = format!("{valid}.drv");
            let subpath = format!("{valid}/bin");
            let traversal = format!("/nix/store/{hash}-../{name}");
            prop_assert!(validate_store_path(&valid).is_ok());
            prop_assert!(validate_store_path(&drv).is_err());
            prop_assert!(validate_store_path(&subpath).is_err());
            prop_assert!(validate_store_path(&traversal).is_err());

            if raw.contains("..")
                || raw.contains("${")
                || raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            {
                prop_assert!(validate_store_path(&raw).is_err());
                prop_assert!(super::validate_flake_url(&raw).is_err());
            }
        }
    }
}
