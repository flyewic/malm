//! Lean, zero-dependency command-line parser and shell completion scripts for `malm`.

mod completions;
mod help;
mod parse;
mod subcommands;
mod types;

pub(crate) use completions::render_completions;
pub(crate) use parse::parse_args;
pub(crate) use types::{
    CacheAction, CleanArgs, Commands, CompleteKind, EphemeralArgs, ParseOutcome, RunArgs,
};

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::types::Cli;
    use super::{Commands, CompleteKind, ParseOutcome, parse_args};

    fn parse(args: &[&str]) -> crate::output::Result<Cli> {
        match parse_args(args.iter().map(OsString::from))? {
            ParseOutcome::Run(cli) => Ok(cli),
            ParseOutcome::Print(text) => Err(crate::output::AppError::msg(text)),
        }
    }

    #[test]
    fn parses_skill_and_json_flags() {
        let skill = parse(&["malm", "--skill"]).unwrap();
        assert!(skill.skill);
        assert!(skill.command.is_none());

        assert!(parse(&["malm", "--skill", "--json"]).is_err());
        assert!(parse(&["malm", "--skill", "doctor"]).is_err());

        let doctor_json = parse(&["malm", "--json", "doctor"]).unwrap();
        assert!(doctor_json.json);
        assert!(doctor_json.command.is_some());

        let trailing_json = parse(&["malm", "doctor", "--json"]).unwrap();
        assert!(trailing_json.json);
    }

    #[test]
    fn parses_subcommands_flags_and_errors() {
        use malm_core::shell::Shell;

        assert!(matches!(
            parse_args(["malm", "--help"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.contains("Usage: malm")
        ));
        assert!(matches!(
            parse_args(["malm", "-V"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.starts_with("malm ")
        ));

        let hook = parse(&["malm", "hook-env", "--shell=zsh"]).unwrap();
        assert!(matches!(
            hook.command,
            Some(Commands::HookEnv { shell: Shell::Zsh })
        ));

        let clean = parse(&[
            "malm",
            "clean",
            "--dry-run",
            "--stale",
            "--older-than=7d",
            "--repo",
            "/a",
            "--repo=/b",
            "--ignore=/c",
            "--nix-gc",
        ])
        .unwrap();
        match clean.command {
            Some(Commands::Clean(args)) => {
                assert!(args.dry_run && args.stale && args.nix_gc);
                assert_eq!(args.older_than.as_deref(), Some("7d"));
                assert_eq!(args.repos, vec!["/a", "/b"]);
                assert_eq!(args.ignore, vec!["/c"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let search = parse(&["malm", "search", "--backend=nix", "--", "-foo"]).unwrap();
        assert!(matches!(
            search.command,
            Some(Commands::Search { query, backend })
                if query == "-foo" && backend.as_deref() == Some("nix")
        ));

        assert!(parse(&["malm", "remove", "--tool", "--lib", "rg"]).is_err());
        assert!(parse(&["malm", "use"]).is_err());
        assert!(parse(&["malm", "x", "rg"]).is_err());
        assert!(parse(&["malm", "cache", "unknown"]).is_err());
    }

    #[test]
    fn parses_tasks_list_and_help_commands() {
        let init_luau = parse(&["malm", "init", "--luau"]).unwrap();
        assert!(matches!(
            init_luau.command,
            Some(Commands::Init {
                luau: true,
                flake: None,
            })
        ));

        let run_cmd = parse(&[
            "malm",
            "run",
            "--dry-run",
            "--yes",
            "--no-deps",
            "build",
            "release",
            "--",
            "--nocapture",
        ])
        .unwrap();
        match run_cmd.command {
            Some(Commands::Run(args)) => {
                assert_eq!(args.task.as_deref(), Some("build"));
                assert_eq!(args.args, vec!["release"]);
                assert!(args.dry_run && args.yes && args.no_deps);
                assert_eq!(args.passthrough, vec![OsString::from("--nocapture")]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let default_run = parse(&["malm", "run", "--dry-run", "--", "--flag"]).unwrap();
        match default_run.command {
            Some(Commands::Run(args)) => {
                assert!(args.task.is_none());
                assert!(args.dry_run);
                assert_eq!(args.args, Vec::<String>::new());
                assert_eq!(args.passthrough, vec![OsString::from("--flag")]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let tasks_all = parse(&["malm", "tasks", "--all", "--json"]).unwrap();
        assert!(tasks_all.json);
        assert!(matches!(
            tasks_all.command,
            Some(Commands::Tasks { all: true })
        ));
        assert!(matches!(
            parse(&["malm", "check"]).unwrap().command,
            Some(Commands::Check)
        ));
        assert!(matches!(
            parse(&["malm", "types"]).unwrap().command,
            Some(Commands::Types { setup: false })
        ));
        assert!(matches!(
            parse(&["malm", "types", "--setup"]).unwrap().command,
            Some(Commands::Types { setup: true })
        ));
        assert!(matches!(
            parse(&["malm", "explain"]).unwrap().command,
            Some(Commands::Explain { topic: None })
        ));
        let explain_topic = parse(&["malm", "explain", "ctx.fs", "--json"]).unwrap();
        assert!(explain_topic.json);
        assert!(matches!(
            explain_topic.command,
            Some(Commands::Explain { topic }) if topic.as_deref() == Some("ctx.fs")
        ));
        assert!(matches!(
            parse(&["malm", "list"]).unwrap().command,
            Some(Commands::List)
        ));
        assert!(matches!(
            parse(&["malm", "ls", "--json"]).unwrap().command,
            Some(Commands::List)
        ));
        assert!(matches!(
            parse_args(["malm", "help"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.starts_with("Usage: malm")
        ));
        assert!(matches!(
            parse_args(["malm", "help", "run"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.starts_with("Usage: malm run")
        ));
    }

    #[test]
    fn parses_internal_complete_subcommand() {
        assert!(matches!(
            parse(&["malm", "__complete", "tasks"]).unwrap().command,
            Some(Commands::Complete(CompleteKind::Tasks))
        ));
        assert!(matches!(
            parse(&["malm", "__complete", "packages", "--tool"])
                .unwrap()
                .command,
            Some(Commands::Complete(CompleteKind::Packages {
                tool: true,
                lib: false,
            }))
        ));
        assert!(matches!(
            parse(&[
                "malm",
                "__complete",
                "task-args",
                "deploy",
                "--cur",
                "env=",
                "--",
                "region=us",
            ])
            .unwrap()
            .command,
            Some(Commands::Complete(CompleteKind::TaskArgs {
                task,
                cur,
                prior,
            })) if task == "deploy" && cur == "env=" && prior == ["region=us"]
        ));
    }

    #[test]
    fn parses_flake_flags_for_init_shell_and_x() {
        assert!(matches!(
            parse(&["malm", "init", "--flake"]).unwrap().command,
            Some(Commands::Init {
                luau: false,
                flake: Some(ref f),
            }) if f == ".#default"
        ));
        assert!(matches!(
            parse(&["malm", "init", "--luau", "--flake=.#dev"]).unwrap().command,
            Some(Commands::Init {
                luau: true,
                flake: Some(ref f),
            }) if f == ".#dev"
        ));
        assert!(matches!(
            parse(&["malm", "shell", "--flake", ".#default", "--shell-hook"])
                .unwrap()
                .command,
            Some(Commands::Shell(ref args))
                if args.specs.is_empty()
                    && args.flake.as_deref() == Some(".#default")
                    && args.shell_hook
        ));
        assert!(matches!(
            parse(&["malm", "x", "--flake=.#dev", "--", "cargo", "test"])
                .unwrap()
                .command,
            Some(Commands::X { ref env, ref cmd })
                if env.specs.is_empty()
                    && env.flake.as_deref() == Some(".#dev")
                    && !env.shell_hook
                    && cmd == &["cargo", "test"]
        ));
        assert!(parse(&["malm", "init", "--flake=.#default", "extra"]).is_err());
        assert!(parse(&["malm", "init", "--flake", "--luau", "extra"]).is_err());
    }
}
