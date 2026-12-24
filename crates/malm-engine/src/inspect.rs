//! Project inspection, validation, and `malm doctor` diagnostics.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use malm_backend::{BackendDiagnostic, BackendRegistry, DiagnosticSeverity};
use malm_core::env::{ENV_HASH_VAR, EnvLookup};
use malm_core::lockfile::PackageKind;
use malm_core::task::validate_task_graph;

use crate::Engine;
use crate::discovery::discover_raw;
use crate::error::EngineError;
use crate::types::{CheckReport, DoctorReport, ValidateReport};

impl Engine {
    /// Inspects the active environment state for `malm doctor`.
    ///
    /// Never aborts on a broken `malm.toml`/`malm.lock`; surfaces the error in `config_error`.
    pub fn doctor<E: EnvLookup + ?Sized>(&self, cwd: &Path, current_env: &E) -> DoctorReport {
        let backends = self
            .registry()
            .names()
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let active_hash = current_env
            .get_var(ENV_HASH_VAR)
            .map(std::borrow::Cow::into_owned);

        let raw = match discover_raw(&self.paths, cwd) {
            Ok(r) => r,
            Err(err) => {
                return DoctorReport {
                    config_files: Vec::new(),
                    config_error: Some(err.to_string()),
                    env_key: None,
                    active_hash,
                    cached: false,
                    auto_build: false,
                    flake_dev_shell: None,
                    backends,
                };
            }
        };

        let config_files: Vec<PathBuf> = raw.layers.iter().map(|l| l.config_path.clone()).collect();
        match raw.parse() {
            Ok(discovered) => {
                let has_active_env =
                    !discovered.layers.is_empty() && !discovered.resolved.is_empty();
                let cached = has_active_env && self.cache.is_valid(&discovered.env_key);
                DoctorReport {
                    config_files,
                    config_error: None,
                    env_key: has_active_env.then_some(discovered.env_key),
                    active_hash,
                    cached,
                    auto_build: discovered.resolved.auto_build,
                    flake_dev_shell: discovered
                        .resolved
                        .flake
                        .as_ref()
                        .map(|f| f.dev_shell.clone()),
                    backends,
                }
            }
            Err(err) => DoctorReport {
                config_files,
                config_error: Some(err.to_string()),
                env_key: None,
                active_hash,
                cached: false,
                auto_build: false,
                flake_dev_shell: None,
                backends,
            },
        }
    }

