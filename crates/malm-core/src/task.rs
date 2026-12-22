//! Pure task definitions, argument binding, template rendering, and DAG resolution.
//!
//! Tasks can be declared in either `malm.toml` (`[tasks.<name>]`) or `malm.luau`
//! (`tasks = { ... }`) and executed inside the project's resolved environment via `malm run`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::is_blocked_env_key;
use crate::shell::{is_reserved_env_name, is_valid_shell_ident, posix_quote};

/// Errors produced when validating, resolving, or preparing tasks.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TaskError {
    /// Requested task name does not exist.
    #[error("unknown task `{0}`")]
    UnknownTask(String),
    /// `malm run` was invoked without a task and no default task is configured.
    #[error(
        "no task specified and no default task is configured (set `[settings] default_task` or pass a task name)"
    )]
    NoDefaultTask,
    /// A task declares a dependency that does not exist.
    #[error("task `{task}` depends on unknown task `{dependency}`")]
    MissingDependency {
        /// Task declaring the dependency.
        task: String,
        /// Missing dependency name.
        dependency: String,
    },
    /// The task dependency graph contains a cycle.
    #[error("task dependency cycle detected: {}", cycle.join(" -> "))]
    Cycle {
        /// Ordered cycle path starting and ending at the repeated task.
        cycle: Vec<String>,
    },
    /// A task declares an empty command list or blank command string.
    #[error("task `{0}` has an empty `run` command")]
    EmptyRun(String),
    /// A task declares two arguments with the same name.
    #[error("task `{task}` declares duplicate argument `{arg}`")]
    DuplicateArg {
        /// Task name.
        task: String,
        /// Duplicated argument name.
        arg: String,
    },
    /// A task argument name is not a valid identifier (`[A-Za-z_][A-Za-z0-9_-]*`).
    #[error("task `{task}` has invalid argument name `{arg}`")]
    InvalidArgName {
        /// Task name.
        task: String,
        /// Invalid argument name.
        arg: String,
    },
    /// A required task argument was not supplied on the command line.
    #[error("task `{task}` requires argument `{arg}`")]
    MissingRequiredArg {
        /// Task name.
        task: String,
        /// Missing argument name.
        arg: String,
    },
    /// More positional arguments were provided than the task declares.
    #[error("task `{task}` received unexpected extra argument `{value}`")]
    UnexpectedArg {
        /// Task name.
        task: String,
        /// Extra argument value.
        value: String,
    },
    /// A `{{name}}` placeholder in a command references an undeclared argument.
    #[error("task `{task}` references unknown template argument `{{{{{arg}}}}}`")]
    UnknownTemplateArg {
        /// Task name.
        task: String,
        /// Undeclared placeholder name.
        arg: String,
    },
    /// A command template contains an unclosed `{{` placeholder.
    #[error("task `{task}` has an unclosed `{{{{` placeholder in command")]
    UnclosedPlaceholder {
        /// Task name.
        task: String,
    },
    /// A task's `env` map contains an invalid, reserved, or blocked variable name.
    #[error("task `{task}` has invalid or blocked env variable `{key}`")]
    InvalidEnvKey {
        /// Task name.
        task: String,
        /// Offending env var name.
        key: String,
    },
    /// A task's `dir` is absolute or attempts parent-directory traversal (`..`).
    #[error("task `{task}` has invalid working directory `{dir}` (must be relative without `..`)")]
    InvalidDir {
        /// Task name.
        task: String,
        /// Invalid directory path.
        dir: String,
    },
    /// A task argument value (or default) is not in its declared `choices` list.
    #[error(
        "task `{task}` argument `{arg}` got invalid value `{value}` (expected one of: {})",
        choices.join(", ")
    )]
    InvalidArgChoice {
        /// Task name.
        task: String,
        /// Argument name.
        arg: String,
        /// Rejected value.
        value: String,
        /// Allowed values.
        choices: Vec<String>,
    },
    /// A task depends on another task that has a required argument with no default.
    #[error("task `{task}` depends on `{dependency}`, which requires argument `{arg}`")]
    DependencyRequiresArg {
        /// Task declaring the dependency.
        task: String,
        /// Dependency task name.
        dependency: String,
        /// Required argument name on the dependency.
        arg: String,
    },
}

