//! Nix-specific lockfile metadata (`NixLockedRef` and `NixPlatformRef`).

use std::collections::BTreeMap;

use malm_backend::BackendError;
use malm_core::lockfile::{LockedPackage, PackageKind};

use super::validate::{validate_commit, validate_flake_url, validate_nixpkgs_flake_url};

/// Per-platform Nixpkgs commit (or explicit flake URL), attribute path, and precomputed store paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixPlatformRef {
    /// Pinned 40-char nixpkgs commit SHA (empty when `flake_url` is set instead).
    pub commit: String,
    /// Optional explicit flake URL (e.g. `path:/nix/store/...-source`, `github:oxalica/rust-overlay/...`).
    pub flake_url: Option<String>,
    /// Nixpkgs or flake attribute path (e.g. `ripgrep`, `dev-rust`).
    pub attr: String,
    /// Flake output namespace (`"packages"` or `"legacyPackages"`; defaults to `"legacyPackages"`).
    pub attr_root: Option<String>,
    /// Precomputed `/nix/store/...` output paths.
    pub store_paths: Vec<String>,
    /// Selected Nix output names (e.g. `bin`, `out`, `dev`), aligned with `store_paths`.
    pub outputs: Vec<String>,
}

/// Parsed Nix-specific fields stored inside [`LockedPackage::backend_data`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixLockedRef {
    /// Package name.
    pub name: String,
    /// Tool vs library.
    pub kind: PackageKind,
    /// Fallback commit hash (host platform when locked; empty if `flake_url` is used).
    pub commit: String,
    /// Optional explicit flake URL when `commit` is empty.
    pub flake_url: Option<String>,
    /// Fallback attribute path (host platform when locked).
    pub attr: String,
    /// Optional flake output namespace (`"packages"` or `"legacyPackages"`).
    pub attr_root: Option<String>,
    /// True when this entry came from an explicit `{ flake = "..." }` spec in `malm.toml`.
    pub explicit_flake: bool,
    /// Per-platform Nixpkgs references keyed by system tuple (e.g. `x86_64-linux`).
    pub platforms: BTreeMap<String, NixPlatformRef>,
}

impl NixLockedRef {
    /// Returns `true` if this lock entry has metadata for `system`.
    pub fn has_platform(&self, system: &str) -> bool {
        self.platforms.is_empty() || self.platforms.contains_key(system)
    }

    /// Returns `(flake_url, attr)` for `system`, falling back to legacy top-level fields only
    /// when the lock entry predates per-platform metadata.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if the entry has per-platform metadata but none for
    /// `system`, or if the commit/flake URL is malformed.
    pub fn flake_source_and_attr_for(&self, system: &str) -> Result<(String, &str), BackendError> {
        let (commit, flake_url, attr) = if let Some(plat) = self.platforms.get(system) {
            (
                plat.commit.as_str(),
                plat.flake_url.as_deref(),
                plat.attr.as_str(),
            )
        } else if self.platforms.is_empty() {
            (
                self.commit.as_str(),
                self.flake_url.as_deref(),
                self.attr.as_str(),
            )
        } else {
            return Err(BackendError::Realize(format!(
                "locked package `{}` has no metadata for system `{system}`",
                self.name
            )));
        };
        let source = if let Some(url) = flake_url {
            validate_flake_url(url)?;
            url.to_owned()
        } else {
            validate_commit(commit)?;
            format!("github:NixOS/nixpkgs/{commit}")
        };
        Ok((source, attr))
    }

    /// Returns `(commit, attr)` for `system` (for compatibility and validation).
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if the entry has per-platform metadata but none for
    /// `system`.
    pub fn commit_and_attr_for(&self, system: &str) -> Result<(&str, &str), BackendError> {
        if let Some(plat) = self.platforms.get(system) {
            Ok((&plat.commit, &plat.attr))
        } else if self.platforms.is_empty() {
            Ok((&self.commit, &self.attr))
        } else {
            Err(BackendError::Realize(format!(
                "locked package `{}` has no metadata for system `{system}`",
                self.name
            )))
        }
    }

    /// Returns the flake output namespace (`"packages"` or `"legacyPackages"`) for `system`.
    pub fn attr_root_for(&self, system: &str) -> &str {
        self.platforms
            .get(system)
            .and_then(|plat| plat.attr_root.as_deref())
            .or(self.attr_root.as_deref())
            .unwrap_or("legacyPackages")
    }

    /// Returns selected output names for `system`, or an empty slice for legacy locks.
    pub fn outputs_for(&self, system: &str) -> &[String] {
        self.platforms
            .get(system)
            .map_or(&[], |plat| plat.outputs.as_slice())
    }

    /// Returns precomputed store paths for `system`, if any.
    pub fn store_paths_for(&self, system: &str) -> Option<&[String]> {
        self.platforms
            .get(system)
            .filter(|p| !p.store_paths.is_empty())
            .map(|p| p.store_paths.as_slice())
    }

