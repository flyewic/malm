//! Granular garbage-collection configuration (`[gc]` in global `config.toml`) and duration parsing.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cache::{SizeError, parse_byte_size};

/// Errors returned when parsing `[gc]` settings or CLI `--older-than` durations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DurationError {
    /// Duration string was empty.
    #[error("duration cannot be empty")]
    Empty,
    /// Duration string did not match `<number><s|m|h|d|w>`.
    #[error("invalid duration `{0}` (expected e.g. `30m`, `24h`, `7d`, `4w`)")]
    Invalid(String),
    /// Duration value overflowed `u64` seconds.
    #[error("duration `{0}` is too large")]
    Overflow(String),
}

/// Parses a human-friendly duration string (`30s`, `15m`, `24h`, `7d`, `4w`).
///
/// # Errors
///
/// Returns [`DurationError`] if the string is empty, malformed, or overflows `u64` seconds.
pub fn parse_duration(input: &str) -> Result<Duration, DurationError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(DurationError::Empty);
    }

    let digit_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 || digit_len == trimmed.len() {
        return Err(DurationError::Invalid(input.to_owned()));
    }

    let (num_str, unit) = trimmed.split_at(digit_len);
    let value: u64 = num_str
        .parse()
        .map_err(|_parse_err| DurationError::Invalid(input.to_owned()))?;

    let multiplier: u64 = match unit.trim() {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        "w" => 7 * 24 * 60 * 60,
        _ => return Err(DurationError::Invalid(input.to_owned())),
    };

    let secs = value
        .checked_mul(multiplier)
        .ok_or_else(|| DurationError::Overflow(input.to_owned()))?;
    Ok(Duration::from_secs(secs))
}

/// Raw `[gc]` table in `~/.config/malm/config.toml` (global-only).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GcConfig {
    /// Enable opportunistic automatic cleanup on cold-path commands (`default: false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Minimum interval between automatic cleanups (e.g. `"24h"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<String>,
    /// Remove envs whose project was deleted or whose `malm.toml`/`malm.lock` changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    /// Expire cached `malm shell` / `malm x` environments unused for longer than this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral_older_than: Option<String>,
    /// Expire unused project environments older than this duration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub older_than: Option<String>,
    /// Expire unused Nixhub index cache files older than this duration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_older_than: Option<String>,
    /// Also run `nix-collect-garbage` when GC roots are unpinned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_gc: Option<bool>,
    /// Sweep stale repo build artifact directories (e.g. `target/`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<bool>,
    /// Artifact directory names to sweep (defaults to `["target"]` when `artifacts = true`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_dirs: Vec<String>,
    /// Max idle age for artifact directories (falls back to `older_than`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_older_than: Option<String>,
    /// Extra workspace root directories to scan for repos with artifact directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scan_dirs: Vec<String>,
    /// Optional size cap for `<cache_dir>/shared` (excluding `sccache`); oldest entries pruned first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_max_size: Option<String>,
    /// If non-empty, only auto-clean project envs matching one of these path prefixes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_repos: Vec<String>,
    /// Never auto-clean project envs matching any of these path prefixes (wins over `include_repos`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore_repos: Vec<String>,
    /// Per-path retention overrides (most specific matching prefix wins).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<GcRule>,
}

impl GcConfig {
    /// Returns `true` if no `[gc]` fields are configured.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.interval.is_none()
            && self.stale.is_none()
            && self.ephemeral_older_than.is_none()
            && self.older_than.is_none()
            && self.index_older_than.is_none()
            && self.nix_gc.is_none()
            && self.artifacts.is_none()
            && self.artifact_dirs.is_empty()
            && self.artifact_older_than.is_none()
            && self.scan_dirs.is_empty()
            && self.shared_max_size.is_none()
            && self.include_repos.is_empty()
            && self.ignore_repos.is_empty()
            && self.rules.is_empty()
    }
}

/// A per-path override inside `[[gc.rules]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcRule {
    /// Directory prefix to match (supports leading `~`).
    pub path: String,
    /// Override `older_than` for environments under `path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub older_than: Option<String>,
    /// If `true`, never auto-clean environments under `path`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignore: bool,
}

/// Validated, resolved `[gc]` configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "maps independent [gc] policy toggles from global config.toml"
)]
pub struct ResolvedGcConfig {
    /// Whether automatic cleanup is enabled.
    pub enabled: bool,
    /// Minimum interval between auto-cleanups (defaults to 24h).
    pub interval: Duration,
    /// Whether to prune stale/broken environments.
    pub stale: bool,
    /// Optional max idle age for ephemeral (`shell`/`x`) environments.
    pub ephemeral_older_than: Option<Duration>,
    /// Optional max idle age for project environments.
    pub older_than: Option<Duration>,
    /// Optional max idle age for Nixhub index cache files.
    pub index_older_than: Option<Duration>,
    /// Whether to run `nix-collect-garbage` after unpinning roots.
    pub nix_gc: bool,
    /// Whether to sweep stale repo build artifact directories.
    pub artifacts: bool,
    /// Artifact directory names to sweep (empty defaults to `["target"]` at runtime).
    pub artifact_dirs: Vec<String>,
    /// Optional max idle age for artifact directories (falls back to `older_than`).
    pub artifact_older_than: Option<Duration>,
    /// Extra workspace directories to scan for repos with artifact directories.
    pub scan_dirs: Vec<String>,
    /// Optional byte-size cap for `<cache_dir>/shared` (excluding `sccache`).
    pub shared_max_size: Option<u64>,
    /// Restrict auto-clean to these repo prefixes when non-empty.
    pub include_repos: Vec<String>,
    /// Never auto-clean these repo prefixes.
    pub ignore_repos: Vec<String>,
    /// Per-path overrides.
    pub rules: Vec<ResolvedGcRule>,
}

