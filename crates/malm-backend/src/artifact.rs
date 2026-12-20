//! Supply-chain security helpers shared by HTTP/archive backends (`aqua`, `brew`).
//!
//! Enforces HTTPS-only downloads, streaming SHA-256 / SHA-512 verification before
//! extraction, bounded decompression (zip/tar bomb defense), path-traversal checks
//! (zip-slip / tar-slip defense), and atomic staging directory installation.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use flate2::read::GzDecoder;
use sha2::{Digest as _, Sha256, Sha512};
use tar::Archive;
use tempfile::NamedTempFile;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};
use zip::ZipArchive;

use crate::BackendError;

/// Default download / decompressed size cap (512 MiB) to guard against archive bombs.
pub const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

/// Supported cryptographic checksum algorithms for artifact verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumAlgo {
    /// SHA-256 (64 lowercase hex characters).
    Sha256,
    /// SHA-512 (128 lowercase hex characters).
    Sha512,
}

impl ChecksumAlgo {
    /// Expected hex digest length in ASCII characters.
    pub const fn hex_len(self) -> usize {
        match self {
            Self::Sha256 => 64,
            Self::Sha512 => 128,
        }
    }

    /// Lowercase algorithm identifier used in lockfiles and diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }
}

/// Returns true if `hex` is a valid lowercase/uppercase hex digest of the expected length.
pub fn is_valid_hex_digest(algo: ChecksumAlgo, hex: &str) -> bool {
    hex.len() == algo.hex_len() && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validates that `url` uses HTTPS (rejects plaintext HTTP, `file://`, etc.).
///
/// # Errors
///
/// Returns [`BackendError::Realize`] if the URL does not start with `https://`.
pub fn ensure_https_url(url: &str) -> Result<(), BackendError> {
    if !url.starts_with("https://") {
        return Err(BackendError::Realize(format!(
            "refusing non-HTTPS artifact URL `{url}`"
        )));
    }
    Ok(())
}

/// Builds a shared HTTPS-only `ureq::Agent` configured with `rustls` (ring) and platform TLS verification.
pub fn build_http_agent() -> Agent {
    #[expect(
        deprecated,
        reason = "ring is chosen over aws-lc-rs for smaller binary size"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config = Agent::config_builder()
        .tls_config(tls)
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(120)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .user_agent(concat!("malm/", env!("CARGO_PKG_VERSION")))
        .build();
    Agent::new_with_config(config)
}

/// Downloads an HTTPS artifact to a temp file while computing its digest.
///
/// If `expected` is provided, verifies the digest matches **before** returning;
/// mismatches delete the temp file immediately and return [`BackendError::Realize`].
///
/// # Errors
///
/// Returns [`BackendError`] on non-HTTPS URLs, HTTP errors, size limit overflow,
/// I/O failures, or checksum mismatch.
pub fn download_and_verify(
    agent: &Agent,
    url: &str,
    bearer_token: Option<&str>,
    algo: ChecksumAlgo,
    expected: Option<&str>,
    dest_dir: &Path,
) -> Result<(NamedTempFile, String), BackendError> {
    ensure_https_url(url)?;
    if let Some(exp) = expected
        && !is_valid_hex_digest(algo, exp)
    {
        return Err(BackendError::Realize(format!(
            "invalid expected {} digest `{exp}`",
            algo.as_str()
        )));
    }

    fs::create_dir_all(dest_dir)?;
    let mut req = agent.get(url);
    if let Some(token) = bearer_token {
        req = req.header("Authorization", &format!("Bearer {token}"));
    }

    let response = req
        .call()
        .map_err(|err| BackendError::Realize(format!("download failed for `{url}`: {err}")))?;

    let mut reader = response
        .into_body()
        .into_reader()
        .take(MAX_ARTIFACT_BYTES + 1);
    let mut tmp = NamedTempFile::new_in(dest_dir)?;
    let mut total: u64 = 0;
    let mut buf = [0u8; 8 * 1024];

    let actual = match algo {
        ChecksumAlgo::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                if total > MAX_ARTIFACT_BYTES {
                    return Err(BackendError::Realize(format!(
                        "artifact `{url}` exceeds maximum allowed size ({MAX_ARTIFACT_BYTES} bytes)"
                    )));
                }
                if let Some(chunk) = buf.get(..n) {
                    hasher.update(chunk);
                    tmp.write_all(chunk)?;
                }
            }
            encode_hex(&hasher.finalize())
        }
        ChecksumAlgo::Sha512 => {
            let mut hasher = Sha512::new();
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                if total > MAX_ARTIFACT_BYTES {
                    return Err(BackendError::Realize(format!(
                        "artifact `{url}` exceeds maximum allowed size ({MAX_ARTIFACT_BYTES} bytes)"
                    )));
                }
                if let Some(chunk) = buf.get(..n) {
                    hasher.update(chunk);
                    tmp.write_all(chunk)?;
                }
            }
            encode_hex(&hasher.finalize())
        }
    };

    tmp.flush()?;

    if let Some(exp) = expected
        && !actual.eq_ignore_ascii_case(exp)
    {
        return Err(BackendError::Realize(format!(
            "{} checksum mismatch for `{url}`: expected {}, got {actual}",
            algo.as_str(),
            exp.to_ascii_lowercase()
        )));
    }

    Ok((tmp, actual))
}

