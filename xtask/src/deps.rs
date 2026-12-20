//! Enforces unidirectional crate layering and keeps `malm-core` free of I/O dependencies.
#![expect(clippy::print_stdout, reason = "CLI output")]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Result, bail};
use cargo_metadata::{DependencyKind, MetadataCommand};

/// External crates `malm-core` may use. None of them performs I/O.
const CORE_EXTERNAL_DEPS: &[&str] = &[
    "base64",
    "blake3",
    "serde",
    "serde_json",
    "thiserror",
    "toml",
    "toml_edit",
];

pub(crate) fn run() -> Result<()> {
    let metadata = MetadataCommand::new().no_deps().exec()?;

    let workspace_names: BTreeSet<&str> = metadata
        .workspace_packages()
        .into_iter()
        .map(|pkg| pkg.name.as_str())
        .collect();

    let allowed = allowed_edges();
    let mut violations = Vec::new();

    for pkg in metadata.workspace_packages() {
        let name = pkg.name.as_str();
        let Some(allowed_deps) = allowed.get(name) else {
            violations.push(format!(
                "crate `{name}` is not registered in xtask/src/deps.rs"
            ));
            continue;
        };

        if !manifest_inherits_workspace_lints(pkg.manifest_path.as_std_path()) {
            violations.push(format!(
                "crate `{name}` does not declare `[lints] workspace = true`"
            ));
        }

        for dep in &pkg.dependencies {
            let dep_name = dep.name.as_str();
            if name == "malm-core"
                && dep.kind != DependencyKind::Development
                && !workspace_names.contains(dep_name)
                && !CORE_EXTERNAL_DEPS.contains(&dep_name)
            {
                violations.push(format!(
                    "`malm-core` must stay free of I/O: `{dep_name}` is not in CORE_EXTERNAL_DEPS"
                ));
            }
            if workspace_names.contains(dep_name) && !allowed_deps.contains(&dep_name) {
                violations.push(format!(
                    "disallowed workspace dependency: `{name}` -> `{dep_name}`"
                ));
            }
        }
    }

    if !violations.is_empty() {
        bail!(
            "crate layering violations:\n  - {}",
            violations.join("\n  - ")
        );
    }

    println!("xtask deps: crate layering verified");
    Ok(())
}

fn manifest_inherits_workspace_lints(path: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    let mut in_lints = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_lints = trimmed == "[lints]";
            continue;
        }
        if in_lints && trimmed == "workspace = true" {
            return true;
        }
    }
    false
}

fn allowed_edges() -> BTreeMap<&'static str, Vec<&'static str>> {
    BTreeMap::from([
        ("malm-core", vec![]),
        ("malm-backend", vec!["malm-core"]),
        ("malm-backend-aqua", vec!["malm-core", "malm-backend"]),
        ("malm-backend-brew", vec!["malm-core", "malm-backend"]),
        ("malm-backend-nix", vec!["malm-core", "malm-backend"]),
        ("malm-script", vec!["malm-core"]),
        (
            "malm-engine",
            vec!["malm-core", "malm-backend", "malm-script"],
        ),
        (
            "malm",
            vec![
                "malm-core",
                "malm-backend",
                "malm-backend-aqua",
                "malm-backend-brew",
                "malm-backend-nix",
                "malm-engine",
                "malm-script",
            ],
        ),
        ("xtask", vec![]),
    ])
}