/// Validated per-path cleanup rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGcRule {
    /// Directory prefix (unexpanded; expanded at runtime against `$HOME`).
    pub path: String,
    /// Optional retention duration override.
    pub older_than: Option<Duration>,
    /// Whether matching repos are protected from auto-cleanup.
    pub ignore: bool,
}

impl Default for ResolvedGcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_hours(24),
            stale: true,
            ephemeral_older_than: None,
            older_than: None,
            index_older_than: None,
            nix_gc: false,
            artifacts: false,
            artifact_dirs: Vec::new(),
            artifact_older_than: None,
            scan_dirs: Vec::new(),
            shared_max_size: None,
            include_repos: Vec::new(),
            ignore_repos: Vec::new(),
            rules: Vec::new(),
        }
    }
}

/// Errors returned when validating a raw [`GcConfig`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GcConfigError {
    /// Invalid duration string.
    #[error(transparent)]
    Duration(#[from] DurationError),
    /// Invalid byte-size string.
    #[error(transparent)]
    Size(#[from] SizeError),
    /// Entry in `artifact_dirs` was not a single normal directory name.
    #[error(
        "invalid [gc].artifact_dirs entry `{0}` (expected a single directory name like `target`)"
    )]
    InvalidArtifactDir(String),
    /// Entry in `scan_dirs` was empty or whitespace-only.
    #[error("[gc].scan_dirs cannot contain empty paths")]
    EmptyScanDir,
}

fn is_single_normal_name(name: &str) -> bool {
    use std::path::{Component, Path};
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

impl ResolvedGcConfig {
    /// Validates and resolves a raw [`GcConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`GcConfigError`] if any configured duration or byte-size string is malformed.
    pub fn resolve(raw: &GcConfig) -> Result<Self, GcConfigError> {
        let interval = match raw.interval.as_deref() {
            Some(s) => parse_duration(s)?,
            None => Duration::from_hours(24),
        };
        let ephemeral_older_than = raw
            .ephemeral_older_than
            .as_deref()
            .map(parse_duration)
            .transpose()?;
        let older_than = raw.older_than.as_deref().map(parse_duration).transpose()?;
        let index_older_than = raw
            .index_older_than
            .as_deref()
            .map(parse_duration)
            .transpose()?;
        let artifact_older_than = raw
            .artifact_older_than
            .as_deref()
            .map(parse_duration)
            .transpose()?;
        let shared_max_size = raw
            .shared_max_size
            .as_deref()
            .map(parse_byte_size)
            .transpose()?;

        for dir_name in &raw.artifact_dirs {
            if !is_single_normal_name(dir_name) {
                return Err(GcConfigError::InvalidArtifactDir(dir_name.clone()));
            }
        }
        for scan_dir in &raw.scan_dirs {
            if scan_dir.trim().is_empty() {
                return Err(GcConfigError::EmptyScanDir);
            }
        }

        let mut rules = Vec::with_capacity(raw.rules.len());
        for rule in &raw.rules {
            rules.push(ResolvedGcRule {
                path: rule.path.clone(),
                older_than: rule.older_than.as_deref().map(parse_duration).transpose()?,
                ignore: rule.ignore,
            });
        }

        Ok(Self {
            enabled: raw.enabled.unwrap_or(false),
            interval,
            stale: raw.stale.unwrap_or(true),
            ephemeral_older_than,
            older_than,
            index_older_than,
            nix_gc: raw.nix_gc.unwrap_or(false),
            artifacts: raw.artifacts.unwrap_or(false),
            artifact_dirs: raw.artifact_dirs.clone(),
            artifact_older_than,
            scan_dirs: raw.scan_dirs.clone(),
            shared_max_size,
            include_repos: raw.include_repos.clone(),
            ignore_repos: raw.ignore_repos.clone(),
            rules,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{GcConfig, ResolvedGcConfig, parse_duration};

    #[test]
    fn parses_human_durations() {
        assert_eq!(parse_duration("45s").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_mins(15));
        assert_eq!(parse_duration("24h").unwrap(), Duration::from_hours(24));
        assert_eq!(parse_duration("7d").unwrap(), Duration::from_hours(7 * 24));
        assert_eq!(parse_duration("2w").unwrap(), Duration::from_hours(14 * 24));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("10").is_err());
        assert!(parse_duration("10y").is_err());
    }

    #[test]
    fn resolves_gc_config_from_toml() {
        let raw: GcConfig = toml::from_str(
            r#"
enabled = true
interval = "12h"
stale = true
ephemeral_older_than = "7d"
older_than = "30d"
ignore_repos = ["~/Projects/malm"]

[[rules]]
path = "/tmp"
older_than = "1d"
"#,
        )
        .unwrap();

        let resolved = ResolvedGcConfig::resolve(&raw).unwrap();
        assert!(resolved.enabled);
        assert_eq!(resolved.interval, Duration::from_hours(12));
        assert_eq!(
            resolved.ephemeral_older_than,
            Some(Duration::from_hours(7 * 24))
        );
        assert_eq!(resolved.older_than, Some(Duration::from_hours(30 * 24)));
        assert_eq!(resolved.ignore_repos, vec!["~/Projects/malm"]);
        assert_eq!(resolved.rules.len(), 1);
        assert_eq!(resolved.rules[0].older_than, Some(Duration::from_hours(24)));
    }
}
