//! Nixhub v2 version index client with local atomic disk caching.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use log::debug;
use malm_backend::{BackendError, SearchResult};
use serde::{Deserialize, Deserializer, Serialize};
use tempfile::NamedTempFile;

const DEFAULT_BASE_URL: &str = "https://search.devbox.sh/v2";
const CACHE_TTL: Duration = Duration::from_hours(6);

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Whether a lookup may be answered from a recent cache entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Use cached data that is still within its TTL.
    AllowCached,
    /// Ask the index, falling back to cached data only if that fails.
    Refresh,
}

/// Pluggable version index backing [`crate::NixBackend`].
pub trait VersionIndex: Send + Sync {
    /// Fetches all known releases for `name`, as fresh as `freshness` demands.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::PackageNotFound`] or [`BackendError::Index`].
    fn fetch_package(
        &self,
        name: &str,
        freshness: Freshness,
    ) -> Result<PackageRecord, BackendError>;

    /// Searches for packages matching `query`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Index`] if the search request fails.
    fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError>;
}

/// Package metadata returned by Nixhub v2 (`/v2/pkg`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageRecord {
    /// Package name.
    pub name: String,
    /// Short summary.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub summary: String,
    /// Available releases (usually newest first).
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub releases: Vec<ReleaseRecord>,
}

/// A single versioned release in [`PackageRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseRecord {
    /// Release version string.
    pub version: String,
    /// Per-platform nixpkgs references.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub platforms: Vec<PlatformRecord>,
}

/// Platform-specific Nixpkgs reference for a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformRecord {
    /// Nix system tuple (e.g. `x86_64-linux`, `aarch64-darwin`).
    pub system: String,
    /// Nixpkgs attribute path (e.g. `ripgrep`, `openssl`).
    pub attribute_path: String,
    /// Nixpkgs git commit hash (empty when resolved from a local path flake).
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub commit_hash: String,
    /// Optional explicit flake URL (used when `commit_hash` is absent, e.g. local nixpkgs registry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flake_url: Option<String>,
    /// Precomputed Nix store output paths, when available.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub outputs: Vec<OutputRecord>,
}

/// A single Nix derivation output (e.g. `out`, `bin`, `dev`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputRecord {
    /// Output name (`out`, `bin`, `dev`, `lib`, ...).
    pub name: String,
    /// Full `/nix/store/...` path.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub path: String,
    /// Whether Nixhub marks this as a default output.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub default: bool,
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    results: Vec<SearchHit>,
}

#[derive(Debug, Deserialize)]
struct SearchHit {
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    summary: String,
}

/// HTTP client for Jetify's Nixhub v2 API with local JSON caching.
#[derive(Debug)]
pub struct NixhubClient {
    base_url: String,
    cache_dir: PathBuf,
    agent: ureq::Agent,
}

impl NixhubClient {
    /// Creates a Nixhub client storing cached responses under `cache_dir/index/nixhub`.
    pub fn new(cache_dir: &Path) -> Self {
        Self::with_base_url(cache_dir, None)
    }

    /// Creates a Nixhub client with an optional custom HTTPS base URL.
    pub fn with_base_url(cache_dir: &Path, base_url: Option<&str>) -> Self {
        #[expect(
            deprecated,
            reason = "ring is chosen over aws-lc-rs for smaller binary size"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(Duration::from_secs(20)))
            .timeout_connect(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .https_only(true)
            .build();
        let effective_url = base_url
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map_or_else(
                || DEFAULT_BASE_URL.to_owned(),
                |u| u.trim_end_matches('/').to_owned(),
            );
        Self {
            base_url: effective_url,
            cache_dir: cache_dir.join("index").join("nixhub"),
            agent: ureq::Agent::new_with_config(config),
        }
    }

    fn cache_path(&self, name: &str) -> PathBuf {
        // Percent-encoding is injective and filesystem-safe, avoiding collisions like `a+b` vs `a_b`.
        self.cache_dir.join(format!("{}.json", url_encode(name)))
    }