/// Sentinel payload for [`TaskRun::Script`] so TOML configs cannot accidentally
/// deserialize arbitrary values as a Luau script task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptRunMarker {
    /// Internal marker set by `malm-script` when a task's `run` field is a Luau function.
    #[serde(rename = "__malm_script")]
    pub marker: bool,
}

/// Shell command(s) or Luau function executed by a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TaskRun {
    /// A single shell command string.
    Single(String),
    /// A sequence of shell commands executed in order (stopping on first failure).
    Multiple(Vec<String>),
    /// An imperative Luau function (`run = function(ctx) ... end`) defined in `malm.luau`.
    Script(ScriptRunMarker),
}

impl TaskRun {
    /// Constructs the [`TaskRun::Script`] variant.
    pub const fn script() -> Self {
        Self::Script(ScriptRunMarker { marker: true })
    }

    /// Returns `true` if this task runs an imperative Luau function.
    pub const fn is_script(&self) -> bool {
        matches!(self, Self::Script(_))
    }

    /// Returns the ordered list of shell command strings as a slice (empty for Luau script tasks).
    pub fn commands(&self) -> &[String] {
        match self {
            Self::Single(cmd) => std::slice::from_ref(cmd),
            Self::Multiple(cmds) => cmds.as_slice(),
            Self::Script(_) => &[],
        }
    }
}

/// Positional/named argument definition for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskArgSpec {
    /// Parameter name used in `{{name}}` templates and help text.
    pub name: String,
    /// Optional default value when omitted on the CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Optional short description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// Optional list of allowed values validated during argument binding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// Declarative task definition in `malm.toml` or `malm.luau`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    /// Optional human-readable description shown by `malm tasks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// Task names that must run before this task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends: Vec<String>,
    /// Shell command or list of commands to run.
    pub run: TaskRun,
    /// Additional environment variables applied when running this task.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Optional working directory (relative to the project root containing the config).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Ordered positional arguments bound to `{{name}}` placeholders in `run`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<TaskArgSpec>,
    /// Require interactive confirmation (`[y/N]`) unless `--yes` is passed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub confirm: bool,
    /// Hide from default `malm tasks` output (shown with `--all`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub private: bool,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

impl TaskSpec {
    /// Validates static invariants of a single task definition.
    ///
    /// # Errors
    ///
    /// Returns [`TaskError`] if `run` is empty, `args` has invalid or duplicate names,
    /// `env` contains invalid/blocked keys, or a template placeholder is invalid.
    pub fn validate(&self, name: &str) -> Result<(), TaskError> {
        let cmds = self.run.commands();
        if !self.run.is_script() && (cmds.is_empty() || cmds.iter().any(|c| c.trim().is_empty())) {
            return Err(TaskError::EmptyRun(name.to_owned()));
        }

        let mut arg_names = BTreeSet::new();
        for arg in &self.args {
            if !is_valid_arg_name(&arg.name) {
                return Err(TaskError::InvalidArgName {
                    task: name.to_owned(),
                    arg: arg.name.clone(),
                });
            }
            if !arg_names.insert(arg.name.as_str()) {
                return Err(TaskError::DuplicateArg {
                    task: name.to_owned(),
                    arg: arg.name.clone(),
                });
            }
            if let Some(ref default) = arg.default
                && !arg.choices.is_empty()
                && !arg.choices.iter().any(|c| c == default)
            {
                return Err(TaskError::InvalidArgChoice {
                    task: name.to_owned(),
                    arg: arg.name.clone(),
                    value: default.clone(),
                    choices: arg.choices.clone(),
                });
            }
        }

        for key in self.env.keys() {
            if !is_valid_shell_ident(key) || is_reserved_env_name(key) || is_blocked_env_key(key) {
                return Err(TaskError::InvalidEnvKey {
                    task: name.to_owned(),
                    key: key.clone(),
                });
            }
        }

        if let Some(ref dir) = self.dir {
            for component in Path::new(dir).components() {
                if matches!(
                    component,
                    Component::RootDir | Component::Prefix(_) | Component::ParentDir
                ) {
                    return Err(TaskError::InvalidDir {
                        task: name.to_owned(),
                        dir: dir.clone(),
                    });
                }
            }
        }

        let dummy_bound: BTreeMap<String, String> = arg_names
            .iter()
            .map(|k| ((*k).to_owned(), String::new()))
            .collect();
        for cmd in cmds {
            drop(render_command(name, cmd, &dummy_bound)?);
        }

        Ok(())
    }

