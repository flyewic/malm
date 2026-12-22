//! In-place `malm.toml` edits that keep comments, ordering, and formatting.

use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

use crate::config::{ConfigError, ToolSpec};
use crate::lockfile::PackageKind;

fn section_name(kind: PackageKind) -> &'static str {
    match kind {
        PackageKind::Tool => "tools",
        PackageKind::Library => "libraries",
    }
}

/// Adds or updates `entries` in the `[tools]` or `[libraries]` table of `input`.
///
/// # Errors
///
/// Returns [`ConfigError`] if `input` is not valid TOML or the section is not a table.
pub fn set_packages(
    input: &str,
    kind: PackageKind,
    entries: &[(String, ToolSpec)],
) -> Result<String, ConfigError> {
    let mut doc: DocumentMut = input.parse()?;
    let section = section_name(kind);
    let table = doc
        .entry(section)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or(ConfigError::NotATable(section))?;

    for (name, spec) in entries {
        set_one(table, name, spec);
    }
    Ok(doc.to_string())
}

fn set_one(table: &mut dyn TableLike, name: &str, spec: &ToolSpec) {
    let mut new_value = if let Some(flake) = spec.flake_ref() {
        let mut inline = InlineTable::new();
        inline.insert("flake", Value::from(flake));
        Value::InlineTable(inline)
    } else {
        let version = spec.version_str().unwrap_or("latest");
        match spec.backend() {
            None => Value::from(version),
            Some(backend) => {
                let mut inline = InlineTable::new();
                inline.insert("version", Value::from(version));
                inline.insert("backend", Value::from(backend));
                Value::InlineTable(inline)
            }
        }
    };

    if let Some(existing) = table.get_mut(name) {
        // Keep whatever surrounds the old value, such as a trailing comment.
        if let Some(old) = existing.as_value() {
            *new_value.decor_mut() = old.decor().clone();
        }
        *existing = Item::Value(new_value);
    } else {
        table.insert(name, Item::Value(new_value));
    }
}

/// Removes `names` from `[tools]` and `[libraries]` (or only the section for `kind_filter`).
///
/// Returns the edited document and the names that were actually declared.
///
/// # Errors
///
/// Returns [`ConfigError::TomlEdit`] if `input` is not valid TOML.
pub fn remove_packages(
    input: &str,
    names: &[String],
    kind_filter: Option<PackageKind>,
) -> Result<(String, Vec<String>), ConfigError> {
    let mut doc: DocumentMut = input.parse()?;
    let mut removed = Vec::new();

    for name in names {
        let mut hit = false;
        for kind in [PackageKind::Tool, PackageKind::Library] {
            if kind_filter.is_some_and(|only| only != kind) {
                continue;
            }
            if let Some(table) = doc
                .get_mut(section_name(kind))
                .and_then(Item::as_table_like_mut)
            {
                hit |= table.remove(name).is_some();
            }
        }
        if hit && !removed.contains(name) {
            removed.push(name.clone());
        }
    }
    Ok((doc.to_string(), removed))
}

#[cfg(test)]
mod tests {
    use super::{remove_packages, set_packages};
    use crate::config::{ConfigFile, ToolSpec};
    use crate::lockfile::PackageKind;

    const SAMPLE: &str = r#"# project tools
[tools]
# why pinned
fd = "9" # trailing note
node = { version = "20", backend = "nix" }

[env]
FOO = "bar"
"#;

    #[test]
    fn set_keeps_comments_and_updates_in_place() {
        let out = set_packages(
            SAMPLE,
            PackageKind::Tool,
            &[
                ("fd".to_owned(), ToolSpec::Simple("10".to_owned())),
                ("rg".to_owned(), ToolSpec::Simple("latest".to_owned())),
            ],
        )
        .unwrap();
        assert!(out.contains("# project tools\n"));
        assert!(out.contains("# why pinned\nfd = \"10\" # trailing note\n"));
        assert!(out.contains("rg = \"latest\"\n"));
        let parsed = ConfigFile::from_toml_str(&out).unwrap();
        assert_eq!(parsed.tools.len(), 3);
    }

    #[test]
    fn set_creates_missing_sections_and_detailed_entries() {
        let out = set_packages(
            "",
            PackageKind::Library,
            &[(
                "openssl".to_owned(),
                ToolSpec::detailed("3".to_owned(), Some("nix".to_owned())),
            )],
        )
        .unwrap();
        let parsed = ConfigFile::from_toml_str(&out).unwrap();
        assert_eq!(parsed.libraries["openssl"].backend(), Some("nix"));
        assert!(set_packages("tools = 1\n", PackageKind::Tool, &[]).is_err());

        let flake_out = set_packages(
            "",
            PackageKind::Tool,
            &[(
                "nixfmt".to_owned(),
                ToolSpec::flake("nixpkgs#nixfmt".to_owned()),
            )],
        )
        .unwrap();
        let flake_parsed = ConfigFile::from_toml_str(&flake_out).unwrap();
        assert_eq!(
            flake_parsed.tools["nixfmt"].flake_ref(),
            Some("nixpkgs#nixfmt")
        );
    }

    #[test]
    fn remove_reports_only_declared_names() {
        let (out, removed) =
            remove_packages(SAMPLE, &["node".to_owned(), "nope".to_owned()], None).unwrap();
        assert_eq!(removed, vec!["node"]);
        assert!(out.contains("# why pinned\nfd = \"9\" # trailing note\n"));
        assert!(!out.contains("node"));

        let (unchanged, none) =
            remove_packages(SAMPLE, &["fd".to_owned()], Some(PackageKind::Library)).unwrap();
        assert_eq!(none, Vec::<String>::new());
        assert_eq!(unchanged, SAMPLE);
    }

    #[test]
    fn switches_between_simple_and_flake_specs_and_deduplicates_removals() {
        let updated = set_packages(
            SAMPLE,
            PackageKind::Tool,
            &[("fd".to_owned(), ToolSpec::flake("nixpkgs#fd".to_owned()))],
        )
        .unwrap();
        assert!(updated.contains("fd = { flake = \"nixpkgs#fd\" } # trailing note\n"));

        let both_sections = "[tools]\nopenssl = \"3\"\n\n[libraries]\nopenssl = \"3\"\n";
        let (after, removed) = remove_packages(
            both_sections,
            &["openssl".to_owned(), "openssl".to_owned()],
            None,
        )
        .unwrap();
        assert_eq!(removed, vec!["openssl"]);
        let parsed = ConfigFile::from_toml_str(&after).unwrap();
        assert!(parsed.tools.is_empty());
        assert!(parsed.libraries.is_empty());
    }
}