/// Parses a standard checksum file (`SHA256SUMS`, `checksums.txt`, BSD `SHA256 (file) = hash`,
/// or a bare single-hash file) and returns the lowercase hex digest for `asset_name`.
pub fn parse_checksum_file(contents: &str, asset_name: &str, algo: ChecksumAlgo) -> Option<String> {
    let trimmed_all = contents.trim();
    if is_valid_hex_digest(algo, trimmed_all) {
        return Some(trimmed_all.to_ascii_lowercase());
    }

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // BSD style: `SHA256 (filename) = <hex>`
        if let Some((_, rest)) = line.split_once('(')
            && let Some((fname, hash_part)) = rest.split_once(") =")
        {
            let digest = hash_part.trim();
            if filename_matches(fname.trim(), asset_name) && is_valid_hex_digest(algo, digest) {
                return Some(digest.to_ascii_lowercase());
            }
            continue;
        }

        // GNU coreutils style: `<hex>  <filename>` or `<hex> *<filename>`
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let Some(second) = parts.next() else {
            continue;
        };
        let candidate = second.trim_start_matches('*');
        if is_valid_hex_digest(algo, first) && filename_matches(candidate, asset_name) {
            return Some(first.to_ascii_lowercase());
        }
        // Reverse order occasionally seen in release files: `<filename> <hex>`
        if is_valid_hex_digest(algo, second) && filename_matches(first, asset_name) {
            return Some(second.to_ascii_lowercase());
        }
    }

    None
}

fn filename_matches(candidate: &str, asset_name: &str) -> bool {
    let normalized = candidate.trim_start_matches("./");
    if normalized == asset_name {
        return true;
    }
    Path::new(normalized)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|base| base == asset_name)
}

/// Validates that an archive entry path stays strictly inside `dest_dir` (no `..` or absolute paths).
fn safe_join(dest_dir: &Path, entry_path: &Path) -> Result<PathBuf, BackendError> {
    let mut clean = PathBuf::new();
    for comp in entry_path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(BackendError::Realize(format!(
                    "archive entry `{}` escapes destination directory",
                    entry_path.display()
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Ok(dest_dir.to_path_buf());
    }
    Ok(dest_dir.join(clean))
}

/// Safely extracts a `.tar.gz` / `.tgz` archive into `dest_dir` with path-traversal and size checks.
///
/// # Errors
///
/// Returns [`BackendError`] on corrupt archives, path traversal attempts, or size limit overflow.
pub fn extract_tar_gz(archive_path: &Path, dest_dir: &Path) -> Result<(), BackendError> {
    fs::create_dir_all(dest_dir)?;
    let file = File::open(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    let mut total_written: u64 = 0;

    let entries = archive
        .entries()
        .map_err(|err| BackendError::Realize(format!("failed to read tar.gz entries: {err}")))?;

    for entry_res in entries {
        let mut entry = entry_res
            .map_err(|err| BackendError::Realize(format!("corrupt tar.gz entry: {err}")))?;
        let rel = entry
            .path()
            .map_err(|err| BackendError::Realize(format!("invalid tar entry path: {err}")))?
            .into_owned();
        let target = safe_join(dest_dir, &rel)?;
        let entry_type = entry.header().entry_type();

        if entry_type.is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry_type.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let size = entry.header().size().unwrap_or(0);
            total_written = total_written.saturating_add(size);
            if total_written > MAX_ARTIFACT_BYTES {
                return Err(BackendError::Realize(format!(
                    "extracted tar.gz exceeds maximum allowed size ({MAX_ARTIFACT_BYTES} bytes)"
                )));
            }
            let mut out = File::create(&target)?;
            io::copy(&mut entry.by_ref().take(MAX_ARTIFACT_BYTES), &mut out)?;
            #[cfg(unix)]
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt as _;
                let _ignored =
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
            }
        } else if entry_type.is_symlink() {
            let link_target = entry
                .link_name()
                .map_err(|err| BackendError::Realize(format!("invalid symlink target: {err}")))?;
            if let Some(link_path) = link_target {
                validate_symlink_target(dest_dir, &target, &link_path)?;
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                #[cfg(unix)]
                {
                    if target.exists() || target.symlink_metadata().is_ok() {
                        let _ignored = fs::remove_file(&target);
                    }
                    std::os::unix::fs::symlink(&link_path, &target)?;
                }
            }
        }
    }

    Ok(())
}

/// Safely extracts a `.zip` archive into `dest_dir` with path-traversal and size checks.
///
/// # Errors
///
/// Returns [`BackendError`] on corrupt archives, path traversal attempts, or size limit overflow.
pub fn extract_zip(archive_path: &Path, dest_dir: &Path) -> Result<(), BackendError> {
    fs::create_dir_all(dest_dir)?;
    let file = File::open(archive_path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|err| BackendError::Realize(format!("failed to open zip archive: {err}")))?;
    let mut total_written: u64 = 0;

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|err| BackendError::Realize(format!("corrupt zip entry: {err}")))?;
        let Some(enclosed) = entry.enclosed_name() else {
            return Err(BackendError::Realize(format!(
                "zip entry `{}` escapes destination directory",
                entry.name()
            )));
        };
        let target = safe_join(dest_dir, &enclosed)?;

        if entry.is_dir() {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            total_written = total_written.saturating_add(entry.size());
            if total_written > MAX_ARTIFACT_BYTES {
                return Err(BackendError::Realize(format!(
                    "extracted zip exceeds maximum allowed size ({MAX_ARTIFACT_BYTES} bytes)"
                )));
            }
            let mut out = File::create(&target)?;
            io::copy(&mut entry.by_ref().take(MAX_ARTIFACT_BYTES), &mut out)?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt as _;
                let _ignored =
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
            }
        }
    }

    Ok(())
}