    /// Binds positional CLI values (or `name=value` pairs) to this task's declared [`TaskArgSpec`]s.
    ///
    /// # Errors
    ///
    /// Returns [`TaskError::MissingRequiredArg`] or [`TaskError::UnexpectedArg`] if binding fails.
    pub fn bind_args(
        &self,
        task_name: &str,
        provided: &[String],
    ) -> Result<BTreeMap<String, String>, TaskError> {
        let mut bound = BTreeMap::new();
        let mut positional_idx = 0usize;

        for raw in provided {
            if let Some((key, val)) = raw.split_once('=')
                && self.args.iter().any(|a| a.name == key)
            {
                bound.insert(key.to_owned(), val.to_owned());
                continue;
            }
            while self
                .args
                .get(positional_idx)
                .is_some_and(|spec| bound.contains_key(&spec.name))
            {
                positional_idx += 1;
            }
            let Some(spec) = self.args.get(positional_idx) else {
                return Err(TaskError::UnexpectedArg {
                    task: task_name.to_owned(),
                    value: raw.clone(),
                });
            };
            bound.insert(spec.name.clone(), raw.clone());
            positional_idx += 1;
        }

        for spec in &self.args {
            if !bound.contains_key(&spec.name) {
                if let Some(ref default) = spec.default {
                    bound.insert(spec.name.clone(), default.clone());
                } else {
                    return Err(TaskError::MissingRequiredArg {
                        task: task_name.to_owned(),
                        arg: spec.name.clone(),
                    });
                }
            }
            if !spec.choices.is_empty()
                && let Some(val) = bound.get(&spec.name)
                && !spec.choices.iter().any(|c| c == val)
            {
                return Err(TaskError::InvalidArgChoice {
                    task: task_name.to_owned(),
                    arg: spec.name.clone(),
                    value: val.clone(),
                    choices: spec.choices.clone(),
                });
            }
        }

        Ok(bound)
    }
}

fn is_valid_arg_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Renders `{{name}}` placeholders in `template` using `bound_args`.
///
/// # Errors
///
/// Returns [`TaskError::UnclosedPlaceholder`] or [`TaskError::UnknownTemplateArg`] on syntax or
/// missing-variable errors.
pub fn render_command(
    task_name: &str,
    template: &str,
    bound_args: &BTreeMap<String, String>,
) -> Result<String, TaskError> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(open_idx) = rest.find("{{") {
        let Some((before, after_open_with_delim)) = rest.split_at_checked(open_idx) else {
            break;
        };
        out.push_str(before);
        let after_open = after_open_with_delim
            .strip_prefix("{{")
            .unwrap_or(after_open_with_delim);

        let Some(close_idx) = after_open.find("}}") else {
            return Err(TaskError::UnclosedPlaceholder {
                task: task_name.to_owned(),
            });
        };
        let Some((raw_key, after_close_with_delim)) = after_open.split_at_checked(close_idx) else {
            return Err(TaskError::UnclosedPlaceholder {
                task: task_name.to_owned(),
            });
        };
        let key = raw_key.trim();
        let Some(val) = bound_args.get(key) else {
            return Err(TaskError::UnknownTemplateArg {
                task: task_name.to_owned(),
                arg: key.to_owned(),
            });
        };
        out.push_str(&posix_quote(val));
        rest = after_close_with_delim
            .strip_prefix("}}")
            .unwrap_or(after_close_with_delim);
    }

    out.push_str(rest);
    Ok(out)
}

