//! Task listing, DAG planning, and on-demand project environment resolution.

use std::collections::BTreeMap;
use std::path::Path;

use malm_core::env::EnvPatch;
use malm_core::task::{TaskError, render_command, resolve_execution_order, validate_task_graph};

use crate::Engine;
use crate::discovery::discover_raw;
use crate::error::EngineError;
use crate::fs::config_parent_dir;
use crate::sync::{BuildOrigin, ConfigWrite, SyncMode};
use crate::types::{PreparedTaskStep, TaskDepsMode, TaskInfo, TaskPlan, TaskVisibility};

impl Engine {
    /// Lists all tasks declared in the active config stack for `cwd`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery, Luau evaluation, or task validation fails.
    pub fn list_tasks(
        &self,
        cwd: &Path,
        visibility: TaskVisibility,
    ) -> Result<Vec<TaskInfo>, EngineError> {
        let discovered = discover_raw(&self.paths, cwd)?.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;

        let mut sources = BTreeMap::new();
        for layer in &discovered.layers {
            for name in layer.config.tasks.keys() {
                sources.insert(name.clone(), layer.config_path.clone());
            }
        }

        let mut out = Vec::new();
        for (name, spec) in &discovered.resolved.tasks {
            if spec.private && visibility == TaskVisibility::PublicOnly {
                continue;
            }
            out.push(TaskInfo {
                name: name.clone(),
                desc: spec.desc.clone(),
                depends: spec.depends.clone(),
                args: spec.args.clone(),
                confirm: spec.confirm,
                private: spec.private,
                default: discovered.resolved.default_task.as_deref() == Some(name.as_str()),
                source: sources
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| cwd.to_path_buf()),
            });
        }
        Ok(out)
    }

    /// Plans a task (and optionally its DAG dependencies) without realizing or mutating the
    /// environment or lockfiles. Safe for `--dry-run` and pre-confirmation checks.
    ///
    /// When `task_name` is `None`, runs `[settings].default_task`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery, script evaluation, task resolution,
    /// or argument binding fails.
    pub fn plan_task_run(
        &self,
        cwd: &Path,
        task_name: Option<&str>,
        raw_args: &[String],
        deps_mode: TaskDepsMode,
    ) -> Result<TaskPlan, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Err(EngineError::NoConfigFound(cwd.to_path_buf()));
        }
        let discovered = raw.parse()?;
        validate_task_graph(&discovered.resolved.tasks)?;

        let resolved_name = match task_name {
            Some(name) => name.to_owned(),
            None => discovered
                .resolved
                .default_task
                .clone()
                .ok_or(TaskError::NoDefaultTask)?,
        };
        let target_name = resolved_name.as_str();

        let order: Vec<String> = if deps_mode == TaskDepsMode::SkipDeps {
            if !discovered.resolved.tasks.contains_key(target_name) {
                return Err(TaskError::UnknownTask(target_name.to_owned()).into());
            }
            vec![target_name.to_owned()]
        } else {
            resolve_execution_order(&discovered.resolved.tasks, target_name)?
                .into_iter()
                .map(str::to_owned)
                .collect()
        };

        // Project tasks default to their config's directory; global tasks run in `cwd`.
        let mut task_roots = BTreeMap::new();
        let mut task_sources = BTreeMap::new();
        for layer in &discovered.layers {
            for name in layer.config.tasks.keys() {
                task_sources.insert(name.clone(), layer.config_path.clone());
            }
            if layer.is_global {
                continue;
            }
            let root = config_parent_dir(&layer.config_path);
            for name in layer.config.tasks.keys() {
                task_roots.insert(name.clone(), root.clone());
            }
        }

        let mut steps = Vec::with_capacity(order.len());
        for name in &order {
            let Some(spec) = discovered.resolved.tasks.get(name) else {
                return Err(TaskError::UnknownTask(name.clone()).into());
            };
            let provided = if name == target_name { raw_args } else { &[] };
            let bound = spec.bind_args(name, provided)?;
            let (commands, script_path) = if spec.run.is_script() {
                (Vec::new(), task_sources.get(name).cloned())
            } else {
                let cmds = spec
                    .run
                    .commands()
                    .iter()
                    .map(|tpl| render_command(name, tpl, &bound))
                    .collect::<Result<Vec<_>, _>>()?;
                (cmds, None)
            };

            let base_dir = task_roots
                .get(name)
                .cloned()
                .unwrap_or_else(|| cwd.to_path_buf());
            let working_dir = match spec.dir {
                Some(ref rel) => base_dir.join(rel),
                None => base_dir,
            };

            steps.push(PreparedTaskStep {
                name: name.clone(),
                desc: spec.desc.clone(),
                working_dir,
                env: spec.env.clone(),
                commands,
                script_path,
                bound_args: bound,
                confirm: spec.confirm,
            });
        }

        Ok(TaskPlan {
            env_is_empty: discovered.resolved.is_empty(),
            steps,
        })
    }

    /// Resolves and returns the active project's [`EnvPatch`], reusing the cache when valid
    /// or building and locking the environment on demand.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] if config discovery, resolution, or realization fails.
    pub fn resolve_project_env(&self, cwd: &Path) -> Result<EnvPatch, EngineError> {
        let raw = discover_raw(&self.paths, cwd)?;
        if raw.layers.is_empty() {
            return Ok(EnvPatch::default());
        }
        if let Some(cached) = self.cache.read_valid(&raw.env_key) {
            return Ok(cached.patch);
        }
        let discovered = raw.parse()?;
        if discovered.resolved.is_empty() {
            return Ok(EnvPatch::default());
        }
        let target = self.nearest_config(cwd)?;
        let guard = self.lock_config(&target)?;
        let fresh = discover_raw(&self.paths, cwd)?.parse()?;
        let (cached, _) = self.commit(
            fresh,
            SyncMode::LockMissing,
            &[],
            ConfigWrite::Keep,
            BuildOrigin::Explicit,
        )?;
        drop(guard);
        Ok(cached.patch)
    }
}
