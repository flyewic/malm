//! In-place `malm.toml` edits that preserve comments, ordering, and formatting.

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
    let mut new_value = match spec.backend() {
        None => Value::from(spec.version_str()),
        Some(backend) => {
            let mut inline = InlineTable::new();
            inline.insert("version", Value::from(spec.version_str()));
            inline.insert("backend", Value::from(backend));
            Value::InlineTable(inline)
        }
    };

    if let Some(existing) = table.get_mut(name) {
        // Keep surrounding decorations, such as a trailing comment.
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
/// Returns [`ConfigError`] if `input` is not valid TOML.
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
        assert!(out.contains("# project tools"));
        assert!(out.contains("# why pinned"));
        assert!(out.contains("fd = \"10\" # trailing note"));
        assert!(out.contains("rg = \"latest\""));
        let parsed = ConfigFile::from_toml_str(&out).unwrap();
        assert_eq!(parsed.tools["fd"].version_str(), "10");
        assert_eq!(parsed.tools["rg"].version_str(), "latest");
    }

    #[test]
    fn set_on_empty_input_creates_section() {
        let out = set_packages(
            "",
            PackageKind::Tool,
            &[("ripgrep".to_owned(), ToolSpec::Simple("15.2".to_owned()))],
        )
        .unwrap();
        assert!(out.contains("[tools]"));
        assert!(out.contains("ripgrep = \"15.2\""));
        let parsed = ConfigFile::from_toml_str(&out).unwrap();
        assert_eq!(parsed.tools["ripgrep"].version_str(), "15.2");
    }

    #[test]
    fn remove_preserves_other_sections_and_reports_matches() {
        let (out, removed) = remove_packages(
            SAMPLE,
            &["fd".to_owned(), "missing".to_owned()],
            Some(PackageKind::Tool),
        )
        .unwrap();
        assert_eq!(removed, vec!["fd".to_owned()]);
        assert!(!out.contains("fd ="));
        assert!(out.contains("FOO = \"bar\""));
        assert!(out.contains("node ="));
    }
}
