//! Lockfile platform table extraction, preservation, building, validation, and tag matching.

use malm_backend::artifact::{ChecksumAlgo, is_valid_hex_digest};
use malm_backend::{BackendDiagnostic, BackendError, DiagnosticSeverity};
use malm_core::lockfile::{LockedPackage, PackageKind};
use malm_core::version::{ParsedVersion, VersionReq};

use crate::extract::{default_binary_name, validate_bin_name, validate_relative_path};
use crate::registry::{AquaPackage, current_go_os_arch};

pub(crate) fn validate_locked_package(pkg: &LockedPackage) -> Vec<BackendDiagnostic> {
    let mut diags = Vec::new();
    if pkg.kind != PackageKind::Tool {
        diags.push(BackendDiagnostic::error(
            "unsupported_kind",
            format!(
                "`{}` is a library, but backend `aqua` only supports `[tools]`",
                pkg.name
            ),
        ));
    }

    let (goos, goarch) = current_go_os_arch();
    let current_sys = format!("{goos}-{goarch}");

    if let Some(platforms_val) = pkg.backend_data.get("platforms") {
        let Some(platforms) = platforms_val.as_table() else {
            diags.push(BackendDiagnostic::error(
                "invalid_platforms",
                format!(
                    "`{}` has malformed `platforms` metadata in malm.lock (expected table)",
                    pkg.name
                ),
            ));
            return diags;
        };
        if !platforms.contains_key(&current_sys) {
            diags.push(BackendDiagnostic::error(
                "missing_platform",
                format!(
                    "`{}` has no locked Aqua metadata for current host `{current_sys}` (run `malm install`)",
                    pkg.name
                ),
            ));
        }
        for (sys, val) in platforms {
            let Some(table) = val.as_table() else {
                diags.push(BackendDiagnostic::error(
                    "invalid_platforms",
                    format!(
                        "`{}` has malformed platform entry `{sys}` in malm.lock",
                        pkg.name
                    ),
                ));
                continue;
            };
            validate_platform_table(&pkg.name, Some(sys), table, &mut diags);
        }
        return diags;
    }

    // Legacy single-platform lockfile format.
    validate_platform_table(&pkg.name, None, &pkg.backend_data, &mut diags);
    match pkg.backend_data.get("system") {
        None => {}
        Some(toml::Value::String(locked_sys)) if locked_sys == &current_sys => {}
        Some(toml::Value::String(locked_sys)) => {
            diags.push(BackendDiagnostic::error(
                "wrong_platform",
                format!(
                    "`{}` is locked for `{locked_sys}` but current host is `{current_sys}` (run `malm install`)",
                    pkg.name
                ),
            ));
        }
        Some(_) => {
            diags.push(BackendDiagnostic::error(
                "invalid_system",
                format!(
                    "`{}` has non-string `system` metadata in malm.lock",
                    pkg.name
                ),
            ));
        }
    }

    diags
}

pub(crate) fn extract_platform_table<'a>(
    pkg: &'a LockedPackage,
    current_sys: &str,
) -> Result<Option<&'a toml::Table>, BackendError> {
    if let Some(platforms_val) = pkg.backend_data.get("platforms") {
        let platforms = platforms_val.as_table().ok_or_else(|| {
            BackendError::Realize(format!(
                "`{}` has malformed `platforms` metadata in malm.lock (expected table)",
                pkg.name
            ))
        })?;
        return match platforms.get(current_sys) {
            Some(toml::Value::Table(table)) => Ok(Some(table)),
            Some(_) => Err(BackendError::Realize(format!(
                "`{}` has malformed platform entry `{current_sys}` in malm.lock",
                pkg.name
            ))),
            None => Ok(None),
        };
    }

    // Legacy single-platform lockfile fallback.
    match pkg.backend_data.get("system") {
        None => Ok(Some(&pkg.backend_data)),
        Some(toml::Value::String(locked_sys)) if locked_sys == current_sys => {
            Ok(Some(&pkg.backend_data))
        }
        Some(toml::Value::String(_)) => Ok(None),
        Some(_) => Err(BackendError::Realize(format!(
            "`{}` has non-string `system` metadata in malm.lock",
            pkg.name
        ))),
    }
}

