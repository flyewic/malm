//! Global shared build-cache configuration (`[cache]` in `~/.config/malm/config.toml`)
//! and human-readable byte-size parsing/formatting.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned when parsing `[cache]` byte sizes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SizeError {
    /// Size string was empty.
    #[error("size cannot be empty")]
    Empty,
    /// Size string did not match `<number>[B|K|KB|KiB|M|MB|MiB|G|GB|GiB|T|TB|TiB]`.
    #[error("invalid size `{0}` (expected e.g. `500M`, `10G`, `1TiB`)")]
    Invalid(String),
    /// Size value overflowed `u64` bytes.
    #[error("size `{0}` is too large")]
    Overflow(String),
    /// A configured directory path was empty or whitespace-only.
    #[error("cache path `{0}` cannot be empty")]
    EmptyPath(&'static str),
}

/// Parses a human-friendly byte size string (base-1024 units).
///
/// Accepts `B`, `K`/`KB`/`KiB`, `M`/`MB`/`MiB`, `G`/`GB`/`GiB`, `T`/`TB`/`TiB` (case-insensitive).
///
/// # Errors
///
/// Returns [`SizeError`] if the string is empty, malformed, or overflows `u64` bytes.
pub fn parse_byte_size(input: &str) -> Result<u64, SizeError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(SizeError::Empty);
    }

    let digit_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return Err(SizeError::Invalid(input.to_owned()));
    }

    let (num_str, unit) = trimmed.split_at(digit_len);
    let value: u64 = num_str
        .parse()
        .map_err(|_parse_err| SizeError::Invalid(input.to_owned()))?;

    let multiplier: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return Err(SizeError::Invalid(input.to_owned())),
    };

    value
        .checked_mul(multiplier)
        .ok_or_else(|| SizeError::Overflow(input.to_owned()))
}

/// Formats a byte count using compact binary units (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;

    if bytes >= TIB {
        format_tenths(bytes, TIB, "TiB")
    } else if bytes >= GIB {
        format_tenths(bytes, GIB, "GiB")
    } else if bytes >= MIB {
        format_tenths(bytes, MIB, "MiB")
    } else if bytes >= KIB {
        format_tenths(bytes, KIB, "KiB")
    } else {
        format!("{bytes} B")
    }
}

fn format_tenths(bytes: u64, unit: u64, suffix: &str) -> String {
    let whole = bytes / unit;
    let rem = bytes % unit;
    let tenth = (u128::from(rem) * 10 + u128::from(unit) / 2) / u128::from(unit);
    if tenth == 10 {
        format!("{}.0 {suffix}", whole + 1)
    } else {
        format!("{whole}.{tenth} {suffix}")
    }
}

/// Strategy for sharing Cargo's `target/` directory across projects.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CargoTargetMode {
    /// Leave `CARGO_TARGET_DIR` unset (per-repo `target/`, default).
    #[default]
    Off,
    /// Point every project at a single shared `CARGO_TARGET_DIR`.
    Shared,
    /// Bucket `CARGO_TARGET_DIR` by the project's parent directory (useful for worktree folders).
    PerParent,
}

/// Raw `[cache.sccache]` table in `~/.config/malm/config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SccacheConfig {
    /// Export `RUSTC_WRAPPER=sccache` and `SCCACHE_*` variables.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Override `SCCACHE_DIR` (defaults to `<cache.root>/sccache`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Optional `SCCACHE_CACHE_SIZE` limit (e.g. `"10G"`, `"500M"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

impl SccacheConfig {
    /// Returns `true` if no fields are configured.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.dir.is_none() && self.size.is_none()
    }
}

/// Raw `[cache.cargo]` table in `~/.config/malm/config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CargoCacheConfig {
    /// Sharing strategy for `CARGO_TARGET_DIR`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_dir: Option<CargoTargetMode>,
    /// Override base directory for shared `CARGO_TARGET_DIR` (defaults to `<cache.root>/cargo-target`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Export `CARGO_HOME=<cache.root>/cargo` to relocate/centralize Cargo registry & git cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<bool>,
}

impl CargoCacheConfig {
    /// Returns `true` if no fields are configured.
    pub fn is_empty(&self) -> bool {
        self.target_dir.is_none() && self.dir.is_none() && self.home.is_none()
    }
}

/// Raw `[cache]` table in `~/.config/malm/config.toml` (global-only).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    /// Root directory for shared caches (defaults to `<cache_dir>/shared`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// `sccache` compiler cache configuration.
    #[serde(default, skip_serializing_if = "SccacheConfig::is_empty")]
    pub sccache: SccacheConfig,
    /// Cargo cache sharing configuration.
    #[serde(default, skip_serializing_if = "CargoCacheConfig::is_empty")]
    pub cargo: CargoCacheConfig,
    /// Share Go build and module caches (`GOCACHE`, `GOMODCACHE`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub go: Option<bool>,
    /// Share `uv` Python package cache (`UV_CACHE_DIR`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uv: Option<bool>,
    /// Share `pip` cache (`PIP_CACHE_DIR`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pip: Option<bool>,
    /// Share `npm` cache (`NPM_CONFIG_CACHE`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub npm: Option<bool>,
}