/// Validates every task in `tasks` and verifies the entire dependency graph is acyclic.
///
/// # Errors
///
/// Returns [`TaskError`] on invalid task specs, missing dependencies, or dependency cycles.
pub fn validate_task_graph(tasks: &BTreeMap<String, TaskSpec>) -> Result<(), TaskError> {
    for (name, spec) in tasks {
        spec.validate(name)?;
    }
    for (name, spec) in tasks {
        for dep in &spec.depends {
            if let Some(dep_spec) = tasks.get(dep)
                && let Some(req_arg) = dep_spec.args.iter().find(|a| a.default.is_none())
            {
                return Err(TaskError::DependencyRequiresArg {
                    task: name.clone(),
                    dependency: dep.clone(),
                    arg: req_arg.name.clone(),
                });
            }
        }
        drop(resolve_execution_order(tasks, name)?);
    }
    Ok(())
}

/// Resolves the topological execution order for `target` (dependencies first, deduplicated).
///
/// # Errors
///
/// Returns [`TaskError::UnknownTask`], [`TaskError::MissingDependency`], or [`TaskError::Cycle`].
pub fn resolve_execution_order<'a>(
    tasks: &'a BTreeMap<String, TaskSpec>,
    target: &str,
) -> Result<Vec<&'a str>, TaskError> {
    let Some((root_key, _)) = tasks.get_key_value(target) else {
        return Err(TaskError::UnknownTask(target.to_owned()));
    };

    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();
    let mut order = Vec::new();

    dfs_resolve(
        tasks,
        root_key.as_str(),
        &mut visited,
        &mut stack,
        &mut order,
    )?;
    Ok(order)
}