fn is_valid_platform_table(pkg_name: &str, sys: &str, table: &toml::Table) -> bool {
    let mut diags = Vec::new();
    validate_platform_table(pkg_name, Some(sys), table, &mut diags);
    diags
        .iter()
        .all(|d| d.severity != DiagnosticSeverity::Error)
}

pub(crate) fn preserve_existing_platforms(
    pkg_name: &str,
    existing: Option<&LockedPackage>,
    matched_tag: &str,
) -> toml::Table {
    let Some(entry) = existing else {
        return toml::Table::new();
    };
    if entry.backend_data.get("tag").and_then(toml::Value::as_str) != Some(matched_tag) {
        return toml::Table::new();
    }
    if let Some(platforms) = entry
        .backend_data
        .get("platforms")
        .and_then(toml::Value::as_table)
    {
        let mut valid = toml::Table::new();
        for (sys, val) in platforms {
            if let Some(tbl) = val.as_table()
                && is_valid_platform_table(pkg_name, sys, tbl)
            {
                valid.insert(sys.clone(), toml::Value::Table(tbl.clone()));
            }
        }
        return valid;
    }
    // Migrate a legacy single-platform lock entry for the same tag into `platforms.<system>`.
    if let Some(sys) = entry
        .backend_data
        .get("system")
        .and_then(toml::Value::as_str)
    {
        let mut migrated = toml::Table::new();
        for key in [
            "url",
            "asset",
            "format",
            "algo",
            "checksum",
            "checksum_source",
            "files",
        ] {
            if let Some(val) = entry.backend_data.get(key) {
                migrated.insert(key.to_owned(), val.clone());
            }
        }
        if is_valid_platform_table(pkg_name, sys, &migrated) {
            let mut out = toml::Table::new();
            out.insert(sys.to_owned(), toml::Value::Table(migrated));
            return out;
        }
    }
    toml::Table::new()
}

pub(crate) fn build_platform_table(
    url: &str,
    asset: &str,
    format: &str,
    algo: ChecksumAlgo,
    checksum: &str,
    checksum_source: &str,
    files: &[(String, Option<String>)],
) -> toml::Table {
    let mut table = toml::Table::new();
    table.insert("url".to_owned(), toml::Value::String(url.to_owned()));
    table.insert("asset".to_owned(), toml::Value::String(asset.to_owned()));
    table.insert("format".to_owned(), toml::Value::String(format.to_owned()));
    table.insert(
        "algo".to_owned(),
        toml::Value::String(algo.as_str().to_owned()),
    );
    table.insert(
        "checksum".to_owned(),
        toml::Value::String(checksum.to_owned()),
    );
    table.insert(
        "checksum_source".to_owned(),
        toml::Value::String(checksum_source.to_owned()),
    );
    if !files.is_empty() {
        let file_arr: Vec<toml::Value> = files
            .iter()
            .map(|(fname, src)| {
                let mut tbl = toml::Table::new();
                tbl.insert("name".to_owned(), toml::Value::String(fname.clone()));
                if let Some(s) = src {
                    tbl.insert("src".to_owned(), toml::Value::String(s.clone()));
                }
                toml::Value::Table(tbl)
            })
            .collect();
        table.insert("files".to_owned(), toml::Value::Array(file_arr));
    }
    table
}

pub(crate) fn is_supported_format(format: &str) -> bool {
    matches!(format, "raw" | "tar.gz" | "tgz" | "zip")
}

