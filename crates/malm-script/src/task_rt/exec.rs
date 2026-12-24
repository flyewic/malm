//! Process execution, environment lookup, and host process probes for `malm.luau` tasks.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use ruau_vm::{
    FromLua as _, IntoLuaMulti as _, ModuleBinding, MultiValue, RuntimeError, Scope, ScopedValue,
    Table, borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};

use super::TaskRuntime;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FailureMode {
    FailOnError,
    AllowFail,
}

enum CommandInput {
    Shell(String),
    Argv(Vec<String>),
}

struct ExecSpec {
    cmd: CommandInput,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    stdin: Option<String>,
}

impl TaskRuntime {
    fn build_command(&self, spec: &ExecSpec) -> Result<Command, RuntimeError> {
        let mut command = match &spec.cmd {
            CommandInput::Shell(script) => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(script);
                c
            }
            CommandInput::Argv(argv) => {
                let Some((prog, rest)) = argv.split_first() else {
                    return Err(RuntimeError::external("exec command array cannot be empty"));
                };
                let mut c = Command::new(prog);
                c.args(rest);
                c
            }
        };
        let work_dir = spec
            .cwd
            .as_deref()
            .map_or_else(|| self.cwd.clone(), |raw| self.resolve_path(raw));
        command.current_dir(work_dir);
        command.env_clear();
        command.envs(&self.env);
        command.envs(&spec.env);
        Ok(command)
    }

    fn exec(&self, spec: &ExecSpec, mode: FailureMode) -> Result<i64, RuntimeError> {
        let mut command = self.build_command(spec)?;
        if self.json_mode {
            command.stdout(Stdio::from(io::stderr()));
        }
        let status = if let Some(ref input) = spec.stdin {
            command.stdin(Stdio::piped());
            let mut child = command
                .spawn()
                .map_err(|err| RuntimeError::external(format!("failed to spawn command: {err}")))?;
            let child_stdin = child.stdin.take();
            let (write_res, wait_res) = std::thread::scope(|s| {
                let writer = s.spawn(move || -> io::Result<()> {
                    if let Some(mut stdin) = child_stdin {
                        match stdin.write_all(input.as_bytes()) {
                            Ok(()) => Ok(()),
                            Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
                            Err(err) => Err(err),
                        }
                    } else {
                        Ok(())
                    }
                });
                let wait_res = child.wait();
                let write_res = writer
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("stdin writer thread panicked")));
                (write_res, wait_res)
            });
            let status = wait_res.map_err(|err| {
                RuntimeError::external(format!("failed to wait on command: {err}"))
            })?;
            write_res.map_err(|err| {
                RuntimeError::external(format!("failed to write command stdin: {err}"))
            })?;
            status
        } else {
            command
                .status()
                .map_err(|err| RuntimeError::external(format!("failed to spawn command: {err}")))?
        };
        let code = i64::from(status.code().unwrap_or(1));
        if !status.success() && mode == FailureMode::FailOnError {
            return Err(RuntimeError::external(format!(
                "command exited with status {code}"
            )));
        }
        Ok(code)
    }

    fn capture(
        &self,
        spec: &ExecSpec,
        mode: FailureMode,
    ) -> Result<(i64, String, String), RuntimeError> {
        let mut command = self.build_command(spec)?;
        let output = if let Some(ref input) = spec.stdin {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command
                .spawn()
                .map_err(|err| RuntimeError::external(format!("failed to spawn command: {err}")))?;
            let child_stdin = child.stdin.take();
            let (write_res, out_res) = std::thread::scope(|s| {
                let writer = s.spawn(move || -> io::Result<()> {
                    if let Some(mut stdin) = child_stdin {
                        match stdin.write_all(input.as_bytes()) {
                            Ok(()) => Ok(()),
                            Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
                            Err(err) => Err(err),
                        }
                    } else {
                        Ok(())
                    }
                });
                let out_res = child.wait_with_output();
                let write_res = writer
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("stdin writer thread panicked")));
                (write_res, out_res)
            });
            let output = out_res.map_err(|err| {
                RuntimeError::external(format!("failed to wait on command: {err}"))
            })?;
            write_res.map_err(|err| {
                RuntimeError::external(format!("failed to write command stdin: {err}"))
            })?;
            output
        } else {
            command
                .output()
                .map_err(|err| RuntimeError::external(format!("failed to spawn command: {err}")))?
        };
        let code = i64::from(output.status.code().unwrap_or(1));
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() && mode == FailureMode::FailOnError {
            let detail = stderr.trim();
            let msg = if detail.is_empty() {
                format!("command exited with status {code}")
            } else {
                format!("command exited with status {code}: {detail}")
            };
            return Err(RuntimeError::external(msg));
        }
        Ok((code, stdout, stderr))
    }

    fn which(&self, program: &str) -> Option<String> {
        if program.is_empty() {
            return None;
        }
        let candidate = Path::new(program);
        if candidate.components().count() > 1 {
            let resolved = self.resolve_path(program);
            return is_executable_file(&resolved).then(|| resolved.to_string_lossy().into_owned());
        }
        let path_env = self.env.get("PATH")?;
        for dir in std::env::split_paths(path_env) {
            let base = if dir.as_os_str().is_empty() {
                self.cwd.as_path()
            } else {
                dir.as_path()
            };
            let full = base.join(program);
            if is_executable_file(&full) {
                return Some(full.to_string_lossy().into_owned());
            }
        }
        None
    }
}