    fn read_fresh_cache(path: &Path) -> Option<PackageRecord> {
        let meta = fs::metadata(path).ok()?;
        let modified = meta.modified().ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        if age > CACHE_TTL {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn read_stale_cache(path: &Path) -> Option<PackageRecord> {
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn write_cache(path: &Path, body: &[u8]) {
        let Some(parent) = path.parent() else {
            return;
        };
        if let Err(err) = fs::create_dir_all(parent) {
            debug!("failed creating nixhub cache dir: {err}");
            return;
        }
        let Ok(mut tmp) = NamedTempFile::new_in(parent) else {
            debug!("failed creating nixhub cache temp file");
            return;
        };
        if let Err(err) = tmp.write_all(body) {
            debug!("failed writing nixhub cache temp file: {err}");
            return;
        }
        if let Err(err) = tmp.persist(path) {
            debug!("failed persisting nixhub cache file: {err}");
        }
    }
}

impl VersionIndex for NixhubClient {
    fn fetch_package(
        &self,
        name: &str,
        freshness: Freshness,
    ) -> Result<PackageRecord, BackendError> {
        let cache_file = self.cache_path(name);
        if freshness == Freshness::AllowCached
            && let Some(cached) = Self::read_fresh_cache(&cache_file)
        {
            debug!("nixhub cache hit for {name}");
            return Ok(cached);
        }

        let url = format!("{}/pkg?name={}", self.base_url, url_encode(name));
        let response = match self.agent.get(&url).call() {
            Ok(resp) => resp,
            Err(err) => {
                if let Some(stale) = Self::read_stale_cache(&cache_file) {
                    debug!("nixhub offline for {name}, using stale cache");
                    return Ok(stale);
                }
                return Err(BackendError::Index(format!(
                    "failed to query nixhub for `{name}`: {err}"
                )));
            }
        };

        let status = response.status().as_u16();
        if status == 404 {
            return Err(BackendError::PackageNotFound {
                backend: "nix".to_owned(),
                name: name.to_owned(),
            });
        }
        if status == 429 || status >= 500 {
            if let Some(stale) = Self::read_stale_cache(&cache_file) {
                debug!("nixhub transient HTTP {status} for {name}, using stale cache");
                return Ok(stale);
            }
            return Err(BackendError::Index(format!(
                "nixhub returned HTTP {status} for `{name}`"
            )));
        }
        if status >= 400 {
            return Err(BackendError::Index(format!(
                "nixhub returned HTTP {status} for `{name}`"
            )));
        }

        let body = match response.into_body().read_to_vec() {
            Ok(bytes) => bytes,
            Err(err) => {
                if let Some(stale) = Self::read_stale_cache(&cache_file) {
                    debug!("nixhub read error for {name}, using stale cache");
                    return Ok(stale);
                }
                return Err(BackendError::Index(format!(
                    "failed reading nixhub response: {err}"
                )));
            }
        };

        let record: PackageRecord = match serde_json::from_slice(&body) {
            Ok(record) => record,
            Err(err) => {
                if let Some(stale) = Self::read_stale_cache(&cache_file) {
                    debug!("nixhub malformed response for {name}, using stale cache: {err}");
                    return Ok(stale);
                }
                return Err(BackendError::Index(format!(
                    "failed parsing nixhub JSON: {err}"
                )));
            }
        };
        Self::write_cache(&cache_file, &body);
        Ok(record)
    }

    fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError> {
        let url = format!("{}/search?q={}", self.base_url, url_encode(query));
        let response = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| BackendError::Index(format!("nixhub search failed: {e}")))?;

        let status = response.status().as_u16();
        if status >= 400 {
            return Err(BackendError::Index(format!(
                "nixhub search returned HTTP {status}"
            )));
        }

        let parsed: SearchResponse = response
            .into_body()
            .read_json()
            .map_err(|e| BackendError::Index(format!("failed parsing nixhub search JSON: {e}")))?;

        Ok(parsed
            .results
            .into_iter()
            .map(|hit| SearchResult {
                name: hit.name,
                summary: hit.summary,
            })
            .collect())
    }
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let hi = hex_digit(byte >> 4);
            let lo = hex_digit(byte & 0x0f);
            out.push('%');
            out.push(hi);
            out.push(lo);
        }
    }
    out
}

fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        10..=15 => char::from(b'A' + (nibble - 10)),
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::{PackageRecord, url_encode};

    #[test]
    fn encodes_query_strings_injectively() {
        assert_eq!(url_encode("ripgrep"), "ripgrep");
        assert_eq!(url_encode("c++ pkg"), "c%2B%2B%20pkg");
        assert_ne!(url_encode("foo+bar"), url_encode("foo_bar"));
    }

    #[test]
    fn parses_nixhub_v2_package_json_with_nulls() {
        let sample = r#"{
            "name": "ripgrep",
            "summary": null,
            "releases": [{
                "version": "15.2.0",
                "platforms": [{
                    "system": "x86_64-linux",
                    "attribute_path": "ripgrep",
                    "commit_hash": "55ba7f49ef2962b42cbd126522b7df5f95037679",
                    "outputs": [{"name": "out", "path": "/nix/store/abc-ripgrep-15.2.0", "default": true}]
                }]
            }]
        }"#;
        let parsed: PackageRecord = serde_json::from_str(sample).unwrap();
        assert_eq!(parsed.name, "ripgrep");
        assert_eq!(parsed.summary, "");
        assert_eq!(parsed.releases.len(), 1);
        assert_eq!(parsed.releases[0].platforms[0].outputs[0].name, "out");
    }
}