/// Validates a locked release `tag` before reusing it on another platform to prevent URL path
/// traversal (e.g. `../../attacker/repo`) or silent version downgrade.
pub(crate) fn is_safe_reuse_tag(tag: &str, pkg: &AquaPackage, expected_version: &str) -> bool {
    if tag.is_empty()
        || tag.contains("..")
        || tag.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%')
        })
    {
        return false;
    }
    let mut prefixes: Vec<&str> = Vec::new();
    if let Some(ref p) = pkg.version_prefix {
        prefixes.push(p.as_str());
    }
    for ov in &pkg.version_overrides {
        if let Some(ref p) = ov.version_prefix
            && !prefixes.contains(&p.as_str())
        {
            prefixes.push(p.as_str());
        }
    }
    if prefixes.is_empty() {
        prefixes.push("");
    }
    prefixes.into_iter().any(|prefix| {
        (prefix.is_empty() || tag.starts_with(prefix))
            && tag
                .strip_prefix(prefix)
                .unwrap_or(tag)
                .trim_start_matches('v')
                == expected_version
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "validates format, URL, checksum, TOFU warning, and files for one Aqua platform entry"
)]
pub(crate) fn validate_platform_table(
    pkg_name: &str,
    platform: Option<&str>,
    table: &toml::Table,
    diags: &mut Vec<BackendDiagnostic>,
) {
    let scope = match platform {
        Some(sys) => format!("`{pkg_name}` ({sys})"),
        None => format!("`{pkg_name}`"),
    };
    if let Some(fmt_val) = table.get("format") {
        match fmt_val.as_str() {
            Some(fmt) if is_supported_format(fmt) => {}
            Some(bad) => diags.push(BackendDiagnostic::error(
                "unsupported_format",
                format!("{scope} has unsupported archive format `{bad}` in malm.lock"),
            )),
            None => diags.push(BackendDiagnostic::error(
                "unsupported_format",
                format!("{scope} has non-string `format` metadata in malm.lock"),
            )),
        }
    }
    let url = table.get("url").and_then(toml::Value::as_str);
    match url {
        Some(u) if u.starts_with("https://") => {}
        Some(u) => diags.push(BackendDiagnostic::error(
            "insecure_url",
            format!("{scope} has non-HTTPS locked URL `{u}`"),
        )),
        None => diags.push(BackendDiagnostic::error(
            "missing_url",
            format!("{scope} is missing locked `url` in malm.lock"),
        )),
    }

    let algo = match table.get("algo").and_then(toml::Value::as_str) {
        Some("sha512") => ChecksumAlgo::Sha512,
        Some("sha256") | None => ChecksumAlgo::Sha256,
        Some(other) => {
            diags.push(BackendDiagnostic::error(
                "invalid_algo",
                format!("{scope} has unsupported checksum algorithm `{other}` in malm.lock"),
            ));
            ChecksumAlgo::Sha256
        }
    };
    let checksum = table.get("checksum").and_then(toml::Value::as_str);
    match checksum {
        Some(hex) if is_valid_hex_digest(algo, hex) => {}
        Some(bad) => diags.push(BackendDiagnostic::error(
            "invalid_checksum",
            format!(
                "{scope} has invalid {} digest `{bad}` in malm.lock",
                algo.as_str()
            ),
        )),
        None => diags.push(BackendDiagnostic::error(
            "missing_checksum",
            format!(
                "{scope} is missing a pinned checksum in malm.lock (run `malm update {pkg_name}`)"
            ),
        )),
    }

    if table.get("checksum_source").and_then(toml::Value::as_str) == Some("tofu") {
        diags.push(BackendDiagnostic::warning(
            "tofu_checksum",
            format!(
                "{scope} has no upstream checksum file; digest was pinned via trust-on-first-use (TOFU)"
            ),
        ));
    }

    match table.get("files") {
        None => {}
        Some(toml::Value::Array(items)) => {
            for item in items {
                let Some(entry) = item.as_table() else {
                    diags.push(BackendDiagnostic::error(
                        "invalid_files",
                        format!("{scope} has a malformed `files` entry in malm.lock"),
                    ));
                    continue;
                };
                match entry.get("name").and_then(toml::Value::as_str) {
                    Some(name) if validate_bin_name(name).is_ok() => {}
                    Some(name) => diags.push(BackendDiagnostic::error(
                        "invalid_file_name",
                        format!("{scope} has unsafe binary name `{name}` in malm.lock"),
                    )),
                    None => diags.push(BackendDiagnostic::error(
                        "invalid_files",
                        format!("{scope} file mapping is missing `name` in malm.lock"),
                    )),
                }
                if let Some(src) = entry.get("src").and_then(toml::Value::as_str)
                    && validate_relative_path(src).is_err()
                {
                    diags.push(BackendDiagnostic::error(
                        "invalid_file_src",
                        format!("{scope} has unsafe file `src` path `{src}` in malm.lock"),
                    ));
                }
            }
        }
        Some(_) => diags.push(BackendDiagnostic::error(
            "invalid_files",
            format!("{scope} has malformed `files` metadata in malm.lock (expected array)"),
        )),
    }
}

