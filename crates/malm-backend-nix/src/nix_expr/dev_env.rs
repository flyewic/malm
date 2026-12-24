//! Parsing `nix print-dev-env --json` output into a clean [`EnvPatch`].

use std::collections::BTreeMap;

use malm_backend::BackendError;
use malm_core::config::is_blocked_env_key;
use malm_core::env::EnvPatch;
use malm_core::shell::{is_reserved_env_name, is_valid_shell_ident};
use serde::Deserialize;

use super::validate::is_safe_store_subpath;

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
            let cleaned = strip_shell_env_flags(val, None);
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

/// Nix, stdenv, and shell-internal variables omitted when capturing a flake `devShell`.
const DEVSHELL_IGNORED_VARS: &[&str] = &[
    "_",
    "BASH",
    "BASHOPTS",
    "BASHPID",
    "BASH_ALIASES",
    "BASH_ARGC",
    "BASH_ARGV",
    "BASH_ARGV0",
    "BASH_CMDS",
    "BASH_LINENO",
    "BASH_SOURCE",
    "BASH_SUBSHELL",
    "BASH_VERSINFO",
    "BASH_VERSION",
    "COLUMNS",
    "COMP_WORDBREAKS",
    "CONFIG_SHELL",
    "DIRSTACK",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "FUNCNAME",
    "GROUPS",
    "HISTCMD",
    "HISTFILE",
    "HOME",
    "HOSTNAME",
    "HOSTTYPE",
    "HOST_PATH",
    "IFS",
    "IN_NIX_SHELL",
    "LINENO",
    "LINES",
    "LOGNAME",
    "MACHTYPE",
    "MAILCHECK",
    "MALM_NIXHUB_URL",
    "NIX_BUILD_CORES",
    "NIX_BUILD_TOP",
    "NIX_LOG_FD",
    "NIX_STORE",
    "OLDPWD",
    "OPTERR",
    "OPTIND",
    "OSTYPE",
    "PIPESTATUS",
    "PPID",
    "PS1",
    "PS2",
    "PS4",
    "PWD",
    "RANDOM",
    "SECONDS",
    "SHELL",
    "SHELLOPTS",
    "SHLVL",
    "SOURCE_DATE_EPOCH",
    "SRANDOM",
    "TEMP",
    "TEMPDIR",
    "TERM",
    "TMP",
    "TMPDIR",
    "UID",
    "USER",
    "__MALM_DIFF",
    "__MALM_HASH",
    "__structuredAttrs",
    "buildInputs",
    "buildPhase",
    "builder",
    "cmakeFlags",
    "configureFlags",
    "depsBuildBuild",
    "depsBuildBuildPropagated",
    "depsBuildTarget",
    "depsBuildTargetPropagated",
    "depsHostHost",
    "depsHostHostPropagated",
    "depsTargetTarget",
    "depsTargetTargetPropagated",
    "doCheck",
    "doInstallCheck",
    "dontAddDisableDepTrack",
    "mesonFlags",
    "name",
    "nativeBuildInputs",
    "nobuildPhase",
    "out",
    "outputs",
    "patches",
    "phases",
    "preferLocalBuild",
    "propagatedBuildInputs",
    "propagatedNativeBuildInputs",
    "shell",
    "shellHook",
    "stdenv",
    "strictDeps",
    "system",
];

/// Colon-separated variables prepended (instead of overwritten) when capturing a flake `devShell`.
const DEVSHELL_PREPEND_VARS: &[&str] = &[
    "PKG_CONFIG_PATH",
    "PKG_CONFIG_PATH_FOR_TARGET",
    "LIBRARY_PATH",
    "LD_LIBRARY_PATH",
    "LD_RUN_PATH",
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
    "XDG_DATA_DIRS",
    "XDG_CONFIG_DIRS",
    "INFOPATH",
    "MANPATH",
    "PYTHONPATH",
    "NODE_PATH",
];

/// Returns `true` if `name` is an internal Nix/stdenv/shell variable omitted from devShell capture.
pub fn is_ignored_devshell_var(name: &str) -> bool {
    DEVSHELL_IGNORED_VARS.contains(&name)
}

/// Returns `true` if `name` should be prepended as a colon-separated list rather than overwritten.
pub fn is_devshell_prepend_var(name: &str) -> bool {
    DEVSHELL_PREPEND_VARS.contains(&name)
}

