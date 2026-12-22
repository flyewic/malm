//! Cross-platform lockfile schema (`malm.lock`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current lockfile format version.
pub const LOCKFILE_VERSION: u32 = 1;

/// Errors returned when parsing or serializing `malm.lock`.
#[derive(Debug, Error)]
pub enum LockfileError {
    /// Failed to parse lockfile TOML.
    #[error("failed to parse lockfile TOML: {0}")]
    TomlParse(#[from] toml::de::Error),
    /// Failed to serialize lockfile TOML.
    #[error("failed to serialize lockfile TOML: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    /// Lockfile version is newer than supported.
    #[error("unsupported lockfile version {found} (supported: {supported})")]
    UnsupportedVersion {
        /// Version found in the file.
        found: u32,
        /// Version supported by this binary.
        supported: u32,
    },
    /// Lockfile map key does not match the entry's `kind` and `name`.
    #[error("lockfile key `{key}` does not match entry `{expected}`")]
    KeyMismatch {
        /// Map key present in `malm.lock`.
        key: String,
        /// Canonical key expected from `kind` and `name`.
        expected: String,
    },
}

/// Distinguishes CLI tools from native libraries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageKind {
    /// CLI executable package exposed on `PATH`.
    Tool,
    /// Native library package exposed via compiler/linker/pkg-config env vars.
    Library,
}

impl PackageKind {
    /// Short stable prefix used in lockfile map keys.
    pub fn key_prefix(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Library => "lib",
        }
    }
}

/// A pinned package entry inside `malm.lock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LockedPackage {
    /// Package name.
    pub name: String,
    /// Whether this entry is a tool or a library.
    pub kind: PackageKind,
    /// Backend that resolved and owns this package.
    pub backend: String,
    /// Original requested version string from `malm.toml`.
    pub requested: String,
    /// Concrete resolved version string.
    pub resolved_version: String,
    /// Backend-specific pinned metadata (e.g. Nix commit, attr, outputs).
    #[serde(default)]
    pub backend_data: toml::Table,
}

impl LockedPackage {
    /// Returns `true` when this lock entry was resolved from an explicit `{ flake = "..." }` spec.
    pub fn is_explicit_flake(&self) -> bool {
        self.backend_data
            .get("explicit_flake")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
    }
}

/// Serializable `malm.lock` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lockfile {
    /// Schema version (currently `1`).
    pub version: u32,
    /// Locked packages keyed by `"{kind}:{name}"`.
    #[serde(default)]
    pub packages: BTreeMap<String, LockedPackage>,
}

#[derive(Debug, Deserialize)]
struct LockfileHeader {
    version: u32,
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            version: LOCKFILE_VERSION,
            packages: BTreeMap::new(),
        }
    }
}

impl Lockfile {
    /// Builds the canonical map key for a `(kind, name)` pair.
    pub fn key(kind: PackageKind, name: &str) -> String {
        format!("{}:{name}", kind.key_prefix())
    }

    /// Looks up a locked package by kind and name.
    pub fn get(&self, kind: PackageKind, name: &str) -> Option<&LockedPackage> {
        self.packages.get(&Self::key(kind, name))
    }

    /// Inserts or replaces a locked package.
    pub fn insert(&mut self, pkg: LockedPackage) {
        let key = Self::key(pkg.kind, &pkg.name);
        self.packages.insert(key, pkg);
    }

    /// Removes a locked package by kind and name.
    pub fn remove(&mut self, kind: PackageKind, name: &str) -> Option<LockedPackage> {
        self.packages.remove(&Self::key(kind, name))
    }

    /// Parses a `malm.lock` TOML document.
    ///
    /// # Errors
    ///
    /// Returns [`LockfileError`] if TOML parsing fails, the schema version is unsupported, or an
    /// entry is filed under the wrong key.
    pub fn from_toml_str(input: &str) -> Result<Self, LockfileError> {
        let lock: Self = match toml::from_str(input) {
            Ok(lock) => lock,
            Err(parse_err) => {
                // Other schema versions may not match `Lockfile`; surface UnsupportedVersion if so.
                if let Ok(header) = toml::from_str::<LockfileHeader>(input)
                    && header.version != LOCKFILE_VERSION
                {
                    return Err(LockfileError::UnsupportedVersion {
                        found: header.version,
                        supported: LOCKFILE_VERSION,
                    });
                }
                return Err(LockfileError::TomlParse(parse_err));
            }
        };
        if lock.version != LOCKFILE_VERSION {
            return Err(LockfileError::UnsupportedVersion {
                found: lock.version,
                supported: LOCKFILE_VERSION,
            });
        }
        for (key, pkg) in &lock.packages {
            let expected = Self::key(pkg.kind, &pkg.name);
            if key != &expected {
                return Err(LockfileError::KeyMismatch {
                    key: key.clone(),
                    expected,
                });
            }
        }
        Ok(lock)
    }

    /// Serializes this lockfile to a pretty TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`LockfileError::TomlSerialize`] if serialization fails.
    pub fn to_toml_string(&self) -> Result<String, LockfileError> {
        Ok(toml::to_string_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::{LOCKFILE_VERSION, LockedPackage, Lockfile, LockfileError, PackageKind};

    #[test]
    fn rejects_newer_schemas_and_misfiled_entries() {
        assert!(matches!(
            Lockfile::from_toml_str("version = 2\npackages = []\n"),
            Err(LockfileError::UnsupportedVersion { found: 2, .. })
        ));
        let misfiled = r#"
version = 1
[packages."tool:fd"]
name = "evil"
kind = "library"
backend = "nix"
requested = "latest"
resolved_version = "1"
"#;
        assert!(matches!(
            Lockfile::from_toml_str(misfiled),
            Err(LockfileError::KeyMismatch { .. })
        ));
    }

    #[test]
    fn roundtrips_lockfile_toml() {
        let mut lock = Lockfile::default();
        let mut backend_data = toml::Table::new();
        backend_data.insert(
            "commit".to_owned(),
            toml::Value::String("55ba7f49".to_owned()),
        );
        backend_data.insert("attr".to_owned(), toml::Value::String("ripgrep".to_owned()));

        lock.insert(LockedPackage {
            name: "ripgrep".to_owned(),
            kind: PackageKind::Tool,
            backend: "nix".to_owned(),
            requested: "15.2".to_owned(),
            resolved_version: "15.2.0".to_owned(),
            backend_data,
        });

        let raw = lock.to_toml_string().unwrap();
        let parsed = Lockfile::from_toml_str(&raw).unwrap();
        assert_eq!(parsed.version, LOCKFILE_VERSION);
        assert_eq!(parsed, lock);
        assert!(
            !parsed
                .get(PackageKind::Tool, "ripgrep")
                .unwrap()
                .is_explicit_flake()
        );

        let mut flake_data = toml::Table::new();
        flake_data.insert("explicit_flake".to_owned(), toml::Value::Boolean(true));
        let flake_pkg = LockedPackage {
            name: "rust".to_owned(),
            kind: PackageKind::Tool,
            backend: "nix".to_owned(),
            requested: ".#dev-rust".to_owned(),
            resolved_version: "1.100.0".to_owned(),
            backend_data: flake_data,
        };
        assert!(flake_pkg.is_explicit_flake());
    }
}
