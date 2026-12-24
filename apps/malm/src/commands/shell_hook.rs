//! Shell integration and completion subcommands: `activate`, `completions`, `__complete`, `hook-env`.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::Path;
use std::process::ExitCode;

use malm_core::lockfile::PackageKind;
use malm_core::shell::{Shell, render_activate};
use malm_core::task::TaskArgSpec;
use malm_engine::TaskVisibility;

use super::ephemeral::{ProcessEnv, validate_path_utf8};
use super::{Command, CommandContext, current_dir, cwd_or_root};
use crate::cli::{CompleteKind, render_completions};
use crate::output::{Result, engine_err_to_report, write_raw_out, yellow};

pub(super) fn cmd_activate(shell: Shell) -> Result<ExitCode> {
    let exe = env::args()
        .next()
        .filter(|arg| Path::new(arg).is_absolute())
        .or_else(|| {
            env::current_exe()
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
        })
        .unwrap_or_else(|| "malm".to_owned());
    write_raw_out(render_activate(shell, &exe).as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

pub(super) fn cmd_completions(shell: Shell) -> Result<ExitCode> {
    write_raw_out(render_completions(shell).as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

impl Command for CompleteKind {
    fn execute(&self, ctx: &CommandContext<'_>) -> Result<ExitCode> {
        let Ok(cwd) = current_dir() else {
            return Ok(ExitCode::SUCCESS);
        };
        let mut out = String::new();
        match self {
            Self::Tasks => {
                if let Ok(tasks) = ctx.engine.list_tasks(&cwd, TaskVisibility::PublicOnly) {
                    for task in tasks {
                        let desc = task
                            .desc
                            .as_deref()
                            .or(task.default.then_some("default task"));
                        write_completion_line(&mut out, &task.name, desc);
                    }
                }
            }
            Self::TaskArgs { task, cur, prior } => {
                if let Ok(tasks) = ctx.engine.list_tasks(&cwd, TaskVisibility::IncludePrivate)
                    && let Some(found) = tasks.into_iter().find(|t| t.name == *task)
                {
                    for (value, desc) in complete_task_args(&found.args, cur, prior) {
                        write_completion_line(&mut out, &value, desc.as_deref());
                    }
                }
            }
            Self::Packages { tool, lib } => {
                if let Ok(packages) = ctx.engine.list_packages(&cwd) {
                    let mut entries: BTreeMap<String, String> = BTreeMap::new();
                    for pkg in packages {
                        if *tool && !*lib && pkg.kind != PackageKind::Tool {
                            continue;
                        }
                        if *lib && !*tool && pkg.kind != PackageKind::Library {
                            continue;
                        }
                        let kind_label = match pkg.kind {
                            PackageKind::Tool => "tool",
                            PackageKind::Library => "library",
                        };
                        entries
                            .entry(pkg.name)
                            .or_insert_with(|| format!("{kind_label} ({})", pkg.requested));
                    }
                    for (name, desc) in entries {
                        write_completion_line(&mut out, &name, Some(&desc));
                    }
                }
            }
        }
        write_raw_out(out.as_bytes())?;
        Ok(ExitCode::SUCCESS)
    }
}

pub(super) fn cmd_hook_env(ctx: &CommandContext<'_>, shell: Shell) -> Result<ExitCode> {
    validate_path_utf8()?;
    // In a deleted directory no project applies, so let the hook revert whatever is active.
    let cwd = cwd_or_root();
    let output = ctx
        .engine
        .hook_env(&cwd, shell, &ProcessEnv, &|message| {
            anstream::eprintln!("{message}");
        })
        .map_err(engine_err_to_report)?;
    if let Some(notice) = output.notice {
        let y = yellow();
        anstream::eprintln!("{y}{notice}{y:#}");
    }
    write_raw_out(output.script.as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

fn complete_task_args(
    args: &[TaskArgSpec],
    cur: &str,
    prior: &[String],
) -> Vec<(String, Option<String>)> {
    if let Some((key, _)) = cur.split_once('=') {
        let Some(spec) = args.iter().find(|a| a.name == key) else {
            return Vec::new();
        };
        return spec
            .choices
            .iter()
            .map(|choice| (format!("{key}={choice}"), spec.desc.clone()))
            .collect();
    }

    let mut bound: BTreeSet<&str> = BTreeSet::new();
    let mut positional_idx = 0usize;
    for raw in prior {
        if let Some((key, _)) = raw.split_once('=')
            && args.iter().any(|a| a.name == key)
        {
            bound.insert(key);
            continue;
        }
        while args
            .get(positional_idx)
            .is_some_and(|spec| bound.contains(spec.name.as_str()))
        {
            positional_idx += 1;
        }
        if let Some(spec) = args.get(positional_idx) {
            bound.insert(spec.name.as_str());
            positional_idx += 1;
        }
    }
    while args
        .get(positional_idx)
        .is_some_and(|spec| bound.contains(spec.name.as_str()))
    {
        positional_idx += 1;
    }

    let Some(spec) = args.get(positional_idx) else {
        return Vec::new();
    };
    let desc = spec.desc.clone().or_else(|| Some(spec.name.clone()));
    spec.choices
        .iter()
        .map(|choice| (choice.clone(), desc.clone()))
        .collect()
}

fn write_completion_line(out: &mut String, value: &str, desc: Option<&str>) {
    let clean_val = sanitize_completion_field(value);
    if clean_val.is_empty() {
        return;
    }
    out.push_str(&clean_val);
    if let Some(raw_desc) = desc {
        let clean_desc = sanitize_completion_field(raw_desc);
        if !clean_desc.is_empty() {
            out.push('\t');
            out.push_str(&clean_desc);
        }
    }
    out.push('\n');
}

fn sanitize_completion_field(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use malm_core::task::TaskArgSpec;

    use super::complete_task_args;

    fn sample_args() -> Vec<TaskArgSpec> {
        vec![
            TaskArgSpec {
                name: "env".to_owned(),
                default: None,
                desc: Some("Target environment".to_owned()),
                choices: vec!["staging".to_owned(), "prod".to_owned()],
            },
            TaskArgSpec {
                name: "region".to_owned(),
                default: Some("us".to_owned()),
                desc: None,
                choices: vec!["us".to_owned(), "eu".to_owned()],
            },
        ]
    }

    #[test]
    fn complete_task_args_positional_and_named() {
        let args = sample_args();
        let first = complete_task_args(&args, "", &[]);
        assert_eq!(
            first,
            vec![
                ("staging".to_owned(), Some("Target environment".to_owned())),
                ("prod".to_owned(), Some("Target environment".to_owned())),
            ]
        );

        let second = complete_task_args(&args, "", &["prod".to_owned()]);
        assert_eq!(
            second,
            vec![
                ("us".to_owned(), Some("region".to_owned())),
                ("eu".to_owned(), Some("region".to_owned())),
            ]
        );

        let named = complete_task_args(&args, "env=s", &[]);
        assert_eq!(
            named,
            vec![
                (
                    "env=staging".to_owned(),
                    Some("Target environment".to_owned())
                ),
                ("env=prod".to_owned(), Some("Target environment".to_owned())),
            ]
        );

        let after_named = complete_task_args(&args, "", &["env=prod".to_owned()]);
        assert_eq!(
            after_named,
            vec![
                ("us".to_owned(), Some("region".to_owned())),
                ("eu".to_owned(), Some("region".to_owned())),
            ]
        );
    }
}
