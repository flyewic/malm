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
    /// Optional prerelease tag (e.g. `rc1`, `alpha.1`); sorts below the plain version.
    pub prerelease: Option<String>,
    /// Optional patch-level suffix (e.g. `p2`, `a` in `3.5a`, `31` in `7.1.2-31`); sorts above the
    /// plain version.
    pub patch: Option<String>,
    /// Original unparsed version string.
    pub raw: String,
}

impl ParsedVersion {
    /// Parses a version string such as `20.11.1`, `3.12.0-rc1`, `9.9p2`, or `1.0.0+git2024`.
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
        // `+build` metadata is neither a prerelease nor a patch level.
        let mut rest = trimmed.split_once('+').map_or(trimmed, |(head, _)| head);

        let mut numbers = Vec::new();
        loop {
            let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
            let Some((digits, tail)) = rest.split_at_checked(digit_len) else {
                break;
            };
            let Ok(num) = digits.parse::<u64>() else {
                break;
            };
            numbers.push(num);
            rest = tail;
            match tail.strip_prefix('.') {
                Some(next) if next.starts_with(|c: char| c.is_ascii_digit()) => rest = next,
                _ => break,
            }
        }

        let (prerelease, patch) = match classify_suffix(rest) {
            SuffixKind::None => (None, None),
            SuffixKind::Prerelease => (Some(rest.to_owned()), None),
            SuffixKind::Patch => (None, Some(rest.to_owned())),
        };

        Self {
            numbers,
            prerelease,
            patch,
            raw: raw.to_owned(),
        }
    }

    /// Returns `true` if this version carries a prerelease tag.
    pub fn is_prerelease(&self) -> bool {
        self.prerelease.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuffixKind {
    None,
    Prerelease,
    Patch,
}

/// Decides whether the text after the numeric components marks a prerelease or a patch level.
fn classify_suffix(suffix: &str) -> SuffixKind {
    let tokens: Vec<&str> = tokenize_alnum(suffix).collect();
    if tokens.is_empty() {
        return SuffixKind::None;
    }

    let mut kind = SuffixKind::Patch;
    for (idx, token) in tokens.iter().enumerate() {
        if token.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let numbered = tokens
            .get(idx + 1)
            .is_some_and(|next| next.starts_with(|c: char| c.is_ascii_digit()));
        match token.to_ascii_lowercase().as_str() {
            "p" | "pl" | "patch" | "post" | "r" | "rev" | "sp" => {}
            "final" | "ga" | "lts" | "release" | "stable" => {
                if tokens.len() == 1 {
                    kind = SuffixKind::None;
                }
            }
            // A bare letter is a patch release (`3.5a`, `1.1.1w`), a numbered one is not (`1.2a1`).
            letter if letter.len() == 1 && !numbered => {}
            _ => return SuffixKind::Prerelease,
        }
    }
    kind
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

        // Prereleases sort below the plain version, patch levels above it.
        let pre_ord = match (self.prerelease.as_deref(), other.prerelease.as_deref()) {
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => cmp_natural(a, b),
            (None, None) => Ordering::Equal,
        };

        pre_ord
            .then_with(|| match (self.patch.as_deref(), other.patch.as_deref()) {
                (None, Some(_)) => Ordering::Less,
                (Some(_), None) => Ordering::Greater,
                (Some(a), Some(b)) => cmp_natural(a, b),
                (None, None) => Ordering::Equal,
            })
            .then_with(|| cmp_natural(&self.raw, &other.raw))
            .then_with(|| self.raw.cmp(&other.raw))
    }
}