impl CacheConfig {
    /// Returns `true` if no `[cache]` fields are configured.
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
            && self.sccache.is_empty()
            && self.cargo.is_empty()
            && self.go.is_none()
            && self.uv.is_none()
            && self.pip.is_none()
            && self.npm.is_none()
    }
}

/// Validated, resolved `[cache]` configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "maps independent [cache] opt-in toggles from global config.toml"
)]
pub struct ResolvedCacheConfig {
    /// Optional custom root directory (unexpanded; expanded at runtime).
    pub root: Option<String>,
    /// Whether `sccache` env vars should be exported.
    pub sccache_enabled: bool,
    /// Optional `SCCACHE_DIR` override (unexpanded).
    pub sccache_dir: Option<String>,
    /// Optional validated `SCCACHE_CACHE_SIZE` string (e.g. `"10G"`).
    pub sccache_size: Option<String>,
    /// `CARGO_TARGET_DIR` sharing mode.
    pub cargo_target_dir: CargoTargetMode,
    /// Optional override for `CARGO_TARGET_DIR` base path (unexpanded).
    pub cargo_target_base: Option<String>,
    /// Whether to export `CARGO_HOME=<root>/cargo`.
    pub cargo_home: bool,
    /// Whether to export `GOCACHE` and `GOMODCACHE`.
    pub go: bool,
    /// Whether to export `UV_CACHE_DIR`.
    pub uv: bool,
    /// Whether to export `PIP_CACHE_DIR`.
    pub pip: bool,
    /// Whether to export `NPM_CONFIG_CACHE`.
    pub npm: bool,
}

impl ResolvedCacheConfig {
    /// Validates and resolves a raw [`CacheConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`SizeError`] if `[cache.sccache].size` is malformed.
    pub fn resolve(raw: &CacheConfig) -> Result<Self, SizeError> {
        let root = validate_non_empty_opt("cache.root", raw.root.as_deref())?;
        let sccache_dir = validate_non_empty_opt("cache.sccache.dir", raw.sccache.dir.as_deref())?;
        let cargo_target_base =
            validate_non_empty_opt("cache.cargo.dir", raw.cargo.dir.as_deref())?;
        let sccache_size = match raw.sccache.size.as_deref() {
            Some(s) => {
                let _bytes = parse_byte_size(s)?;
                Some(s.trim().to_owned())
            }
            None => None,
        };
        Ok(Self {
            root,
            sccache_enabled: raw.sccache.enabled.unwrap_or(false),
            sccache_dir,
            sccache_size,
            cargo_target_dir: raw.cargo.target_dir.unwrap_or(CargoTargetMode::Off),
            cargo_target_base,
            cargo_home: raw.cargo.home.unwrap_or(false),
            go: raw.go.unwrap_or(false),
            uv: raw.uv.unwrap_or(false),
            pip: raw.pip.unwrap_or(false),
            npm: raw.npm.unwrap_or(false),
        })
    }

    /// Returns `true` if any shared cache integration is active.
    pub fn is_enabled(&self) -> bool {
        self.sccache_enabled
            || self.cargo_target_dir != CargoTargetMode::Off
            || self.cargo_home
            || self.go
            || self.uv
            || self.pip
            || self.npm
    }

    /// Computes the environment variables to inject for this cache configuration.
    ///
    /// `root` and `cargo_target_base` / `sccache_dir` must already be resolved to absolute paths
    /// by the caller (since `malm-core` performs no I/O). `target_bucket` is appended to the Cargo
    /// target base when `cargo_target_dir == CargoTargetMode::PerParent`.
    pub fn build_env(
        &self,
        root: &str,
        sccache_dir: Option<&str>,
        cargo_target_dir: Option<&str>,
    ) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if self.sccache_enabled {
            env.insert("RUSTC_WRAPPER".to_owned(), "sccache".to_owned());
            let dir = sccache_dir.map_or_else(|| join_path(root, "sccache"), str::to_owned);
            env.insert("SCCACHE_DIR".to_owned(), dir);
            if let Some(size) = &self.sccache_size {
                env.insert("SCCACHE_CACHE_SIZE".to_owned(), size.clone());
            }
        }
        if self.cargo_target_dir != CargoTargetMode::Off {
            let dir =
                cargo_target_dir.map_or_else(|| join_path(root, "cargo-target"), str::to_owned);
            env.insert("CARGO_TARGET_DIR".to_owned(), dir);
        }
        if self.cargo_home {
            env.insert("CARGO_HOME".to_owned(), join_path(root, "cargo"));
        }
        if self.go {
            env.insert("GOCACHE".to_owned(), join_path(root, "go-build"));
            env.insert("GOMODCACHE".to_owned(), join_path(root, "go-mod"));
        }
        if self.uv {
            env.insert("UV_CACHE_DIR".to_owned(), join_path(root, "uv"));
        }
        if self.pip {
            env.insert("PIP_CACHE_DIR".to_owned(), join_path(root, "pip"));
        }
        if self.npm {
            env.insert("NPM_CONFIG_CACHE".to_owned(), join_path(root, "npm"));
        }
        env
    }
}

