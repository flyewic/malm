//! Nix expression generation and `nix print-dev-env --json` parsing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use malm_backend::BackendError;
use malm_core::env::EnvPatch;
use malm_core::lockfile::{LockedPackage, PackageKind};
use serde::Deserialize;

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
    "ACLOCAL_PATH",
    "XDG_DATA_DIRS",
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
    "CC",
    "CXX",
    "AR",
];

/// Parsed Nix-specific fields stored inside [`LockedPackage::backend_data`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixLockedRef {
    /// Package name.
    pub name: String,
    /// Tool vs library.
    pub kind: PackageKind,
    /// Pinned nixpkgs git commit hash.
    pub commit: String,
    /// Nixpkgs attribute path (e.g. `ripgrep` or `python312Packages.pip`).
    pub attr: String,
    /// Precomputed store paths keyed by Nix system tuple (e.g. `x86_64-linux`).
    pub store_paths: BTreeMap<String, Vec<String>>,
}

impl NixLockedRef {
    /// Extracts a [`NixLockedRef`] from a [`LockedPackage`].
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if required fields (`commit`, `attr`) are missing.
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

        let mut store_paths = BTreeMap::new();
        if let Some(table) = pkg
            .backend_data
            .get("store_paths")
            .and_then(toml::Value::as_table)
        {
            for (sys, val) in table {
                if let Some(arr) = val.as_array() {
                    let paths: Vec<String> = arr
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect();
                    if !paths.is_empty() {
                        store_paths.insert(sys.clone(), paths);
                    }
                }
            }
        }