    /// Extracts a [`NixLockedRef`] from a [`LockedPackage`].
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Realize`] if required fields (`commit`, `attr`) are missing or invalid.
    #[expect(
        clippy::too_many_lines,
        reason = "parses per-platform lock metadata plus legacy fallback"
    )]
    pub fn from_locked(pkg: &LockedPackage) -> Result<Self, BackendError> {
        let explicit_flake = pkg
            .backend_data
            .get("explicit_flake")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);

        let flake_url = pkg
            .backend_data
            .get("flake_url")
            .and_then(toml::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref url) = flake_url {
            validate_flake_url(url)?;
            if !explicit_flake {
                validate_nixpkgs_flake_url(url)?;
            }
        }

        let commit = pkg
            .backend_data
            .get("commit")
            .and_then(toml::Value::as_str)
            .unwrap_or("")
            .to_owned();
        if commit.is_empty() {
            if flake_url.is_none() {
                return Err(BackendError::Realize(format!(
                    "locked package `{}` is missing `backend_data.commit` (or `flake_url`)",
                    pkg.name
                )));
            }
        } else {
            validate_commit(&commit)?;
        }

        let attr = pkg
            .backend_data
            .get("attr")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                BackendError::Realize(format!(
                    "locked package `{}` is missing `backend_data.attr`",
                    pkg.name
                ))
            })?
            .to_owned();

        let attr_root = parse_attr_root(pkg.backend_data.get("attr_root"), &pkg.name)?;

        let mut platforms = BTreeMap::new();

        // New per-platform table (`backend_data.platforms.<system> = { commit, flake_url, attr, attr_root, store_paths }`).
        if let Some(table) = pkg
            .backend_data
            .get("platforms")
            .and_then(toml::Value::as_table)
        {
            for (sys, val) in table {
                if let Some(pt) = val.as_table() {
                    let raw_p_flake = pt
                        .get("flake_url")
                        .and_then(toml::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let raw_p_commit = pt
                        .get("commit")
                        .and_then(toml::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let (p_commit, p_flake_url) = match (raw_p_commit, raw_p_flake) {
                        (Some(c), f) => (c, f),
                        (None, Some(f)) => (String::new(), Some(f)),
                        (None, None) => (commit.clone(), flake_url.clone()),
                    };
                    if let Some(ref url) = p_flake_url {
                        validate_flake_url(url)?;
                        if !explicit_flake {
                            validate_nixpkgs_flake_url(url)?;
                        }
                    }
                    if p_commit.is_empty() {
                        if p_flake_url.is_none() {
                            return Err(BackendError::Realize(format!(
                                "locked package `{}` platform `{sys}` is missing `commit` (or `flake_url`)",
                                pkg.name
                            )));
                        }
                    } else {
                        validate_commit(&p_commit)?;
                    }
                    let p_attr = pt
                        .get("attr")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(&attr)
                        .to_owned();
                    let p_attr_root = parse_attr_root(pt.get("attr_root"), &pkg.name)?
                        .or_else(|| attr_root.clone());
                    let p_paths: Vec<String> = pt
                        .get("store_paths")
                        .and_then(toml::Value::as_array)
                        .map_or_default(|arr| {
                            arr.iter()
                                .filter_map(toml::Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect()
                        });
                    let p_outputs: Vec<String> = pt
                        .get("outputs")
                        .and_then(toml::Value::as_array)
                        .map_or_default(|arr| {
                            arr.iter()
                                .filter_map(toml::Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect()
                        });
                    platforms.insert(
                        sys.clone(),
                        NixPlatformRef {
                            commit: p_commit,
                            flake_url: p_flake_url,
                            attr: p_attr,
                            attr_root: p_attr_root,
                            store_paths: p_paths,
                            outputs: p_outputs,
                        },
                    );
                }
            }
        }

        // Backward compatibility with v0 `backend_data.store_paths.<system>`.
        if platforms.is_empty()
            && let Some(table) = pkg
                .backend_data
                .get("store_paths")
                .and_then(toml::Value::as_table)
        {
            for (sys, val) in table {
                if let Some(arr) = val.as_array() {
                    let paths: Vec<String> = arr
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    if !paths.is_empty() {
                        platforms.insert(
                            sys.clone(),
                            NixPlatformRef {
                                commit: commit.clone(),
                                flake_url: flake_url.clone(),
                                attr: attr.clone(),
                                attr_root: attr_root.clone(),
                                store_paths: paths,
                                outputs: Vec::new(),
                            },
                        );
                    }
                }
            }
        }

        Ok(Self {
            name: pkg.name.clone(),
            kind: pkg.kind,
            commit,
            flake_url,
            attr,
            attr_root,
            explicit_flake,
            platforms,
        })
    }

    /// Serializes Nix metadata into a `toml::Table` for [`LockedPackage::backend_data`].
    pub fn to_backend_data(&self) -> toml::Table {
        let mut table = toml::Table::new();
        if self.explicit_flake {
            table.insert("explicit_flake".to_owned(), toml::Value::Boolean(true));
        }
        if !self.commit.is_empty() {
            table.insert(
                "commit".to_owned(),
                toml::Value::String(self.commit.clone()),
            );
        }
        if let Some(ref url) = self.flake_url {
            table.insert("flake_url".to_owned(), toml::Value::String(url.clone()));
        }
        table.insert("attr".to_owned(), toml::Value::String(self.attr.clone()));
        if let Some(ref root) = self.attr_root {
            table.insert("attr_root".to_owned(), toml::Value::String(root.clone()));
        }

        if !self.platforms.is_empty() {
            let mut plats_table = toml::Table::new();
            for (sys, plat) in &self.platforms {
                let mut pt = toml::Table::new();
                if !plat.commit.is_empty() {
                    pt.insert(
                        "commit".to_owned(),
                        toml::Value::String(plat.commit.clone()),
                    );
                }
                if let Some(ref url) = plat.flake_url {
                    pt.insert("flake_url".to_owned(), toml::Value::String(url.clone()));
                }
                pt.insert("attr".to_owned(), toml::Value::String(plat.attr.clone()));
                if let Some(ref root) = plat.attr_root {
                    pt.insert("attr_root".to_owned(), toml::Value::String(root.clone()));
                }
                if !plat.store_paths.is_empty() {
                    let arr = plat
                        .store_paths
                        .iter()
                        .map(|p| toml::Value::String(p.clone()))
                        .collect();
                    pt.insert("store_paths".to_owned(), toml::Value::Array(arr));
                }
                if !plat.outputs.is_empty() {
                    let arr = plat
                        .outputs
                        .iter()
                        .map(|name| toml::Value::String(name.clone()))
                        .collect();
                    pt.insert("outputs".to_owned(), toml::Value::Array(arr));
                }
                plats_table.insert(sys.clone(), toml::Value::Table(pt));
            }
            table.insert("platforms".to_owned(), toml::Value::Table(plats_table));
        }

        table
    }
}

fn parse_attr_root(
    val: Option<&toml::Value>,
    pkg_name: &str,
) -> Result<Option<String>, BackendError> {
    match val {
        None => Ok(None),
        Some(toml::Value::String(s)) if matches!(s.as_str(), "packages" | "legacyPackages") => {
            Ok(Some(s.clone()))
        }
        Some(other) => Err(BackendError::Realize(format!(
            "locked package `{pkg_name}` has invalid `attr_root` {other} (expected `packages` or `legacyPackages`)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use malm_core::lockfile::{LockedPackage, PackageKind};

    use super::{NixLockedRef, NixPlatformRef};

    const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn roundtrips_locked_ref_without_top_level_bleed_and_validates_explicit_flake() {
        let locked = NixLockedRef {
            name: "rust".to_owned(),
            kind: PackageKind::Tool,
            commit: String::new(),
            flake_url: Some(".".to_owned()),
            attr: "dev-rust".to_owned(),
            attr_root: Some("packages".to_owned()),
            explicit_flake: true,
            platforms: BTreeMap::from([
                (
                    "x86_64-linux".to_owned(),
                    NixPlatformRef {
                        commit: String::new(),
                        flake_url: Some(".".to_owned()),
                        attr: "dev-rust".to_owned(),
                        attr_root: Some("packages".to_owned()),
                        store_paths: vec![
                            "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rust-1.100.0".to_owned(),
                        ],
                        outputs: vec!["out".to_owned()],
                    },
                ),
                (
                    "aarch64-darwin".to_owned(),
                    NixPlatformRef {
                        commit: COMMIT_A.to_owned(),
                        flake_url: None,
                        attr: "rustc".to_owned(),
                        attr_root: Some("legacyPackages".to_owned()),
                        store_paths: Vec::new(),
                        outputs: Vec::new(),
                    },
                ),
            ]),
        };

        let pkg = LockedPackage {
            name: "rust".to_owned(),
            kind: PackageKind::Tool,
            backend: "nix".to_owned(),
            requested: ".#dev-rust".to_owned(),
            resolved_version: "1.100.0".to_owned(),
            backend_data: locked.to_backend_data(),
        };
        let parsed = NixLockedRef::from_locked(&pkg).unwrap();
        assert_eq!(parsed, locked);
        // Platform with commit must NOT inherit top-level `flake_url = "."`.
        assert_eq!(parsed.platforms["aarch64-darwin"].flake_url, None);
        assert_eq!(parsed.platforms["aarch64-darwin"].commit, COMMIT_A);

        // Non-explicit package cannot use arbitrary `flake_url`.
        let mut tampered = pkg.clone();
        tampered.backend_data.remove("explicit_flake");
        assert!(NixLockedRef::from_locked(&tampered).is_err());

        // Invalid `attr_root` is rejected rather than silently ignored.
        let mut bad_root = pkg;
        bad_root.backend_data.insert(
            "attr_root".to_owned(),
            toml::Value::String("devShells".to_owned()),
        );
        assert!(NixLockedRef::from_locked(&bad_root).is_err());
    }
}
