//! Nix expression generation, input validation, and `nix print-dev-env --json` parsing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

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
        || std::path::Path::new(rest)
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

/// Per-platform Nixpkgs commit, attribute path, and precomputed store paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixPlatformRef {
    /// Pinned 40-char nixpkgs commit SHA.
    pub commit: String,
    /// Nixpkgs attribute path (e.g. `ripgrep`).
    pub attr: String,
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
    /// Fallback commit hash (host platform when locked).
    pub commit: String,
    /// Fallback attribute path (host platform when locked).
    pub attr: String,
    /// Per-platform Nixpkgs references keyed by system tuple (e.g. `x86_64-linux`).
    pub platforms: BTreeMap<String, NixPlatformRef>,
}

impl NixLockedRef {
    /// Returns `(commit, attr)` for `system`, falling back to legacy top-level fields only
    /// when the lock entry predates per-platform metadata.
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
        let commit = pkg
            .backend_data
            .get("commit")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                BackendError::Realize(format!(
                    "locked package `{}` is missing `backend_data.commit`",
                    pkg.name
                ))
            })?
            .to_owned();
        validate_commit(&commit)?;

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

        let mut platforms = BTreeMap::new();

        // New per-platform table (`backend_data.platforms.<system> = { commit, attr, store_paths }`).
        if let Some(table) = pkg
            .backend_data
            .get("platforms")
            .and_then(toml::Value::as_table)
        {
            for (sys, val) in table {
                if let Some(pt) = val.as_table() {
                    let p_commit = pt
                        .get("commit")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(&commit)
                        .to_owned();
                    validate_commit(&p_commit)?;
                    let p_attr = pt
                        .get("attr")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(&attr)
                        .to_owned();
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
                            attr: p_attr,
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
                                attr: attr.clone(),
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
            attr,
            platforms,
        })
    }

    /// Serializes Nix metadata into a `toml::Table` for [`LockedPackage::backend_data`].
    pub fn to_backend_data(&self) -> toml::Table {
        let mut table = toml::Table::new();
        table.insert(
            "commit".to_owned(),
            toml::Value::String(self.commit.clone()),
        );
        table.insert("attr".to_owned(), toml::Value::String(self.attr.clone()));

        if !self.platforms.is_empty() {
            let mut plats_table = toml::Table::new();
            for (sys, plat) in &self.platforms {
                let mut pt = toml::Table::new();
                pt.insert(
                    "commit".to_owned(),
                    toml::Value::String(plat.commit.clone()),
                );
                pt.insert("attr".to_owned(), toml::Value::String(plat.attr.clone()));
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
) -> Result<String, BackendError> {
    if refs.is_empty() {
        return Err(BackendError::Realize(
            "cannot generate symlinkJoin expression for empty package set".to_owned(),
        ));
    }
    validate_system(system)?;

    let commits = unique_commits(system, refs)?;
    let mut expr = String::from("let\n");
    write_nixpkgs_bindings(&mut expr, system, &commits);

    write_line(&mut expr, format_args!("in\npkgs_0.symlinkJoin {{"));
    write_line(&mut expr, format_args!("  name = \"malm-env\";"));
    write_line(&mut expr, format_args!("  paths = ["));
    for r in refs {
        emit_ref_outputs(&mut expr, r, system, &commits)?;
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
pub fn generate_mk_shell_expr(system: &str, refs: &[NixLockedRef]) -> Result<String, BackendError> {
    if refs.is_empty() {
        return Err(BackendError::Realize(
            "cannot generate mkShellNoCC expression for empty package set".to_owned(),
        ));
    }
    validate_system(system)?;

    let commits = unique_commits(system, refs)?;
    let mut expr = String::from("let\n");
    write_nixpkgs_bindings(&mut expr, system, &commits);

    expr.push_str("  lib = pkgs_0.lib;\n");
    write_package_list(
        &mut expr,
        system,
        "tools",
        PackageKind::Tool,
        refs,
        &commits,
    )?;
    write_package_list(
        &mut expr,
        system,
        "libraries",
        PackageKind::Library,
        refs,
        &commits,
    )?;
    expr.push_str(MK_SHELL_BODY);
    Ok(expr)
}

/// Compiler wrappers don't ship `ar` and friends themselves, so their `bintools` join `PATH` too.
const MK_SHELL_BODY: &str = r#"  bintoolsOf = p: lib.optional ((p.bintools or null) != null) p.bintools;
in
pkgs_0.mkShellNoCC {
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
    refs: &[NixLockedRef],
    commits: &[String],
) -> Result<(), BackendError> {
    write_line(out, format_args!("  {binding} = ["));
    for r in refs.iter().filter(|r| r.kind == kind) {
        emit_ref_outputs(out, r, system, commits)?;
    }
    write_line(out, format_args!("  ];"));
    Ok(())
}

fn unique_commits(system: &str, refs: &[NixLockedRef]) -> Result<Vec<String>, BackendError> {
    let mut set = BTreeSet::new();
    let mut ordered = Vec::new();
    for r in refs {
        let (commit, _) = r.commit_and_attr_for(system)?;
        validate_commit(commit)?;
        if set.insert(commit.to_owned()) {
            ordered.push(commit.to_owned());
        }
    }
    Ok(ordered)
}

fn emit_ref_outputs(
    out: &mut String,
    r: &NixLockedRef,
    system: &str,
    commits: &[String],
) -> Result<(), BackendError> {
    let (commit, attr_name) = r.commit_and_attr_for(system)?;
    let idx = commit_index(commits, commit);
    let attr = nix_attr_access(&format!("pkgs_{idx}"), attr_name)?;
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

fn output_ref(attr: &str, output: &str) -> Result<String, BackendError> {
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

fn commit_index(commits: &[String], commit: &str) -> usize {
    commits.iter().position(|c| c == commit).unwrap_or(0)
}

fn write_nixpkgs_bindings(out: &mut String, system: &str, commits: &[String]) {
    for (idx, commit) in commits.iter().enumerate() {
        write_line(
            out,
            format_args!(
                "  pkgs_{idx} = (builtins.getFlake \"github:NixOS/nixpkgs/{commit}\").legacyPackages.\"{system}\";"
            ),
        );
    }
}

fn write_line(out: &mut String, args: std::fmt::Arguments<'_>) {
    if out.write_fmt(args).is_ok() {
        out.push('\n');
    }
}

fn nix_attr_access(root: &str, attr_path: &str) -> Result<String, BackendError> {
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

    use super::{
        NixLockedRef, extract_dev_env_patch, generate_mk_shell_expr, generate_symlink_join_expr,
        nix_attr_access, validate_commit, validate_store_path,
    };

    const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const COMMIT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn emits_explicit_output_selections_for_multi_output_packages() {
        let refs = vec![NixLockedRef {
            name: "openssl".to_owned(),
            kind: PackageKind::Tool,
            commit: COMMIT_A.to_owned(),
            attr: "openssl".to_owned(),
            platforms: BTreeMap::from([(
                "x86_64-linux".to_owned(),
                super::NixPlatformRef {
                    commit: COMMIT_A.to_owned(),
                    attr: "openssl".to_owned(),
                    store_paths: Vec::new(),
                    outputs: vec!["bin".to_owned(), "out".to_owned()],
                },
            )]),
        }];
        let join = generate_symlink_join_expr("x86_64-linux", &refs).unwrap();
        assert!(join.contains("pkgs_0.\"openssl\".\"bin\""));
        // The bare attribute is `openssl.bin`, so `out` has to be spelled out.
        assert!(join.contains("pkgs_0.\"openssl\".\"out\""));
        let shell = generate_mk_shell_expr("x86_64-linux", &refs).unwrap();
        assert!(shell.contains("pkgs_0.\"openssl\".\"bin\""));
    }

    #[test]
    fn rejects_missing_platform_metadata_for_current_system() {
        let refs = vec![NixLockedRef {
            name: "openssl".to_owned(),
            kind: PackageKind::Tool,
            commit: COMMIT_A.to_owned(),
            attr: "openssl".to_owned(),
            platforms: BTreeMap::from([(
                "aarch64-darwin".to_owned(),
                super::NixPlatformRef {
                    commit: COMMIT_B.to_owned(),
                    attr: "openssl".to_owned(),
                    store_paths: Vec::new(),
                    outputs: Vec::new(),
                },
            )]),
        }];
        assert!(generate_symlink_join_expr("x86_64-linux", &refs).is_err());
    }

    #[test]
    fn generates_symlink_join_and_mk_shell_expressions() {
        let refs = vec![
            NixLockedRef {
                name: "ripgrep".to_owned(),
                kind: PackageKind::Tool,
                commit: COMMIT_A.to_owned(),
                attr: "ripgrep".to_owned(),
                platforms: BTreeMap::new(),
            },
            NixLockedRef {
                name: "openssl".to_owned(),
                kind: PackageKind::Library,
                commit: COMMIT_B.to_owned(),
                attr: "openssl".to_owned(),
                platforms: BTreeMap::new(),
            },
        ];

        let join = generate_symlink_join_expr("x86_64-linux", &refs).unwrap();
        assert!(join.contains("pkgs_0.symlinkJoin"));
        assert!(join.contains("pkgs_0.\"ripgrep\""));
        assert!(join.contains("pkgs_1.\"openssl\""));

        let shell = generate_mk_shell_expr("x86_64-linux", &refs).unwrap();
        assert!(shell.contains("pkgs_0.mkShellNoCC"));
        assert!(shell.contains("tools = [\n    (pkgs_0.\"ripgrep\")\n  ];"));
        assert!(shell.contains("libraries = [\n    (pkgs_1.\"openssl\")\n  ];"));
    }

    #[test]
    fn rejects_injection_in_commit_attr_and_store_paths() {
        assert!(validate_commit("55ba7f49ef2962b42cbd126522b7df5f95037679").is_ok());
        assert!(validate_commit("55ba7f4").is_err());
        assert!(validate_commit("aaaa\"; builtins.readFile /etc/passwd").is_err());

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
}