        Ok(Self {
            name: pkg.name.clone(),
            kind: pkg.kind,
            commit,
            attr,
            store_paths,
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

        if !self.store_paths.is_empty() {
            let mut sp_table = toml::Table::new();
            for (sys, paths) in &self.store_paths {
                let arr = paths
                    .iter()
                    .map(|p| toml::Value::String(p.clone()))
                    .collect();
                sp_table.insert(sys.clone(), toml::Value::Array(arr));
            }
            table.insert("store_paths".to_owned(), toml::Value::Table(sp_table));
        }

        table
    }
}

/// Generates a Nix expression that combines all packages with `symlinkJoin`.
pub fn generate_symlink_join_expr(system: &str, refs: &[NixLockedRef]) -> String {
    let commits = unique_commits(refs);
    let mut expr = String::from("let\n");
    write_nixpkgs_bindings(&mut expr, system, &commits);

    write_line(&mut expr, format_args!("in\npkgs_0.symlinkJoin {{"));
    write_line(&mut expr, format_args!("  name = \"malm-env\";"));
    write_line(&mut expr, format_args!("  paths = ["));
    for r in refs {
        let idx = commit_index(&commits, &r.commit);
        let attr = nix_attr_access(&format!("pkgs_{idx}"), &r.attr);
        write_line(&mut expr, format_args!("    ({attr})"));
    }
    write_line(&mut expr, format_args!("  ];"));
    expr.push_str("}\n");
    expr
}

/// Generates a `mkShellNoCC` Nix expression for environments with `[libraries]`.
pub fn generate_mk_shell_expr(system: &str, refs: &[NixLockedRef]) -> String {
    let commits = unique_commits(refs);
    let mut expr = String::from("let\n");
    write_nixpkgs_bindings(&mut expr, system, &commits);

    write_line(&mut expr, format_args!("in\npkgs_0.mkShellNoCC {{"));
    write_line(&mut expr, format_args!("  packages = ["));
    for r in refs.iter().filter(|r| r.kind == PackageKind::Tool) {
        let idx = commit_index(&commits, &r.commit);
        let attr = nix_attr_access(&format!("pkgs_{idx}"), &r.attr);
        write_line(&mut expr, format_args!("    ({attr})"));
    }
    write_line(&mut expr, format_args!("  ];"));

    write_line(&mut expr, format_args!("  buildInputs = ["));
    for r in refs.iter().filter(|r| r.kind == PackageKind::Library) {
        let idx = commit_index(&commits, &r.commit);
        let attr = nix_attr_access(&format!("pkgs_{idx}"), &r.attr);
        write_line(&mut expr, format_args!("    ({attr})"));
    }
    write_line(&mut expr, format_args!("  ];"));

    expr.push_str("}\n");
    expr
}

fn unique_commits(refs: &[NixLockedRef]) -> Vec<String> {
    let mut set = BTreeSet::new();
    let mut ordered = Vec::new();
    for r in refs {
        if set.insert(r.commit.clone()) {
            ordered.push(r.commit.clone());
        }
    }
    ordered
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

fn nix_attr_access(root: &str, attr_path: &str) -> String {
    let mut out = root.to_owned();
    for segment in attr_path.split('.') {
        out.push_str(".\"");
        for ch in segment.chars() {
            if ch == '"' || ch == '\\' {
                out.push('\\');
            }
            out.push(ch);
        }
        out.push('"');
    }
    out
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

    let mut patch = EnvPatch::default();

    if let Some(path_var) = parsed.variables.get("PATH")
        && path_var.kind == "exported"
        && let Some(path_str) = path_var.value.as_str()
    {
        for segment in path_str.split(':') {
            if segment.starts_with("/nix/store/")
                && !patch.path_prepend.iter().any(|p| p == segment)
            {
                patch.path_prepend.push(segment.to_owned());
            }
        }
    }

    for &var_name in PREPEND_VARS {
        if let Some(var) = parsed.variables.get(var_name)
            && var.kind == "exported"
            && let Some(val) = var.value.as_str()
        {
            let entries: Vec<String> = val
                .split(':')
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if !entries.is_empty() {
                patch.env_prepend.insert(var_name.to_owned(), entries);
            }
        }
    }

    for &var_name in SCALAR_VARS {
        if let Some(var) = parsed.variables.get(var_name)
            && var.kind == "exported"
            && let Some(val) = var.value.as_str()
            && !val.trim().is_empty()
        {
            patch.env_set.insert(var_name.to_owned(), val.to_owned());
        }
    }

    Ok(patch)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use malm_core::lockfile::PackageKind;

    use super::{
        NixLockedRef, extract_dev_env_patch, generate_mk_shell_expr, generate_symlink_join_expr,
    };

    #[test]
    fn generates_symlink_join_and_mk_shell_expressions() {
        let refs = vec![
            NixLockedRef {
                name: "ripgrep".to_owned(),
                kind: PackageKind::Tool,
                commit: "aaaa".to_owned(),
                attr: "ripgrep".to_owned(),
                store_paths: BTreeMap::new(),
            },
            NixLockedRef {
                name: "openssl".to_owned(),
                kind: PackageKind::Library,
                commit: "bbbb".to_owned(),
                attr: "openssl".to_owned(),
                store_paths: BTreeMap::new(),
            },
        ];

        let join = generate_symlink_join_expr("x86_64-linux", &refs);
        assert!(join.contains("pkgs_0.symlinkJoin"));
        assert!(join.contains("pkgs_0.\"ripgrep\""));
        assert!(join.contains("pkgs_1.\"openssl\""));

        let shell = generate_mk_shell_expr("x86_64-linux", &refs);
        assert!(shell.contains("pkgs_0.mkShellNoCC"));
        assert!(shell.contains("packages = ["));
        assert!(shell.contains("buildInputs = ["));
    }

    #[test]
    fn extracts_clean_dev_env_patch() {
        let sample = br#"{
            "variables": {
                "PATH": {"type": "exported", "value": "/nix/store/aaa-rg/bin:/usr/bin:/nix/store/bbb-pkg/bin"},
                "PKG_CONFIG_PATH": {"type": "exported", "value": "/nix/store/ssl-dev/lib/pkgconfig"},
                "NIX_CFLAGS_COMPILE": {"type": "exported", "value": "-isystem /nix/store/ssl-dev/include"},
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
        assert!(!patch.env_set.contains_key("NIX_BUILD_TOP"));
    }
}
