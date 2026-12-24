//! Validation and escaping helpers for Nix commits, flake URLs, systems, and store paths.

use std::path::Path;

use malm_backend::BackendError;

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
pub(super) fn validate_nixpkgs_flake_url(url: &str) -> Result<(), BackendError> {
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
pub(super) fn is_safe_store_subpath(segment: &str) -> bool {
    segment.starts_with("/nix/store/")
        && !segment.contains("..")
        && !segment.bytes().any(|b| b.is_ascii_control())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{escape_nix_string, validate_commit, validate_flake_url, validate_store_path};
    use crate::nix_expr::nix_attr_access;

    #[test]
    fn rejects_injection_in_commit_attr_and_store_paths() {
        assert!(validate_commit("55ba7f49ef2962b42cbd126522b7df5f95037679").is_ok());
        assert!(validate_commit("55ba7f4").is_err());
        assert!(validate_commit("aaaa\"; builtins.readFile /etc/passwd").is_err());

        assert!(validate_flake_url("github:NixOS/nixpkgs/nixos-unstable").is_ok());
        assert!(
            validate_flake_url("path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-source").is_ok()
        );
        assert!(validate_flake_url(".").is_ok());
        assert!(validate_flake_url("./sub").is_ok());
        assert!(validate_flake_url("./symlink?").is_err());
        assert!(validate_flake_url("./symlink?foo=1").is_err());
        assert!(validate_flake_url("..").is_err());
        assert!(validate_flake_url("path:/etc").is_err());
        assert!(validate_flake_url("--impure").is_err());
        assert!(validate_flake_url("foo\"bar").is_err());
        assert!(validate_flake_url("foo${bar}").is_err());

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
                prop_assert!(validate_flake_url(&raw).is_err());
            }
        }
    }
}