pub(crate) fn require_repo<'a>(
    pkg: &'a AquaPackage,
    name: &str,
) -> Result<(&'a str, &'a str), BackendError> {
    let owner = pkg.repo_owner.as_deref().ok_or_else(|| {
        BackendError::Realize(format!("Aqua package `{name}` has no `repo_owner`"))
    })?;
    let repo = pkg.repo_name.as_deref().ok_or_else(|| {
        BackendError::Realize(format!("Aqua package `{name}` has no `repo_name`"))
    })?;
    Ok((owner, repo))
}

pub(crate) fn match_release_tag(
    tags: &[String],
    pkg: &AquaPackage,
    req: &VersionReq,
    name: &str,
) -> Result<(String, String), BackendError> {
    let mut prefixes: Vec<&str> = Vec::new();
    if let Some(ref p) = pkg.version_prefix {
        prefixes.push(p.as_str());
    }
    for ov in &pkg.version_overrides {
        if let Some(ref p) = ov.version_prefix
            && !prefixes.contains(&p.as_str())
        {
            prefixes.push(p.as_str());
        }
    }
    if prefixes.is_empty() {
        prefixes.push("");
    }

    let mut best_stable: Option<(ParsedVersion, String, String)> = None;
    let mut best_any: Option<(ParsedVersion, String, String)> = None;

    for tag in tags {
        let matched_prefix = prefixes
            .iter()
            .copied()
            .find(|p| p.is_empty() || tag.starts_with(p));
        let Some(prefix) = matched_prefix else {
            continue;
        };
        let stripped = tag
            .strip_prefix(prefix)
            .unwrap_or(tag)
            .trim_start_matches('v');
        if !req.matches(stripped) {
            continue;
        }
        let parsed = ParsedVersion::parse(stripped);
        let is_prerelease = parsed.prerelease.is_some();
        if !is_prerelease && best_stable.as_ref().is_none_or(|(cur, _, _)| parsed > *cur) {
            best_stable = Some((parsed.clone(), tag.clone(), stripped.to_owned()));
        }
        if best_any.as_ref().is_none_or(|(cur, _, _)| parsed > *cur) {
            best_any = Some((parsed, tag.clone(), stripped.to_owned()));
        }
    }

    let chosen = if matches!(req, VersionReq::Exact { .. }) {
        best_any
    } else {
        best_stable.or(best_any)
    };

    if let Some((_, tag, ver)) = chosen {
        Ok((tag, ver))
    } else {
        let sample: Vec<&str> = tags.iter().take(5).map(String::as_str).collect();
        Err(BackendError::NoMatchingVersion {
            name: name.to_owned(),
            requested: req.to_string(),
            available: sample.join(", "),
        })
    }
}

pub(crate) fn aqua_cache_slot_key(
    algo: ChecksumAlgo,
    checksum: &str,
    format: &str,
    declared_files: &[(String, Option<String>)],
    pkg: &LockedPackage,
) -> Result<String, BackendError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(algo.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(checksum.as_bytes());
    hasher.update(b"\0");
    hasher.update(format.as_bytes());
    hasher.update(b"\0");
    if declared_files.is_empty() {
        hasher.update(default_binary_name(pkg)?.as_bytes());
    } else {
        for (fname, src) in declared_files {
            hasher.update(fname.as_bytes());
            hasher.update(b"=");
            if let Some(s) = src {
                hasher.update(s.as_bytes());
            }
            hasher.update(b"\0");
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}