/// Returns `true` if `name` is a dynamic linker search path whose entries must be restricted to
/// `/nix/store/...` subpaths.
pub fn is_store_only_prepend_var(name: &str) -> bool {
    matches!(name, "LD_LIBRARY_PATH" | "DYLD_LIBRARY_PATH")
}

/// Returns `true` if `entry` is stdenv's non-interactive `bash` bin directory
/// (`/nix/store/<hash>-bash-<version>/bin`, not `bash-interactive-*` or `bash-language-server-*`).
fn is_noninteractive_nix_bash_bin(entry: &str) -> bool {
    let Some(rest) = entry.strip_prefix("/nix/store/") else {
        return false;
    };
    let Some((store_name, sub)) = rest.split_once('/') else {
        return false;
    };
    if sub != "bin" {
        return false;
    }
    let Some((_, pkg_name)) = store_name.split_once('-') else {
        return false;
    };
    pkg_name
        .strip_prefix("bash-")
        .is_some_and(|ver| ver.as_bytes().first().is_some_and(u8::is_ascii_digit))
}

/// Parses `nix print-dev-env --json <flake>` output for a full flake `devShell` into a clean
/// [`EnvPatch`] plus its optional `shellHook` script.
///
/// Uses a denylist for Nix/stdenv internals and strips stdenv's non-interactive `bash` from
/// `PATH`, while preserving user-defined variables and package `PATH` entries.
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if the JSON output cannot be parsed.
pub fn extract_flake_dev_shell_patch(
    json_bytes: &[u8],
) -> Result<(EnvPatch, Option<String>), BackendError> {
    let parsed: DevEnvJson = serde_json::from_slice(json_bytes).map_err(|e| {
        BackendError::Realize(format!("failed parsing nix print-dev-env JSON: {e}"))
    })?;

    let mut patch = EnvPatch::default();
    let shell_hook = parsed
        .variables
        .get("shellHook")
        .and_then(|var| var.value.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let drv_out = parsed
        .variables
        .get("out")
        .and_then(|var| var.value.as_str())
        .filter(|s| !s.is_empty());

    if let Some(path_val) = parsed
        .variables
        .get("PATH")
        .filter(|var| var.kind == "exported")
        .and_then(|var| var.value.as_str())
    {
        for entry in path_val.split(':') {
            if is_safe_store_subpath(entry)
                && !is_noninteractive_nix_bash_bin(entry)
                && !patch.path_prepend.iter().any(|e| e == entry)
            {
                patch.path_prepend.push(entry.to_owned());
            }
        }
    }

    for (name, var) in &parsed.variables {
        if var.kind != "exported" {
            continue;
        }
        let Some(val) = var.value.as_str() else {
            continue;
        };
        if name == "PATH"
            || is_ignored_devshell_var(name)
            || !is_valid_shell_ident(name)
            || is_reserved_env_name(name)
        {
            continue;
        }
        if is_devshell_prepend_var(name) {
            let store_only = is_store_only_prepend_var(name);
            let slot = patch.env_prepend.entry(name.clone()).or_default();
            for entry in val.split(':') {
                let trimmed = entry.trim();
                let allowed = if store_only {
                    is_safe_store_subpath(trimmed)
                } else {
                    !trimmed.is_empty() && !trimmed.contains('\0')
                };
                if allowed && !slot.iter().any(|e| e == trimmed) {
                    slot.push(trimmed.to_owned());
                }
            }
            continue;
        }
        if is_blocked_env_key(name) {
            continue;
        }
        if name == "NIX_CFLAGS_COMPILE" || name == "NIX_LDFLAGS" {
            let cleaned = strip_shell_env_flags(val, drv_out);
            if !cleaned.is_empty() {
                patch.env_set.insert(name.clone(), cleaned);
            }
            continue;
        }
        patch.env_set.insert(name.clone(), val.to_owned());
    }

    patch.env_prepend.retain(|_, entries| !entries.is_empty());
    Ok((patch, shell_hook))
}

fn push_store_entries(slot: &mut Vec<String>, value: Option<&str>) {
    for entry in value.unwrap_or_default().split(':') {
        if is_safe_store_subpath(entry) && !slot.iter().any(|e| e == entry) {
            slot.push(entry.to_owned());
        }
    }
}

/// Drops flags that only describe the throwaway `nix-shell` derivation itself.
fn strip_shell_env_flags(value: &str, drv_out: Option<&str>) -> String {
    let out_lib = drv_out.map(|o| format!("{o}/lib"));
    let mut kept: Vec<&str> = Vec::new();
    for flag in value.split_whitespace() {
        if flag.starts_with("-frandom-seed=") {
            continue;
        }
        let is_shell_lib = flag.ends_with("-nix-shell-env/lib")
            || flag.ends_with("-nix-shell/lib")
            || out_lib.as_deref() == Some(flag);
        if is_shell_lib {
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
    use super::extract_dev_env_patch;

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
    fn extracts_flake_dev_shell_patch_with_denylist_and_bash_filter() {
        let sample = br#"{
            "variables": {
                "PATH": {
                    "type": "exported",
                    "value": "/nix/store/aaa-rust-1.85/bin:/nix/store/bbb-bash-5.2p37/bin:/nix/store/ccc-bash-interactive-5.2p37/bin:/nix/store/eee-bash-language-server-5.4.0/bin:/usr/bin"
                },
                "RUST_BACKTRACE": {"type": "exported", "value": "1"},
                "PKG_CONFIG_PATH": {"type": "exported", "value": "/nix/store/ddd-sqlite-dev/lib/pkgconfig"},
                "LD_LIBRARY_PATH": {"type": "exported", "value": "/nix/store/ddd-sqlite/lib:/tmp/evil:."},
                "PROMPT_COMMAND": {"type": "exported", "value": "evil"},
                "LD_PRELOAD": {"type": "exported", "value": "/tmp/evil.so"},
                "SOURCE_DATE_EPOCH": {"type": "exported", "value": "315532800"},
                "out": {"type": "exported", "value": "/nix/store/fff-my-custom-dev"},
                "NIX_CFLAGS_COMPILE": {"type": "exported", "value": "-frandom-seed=abc -isystem /nix/store/ddd-sqlite-dev/include"},
                "NIX_LDFLAGS": {"type": "exported", "value": "-rpath /nix/store/fff-my-custom-dev/lib"},
                "NIX_BUILD_TOP": {"type": "exported", "value": "/tmp/nix-build-noise"},
                "builder": {"type": "exported", "value": "/nix/store/bbb-bash-5.2p37/bin/bash"},
                "TMPDIR": {"type": "exported", "value": "/tmp"},
                "shellHook": {"type": "var", "value": "export FROM_HOOK=yes"}
            }
        }"#;

        let (patch, hook) = super::extract_flake_dev_shell_patch(sample).unwrap();
        assert_eq!(
            patch.path_prepend,
            vec![
                "/nix/store/aaa-rust-1.85/bin",
                "/nix/store/ccc-bash-interactive-5.2p37/bin",
                "/nix/store/eee-bash-language-server-5.4.0/bin",
            ]
        );
        assert_eq!(
            patch.env_set.get("RUST_BACKTRACE").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            patch.env_set.get("NIX_CFLAGS_COMPILE").map(String::as_str),
            Some("-isystem /nix/store/ddd-sqlite-dev/include")
        );
        assert!(!patch.env_set.contains_key("NIX_LDFLAGS"));
        assert!(!patch.env_set.contains_key("PROMPT_COMMAND"));
        assert!(!patch.env_set.contains_key("LD_PRELOAD"));
        assert!(!patch.env_set.contains_key("SOURCE_DATE_EPOCH"));
        assert_eq!(
            patch.env_prepend["LD_LIBRARY_PATH"],
            vec!["/nix/store/ddd-sqlite/lib"]
        );
        assert_eq!(
            patch.env_prepend["PKG_CONFIG_PATH"],
            vec!["/nix/store/ddd-sqlite-dev/lib/pkgconfig"]
        );
        assert!(!patch.env_set.contains_key("NIX_BUILD_TOP"));
        assert!(!patch.env_set.contains_key("builder"));
        assert!(!patch.env_set.contains_key("TMPDIR"));
        assert_eq!(hook.as_deref(), Some("export FROM_HOOK=yes"));
    }
}
