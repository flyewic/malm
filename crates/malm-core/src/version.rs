//! Version parsing, prefix requirements, and CLI package specs.

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned when parsing version requirements or package specs.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VersionError {
    /// The version string was empty or whitespace-only.
    #[error("version requirement cannot be empty")]
    EmptyVersion,
    /// The package name was empty or invalid.
    #[error("invalid package spec `{0}`: package name cannot be empty")]
    MissingPackageName(String),
    /// The backend prefix was empty (e.g. `:ripgrep`).
    #[error("invalid package spec `{0}`: backend prefix cannot be empty")]
    BlankBackendPrefix(String),
}

/// A parsed version used for ordering candidate releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVersion {
    /// Leading numeric components split on `.`.
    pub numbers: Vec<u64>,
    /// Optional prerelease / suffix (e.g. `rc1`, `alpha.1`).
    pub suffix: Option<String>,
    /// Original unparsed version string.
    pub raw: String,
}

impl ParsedVersion {
    /// Parses a version string such as `20.11.1`, `3.12.0-rc1`, or `1.0`.
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let (core, suffix) = match trimmed.split_once(['-', '+']) {
            Some((head, tail)) if !tail.is_empty() => (head, Some(tail.to_owned())),
            _ => (trimmed, None),
        };

        let mut numbers = Vec::new();
        for part in core.split('.') {
            if let Ok(num) = part.parse::<u64>() {
                numbers.push(num);
            } else {
                break;
            }
        }

        Self {
            numbers,
            suffix,
            raw: raw.to_owned(),
        }
    }

    /// Returns `true` if this version carries a prerelease/suffix tag.
    pub fn is_prerelease(&self) -> bool {
        self.suffix.is_some()
    }
}

impl Ord for ParsedVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        let max_len = self.numbers.len().max(other.numbers.len());
        for idx in 0..max_len {
            let lhs = self.numbers.get(idx).copied().unwrap_or(0);
            let rhs = other.numbers.get(idx).copied().unwrap_or(0);
            match lhs.cmp(&rhs) {
                Ordering::Equal => {}
                ord @ (Ordering::Less | Ordering::Greater) => return ord,
            }
        }

        // Stable releases sort higher than prereleases for the same numeric version.
        match (self.suffix.as_deref(), other.suffix.as_deref()) {
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
            (None, None) => self.raw.cmp(&other.raw),
        }
    }
}

impl PartialOrd for ParsedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A user-specified version requirement in `malm.toml` or CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VersionReq {
    /// Latest available release.
    Latest,
    /// Latest release matching `major.*.*`.
    Major {
        /// Major version number.
        major: u64,
    },
    /// Latest release matching `major.minor.*`.
    Minor {
        /// Major version number.
        major: u64,
        /// Minor version number.
        minor: u64,
    },
    /// Exact version string match.
    Exact {
        /// Exact version string.
        version: String,
    },
}

impl VersionReq {
    /// Parses a version requirement string (`latest`, `20`, `20.11`, or `20.11.1`).
    ///
    /// # Errors
    ///
    /// Returns [`VersionError::EmptyVersion`] if `input` is empty.
    pub fn parse(input: &str) -> Result<Self, VersionError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(VersionError::EmptyVersion);
        }
        if trimmed.eq_ignore_ascii_case("latest") || trimmed == "*" {
            return Ok(Self::Latest);
        }

        let normalized = trimmed.strip_prefix('v').unwrap_or(trimmed);
        let parts: Vec<&str> = normalized.split('.').collect();
        match parts.as_slice() {
            [major_s] => {
                if let Ok(major) = major_s.parse::<u64>() {
                    return Ok(Self::Major { major });
                }
            }
            [major_s, minor_s] => {
                if let (Ok(major), Ok(minor)) = (major_s.parse::<u64>(), minor_s.parse::<u64>()) {
                    return Ok(Self::Minor { major, minor });
                }
            }
            _ => {}
        }

        Ok(Self::Exact {
            version: trimmed.to_owned(),
        })
    }

    /// Returns `true` if `candidate` satisfies this version requirement.
    pub fn matches(&self, candidate: &str) -> bool {
        match self {
            Self::Latest => true,
            Self::Major { major } => {
                let parsed = ParsedVersion::parse(candidate);
                parsed.numbers.first().copied() == Some(*major)
            }
            Self::Minor { major, minor } => {
                let parsed = ParsedVersion::parse(candidate);
                parsed.numbers.first().copied() == Some(*major)
                    && parsed.numbers.get(1).copied() == Some(*minor)
            }
            Self::Exact { version } => {
                candidate == version
                    || candidate.strip_prefix('v') == Some(version.as_str())
                    || version.strip_prefix('v') == Some(candidate)
            }
        }
    }

    /// Picks the highest-version candidate matching this requirement.
    ///
    /// Prefers stable releases over prereleases when matching `Latest`, `Major`, or `Minor`.
    pub fn select_best<'a>(&self, candidates: &'a [String]) -> Option<&'a str> {
        let mut matching: Vec<(&'a str, ParsedVersion)> = candidates
            .iter()
            .filter(|cand| self.matches(cand))
            .map(|cand| (cand.as_str(), ParsedVersion::parse(cand)))
            .collect();

        if matching.is_empty() {
            return None;
        }

        let has_stable = matching.iter().any(|(_, pv)| !pv.is_prerelease());
        if has_stable && !matches!(self, Self::Exact { .. }) {
            matching.retain(|(_, pv)| !pv.is_prerelease());
        }

        matching
            .into_iter()
            .max_by(|(_, a), (_, b)| a.cmp(b))
            .map(|(raw, _)| raw)
    }
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Latest => f.write_str("latest"),
            Self::Major { major } => write!(f, "{major}"),
            Self::Minor { major, minor } => write!(f, "{major}.{minor}"),
            Self::Exact { version } => f.write_str(version),
        }
    }
}

