//! Parsing `nix print-dev-env --json` output into a clean [`EnvPatch`].

use std::collections::BTreeMap;

use malm_backend::BackendError;
use malm_core::env::EnvPatch;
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
}