fn decode_cmd<'s>(scope: &Scope<'s>, val: ScopedValue<'s>) -> Result<ExecSpec, RuntimeError> {
    if matches!(val, ScopedValue::String(_)) {
        return Ok(ExecSpec {
            cmd: CommandInput::Shell(String::from_lua(val, scope)?),
            cwd: None,
            env: BTreeMap::new(),
            stdin: None,
        });
    }
    if let ScopedValue::Table(tbl) = val {
        let cmd_field: ScopedValue<'s> = tbl.get(scope, "cmd")?;
        if !matches!(cmd_field, ScopedValue::Nil) {
            let cmd = decode_raw_cmd(scope, cmd_field)?;
            let cwd_val: ScopedValue<'s> = tbl.get(scope, "cwd")?;
            let cwd = if matches!(cwd_val, ScopedValue::Nil) {
                None
            } else {
                Some(String::from_lua(cwd_val, scope)?)
            };
            let stdin_val: ScopedValue<'s> = tbl.get(scope, "stdin")?;
            let stdin = if matches!(stdin_val, ScopedValue::Nil) {
                None
            } else {
                Some(String::from_lua(stdin_val, scope)?)
            };
            let env_val: ScopedValue<'s> = tbl.get(scope, "env")?;
            let mut env = BTreeMap::new();
            if let ScopedValue::Table(env_tbl) = env_val {
                for (k, v) in env_tbl.pairs(scope)? {
                    let key = String::from_lua(k, scope)?;
                    let val_s = String::from_lua(v, scope)?;
                    env.insert(key, val_s);
                }
            } else if !matches!(env_val, ScopedValue::Nil) {
                return Err(RuntimeError::external(format!(
                    "exec opts.env must be table, got {}",
                    env_val.type_name()
                )));
            }
            return Ok(ExecSpec {
                cmd,
                cwd,
                env,
                stdin,
            });
        }
        return Ok(ExecSpec {
            cmd: decode_raw_cmd(scope, ScopedValue::Table(tbl))?,
            cwd: None,
            env: BTreeMap::new(),
            stdin: None,
        });
    }
    Err(RuntimeError::external(format!(
        "exec expects string, {{ string }}, or ExecOpts table, got {}",
        val.type_name()
    )))
}

