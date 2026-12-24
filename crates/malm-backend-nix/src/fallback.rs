//! Local nixpkgs flake fallback when Nixhub is unreachable or missing an attribute.

use std::process::Command;

use malm_backend::BackendError;

use crate::nix_expr::{
    nix_attr_access, validate_commit, validate_flake_url, validate_store_path, validate_system,
};
use crate::nixhub::{OutputRecord, PackageRecord, PlatformRecord, ReleaseRecord};
use crate::realize::resolve_executable;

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
