//! Nix expression generation, input validation, and `nix print-dev-env --json` parsing.

mod dev_env;
mod locked_ref;
mod validate;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use malm_backend::BackendError;
use malm_core::lockfile::PackageKind;

pub use dev_env::{
    extract_dev_env_patch, extract_flake_dev_shell_patch, is_devshell_prepend_var,
    is_ignored_devshell_var, is_store_only_prepend_var,
};
pub use locked_ref::{NixLockedRef, NixPlatformRef};
pub(crate) use validate::{escape_nix_string, is_relative_flake_url, is_safe_store_subpath};
pub use validate::{validate_commit, validate_flake_url, validate_store_path, validate_system};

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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use malm_core::lockfile::PackageKind;

    use super::{NixLockedRef, NixPlatformRef, generate_mk_shell_expr, generate_symlink_join_expr};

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
                NixPlatformRef {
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
                NixPlatformRef {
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
}
