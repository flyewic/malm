//! Explicit Nix flake reference parsing and resolution.

use std::fs;
use std::path::Path;
use std::process::Command;

use malm_backend::BackendError;

use crate::nix_expr::{
    escape_nix_string, is_relative_flake_url, nix_attr_access, validate_flake_url, validate_system,
};
use crate::nixhub::OutputRecord;
use crate::realize::{resolve_executable, run_nix_print_dev_env_installable};

/// Pluggable runner for `nix print-dev-env --json --profile <link> <installable>`.
pub trait FlakeDevShellRunner: Send + Sync {
    /// Captures the `nix print-dev-env --json` payload for `installable` and pins `profile_link`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] if `nix print-dev-env` fails.
    fn print_dev_env(
        &self,
        installable: &str,
        profile_link: &Path,
        cwd: Option<&Path>,
    ) -> Result<Vec<u8>, BackendError>;
}

/// Default [`FlakeDevShellRunner`] backed by the local `nix` binary.
#[derive(Debug, Default)]
pub struct LocalFlakeDevShellRunner;

impl FlakeDevShellRunner for LocalFlakeDevShellRunner {
    fn print_dev_env(
        &self,
        installable: &str,
        profile_link: &Path,
        cwd: Option<&Path>,
    ) -> Result<Vec<u8>, BackendError> {
        run_nix_print_dev_env_installable(installable, profile_link, cwd)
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
pub(crate) struct ParsedFlakeRef {
    /// URL passed to `nix eval` / `nix flake metadata` (resolved `path:<abs>` for local flakes).
    pub(crate) eval_uri: String,
    /// Portable URL persisted in `malm.lock` (`.` or `./sub` for local flakes).
    pub(crate) lock_uri: String,
    pub(crate) attr: String,
    pub(crate) is_local: bool,
}

pub(crate) fn parse_flake_ref(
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
