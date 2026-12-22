//! End-to-end tests that run the `malm` binary against a seeded index and a fake `nix-store`.
#![cfg(all(unix, target_os = "linux"))]

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::io::Read as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};

    use tempfile::TempDir;

    /// Accepts `--realise <paths> [--add-root <link>]` and links the root to an existing directory.
    const FAKE_NIX_STORE: &str = r#"#!/bin/sh
while [ $# -gt 0 ]; do
  if [ "$1" = --add-root ]; then ln -sfn / "$2"; shift; fi
  shift
done
"#;

    struct Sandbox {
        tmp: TempDir,
    }

    impl Sandbox {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let bin = tmp.path().join("bin");
            let index = tmp.path().join("cache/index/nixhub");
            for dir in [&bin, &index, &tmp.path().join("project")] {
                fs::create_dir_all(dir).unwrap();
            }
            let nix_store = bin.join("nix-store");
            fs::write(&nix_store, FAKE_NIX_STORE).unwrap();
            fs::set_permissions(&nix_store, fs::Permissions::from_mode(0o755)).unwrap();

            let platform = format!("{}-linux", std::env::consts::ARCH);
            let commit = "a".repeat(40);
            let releases: Vec<String> = (0..20_000)
                .map(|minor| {
                    format!(
                        r#"{{"version":"1.{minor}","platforms":[{{"system":"{platform}","attribute_path":"demo","commit_hash":"{commit}","outputs":[{{"name":"out","path":"/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-demo","default":true}}]}}]}}"#
                    )
                })
                .collect();
            let record = format!(r#"{{"name":"demo","releases":[{}]}}"#, releases.join(","));
            fs::write(index.join("demo.json"), record).unwrap();
            Self { tmp }
        }

        fn project(&self) -> PathBuf {
            self.tmp.path().join("project")
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = self.program(env!("CARGO_BIN_EXE_malm"));
            command.args(args);
            command
        }

        /// Builds a command that can't see the real user's config or cache.
        fn program(&self, program: &str) -> Command {
            let root = self.tmp.path();
            let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
            let path = format!("{}:{base_path}", root.join("bin").display());
            let mut command = Command::new(program);
            command
                .current_dir(self.project())
                .env("PATH", path)
                .env("HOME", root)
                .env("MALM_CONFIG_DIR", root.join("config"))
                .env("MALM_CACHE_DIR", root.join("cache"))
                .env_remove("__MALM_HASH")
                .env_remove("__MALM_DIFF");
            command
        }

        fn run(&self, args: &[&str]) -> Output {
            self.command(args).output().unwrap()
        }
    }

    fn write_config(dir: &Path, body: &str) {
        fs::write(dir.join("malm.toml"), body).unwrap();
    }

    #[test]
    fn x_hands_over_signals_exit_codes_and_raw_arguments() {
        let sandbox = Sandbox::new();
        let killed = sandbox.run(&["x", "demo", "--", "sh", "-c", "kill -TERM $$"]);
        assert_eq!(killed.status.signal(), Some(15));
        let failed = sandbox.run(&["x", "demo", "--", "sh", "-c", "exit 7"]);
        assert_eq!(failed.status.code(), Some(7));
        let missing = sandbox.run(&["x", "demo", "--", "no-such-command"]);
        assert_eq!(missing.status.code(), Some(127));

        let raw = sandbox
            .command(&["x", "demo", "--", "printf", "%s"])
            .arg(OsStr::from_bytes(b"a\xff"))
            .output()
            .unwrap();
        assert_eq!(raw.stdout, b"a\xff");
    }

    #[test]
    fn a_closed_pipe_is_not_an_error() {
        let sandbox = Sandbox::new();
        let mut child = sandbox
            .command(&["versions", "demo"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut first = [0_u8; 1];
        let mut stdout = child.stdout.take().unwrap();
        stdout.read_exact(&mut first).unwrap();
        drop(stdout);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stderr, b"");
    }

    #[test]
    fn install_works_and_typos_fail() {
        let sandbox = Sandbox::new();
        write_config(&sandbox.project(), "[tools]\ndemo = \"1\"\n");
        assert!(sandbox.run(&["install"]).status.success());
        assert!(!sandbox.run(&["remove", "demmo"]).status.success());
        assert!(!sandbox.run(&["update", "demmo"]).status.success());
    }

    #[test]
    fn activate_works_in_a_deleted_directory() {
        let sandbox = Sandbox::new();
        let gone = sandbox.tmp.path().join("gone");
        fs::create_dir(&gone).unwrap();
        let script = format!(
            "cd '{0}' && rmdir '{0}' && '{1}' activate zsh && '{1}' hook-env --shell zsh",
            gone.display(),
            env!("CARGO_BIN_EXE_malm")
        );
        let output = sandbox
            .program("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("_malm_hook"));
    }

    #[test]
    fn dynamic_completions_work_for_toml_and_luau() {
        let sandbox = Sandbox::new();
        write_config(
            &sandbox.project(),
            r#"
[settings]
default_task = "build"

[tools]
demo = "1"

[libraries]
zlib = "1.3"

[tasks.build]
run = "echo build"

[tasks.deploy]
desc = "Deploy service"
run = "echo {{env}} {{region}}"
args = [
    { name = "env", desc = "Target env", choices = ["staging", "prod"] },
    { name = "region", choices = ["us", "eu"] },
]

[tasks._secret]
private = true
run = "echo secret"
"#,
        );

        let tasks = sandbox.run(&["__complete", "tasks"]);
        assert!(tasks.status.success(), "{tasks:?}");
        let tasks_out = String::from_utf8_lossy(&tasks.stdout);
        assert!(tasks_out.contains("build\tdefault task\n"), "{tasks_out}");
        assert!(
            tasks_out.contains("deploy\tDeploy service\n"),
            "{tasks_out}"
        );
        assert!(!tasks_out.contains("_secret"), "{tasks_out}");

        let arg0 = sandbox.run(&["__complete", "task-args", "deploy", "--cur", "", "--"]);
        assert!(arg0.status.success(), "{arg0:?}");
        let arg0_out = String::from_utf8_lossy(&arg0.stdout);
        assert!(arg0_out.contains("staging\tTarget env\n"), "{arg0_out}");
        assert!(arg0_out.contains("prod\tTarget env\n"), "{arg0_out}");

        let arg1 = sandbox.run(&[
            "__complete",
            "task-args",
            "deploy",
            "--cur",
            "",
            "--",
            "staging",
        ]);
        assert!(arg1.status.success(), "{arg1:?}");
        let arg1_out = String::from_utf8_lossy(&arg1.stdout);
        assert!(arg1_out.contains("us\tregion\n"), "{arg1_out}");
        assert!(arg1_out.contains("eu\tregion\n"), "{arg1_out}");

        let named = sandbox.run(&["__complete", "task-args", "deploy", "--cur", "env=", "--"]);
        assert!(named.status.success(), "{named:?}");
        let named_out = String::from_utf8_lossy(&named.stdout);
        assert!(
            named_out.contains("env=staging\tTarget env\n"),
            "{named_out}"
        );

        let pkgs = sandbox.run(&["__complete", "packages"]);
        assert!(pkgs.status.success(), "{pkgs:?}");
        let pkgs_out = String::from_utf8_lossy(&pkgs.stdout);
        assert!(pkgs_out.contains("demo\ttool (1)\n"), "{pkgs_out}");
        assert!(pkgs_out.contains("zlib\tlibrary (1.3)\n"), "{pkgs_out}");

        let tools_only = sandbox.run(&["__complete", "packages", "--tool"]);
        let tools_out = String::from_utf8_lossy(&tools_only.stdout);
        assert!(tools_out.contains("demo\ttool (1)\n"), "{tools_out}");
        assert!(!tools_out.contains("zlib"), "{tools_out}");

        let libs_only = sandbox.run(&["__complete", "packages", "--lib"]);
        let libs_out = String::from_utf8_lossy(&libs_only.stdout);
        assert!(libs_out.contains("zlib\tlibrary (1.3)\n"), "{libs_out}");
        assert!(!libs_out.contains("demo"), "{libs_out}");

        // Also verify malm.luau works identically.
        fs::remove_file(sandbox.project().join("malm.toml")).unwrap();
        fs::write(
            sandbox.project().join("malm.luau"),
            r#"
return {
    tools = { demo = "1" },
    tasks = {
        fmt = { desc = "Format code", run = "echo fmt" },
    },
}
"#,
        )
        .unwrap();
        let luau_tasks = sandbox.run(&["__complete", "tasks"]);
        assert!(luau_tasks.status.success(), "{luau_tasks:?}");
        assert_eq!(
            String::from_utf8_lossy(&luau_tasks.stdout),
            "fmt\tFormat code\n"
        );

        // Broken configs must fail silently on Tab completion.
        fs::write(sandbox.project().join("malm.luau"), "return { broken = ").unwrap();
        let broken = sandbox.run(&["__complete", "tasks"]);
        assert!(broken.status.success(), "{broken:?}");
        assert_eq!(broken.stdout, b"");
        assert_eq!(broken.stderr, b"");
    }

    #[test]
    fn completion_scripts_pass_shell_syntax_check() {
        let sandbox = Sandbox::new();
        for (shell, checker) in [("bash", "bash"), ("zsh", "zsh"), ("fish", "fish")] {
            let script = sandbox.run(&["completions", shell]);
            assert!(script.status.success(), "{script:?}");
            let path = sandbox.tmp.path().join(format!("malm.{shell}"));
            fs::write(&path, &script.stdout).unwrap();
            let Ok(check) = Command::new(checker).arg("-n").arg(&path).output() else {
                continue;
            };
            assert!(
                check.status.success(),
                "{shell} syntax check failed: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }
}