fn dfs_resolve<'a>(
    tasks: &'a BTreeMap<String, TaskSpec>,
    current: &'a str,
    visited: &mut BTreeSet<&'a str>,
    stack: &mut Vec<&'a str>,
    order: &mut Vec<&'a str>,
) -> Result<(), TaskError> {
    if visited.contains(current) {
        return Ok(());
    }
    if let Some(pos) = stack.iter().position(|&n| n == current) {
        let mut cycle: Vec<String> = stack
            .get(pos..)
            .unwrap_or(&[])
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        cycle.push(current.to_owned());
        return Err(TaskError::Cycle { cycle });
    }

    stack.push(current);
    if let Some(spec) = tasks.get(current) {
        for dep in &spec.depends {
            let Some((dep_key, _)) = tasks.get_key_value(dep.as_str()) else {
                return Err(TaskError::MissingDependency {
                    task: current.to_owned(),
                    dependency: dep.clone(),
                });
            };
            dfs_resolve(tasks, dep_key.as_str(), visited, stack, order)?;
        }
    }
    stack.pop();
    visited.insert(current);
    order.push(current);
    Ok(())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn make_task(deps: &[&str], cmd: &str) -> TaskSpec {
        TaskSpec {
            desc: None,
            depends: deps.iter().map(|s| (*s).to_owned()).collect(),
            run: TaskRun::Single(cmd.to_owned()),
            env: BTreeMap::new(),
            dir: None,
            args: Vec::new(),
            confirm: false,
            private: false,
        }
    }

    #[test]
    fn resolves_diamond_dag_without_duplicates() {
        let mut tasks = BTreeMap::new();
        tasks.insert("fmt".into(), make_task(&[], "cargo fmt --check"));
        tasks.insert("lint".into(), make_task(&["fmt"], "cargo clippy"));
        tasks.insert("unit".into(), make_task(&["fmt"], "cargo test"));
        tasks.insert("ci".into(), make_task(&["lint", "unit"], "echo ok"));

        validate_task_graph(&tasks).unwrap();
        let order = resolve_execution_order(&tasks, "ci").unwrap();
        assert_eq!(order, vec!["fmt", "lint", "unit", "ci"]);
    }

    #[test]
    fn detects_dependency_cycles_and_missing_deps() {
        let mut cyclic = BTreeMap::new();
        cyclic.insert("a".into(), make_task(&["b"], "echo a"));
        cyclic.insert("b".into(), make_task(&["a"], "echo b"));
        assert!(matches!(
            resolve_execution_order(&cyclic, "a"),
            Err(TaskError::Cycle { .. })
        ));

        let mut missing = BTreeMap::new();
        missing.insert("a".into(), make_task(&["nope"], "echo a"));
        assert!(matches!(
            resolve_execution_order(&missing, "a"),
            Err(TaskError::MissingDependency { .. })
        ));
    }

    #[test]
    fn binds_positional_named_and_default_args_and_renders() {
        let mut task = make_task(&[], "cargo build --profile {{profile}} --bin {{bin}}");
        task.args = vec![
            TaskArgSpec {
                name: "profile".into(),
                default: Some("debug".into()),
                desc: None,
                choices: vec!["debug".into(), "release".into()],
            },
            TaskArgSpec {
                name: "bin".into(),
                default: None,
                desc: None,
                choices: Vec::new(),
            },
        ];

        let bound = task
            .bind_args("build", &["release".into(), "malm".into()])
            .unwrap();
        let rendered = render_command("build", &task.run.commands()[0], &bound).unwrap();
        assert_eq!(rendered, "cargo build --profile 'release' --bin 'malm'");

        // Named arg followed by positional arg binds the remaining unbound arg instead of overwriting.
        let bound_mixed = task
            .bind_args("build", &["profile=release".into(), "malm".into()])
            .unwrap();
        assert_eq!(bound_mixed["profile"], "release");
        assert_eq!(bound_mixed["bin"], "malm");

        // Named arg overrides default and fills required arg; special chars are POSIX-quoted.
        let bound_named = task.bind_args("build", &["bin=$(id)".into()]).unwrap();
        let rendered_named =
            render_command("build", &task.run.commands()[0], &bound_named).unwrap();
        assert_eq!(
            rendered_named,
            "cargo build --profile 'debug' --bin '$(id)'"
        );
    }

    #[test]
    fn rejects_invalid_dir_and_deps_with_required_args() {
        let mut abs_dir = make_task(&[], "echo hi");
        abs_dir.dir = Some("/etc".into());
        assert!(matches!(
            abs_dir.validate("bad"),
            Err(TaskError::InvalidDir { .. })
        ));

        let mut parent_dir = make_task(&[], "echo hi");
        parent_dir.dir = Some("../escape".into());
        assert!(matches!(
            parent_dir.validate("bad"),
            Err(TaskError::InvalidDir { .. })
        ));

        let mut req = make_task(&[], "echo {{x}}");
        req.args = vec![TaskArgSpec {
            name: "x".into(),
            default: None,
            desc: None,
            choices: Vec::new(),
        }];
        let mut tasks = BTreeMap::new();
        tasks.insert("req".into(), req);
        tasks.insert("caller".into(), make_task(&["req"], "echo ok"));
        assert!(matches!(
            validate_task_graph(&tasks),
            Err(TaskError::DependencyRequiresArg { .. })
        ));

        let mut bad_choice = make_task(&[], "echo {{mode}}");
        bad_choice.args = vec![TaskArgSpec {
            name: "mode".into(),
            default: Some("bogus".into()),
            desc: None,
            choices: vec!["continue".into(), "status".into()],
        }];
        assert!(matches!(
            bad_choice.validate("sb"),
            Err(TaskError::InvalidArgChoice { .. })
        ));
        bad_choice.args[0].default = Some("continue".into());
        assert!(bad_choice.validate("sb").is_ok());
        assert!(matches!(
            bad_choice.bind_args("sb", &["nope".into()]),
            Err(TaskError::InvalidArgChoice { .. })
        ));
    }

    proptest! {
        #[test]
        fn proptest_random_dag_resolves_topologically_without_duplicates(
            node_count in 1_usize..=10,
            edges in prop::collection::vec((0_usize..10, 0_usize..10), 0..=25),
        ) {
            let names: Vec<String> = (0..node_count).map(|i| format!("t{i}")).collect();
            let mut dep_lists: Vec<Vec<String>> = vec![Vec::new(); node_count];
            for (from, to) in edges {
                let u = from % node_count;
                let v = to % node_count;
                // Only add edges u -> v where v < u so the graph is guaranteed acyclic.
                if v < u {
                    dep_lists[u].push(names[v].clone());
                }
            }

            let mut tasks = BTreeMap::new();
            for (idx, name) in names.iter().enumerate() {
                let deps: Vec<&str> = dep_lists[idx].iter().map(String::as_str).collect();
                tasks.insert(name.clone(), make_task(&deps, "echo ok"));
            }

            prop_assert!(validate_task_graph(&tasks).is_ok());

            for target in &names {
                let order = resolve_execution_order(&tasks, target).unwrap();
                prop_assert_eq!(order.last().copied(), Some(target.as_str()));

                let mut seen = BTreeSet::new();
                for &node in &order {
                    prop_assert!(seen.insert(node), "duplicate task {node} in order");
                    for dep in &tasks[node].depends {
                        prop_assert!(
                            seen.contains(dep.as_str()),
                            "dep {dep} did not run before {node}"
                        );
                    }
                }
            }
        }

        #[test]
        fn proptest_cyclic_graph_always_reports_closed_cycle(
            node_count in 2_usize..=8,
            cycle_len in 2_usize..=8,
        ) {
            let len = cycle_len.min(node_count);
            let mut tasks = BTreeMap::new();
            for i in 0..node_count {
                let dep = if i < len {
                    vec![format!("t{}", (i + 1) % len)]
                } else {
                    vec!["t0".to_owned()]
                };
                let dep_refs: Vec<&str> = dep.iter().map(String::as_str).collect();
                tasks.insert(format!("t{i}"), make_task(&dep_refs, "echo ok"));
            }

            let err = resolve_execution_order(&tasks, "t0").unwrap_err();
            let TaskError::Cycle { cycle } = err else {
                prop_assert!(false, "expected Cycle, got {err:?}");
                unreachable!();
            };
            prop_assert!(cycle.len() >= 2);
            prop_assert_eq!(cycle.first(), cycle.last());
        }

        #[test]
        fn proptest_render_command_never_recursively_expands_values(
            val_a in "\\PC{0,32}",
            val_b in "\\PC{0,32}",
        ) {
            // Even if val_a contains `{{b}}` or shell metacharacters, rendering must substitute
            // each placeholder once and POSIX-quote the value literally.
            let injected_a = format!("{val_a}{{{{b}}}}");
            let bound = BTreeMap::from([
                ("a".to_owned(), injected_a.clone()),
                ("b".to_owned(), val_b.clone()),
            ]);
            let rendered = render_command("t", "cmd {{a}} {{b}}", &bound).unwrap();
            let expected = format!(
                "cmd {} {}",
                posix_quote(&injected_a),
                posix_quote(&val_b)
            );
            prop_assert_eq!(rendered, expected);
        }
    }
}