/// A parsed CLI package specification such as `ripgrep@15.2` or `nix:openssl@3.6`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSpec {
    /// Optional explicit backend name (e.g. `nix`).
    pub backend: Option<String>,
    /// Package name.
    pub name: String,
    /// Requested version (defaults to `latest` when `@version` is omitted).
    pub version: VersionReq,
}

impl PackageSpec {
    /// Parses `[backend:]name[@version]`.
    ///
    /// # Errors
    ///
    /// Returns [`VersionError`] if the package name, backend prefix, or version is empty.
    pub fn parse(input: &str) -> Result<Self, VersionError> {
        let trimmed = input.trim();
        let (backend, rest) = match trimmed.split_once(':') {
            Some((b, r)) => {
                if b.is_empty() {
                    return Err(VersionError::BlankBackendPrefix(input.to_owned()));
                }
                (Some(b.to_owned()), r)
            }
            None => (None, trimmed),
        };

        let (name, version) = match rest.split_once('@') {
            Some((n, v)) => (n, VersionReq::parse(v)?),
            None => (rest, VersionReq::Latest),
        };

        if name.is_empty() {
            return Err(VersionError::MissingPackageName(input.to_owned()));
        }

        Ok(Self {
            backend,
            name: name.to_owned(),
            version,
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{PackageSpec, ParsedVersion, VersionReq};

    #[test]
    fn parses_version_reqs() {
        assert_eq!(VersionReq::parse("latest").unwrap(), VersionReq::Latest);
        assert_eq!(
            VersionReq::parse("20").unwrap(),
            VersionReq::Major { major: 20 }
        );
        assert_eq!(
            VersionReq::parse("20.11").unwrap(),
            VersionReq::Minor {
                major: 20,
                minor: 11
            }
        );
        assert_eq!(
            VersionReq::parse("20.11.1").unwrap(),
            VersionReq::Exact {
                version: "20.11.1".to_owned()
            }
        );
    }

    #[test]
    fn selects_latest_patch_for_minor_and_major() {
        let candidates = vec![
            "20.10.9".to_owned(),
            "20.11.0".to_owned(),
            "20.11.4".to_owned(),
            "20.11.12".to_owned(),
            "20.11.13-rc1".to_owned(),
            "22.1.0".to_owned(),
        ];

        assert_eq!(
            VersionReq::parse("20.11").unwrap().select_best(&candidates),
            Some("20.11.12")
        );
        assert_eq!(
            VersionReq::parse("20").unwrap().select_best(&candidates),
            Some("20.11.12")
        );
        assert_eq!(
            VersionReq::parse("20.11.4")
                .unwrap()
                .select_best(&candidates),
            Some("20.11.4")
        );
        assert_eq!(
            VersionReq::parse("latest")
                .unwrap()
                .select_best(&candidates),
            Some("22.1.0")
        );
    }

    #[test]
    fn parses_package_specs() {
        let spec = PackageSpec::parse("nix:ripgrep@15.2").unwrap();
        assert_eq!(spec.backend.as_deref(), Some("nix"));
        assert_eq!(spec.name, "ripgrep");
        assert_eq!(
            spec.version,
            VersionReq::Minor {
                major: 15,
                minor: 2
            }
        );

        let bare = PackageSpec::parse("fd").unwrap();
        assert_eq!(bare.backend, None);
        assert_eq!(bare.name, "fd");
        assert_eq!(bare.version, VersionReq::Latest);
    }

    proptest! {
        #[test]
        fn parsed_version_ordering_is_transitive(
            a1 in 0_u64..100, a2 in 0_u64..100, a3 in 0_u64..100,
            b1 in 0_u64..100, b2 in 0_u64..100, b3 in 0_u64..100,
        ) {
            let va = ParsedVersion::parse(&format!("{a1}.{a2}.{a3}"));
            let vb = ParsedVersion::parse(&format!("{b1}.{b2}.{b3}"));
            prop_assert_eq!(va.cmp(&vb), (a1, a2, a3).cmp(&(b1, b2, b3)));
        }
    }
}