fn validate_non_empty_opt(
    field: &'static str,
    raw: Option<&str>,
) -> Result<Option<String>, SizeError> {
    match raw {
        Some(s) if s.trim().is_empty() => Err(SizeError::EmptyPath(field)),
        Some(s) => Ok(Some(s.trim().to_owned())),
        None => Ok(None),
    }
}

fn join_path(base: &str, leaf: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.is_empty() {
        format!("/{leaf}")
    } else {
        format!("{trimmed}/{leaf}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CacheConfig, CargoTargetMode, ResolvedCacheConfig, format_byte_size, parse_byte_size,
    };

    #[test]
    fn parses_and_formats_byte_sizes() {
        assert_eq!(parse_byte_size("0").unwrap(), 0);
        assert_eq!(parse_byte_size("512B").unwrap(), 512);
        assert_eq!(parse_byte_size("4k").unwrap(), 4 * 1024);
        assert_eq!(parse_byte_size("250MB").unwrap(), 250 * 1024 * 1024);
        assert_eq!(parse_byte_size("10G").unwrap(), 10 * 1024 * 1024 * 1024);
        assert_eq!(parse_byte_size("1TiB").unwrap(), 1024 * 1024 * 1024 * 1024);
        assert!(parse_byte_size("").is_err());
        assert!(parse_byte_size("10X").is_err());
        assert!(parse_byte_size("G").is_err());

        assert_eq!(format_byte_size(500), "500 B");
        assert_eq!(format_byte_size(2048), "2.0 KiB");
        assert_eq!(format_byte_size(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_byte_size(1536 * 1024 * 1024), "1.5 GiB");
    }

    #[test]
    fn resolves_cache_config_and_builds_env() {
        let raw: CacheConfig = toml::from_str(
            r#"
go = true
uv = true

[sccache]
enabled = true
size = "10G"

[cargo]
target_dir = "shared"
home = true
"#,
        )
        .unwrap();

        let resolved = ResolvedCacheConfig::resolve(&raw).unwrap();
        assert!(resolved.is_enabled());
        assert_eq!(resolved.cargo_target_dir, CargoTargetMode::Shared);

        let env = resolved.build_env("/cache/shared", None, None);
        assert_eq!(env["RUSTC_WRAPPER"], "sccache");
        assert_eq!(env["SCCACHE_DIR"], "/cache/shared/sccache");
        assert_eq!(env["SCCACHE_CACHE_SIZE"], "10G");
        assert_eq!(env["CARGO_TARGET_DIR"], "/cache/shared/cargo-target");
        assert_eq!(env["CARGO_HOME"], "/cache/shared/cargo");
        assert_eq!(env["GOCACHE"], "/cache/shared/go-build");
        assert_eq!(env["GOMODCACHE"], "/cache/shared/go-mod");
        assert_eq!(env["UV_CACHE_DIR"], "/cache/shared/uv");
        assert!(!env.contains_key("PIP_CACHE_DIR"));
        assert!(!env.contains_key("NPM_CONFIG_CACHE"));
    }

    #[test]
    fn rejects_invalid_sccache_size_and_empty_paths() {
        let raw: CacheConfig =
            toml::from_str("[sccache]\nenabled = true\nsize = \"huge\"\n").unwrap();
        assert!(ResolvedCacheConfig::resolve(&raw).is_err());

        let empty_root: CacheConfig = toml::from_str("root = \"  \"\n").unwrap();
        assert!(ResolvedCacheConfig::resolve(&empty_root).is_err());

        let per_parent: CacheConfig =
            toml::from_str("[cargo]\ntarget_dir = \"per_parent\"\n").unwrap();
        let resolved = ResolvedCacheConfig::resolve(&per_parent).unwrap();
        assert_eq!(resolved.cargo_target_dir, CargoTargetMode::PerParent);
        let env = resolved.build_env(
            "/cache/shared",
            None,
            Some("/cache/shared/cargo-target/work-12345678"),
        );
        assert_eq!(
            env["CARGO_TARGET_DIR"],
            "/cache/shared/cargo-target/work-12345678"
        );
    }

    #[test]
    fn handles_byte_size_overflow_whitespace_and_rounding_edges() {
        assert_eq!(parse_byte_size("  2 MiB ").unwrap(), 2 * 1024 * 1024);
        assert!(matches!(
            parse_byte_size("18446744073709551615K"),
            Err(super::SizeError::Overflow(_))
        ));
        assert!(matches!(
            parse_byte_size("99999999999999999999999999999B"),
            Err(super::SizeError::Invalid(_))
        ));
        assert!(matches!(
            parse_byte_size("   "),
            Err(super::SizeError::Empty)
        ));

        assert_eq!(format_byte_size(0), "0 B");
        assert_eq!(format_byte_size(1023), "1023 B");
        assert_eq!(format_byte_size(1024), "1.0 KiB");
        // 1024 * 1024 - 1 rounds to 1024.0 KiB without overflowing tenths into "1023.10".
        assert_eq!(format_byte_size(1024 * 1024 - 1), "1024.0 KiB");
        assert_ne!(format_byte_size(u64::MAX), "");
    }
}
