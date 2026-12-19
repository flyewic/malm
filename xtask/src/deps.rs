//! Enforces unidirectional crate layering.
#![expect(clippy::print_stdout, reason = "CLI output")]

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use cargo_metadata::{DependencyKind, MetadataCommand};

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

        for dep in &pkg.dependencies {
            if dep.kind == DependencyKind::Development {
                continue;
            }
            let dep_name = dep.name.as_str();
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

fn allowed_edges() -> BTreeMap<&'static str, Vec<&'static str>> {
    BTreeMap::from([
        ("malm-core", vec![]),
        ("malm-backend", vec!["malm-core"]),
        ("malm-backend-nix", vec!["malm-core", "malm-backend"]),
        ("malm-engine", vec!["malm-core", "malm-backend"]),
        (
            "malm",
            vec![
                "malm-core",
                "malm-backend",
                "malm-backend-nix",
                "malm-engine",
            ],
        ),
        ("xtask", vec![]),
    ])
}
