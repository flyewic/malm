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
}
