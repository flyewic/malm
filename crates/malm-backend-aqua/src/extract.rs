//! Binary/file mapping validation and archive extraction installation.

use std::fs;
use std::path::{Path, PathBuf};

use malm_backend::BackendError;
use malm_backend::artifact::{extract_tar_gz, extract_zip, make_executable, safe_join};
use malm_core::lockfile::LockedPackage;
use tempfile::TempDir;

pub(crate) fn validate_bin_name(name: &str) -> Result<(), BackendError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(BackendError::Realize(format!(
            "invalid binary file name `{name}`"
        )));
    }
    Ok(())
}

pub(crate) fn validate_relative_path(value: &str) -> Result<(), BackendError> {
    if value.is_empty() || value.contains('\0') {
        return Err(BackendError::Realize(format!(
            "invalid archive path `{value}`"
        )));
    }
    let mut has_component = false;
    for component in Path::new(value).components() {
        match component {
            std::path::Component::Normal(_) => has_component = true,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(BackendError::Realize(format!(
                    "archive path `{value}` escapes extraction directory"
                )));
            }
        }
    }
    if !has_component {
        return Err(BackendError::Realize(format!(
            "invalid archive path `{value}`"
        )));
    }
    Ok(())
}

pub(crate) fn validate_file_mappings(
    pkg_name: &str,
    table: &toml::Table,
) -> Result<Vec<(String, Option<String>)>, BackendError> {
    let Some(value) = table.get("files") else {
        return Ok(Vec::new());
    };
    let toml::Value::Array(items) = value else {
        return Err(BackendError::Realize(format!(
            "`{pkg_name}` has malformed `files` metadata in malm.lock (expected array)"
        )));
    };
    let mut mappings = Vec::with_capacity(items.len());
    for item in items {
        let toml::Value::Table(entry) = item else {
            return Err(BackendError::Realize(format!(
                "`{pkg_name}` has a malformed `files` entry in malm.lock"
            )));
        };
        let name = entry
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                BackendError::Realize(format!(
                    "`{pkg_name}` file mapping is missing `name` in malm.lock"
                ))
            })?;
        validate_bin_name(name)?;
        let src = entry
            .get("src")
            .and_then(toml::Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(ref src) = src {
            validate_relative_path(src)?;
        }
        mappings.push((name.to_owned(), src));
    }
    Ok(mappings)
}

pub(crate) fn default_binary_name(pkg: &LockedPackage) -> Result<String, BackendError> {
    let name = pkg
        .name
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| BackendError::Realize(format!("invalid package name `{}`", pkg.name)))?;
    validate_bin_name(name)?;
    Ok(name.to_owned())
}

pub(crate) fn stage_archive_to_cache(
    aqua_root: &Path,
    archive_path: &Path,
    format: &str,
    pkg: &LockedPackage,
    declared_files: &[(String, Option<String>)],
    pkg_dir: &Path,
    bin_dir: &Path,
) -> Result<(), BackendError> {
    let stage = TempDir::new_in(aqua_root)?;
    let extract_tmp = TempDir::new_in(aqua_root)?;
    let stage_bin = stage.path().join("bin");
    fs::create_dir_all(&stage_bin)?;

    match format {
        "tar.gz" | "tgz" => extract_tar_gz(archive_path, extract_tmp.path())?,
        "zip" => extract_zip(archive_path, extract_tmp.path())?,
        "raw" => {
            let names = if declared_files.is_empty() {
                vec![default_binary_name(pkg)?]
            } else {
                declared_files
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect()
            };
            for bin_name in names {
                let dest = stage_bin.join(&bin_name);
                fs::copy(archive_path, &dest)?;
                make_executable(&dest)?;
            }
        }
        other => {
            return Err(BackendError::Realize(format!(
                "unsupported archive format `{other}` for `{}`",
                pkg.name
            )));
        }
    }

    if format != "raw" {
        install_binaries_from_extract(extract_tmp.path(), &stage_bin, pkg, declared_files)?;
    }
    drop(extract_tmp);

    // Atomic move into content-addressed cache slot.
    let staged_path = stage.keep();
    if let Err(err) = fs::rename(&staged_path, pkg_dir) {
        if !bin_dir.is_dir() {
            let _ignored = fs::remove_dir_all(&staged_path);
            return Err(BackendError::Io(err));
        }
        let _ignored = fs::remove_dir_all(&staged_path);
    }
    Ok(())
}

pub(crate) fn install_binaries_from_extract(
    extract_dir: &Path,
    stage_bin: &Path,
    pkg: &LockedPackage,
    declared_files: &[(String, Option<String>)],
) -> Result<(), BackendError> {
    if !declared_files.is_empty() {
        for (bin_name, src_hint) in declared_files {
            let source = if let Some(src) = src_hint {
                let joined = safe_join(extract_dir, Path::new(src))?;
                let regular =
                    fs::symlink_metadata(&joined).is_ok_and(|meta| meta.file_type().is_file());
                if !regular {
                    return Err(BackendError::Realize(format!(
                        "declared file `{src}` for binary `{bin_name}` not found inside archive for `{}`",
                        pkg.name
                    )));
                }
                Some(joined)
            } else {
                find_file_recursive(extract_dir, bin_name)
            };
            let Some(src_path) = source else {
                return Err(BackendError::Realize(format!(
                    "binary `{bin_name}` not found inside archive for `{}`",
                    pkg.name
                )));
            };
            let dst = stage_bin.join(bin_name);
            fs::copy(&src_path, &dst)?;
            make_executable(&dst)?;
        }
        return Ok(());
    }

    // Fallback: look for an executable matching the short package name.
    let default_name = default_binary_name(pkg)?;
    if let Some(found) = find_file_recursive(extract_dir, &default_name) {
        let dst = stage_bin.join(&default_name);
        fs::copy(&found, &dst)?;
        make_executable(&dst)?;
        return Ok(());
    }

    Err(BackendError::Realize(format!(
        "could not locate executable `{default_name}` inside extracted archive for `{}`",
        pkg.name
    )))
}

fn find_file_recursive(dir: &Path, file_name: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    collect_files_recursive(dir, file_name, 0, &mut candidates);
    candidates.sort();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(exec_path) = candidates
            .iter()
            .find(|p| fs::metadata(p).is_ok_and(|m| (m.permissions().mode() & 0o111) != 0))
        {
            return Some(exec_path.clone());
        }
    }
    candidates.into_iter().next()
}

fn collect_files_recursive(dir: &Path, file_name: &str, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 64 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_file() && entry.file_name().to_str() == Some(file_name) {
            out.push(entry.path());
        } else if file_type.is_dir() {
            collect_files_recursive(&entry.path(), file_name, depth + 1, out);
        }
    }
}