fn decode_raw_cmd<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
) -> Result<CommandInput, RuntimeError> {
    if matches!(val, ScopedValue::String(_)) {
        return Ok(CommandInput::Shell(String::from_lua(val, scope)?));
    }
    if let ScopedValue::Table(tbl) = val {
        let mut argv = Vec::new();
        let mut idx = 1i64;
        loop {
            let item: ScopedValue<'s> = tbl.get(scope, idx)?;
            if matches!(item, ScopedValue::Nil) {
                break;
            }
            if matches!(item, ScopedValue::String(_)) {
                argv.push(String::from_lua(item, scope)?);
            } else {
                return Err(RuntimeError::external(format!(
                    "exec argv element {idx} must be string, got {}",
                    item.type_name()
                )));
            }
            idx += 1;
        }
        return Ok(CommandInput::Argv(argv));
    }
    Err(RuntimeError::external(format!(
        "exec cmd expects string or {{ string }}, got {}",
        val.type_name()
    )))
}

pub(super) fn install_exec_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_env = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_env",
        ModuleBinding::Global,
        move |_scope, name: String| Ok(rt_env.env.get(&name).cloned()),
    );

    let rt_which = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_which",
        ModuleBinding::Global,
        move |_scope, program: String| Ok(rt_which.which(&program)),
    );

    let rt_exec = Arc::clone(rt);
    builder.scoped_function(
        "__malm_exec",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let parsed = decode_cmd(scope, val)?;
            let code = rt_exec.exec(&parsed, FailureMode::FailOnError)?;
            code.into_lua_multi(scope)
        }),
    );

    let rt_try_exec = Arc::clone(rt);
    builder.scoped_function(
        "__malm_try_exec",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let parsed = decode_cmd(scope, val)?;
            let code = rt_try_exec.exec(&parsed, FailureMode::AllowFail)?;
            code.into_lua_multi(scope)
        }),
    );

    let rt_cap = Arc::clone(rt);
    builder.scoped_function(
        "__malm_capture",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let parsed = decode_cmd(scope, val)?;
            let (code, stdout, stderr) = rt_cap.capture(&parsed, FailureMode::FailOnError)?;
            make_exec_result(scope, code, &stdout, &stderr)?.into_lua_multi(scope)
        }),
    );

    let rt_try_cap = Arc::clone(rt);
    builder.scoped_function(
        "__malm_try_capture",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let parsed = decode_cmd(scope, val)?;
            let (code, stdout, stderr) = rt_try_cap.capture(&parsed, FailureMode::AllowFail)?;
            make_exec_result(scope, code, &stdout, &stderr)?.into_lua_multi(scope)
        }),
    );

    let json_mode = rt.json_mode;
    builder.scoped_function_fn(
        "__malm_print",
        ModuleBinding::Global,
        move |_scope, msg: String| {
            if json_mode {
                drop(writeln!(io::stderr(), "{msg}"));
            } else {
                drop(writeln!(io::stdout(), "{msg}"));
            }
            Ok(())
        },
    );

    builder.scoped_function_fn(
        "__malm_eprint",
        ModuleBinding::Global,
        move |_scope, msg: String| {
            drop(writeln!(io::stderr(), "{msg}"));
            Ok(())
        },
    );
}

fn make_exec_result<'s>(
    scope: &Scope<'s>,
    code: i64,
    stdout: &str,
    stderr: &str,
) -> Result<Table<'s>, RuntimeError> {
    let tbl = scope.create_table()?;
    tbl.set(scope, "code", code)?;
    tbl.set(scope, "stdout", stdout)?;
    tbl.set(scope, "stderr", stderr)?;
    Ok(tbl)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(target_os = "linux")]
pub(crate) fn parse_effective_uid_from_proc_status(status: &str) -> Option<u32> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            // Format: Uid:\t<real>\t<effective>\t<saved>\t<fs>
            return rest.split_whitespace().nth(1)?.parse::<u32>().ok();
        }
    }
    None
}

pub(super) fn is_effective_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = fs::read_to_string("/proc/self/status")
            && let Some(euid) = parse_effective_uid_from_proc_status(&status)
        {
            return euid == 0;
        }
        false
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "0")
    }
    #[cfg(not(unix))]
    {
        false
    }
}