/// Ensures a relative symlink inside `dest_dir` never resolves outside `dest_dir`.
fn validate_symlink_target(
    dest_dir: &Path,
    link_location: &Path,
    link_target: &Path,
) -> Result<(), BackendError> {
    if link_target.is_absolute() {
        return Err(BackendError::Realize(format!(
            "refusing absolute symlink target `{}` inside archive",
            link_target.display()
        )));
    }
    let parent = link_location.parent().unwrap_or(dest_dir);
    let mut normalized = Vec::new();
    let rel_parent = parent
        .strip_prefix(dest_dir)
        .unwrap_or_else(|_| Path::new(""));
    for comp in rel_parent.components().chain(link_target.components()) {
        match comp {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.pop().is_none() {
                    return Err(BackendError::Realize(format!(
                        "symlink `{}` -> `{}` escapes extraction root",
                        link_location.display(),
                        link_target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(BackendError::Realize(format!(
                    "refusing symlink target `{}` inside archive",
                    link_target.display()
                )));
            }
        }
    }
    Ok(())
}

/// Marks `path` executable (`0o755`) on Unix.
///
/// # Errors
///
/// Returns [`BackendError::Io`] if setting permissions fails.
pub fn make_executable(path: &Path) -> Result<(), BackendError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let hi = HEX.get(usize::from(byte >> 4)).copied().unwrap_or(b'0');
        let lo = HEX.get(usize::from(byte & 0x0f)).copied().unwrap_or(b'0');
        out.push(char::from(hi));
        out.push(char::from(lo));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        ChecksumAlgo, ensure_https_url, is_valid_hex_digest, parse_checksum_file, safe_join,
        validate_symlink_target,
    };

    #[test]
    fn rejects_non_https_urls() {
        assert!(ensure_https_url("https://example.com/a.tar.gz").is_ok());
        assert!(ensure_https_url("http://example.com/a.tar.gz").is_err());
        assert!(ensure_https_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn parses_gnu_bsd_and_bare_checksum_files() {
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let gnu =
            format!("{h1}  ripgrep-14.1.0-x86_64-unknown-linux-musl.tar.gz\n{h2} *other.zip\n");
        assert_eq!(
            parse_checksum_file(
                &gnu,
                "ripgrep-14.1.0-x86_64-unknown-linux-musl.tar.gz",
                ChecksumAlgo::Sha256
            ),
            Some(h1.clone())
        );
        assert_eq!(
            parse_checksum_file(&gnu, "other.zip", ChecksumAlgo::Sha256),
            Some(h2)
        );

        let bsd = format!("SHA256 (foo-1.0.tar.gz) = {h1}\n");
        assert_eq!(
            parse_checksum_file(&bsd, "foo-1.0.tar.gz", ChecksumAlgo::Sha256),
            Some(h1.clone())
        );
        assert_eq!(
            parse_checksum_file(&h1, "anything.tar.gz", ChecksumAlgo::Sha256),
            Some(h1)
        );
        assert!(is_valid_hex_digest(ChecksumAlgo::Sha512, &"f".repeat(128)));
    }

    #[test]
    fn blocks_path_and_symlink_traversal() {
        let root = Path::new("/tmp/extract");
        assert!(safe_join(root, Path::new("../evil")).is_err());
        assert!(safe_join(root, Path::new("/etc/passwd")).is_err());
        assert!(safe_join(root, Path::new("bin/rg")).is_ok());

        assert!(
            validate_symlink_target(
                root,
                Path::new("/tmp/extract/bin/rg"),
                Path::new("../lib/a")
            )
            .is_ok()
        );
        assert!(
            validate_symlink_target(
                root,
                Path::new("/tmp/extract/bin/rg"),
                Path::new("../../etc/passwd")
            )
            .is_err()
        );
    }
}