    /// Validates all discovered `malm.toml` and `malm.luau` files (including Luau static
    /// typechecking) and verifies the task dependency graph is acyclic.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found or any config, script, or task is invalid.
    pub fn check_project(&self, cwd: &Path) -> Result<CheckReport, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let discovered = raw.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;
        Ok(CheckReport {
            config_files: discovered
                .layers
                .iter()
                .map(|l| l.config_path.clone())
                .collect(),
            tools: discovered.resolved.tools.len(),
            libraries: discovered.resolved.libraries.len(),
            tasks: discovered.resolved.tasks.len(),
            env_key: discovered.env_key,
        })
    }

    /// Validates config syntax, Luau types, task DAG, backend compatibility (`[tools]` vs
    /// `[libraries]`), host readiness, and lockfile checksum integrity.
    ///
    /// Pass `backend_override` (e.g. `Some("aqua")`) to test compatibility against a specific
    /// backend without editing `malm.toml`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if no config is found or any config/script/task fails to parse.
    #[expect(
        clippy::too_many_lines,
        reason = "aggregates config, backend, lockfile, and host diagnostics into one report"
    )]
    pub fn validate_project(
        &self,
        cwd: &Path,
        backend_override: Option<&str>,
    ) -> Result<ValidateReport, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let discovered = raw.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;

        let registry = self.registry();
        let mut diagnostics = Vec::new();
        let mut used_backends = BTreeSet::new();

        for (kind, map) in [
            (PackageKind::Tool, &discovered.resolved.tools),
            (PackageKind::Library, &discovered.resolved.libraries),
        ] {
            for (name, spec) in map {
                let target_backend = backend_override.unwrap_or(spec.backend.as_str());
                used_backends.insert(target_backend.to_owned());

                let Ok(backend) = registry.get(target_backend) else {
                    diagnostics.push(BackendDiagnostic::error(
                        "unknown_backend",
                        format!(
                            "`{name}` targets unknown backend `{target_backend}` (available: {})",
                            registry.names().join(", ")
                        ),
                    ));
                    continue;
                };

                if spec.flake.is_some() && target_backend != "nix" {
                    diagnostics.push(BackendDiagnostic::error(
                        "unsupported_flake",
                        format!(
                            "`{name}` uses a Nix `flake` reference, which backend `{target_backend}` does not support"
                        ),
                    ));
                    continue;
                }

                if !backend.supports_kind(kind) {
                    let kind_label = match kind {
                        PackageKind::Tool => "[tools]",
                        PackageKind::Library => "[libraries]",
                    };
                    diagnostics.push(BackendDiagnostic::error(
                        "unsupported_kind",
                        format!(
                            "`{name}` is declared under {kind_label}, which backend `{target_backend}` does not support"
                        ),
                    ));
                    continue;
                }

                let locked_entry = discovered
                    .layers
                    .iter()
                    .rev()
                    .find(|layer| layer.declares(kind, name))
                    .and_then(|layer| {
                        layer
                            .lockfile
                            .as_ref()
                            .and_then(|lockfile| lockfile.get(kind, name))
                    });
                if let Some(entry) = locked_entry {
                    if entry.backend == target_backend {
                        let requested = spec.requested_label();
                        let version_ok =
                            spec.flake.is_some() || spec.version.matches(&entry.resolved_version);
                        let flake_flag_ok = if entry.backend == "nix" {
                            entry.is_explicit_flake() == spec.flake.is_some()
                        } else {
                            true
                        };
                        if entry.requested == requested && version_ok && flake_flag_ok {
                            diagnostics.extend(backend.validate_locked(entry));
                        } else {
                            diagnostics.push(BackendDiagnostic::warning(
                                "stale_lock",
                                format!(
                                    "`{name}` is locked at `{}` as `{}@{}` but config requests `{requested}` (run `malm install`)",
                                    entry.backend, entry.name, entry.resolved_version
                                ),
                            ));
                        }
                    } else {
                        diagnostics.push(BackendDiagnostic::warning(
                            "backend_mismatch",
                            format!(
                                "`{name}` is locked for backend `{}` but targets `{target_backend}` (run `malm install` or `malm update {name}`)",
                                entry.backend
                            ),
                        ));
                    }
                } else {
                    diagnostics.push(BackendDiagnostic::warning(
                        "unlocked_package",
                        format!("`{name}` is not pinned in malm.lock (run `malm install`)"),
                    ));
                }
            }
        }

        if let Some(ref flake) = discovered.resolved.flake {
            let target_backend = backend_override.unwrap_or("nix");
            used_backends.insert(target_backend.to_owned());
            if target_backend != "nix" {
                diagnostics.push(BackendDiagnostic::error(
                    "unsupported_flake",
                    format!(
                        "`[flake]` (`{}`) requires backend `nix`, not `{target_backend}`",
                        flake.dev_shell
                    ),
                ));
            }
        }

        collect_host_diagnostics(
            registry,
            &discovered.resolved,
            backend_override,
            &mut used_backends,
            &mut diagnostics,
        );

        let ok = !diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error);

        Ok(ValidateReport {
            ok,
            config_files: discovered
                .layers
                .iter()
                .map(|l| l.config_path.clone())
                .collect(),
            backends: used_backends.into_iter().collect(),
            tools: discovered.resolved.tools.len(),
            libraries: discovered.resolved.libraries.len(),
            tasks: discovered.resolved.tasks.len(),
            diagnostics,
        })
    }
}

fn collect_host_diagnostics(
    registry: &BackendRegistry,
    resolved: &malm_core::config::ResolvedConfig,
    backend_override: Option<&str>,
    used_backends: &mut BTreeSet<String>,
    diagnostics: &mut Vec<BackendDiagnostic>,
) {
    if used_backends.is_empty() {
        let fallback = backend_override.unwrap_or(&resolved.default_backend);
        used_backends.insert(fallback.to_owned());
    }

    for backend_name in &*used_backends {
        if let Ok(backend) = registry.get(backend_name) {
            diagnostics.extend(backend.check_host());
        } else if resolved.tools.is_empty() && resolved.libraries.is_empty() {
            diagnostics.push(BackendDiagnostic::error(
                "unknown_backend",
                format!(
                    "configured backend `{backend_name}` is unknown (available: {})",
                    registry.names().join(", ")
                ),
            ));
        }
    }
}