impl PartialOrd for ParsedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn cmp_natural(a: &str, b: &str) -> Ordering {
    let mut a_tokens = tokenize_alnum(a);
    let mut b_tokens = tokenize_alnum(b);
    loop {
        match (a_tokens.next(), b_tokens.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(lhs), Some(rhs)) => {
                let lhs_numeric = lhs.bytes().all(|byte| byte.is_ascii_digit());
                let rhs_numeric = rhs.bytes().all(|byte| byte.is_ascii_digit());
                let ord = match (lhs_numeric, rhs_numeric) {
                    (true, true) => cmp_numeric_ident(lhs, rhs),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => lhs.cmp(rhs),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn cmp_numeric_ident(lhs: &str, rhs: &str) -> Ordering {
    let lhs = lhs.trim_start_matches('0');
    let rhs = rhs.trim_start_matches('0');
    lhs.len().cmp(&rhs.len()).then_with(|| lhs.cmp(rhs))
}

fn tokenize_alnum(s: &str) -> impl Iterator<Item = &str> {
    let bytes = s.as_bytes();
    let mut idx = 0;
    std::iter::from_fn(move || {
        while idx < bytes.len() && bytes.get(idx).is_some_and(|b| !b.is_ascii_alphanumeric()) {
            idx += 1;
        }
        if idx >= bytes.len() {
            return None;
        }
        let start = idx;
        let is_digit = bytes.get(start).is_some_and(u8::is_ascii_digit);
        while idx < bytes.len()
            && bytes
                .get(idx)
                .is_some_and(|b| b.is_ascii_alphanumeric() && b.is_ascii_digit() == is_digit)
        {
            idx += 1;
        }
        s.get(start..idx)
    })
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
            .filter_map(|cand| {
                let raw = cand.as_str();
                match self {
                    Self::Exact { version } => {
                        let matched = raw == version
                            || raw.strip_prefix('v') == Some(version.as_str())
                            || version.strip_prefix('v') == Some(raw);
                        matched.then(|| (raw, ParsedVersion::parse(raw)))
                    }
                    Self::Latest => Some((raw, ParsedVersion::parse(raw))),
                    Self::Major { major } => {
                        let parsed = ParsedVersion::parse(raw);
                        (parsed.numbers.first().copied() == Some(*major)).then_some((raw, parsed))
                    }
                    Self::Minor { major, minor } => {
                        let parsed = ParsedVersion::parse(raw);
                        (parsed.numbers.first().copied() == Some(*major)
                            && parsed.numbers.get(1).copied() == Some(*minor))
                        .then_some((raw, parsed))
                    }
                }
            })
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
        // Split `@` before `:` so epoch versions like `foo@1:2.0` work.
        let (pkg_part, version) = match trimmed.split_once('@') {
            Some((left, v)) => (left.trim(), VersionReq::parse(v)?),
            None => (trimmed, VersionReq::Latest),
        };

        let (backend, name) = match pkg_part.split_once(':') {
            Some((b, n)) => {
                let b = b.trim();
                if b.is_empty() {
                    return Err(VersionError::BlankBackendPrefix(input.to_owned()));
                }
                (Some(b.to_owned()), n.trim())
            }
            None => (None, pkg_part),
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
    fn handles_build_metadata_and_prerelease_ordering() {
        let candidates = vec![
            "0.9.0".to_owned(),
            "1.0.0+git2024".to_owned(),
            "1.0.0-rc2".to_owned(),
            "1.0.0-rc10".to_owned(),
            "1.2.3rc1".to_owned(),
        ];
        assert_eq!(
            VersionReq::Latest.select_best(&candidates),
            Some("1.0.0+git2024")
        );
        assert!(ParsedVersion::parse("1.0.0-rc10") > ParsedVersion::parse("1.0.0-rc2"));
        assert!(ParsedVersion::parse("1.2.3rc1").is_prerelease());
    }

    #[test]
    fn compares_long_numeric_prerelease_tokens_without_overflow() {
        let a = ParsedVersion::parse("1.0.0-9");
        let b = ParsedVersion::parse("1.0.0-100000000000000000000");
        let c = ParsedVersion::parse("1.0.0-10");
        assert!(a < c);
        assert!(c < b);
        assert!(a < b);
    }

    #[test]
    fn parses_package_specs_including_epoch_versions() {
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

        let epoch = PackageSpec::parse("foo@1:2.0").unwrap();
        assert_eq!(epoch.backend, None);
        assert_eq!(epoch.name, "foo");
        assert_eq!(
            epoch.version,
            VersionReq::Exact {
                version: "1:2.0".to_owned()
            }
        );

        assert!(PackageSpec::parse("nix: @15").is_err());
    }

    #[test]
    fn patch_suffixes_are_newer_than_the_plain_release() {
        let best = |req: &str, versions: &[&str]| {
            let candidates: Vec<String> = versions.iter().map(|v| (*v).to_owned()).collect();
            VersionReq::parse(req)
                .unwrap()
                .select_best(&candidates)
                .map(ToOwned::to_owned)
        };
        assert_eq!(
            best("latest", &["1.9.17", "1.9.17p2", "1.9.17p1"]).as_deref(),
            Some("1.9.17p2")
        );
        assert_eq!(
            best("3.5", &["3.5", "3.5a", "3.4"]).as_deref(),
            Some("3.5a")
        );
        assert_eq!(
            best("7.1", &["7.1.0.43", "7.1.2-9", "7.1.2-31"]).as_deref(),
            Some("7.1.2-31")
        );
        assert_eq!(best("9.9", &["9.8p1", "9.9p2"]).as_deref(), Some("9.9p2"));
        assert_eq!(
            best("latest", &["3.14.4", "3.15.0rc2", "3.15.0a1"]).as_deref(),
            Some("3.14.4")
        );
        assert_eq!(
            best("latest", &["1.0", "1.1-unstable-2024-01-01"]).as_deref(),
            Some("1.0")
        );
        assert_eq!(
            best("21", &["21.0.9+8", "21.0.9+10"]).as_deref(),
            Some("21.0.9+10")
        );
    }

    fn arb_version_str() -> impl Strategy<Value = String> {
        let prefix = prop_oneof![Just(""), Just("v")];
        let nums = prop::collection::vec(0_u64..20, 1..=4).prop_map(|ns| {
            ns.into_iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(".")
        });
        let suffix = prop_oneof![
            Just(String::new()),
            Just("-rc1".to_owned()),
            Just("-rc2".to_owned()),
            Just("-rc10".to_owned()),
            Just("-alpha.1".to_owned()),
            Just("-beta".to_owned()),
            Just("p1".to_owned()),
            Just("p2".to_owned()),
            Just("a".to_owned()),
            Just("b".to_owned()),
            Just("-final".to_owned()),
            Just("+build1".to_owned()),
            Just("+build10".to_owned()),
            "[a-z0-9._+-]{0,12}",
        ];
        (prefix, nums, suffix).prop_map(|(p, n, s)| format!("{p}{n}{s}"))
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

        #[test]
        fn parsed_version_is_a_total_order(
            sa in arb_version_str(),
            sb in arb_version_str(),
            sc in arb_version_str(),
        ) {
            let a = ParsedVersion::parse(&sa);
            let b = ParsedVersion::parse(&sb);
            let c = ParsedVersion::parse(&sc);

            // Reflexivity
            prop_assert_eq!(a.cmp(&a), std::cmp::Ordering::Equal);
            // Antisymmetry
            prop_assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
            // Eq / Ord consistency
            if a == b {
                prop_assert_eq!(a.cmp(&b), std::cmp::Ordering::Equal);
            }
            // Transitivity
            if a <= b && b <= c {
                prop_assert!(a <= c);
            }
            if b <= a && a <= c {
                prop_assert!(b <= c);
            }
            if a <= c && c <= b {
                prop_assert!(a <= b);
            }
        }

        #[test]
        fn select_best_always_matches_req_and_prefers_stable(
            candidates in prop::collection::vec(arb_version_str(), 1..=12),
            major in 0_u64..10,
            minor in 0_u64..10,
        ) {
            for req in [
                VersionReq::Latest,
                VersionReq::Major { major },
                VersionReq::Minor { major, minor },
            ] {
                let any_matching = candidates.iter().any(|c| req.matches(c));
                let picked = req.select_best(&candidates);
                prop_assert_eq!(picked.is_some(), any_matching);

                if let Some(best) = picked {
                    prop_assert!(req.matches(best));
                    let has_stable = candidates
                        .iter()
                        .any(|c| req.matches(c) && !ParsedVersion::parse(c).is_prerelease());
                    if has_stable {
                        prop_assert!(!ParsedVersion::parse(best).is_prerelease());
                    }
                }
            }
        }

        #[test]
        fn package_spec_parse_never_panics_and_roundtrips_valid(
            raw in "\\PC{0,48}",
            backend in proptest::option::of("[a-z][a-z0-9_-]{0,8}"),
            name in "[a-z][a-z0-9_-]{0,12}",
            ver in prop_oneof![
                Just("latest".to_owned()),
                (0_u64..50).prop_map(|m| m.to_string()),
                (0_u64..50, 0_u64..50).prop_map(|(m, n)| format!("{m}.{n}")),
                (0_u64..50, 0_u64..50, 0_u64..50).prop_map(|(m, n, p)| format!("{m}.{n}.{p}")),
            ],
        ) {
            drop(PackageSpec::parse(&raw));

            let spec_str = match &backend {
                Some(b) => format!("{b}:{name}@{ver}"),
                None => format!("{name}@{ver}"),
            };
            let parsed = PackageSpec::parse(&spec_str).unwrap();
            prop_assert_eq!(parsed.backend, backend);
            prop_assert_eq!(parsed.name, name);
            prop_assert_eq!(parsed.version.to_string(), ver);
        }
    }
}
