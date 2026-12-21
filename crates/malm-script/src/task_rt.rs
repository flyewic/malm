//! Imperative Luau task execution runtime (`run = function(ctx) ... end`).
//!
//! Only instantiated during explicit `malm run <task>` execution; never available
//! during config evaluation (`malm check`, `malm install`, `malm tasks`, `hook-env`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use ruau_bytecode::{CompileOptions, compile_source};
use ruau_declaration::DeclarationSource;
use ruau_source::ModuleId;
use ruau_surface::{Surface, VmConfig};
use ruau_vm::{
    Ambient, CallOptions, FromLua as _, IntoLua as _, IntoLuaMulti as _, Limits, ModuleBinding,
    ModuleExport, MultiValue, NativeModule, RuntimeError, Scope, ScopedValue, Table,
    borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};
use serde_json::{Map, Number, Value as JsonValue};

use crate::ui::{self, ColorMode, StepEntry};
use crate::{HostContext, MalmModule, ScriptError};

/// Host execution context passed to an imperative `malm.luau` task (`run = function(ctx) ... end`).
#[derive(Debug, Clone)]
pub struct TaskRuntime {
    /// Working directory for the task.
    pub cwd: PathBuf,
    /// Full effective environment variables (process env + malm patch + task env).
    pub env: BTreeMap<String, String>,
    /// Bound task arguments (`TaskSpec::bind_args`).
    pub args: BTreeMap<String, String>,
    /// Trailing `-- <passthrough...>` arguments.
    pub passthrough: Vec<String>,
    /// When `true` (`--json` mode), route `ctx.print` and `ctx.exec` stdout to stderr so JSON on stdout stays valid.
    pub json_mode: bool,
    /// When `true` (`--yes` / `-y` flag), `ctx.confirm` returns `true` without prompting.
    pub auto_yes: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FailureMode {
    FailOnError,
    AllowFail,
}

impl TaskRuntime {
    fn resolve_path(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.cwd.join(p)
        }
    }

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

    fn allows_color(&self) -> bool {
        self.env.get("NO_COLOR").is_none_or(String::is_empty)
            && self.env.get("TERM").is_none_or(|t| t != "dumb")
    }

    fn ui_color_mode(&self) -> ColorMode {
        let stream_tty = if self.json_mode {
            io::stderr().is_terminal()
        } else {
            io::stdout().is_terminal()
        };
        if stream_tty && self.allows_color() {
            ColorMode::Color
        } else {
            ColorMode::Plain
        }
    }

    fn write_ui_block(&self, rendered: &str) {
        if self.json_mode {
            drop(write!(io::stderr(), "{rendered}"));
        } else {
            drop(write!(io::stdout(), "{rendered}"));
        }
    }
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

struct TaskHostModule {
    host_ctx: HostContext,
    rt: Arc<TaskRuntime>,
    task_name: String,
}

const TASK_HOST_DECL: &str = r"
declare __malm_task_name: string
declare __malm_os: string
declare __malm_arch: string
declare __malm_cwd: string
declare __malm_args: () -> { [string]: string }
declare __malm_passthrough: () -> { string }
declare __malm_env: (name: string) -> string?
declare __malm_which: (program: string) -> string?
declare __malm_exec: (cmd: any) -> number
declare __malm_try_exec: (cmd: any) -> number
declare __malm_capture: (cmd: any) -> { code: number, stdout: string, stderr: string }
declare __malm_try_capture: (cmd: any) -> { code: number, stdout: string, stderr: string }
declare __malm_print: (msg: string) -> ()
declare __malm_eprint: (msg: string) -> ()
declare __malm_log_info: (msg: string) -> ()
declare __malm_log_ok: (msg: string) -> ()
declare __malm_log_warn: (msg: string) -> ()
declare __malm_log_error: (msg: string) -> ()
declare __malm_fs_exists: (path: string) -> boolean
declare __malm_fs_is_file: (path: string) -> boolean
declare __malm_fs_is_dir: (path: string) -> boolean
declare __malm_fs_read: (path: string) -> string?
declare __malm_fs_write: (path: string, content: string) -> ()
declare __malm_fs_mkdir: (path: string) -> ()
declare __malm_fs_read_dir: (path: string) -> { string }
declare __malm_fs_remove: (path: string) -> ()
declare __malm_fs_remove_dir: (path: string) -> ()
declare __malm_fs_copy: (src: string, dst: string) -> ()
declare __malm_fs_chmod: (path: string, mode: number) -> ()
declare __malm_path_join: (...string) -> string
declare __malm_path_basename: (path: string) -> string
declare __malm_path_dirname: (path: string) -> string
declare __malm_yes: boolean
declare __malm_is_tty: () -> boolean
declare __malm_is_root: () -> boolean
declare __malm_confirm: (prompt: string, default: boolean?) -> boolean
declare __malm_prompt: (prompt: string, opts: any) -> string
declare __malm_select: (prompt: string, choices: { string }, default: any) -> string
declare __malm_multi_select: (prompt: string, choices: { string }, defaults: any) -> { string }
declare __malm_json_decode: (text: string) -> any
declare __malm_json_encode: (value: any) -> string
declare __malm_style_bold: (text: string) -> string
declare __malm_style_dim: (text: string) -> string
declare __malm_style_red: (text: string) -> string
declare __malm_style_green: (text: string) -> string
declare __malm_style_yellow: (text: string) -> string
declare __malm_style_blue: (text: string) -> string
declare __malm_style_cyan: (text: string) -> string
declare __malm_ui_header: (title: string) -> ()
declare __malm_ui_steps: (title: string, items: any) -> ()
declare __malm_ui_kv: (title: any, rows: any) -> ()
declare __malm_ui_table: (headers: any, rows: any) -> ()
declare __malm_ui_panel: (title: any, lines: any) -> ()
";

impl NativeModule for TaskHostModule {
    fn name(&self) -> &'static str {
        "malm_task_host"
    }

    fn declaration(&self) -> DeclarationSource<'_> {
        DeclarationSource::Text(TASK_HOST_DECL)
    }

    fn export(&self) -> ModuleExport {
        ModuleExport::Globals
    }

    fn install(&self, builder: &mut dyn Installer) {
        install_task_constants(builder, &self.task_name, &self.host_ctx, &self.rt);
        install_exec_fns(builder, &self.rt);
        install_io_fns(builder, &self.rt);
        install_json_fns(builder);
        install_style_fns(builder, &self.rt);
        install_ui_fns(builder, &self.rt);
        install_fs_fns(builder, &self.rt);
        install_path_fns(builder);
    }
}

fn install_task_constants(
    builder: &mut dyn Installer,
    task_name: &str,
    host_ctx: &HostContext,
    rt: &Arc<TaskRuntime>,
) {
    builder.constant(
        "__malm_task_name",
        ModuleBinding::Global,
        ruau_vm::module::Value::Bytes(task_name.as_bytes().to_vec()),
    );
    builder.constant(
        "__malm_os",
        ModuleBinding::Global,
        ruau_vm::module::Value::Bytes(host_ctx.os.as_bytes().to_vec()),
    );
    builder.constant(
        "__malm_arch",
        ModuleBinding::Global,
        ruau_vm::module::Value::Bytes(host_ctx.arch.as_bytes().to_vec()),
    );
    builder.constant(
        "__malm_cwd",
        ModuleBinding::Global,
        ruau_vm::module::Value::Bytes(rt.cwd.to_string_lossy().as_bytes().to_vec()),
    );
    builder.constant(
        "__malm_yes",
        ModuleBinding::Global,
        ruau_vm::module::Value::Boolean(rt.auto_yes),
    );

    let rt_args = Arc::clone(rt);
    builder.scoped_function(
        "__malm_args",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, _args: MultiValue<'_>| {
            let tbl = scope.create_table()?;
            for (k, v) in &rt_args.args {
                tbl.set(scope, k.as_str(), v.as_str())?;
            }
            tbl.into_lua_multi(scope)
        }),
    );

    let rt_pass = Arc::clone(rt);
    builder.scoped_function(
        "__malm_passthrough",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, _args: MultiValue<'_>| {
            let tbl = scope.create_table()?;
            for (i, item) in rt_pass.passthrough.iter().enumerate() {
                tbl.set_index(
                    scope,
                    u64::try_from(i + 1).unwrap_or(u64::MAX),
                    item.as_str(),
                )?;
            }
            tbl.into_lua_multi(scope)
        }),
    );
}

fn install_exec_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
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

    install_log_fns(builder, rt);
}

fn install_log_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_info = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_log_info",
        ModuleBinding::Global,
        move |_scope, msg: String| {
            write_styled_log(&rt_info, LogLevel::Info, &msg);
            Ok(())
        },
    );

    let rt_ok = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_log_ok",
        ModuleBinding::Global,
        move |_scope, msg: String| {
            write_styled_log(&rt_ok, LogLevel::Ok, &msg);
            Ok(())
        },
    );

    let rt_warn = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_log_warn",
        ModuleBinding::Global,
        move |_scope, msg: String| {
            write_styled_log(&rt_warn, LogLevel::Warn, &msg);
            Ok(())
        },
    );

    let rt_err = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_log_error",
        ModuleBinding::Global,
        move |_scope, msg: String| {
            write_styled_log(&rt_err, LogLevel::Error, &msg);
            Ok(())
        },
    );
}

fn install_io_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    builder.scoped_function_fn("__malm_is_tty", ModuleBinding::Global, |_scope, ()| {
        Ok(io::stdin().is_terminal())
    });

    builder.scoped_function_fn("__malm_is_root", ModuleBinding::Global, |_scope, ()| {
        Ok(is_effective_root())
    });

    install_confirm_fn(builder, rt);
    install_prompt_fn(builder, rt);
    install_select_fn(builder, rt);
    install_multi_select_fn(builder, rt);
}

fn install_confirm_fn(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_confirm = Arc::clone(rt);
    builder.scoped_function(
        "__malm_confirm",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let prompt_val = iter.next().unwrap_or(ScopedValue::Nil);
            let prompt = String::from_lua(prompt_val, scope)?;
            let default_val = iter.next().unwrap_or(ScopedValue::Nil);
            let default = if matches!(default_val, ScopedValue::Nil) {
                ConfirmDefault::No
            } else if bool::from_lua(default_val, scope)? {
                ConfirmDefault::Yes
            } else {
                ConfirmDefault::No
            };
            if rt_confirm.auto_yes {
                return true.into_lua_multi(scope);
            }
            if rt_confirm.json_mode || !io::stdin().is_terminal() {
                return Err(RuntimeError::external(
                    "ctx.confirm requires an interactive terminal (pass `--yes` to auto-confirm)",
                ));
            }
            let hint = match default {
                ConfirmDefault::Yes => "[Y/n]",
                ConfirmDefault::No => "[y/N]",
            };
            let mut err_out = io::stderr();
            write!(err_out, "{prompt} {hint} ")
                .and_then(|()| err_out.flush())
                .map_err(|err| RuntimeError::external(format!("ctx.confirm write error: {err}")))?;
            let mut line = String::new();
            let n = io::stdin()
                .read_line(&mut line)
                .map_err(|err| RuntimeError::external(format!("ctx.confirm read error: {err}")))?;
            if n == 0 {
                return Err(RuntimeError::external(
                    "ctx.confirm: unexpected EOF on stdin",
                ));
            }
            parse_confirm_answer(&line, default).into_lua_multi(scope)
        }),
    );
}

fn install_prompt_fn(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_prompt = Arc::clone(rt);
    builder.scoped_function(
        "__malm_prompt",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let prompt_val = iter.next().unwrap_or(ScopedValue::Nil);
            let prompt = String::from_lua(prompt_val, scope)?;
            let opts_val = iter.next().unwrap_or(ScopedValue::Nil);
            let opts = decode_prompt_opts(scope, opts_val)?;

            if let Some(ref def) = opts.default
                && !opts.choices.is_empty()
                && !opts.choices.iter().any(|c| c == def)
            {
                return Err(RuntimeError::external(format!(
                    "ctx.prompt: default `{def}` is not in allowed choices"
                )));
            }

            if rt_prompt.auto_yes || rt_prompt.json_mode || !io::stdin().is_terminal() {
                if let Some(def) = opts.default {
                    return def.into_lua_multi(scope);
                }
                if opts.allow_empty && opts.choices.is_empty() {
                    return String::new().into_lua_multi(scope);
                }
                return Err(RuntimeError::external(
                    "ctx.prompt requires an interactive terminal",
                ));
            }

            let choices_hint = if opts.choices.is_empty() {
                String::new()
            } else {
                format!(" ({})", opts.choices.join("/"))
            };
            let default_hint = match opts.default.as_deref() {
                Some(def) if !def.is_empty() => format!(" [{def}]"),
                _ => String::new(),
            };

            let mut err_out = io::stderr();
            loop {
                write!(err_out, "{prompt}{choices_hint}{default_hint} ")
                    .and_then(|()| err_out.flush())
                    .map_err(|err| {
                        RuntimeError::external(format!("ctx.prompt write error: {err}"))
                    })?;
                let mut line = String::new();
                let n = io::stdin().read_line(&mut line).map_err(|err| {
                    RuntimeError::external(format!("ctx.prompt read error: {err}"))
                })?;
                if n == 0 {
                    if let Some(def) = opts.default {
                        return def.into_lua_multi(scope);
                    }
                    return Err(RuntimeError::external(
                        "ctx.prompt: unexpected EOF on stdin",
                    ));
                }
                match validate_prompt_answer(&line, &opts) {
                    Ok(ans) => return ans.into_lua_multi(scope),
                    Err(msg) => {
                        drop(writeln!(err_out, "  {msg}"));
                    }
                }
            }
        }),
    );
}

fn install_select_fn(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_select = Arc::clone(rt);
    builder.scoped_function(
        "__malm_select",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let prompt_val = iter.next().unwrap_or(ScopedValue::Nil);
            let prompt = String::from_lua(prompt_val, scope)?;
            let choices_val = iter.next().unwrap_or(ScopedValue::Nil);
            let choices = decode_string_list(scope, choices_val, "ctx.select choices")?;
            if choices.is_empty() {
                return Err(RuntimeError::external(
                    "ctx.select: choices list cannot be empty",
                ));
            }
            let default_val = iter.next().unwrap_or(ScopedValue::Nil);
            let default_idx = decode_select_default(scope, default_val, &choices)?;

            if rt_select.auto_yes || rt_select.json_mode || !io::stdin().is_terminal() {
                if let Some(choice) = default_idx.and_then(|idx| choices.get(idx)) {
                    return choice.as_str().into_lua_multi(scope);
                }
                return Err(RuntimeError::external(
                    "ctx.select requires an interactive terminal (or a default choice)",
                ));
            }

            let mut err_out = io::stderr();
            writeln!(err_out, "{prompt}")
                .map_err(|err| RuntimeError::external(format!("ctx.select write error: {err}")))?;
            for (i, choice) in choices.iter().enumerate() {
                let suffix = if default_idx == Some(i) {
                    " (default)"
                } else {
                    ""
                };
                writeln!(err_out, "  {}) {choice}{suffix}", i + 1).map_err(|err| {
                    RuntimeError::external(format!("ctx.select write error: {err}"))
                })?;
            }
            let def_hint = default_idx.map_or_else(String::new, |i| format!(" [{}]", i + 1));

            loop {
                write!(err_out, "Choice{def_hint}: ")
                    .and_then(|()| err_out.flush())
                    .map_err(|err| {
                        RuntimeError::external(format!("ctx.select write error: {err}"))
                    })?;
                let mut line = String::new();
                let n = io::stdin().read_line(&mut line).map_err(|err| {
                    RuntimeError::external(format!("ctx.select read error: {err}"))
                })?;
                if n == 0 {
                    if let Some(choice) = default_idx.and_then(|idx| choices.get(idx)) {
                        return choice.as_str().into_lua_multi(scope);
                    }
                    return Err(RuntimeError::external(
                        "ctx.select: unexpected EOF on stdin",
                    ));
                }
                match parse_select_answer(&line, &choices, default_idx) {
                    Ok(chosen) => return chosen.into_lua_multi(scope),
                    Err(msg) => {
                        drop(writeln!(err_out, "  {msg}"));
                    }
                }
            }
        }),
    );
}

fn install_multi_select_fn(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_multi = Arc::clone(rt);
    builder.scoped_function(
        "__malm_multi_select",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let prompt_val = iter.next().unwrap_or(ScopedValue::Nil);
            let prompt = String::from_lua(prompt_val, scope)?;
            let choices_val = iter.next().unwrap_or(ScopedValue::Nil);
            let choices = decode_string_list(scope, choices_val, "ctx.multi_select choices")?;
            if choices.is_empty() {
                return Err(RuntimeError::external(
                    "ctx.multi_select: choices list cannot be empty",
                ));
            }
            let defaults_val = iter.next().unwrap_or(ScopedValue::Nil);
            let defaults = if matches!(defaults_val, ScopedValue::Nil) {
                None
            } else {
                let list = decode_string_list(scope, defaults_val, "ctx.multi_select defaults")?;
                for d in &list {
                    if !choices.iter().any(|c| c == d) {
                        return Err(RuntimeError::external(format!(
                            "ctx.multi_select: default `{d}` is not in choices"
                        )));
                    }
                }
                Some(list)
            };

            if rt_multi.auto_yes || rt_multi.json_mode || !io::stdin().is_terminal() {
                if let Some(defs) = defaults {
                    return encode_string_list(scope, &defs)?.into_lua_multi(scope);
                }
                return Err(RuntimeError::external(
                    "ctx.multi_select requires an interactive terminal (or defaults)",
                ));
            }

            let default_set = defaults.clone().unwrap_or_default();
            let mut err_out = io::stderr();
            writeln!(
                err_out,
                "{prompt} (comma-separated numbers/names, 'all', or 'none')"
            )
            .map_err(|err| {
                RuntimeError::external(format!("ctx.multi_select write error: {err}"))
            })?;
            let mut def_nums = Vec::new();
            for (i, choice) in choices.iter().enumerate() {
                let checked = default_set.iter().any(|d| d == choice);
                if checked {
                    def_nums.push((i + 1).to_string());
                }
                let mark = if checked { "x" } else { " " };
                writeln!(err_out, "  {}) [{mark}] {choice}", i + 1).map_err(|err| {
                    RuntimeError::external(format!("ctx.multi_select write error: {err}"))
                })?;
            }
            let def_hint = if def_nums.is_empty() {
                String::new()
            } else {
                format!(" [{}]", def_nums.join(","))
            };

            loop {
                write!(err_out, "Selection{def_hint}: ")
                    .and_then(|()| err_out.flush())
                    .map_err(|err| {
                        RuntimeError::external(format!("ctx.multi_select write error: {err}"))
                    })?;
                let mut line = String::new();
                let n = io::stdin().read_line(&mut line).map_err(|err| {
                    RuntimeError::external(format!("ctx.multi_select read error: {err}"))
                })?;
                if n == 0 {
                    if let Some(defs) = defaults {
                        return encode_string_list(scope, &defs)?.into_lua_multi(scope);
                    }
                    return Err(RuntimeError::external(
                        "ctx.multi_select: unexpected EOF on stdin",
                    ));
                }
                match parse_multi_select_answer(&line, &choices, defaults.as_deref()) {
                    Ok(selected) => {
                        return encode_string_list(scope, &selected)?.into_lua_multi(scope);
                    }
                    Err(msg) => {
                        drop(writeln!(err_out, "  {msg}"));
                    }
                }
            }
        }),
    );
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PromptOpts {
    pub(crate) default: Option<String>,
    pub(crate) allow_empty: bool,
    pub(crate) choices: Vec<String>,
}

fn decode_prompt_opts<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
) -> Result<PromptOpts, RuntimeError> {
    if matches!(val, ScopedValue::Nil) {
        return Ok(PromptOpts::default());
    }
    if matches!(val, ScopedValue::String(_)) {
        return Ok(PromptOpts {
            default: Some(String::from_lua(val, scope)?),
            allow_empty: false,
            choices: Vec::new(),
        });
    }
    if let ScopedValue::Table(tbl) = val {
        let mut opts = PromptOpts::default();
        let def_val: ScopedValue<'s> = tbl.get(scope, "default")?;
        if !matches!(def_val, ScopedValue::Nil) {
            opts.default = Some(String::from_lua(def_val, scope)?);
        }
        let empty_val: ScopedValue<'s> = tbl.get(scope, "allow_empty")?;
        if !matches!(empty_val, ScopedValue::Nil) {
            opts.allow_empty = bool::from_lua(empty_val, scope)?;
        }
        let choices_val: ScopedValue<'s> = tbl.get(scope, "choices")?;
        if !matches!(choices_val, ScopedValue::Nil) {
            opts.choices = decode_string_list(scope, choices_val, "ctx.prompt choices")?;
        }
        return Ok(opts);
    }
    Err(RuntimeError::external(format!(
        "ctx.prompt opts expects string or table, got {}",
        val.type_name()
    )))
}

fn decode_string_list<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
    label: &str,
) -> Result<Vec<String>, RuntimeError> {
    let ScopedValue::Table(tbl) = val else {
        return Err(RuntimeError::external(format!(
            "{label} expects {{ string }}, got {}",
            val.type_name()
        )));
    };
    let mut out = Vec::new();
    let mut idx = 1i64;
    loop {
        let item: ScopedValue<'s> = tbl.get(scope, idx)?;
        if matches!(item, ScopedValue::Nil) {
            break;
        }
        if matches!(item, ScopedValue::String(_)) {
            out.push(String::from_lua(item, scope)?);
        } else {
            return Err(RuntimeError::external(format!(
                "{label} element {idx} must be string, got {}",
                item.type_name()
            )));
        }
        idx += 1;
    }
    Ok(out)
}

fn encode_string_list<'s>(scope: &Scope<'s>, items: &[String]) -> Result<Table<'s>, RuntimeError> {
    let tbl = scope.create_table()?;
    for (idx, item) in items.iter().enumerate() {
        tbl.set_index(
            scope,
            u64::try_from(idx + 1).unwrap_or(u64::MAX),
            item.as_str(),
        )?;
    }
    Ok(tbl)
}

fn decode_select_default<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
    choices: &[String],
) -> Result<Option<usize>, RuntimeError> {
    if matches!(val, ScopedValue::Nil) {
        return Ok(None);
    }
    if matches!(val, ScopedValue::String(_)) {
        let s = String::from_lua(val, scope)?;
        let pos = choices.iter().position(|c| c == &s).ok_or_else(|| {
            RuntimeError::external(format!("ctx.select: default `{s}` is not in choices"))
        })?;
        return Ok(Some(pos));
    }
    if let ScopedValue::Integer(i) = val {
        let idx = usize::try_from(i)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|&n| n < choices.len())
            .ok_or_else(|| {
                RuntimeError::external(format!("ctx.select: default index {i} out of range"))
            })?;
        return Ok(Some(idx));
    }
    if let ScopedValue::Number(n) = val
        && n.fract() == 0.0
        && n >= 1.0
    {
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "validated positive integral 1-based choice index"
        )]
        let one_based = n as usize;
        let idx = one_based
            .checked_sub(1)
            .filter(|&k| k < choices.len())
            .ok_or_else(|| {
                RuntimeError::external(format!("ctx.select: default index {n} out of range"))
            })?;
        return Ok(Some(idx));
    }
    Err(RuntimeError::external(format!(
        "ctx.select default expects string or 1-based number, got {}",
        val.type_name()
    )))
}

pub(crate) fn validate_prompt_answer(input: &str, opts: &PromptOpts) -> Result<String, String> {
    let trimmed = input.trim_end_matches(['\r', '\n']);
    let value = if trimmed.is_empty() {
        if let Some(ref def) = opts.default {
            def.clone()
        } else if opts.allow_empty && opts.choices.is_empty() {
            return Ok(String::new());
        } else {
            return Err("Value cannot be empty.".to_owned());
        }
    } else {
        trimmed.to_owned()
    };

    if !opts.choices.is_empty() && !opts.choices.iter().any(|c| c == &value) {
        return Err(format!(
            "Invalid value `{value}`; expected one of: {}",
            opts.choices.join(", ")
        ));
    }
    Ok(value)
}

pub(crate) fn parse_select_answer(
    input: &str,
    choices: &[String],
    default_idx: Option<usize>,
) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return default_idx
            .and_then(|idx| choices.get(idx).cloned())
            .ok_or_else(|| format!("Enter a number (1-{}) or choice name.", choices.len()));
    }
    if let Ok(num) = trimmed.parse::<usize>()
        && let Some(choice) = num.checked_sub(1).and_then(|idx| choices.get(idx))
    {
        return Ok(choice.clone());
    }
    if let Some(choice) = choices.iter().find(|c| c.as_str() == trimmed) {
        return Ok(choice.clone());
    }
    Err(format!(
        "Invalid choice `{trimmed}`; enter 1-{} or one of: {}",
        choices.len(),
        choices.join(", ")
    ))
}

pub(crate) fn parse_multi_select_answer(
    input: &str,
    choices: &[String],
    defaults: Option<&[String]>,
) -> Result<Vec<String>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(defaults.map_or_default(<[String]>::to_vec));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "all" {
        return Ok(choices.to_vec());
    }
    if lower == "none" {
        return Ok(Vec::new());
    }
    let mut picked = vec![false; choices.len()];
    for token in trimmed.split(',') {
        let part = token.trim();
        if part.is_empty() {
            continue;
        }
        if let Ok(num) = part.parse::<usize>()
            && let Some(slot) = num.checked_sub(1).and_then(|idx| picked.get_mut(idx))
        {
            *slot = true;
            continue;
        }
        if let Some(idx) = choices.iter().position(|c| c == part) {
            if let Some(slot) = picked.get_mut(idx) {
                *slot = true;
            }
            continue;
        }
        return Err(format!(
            "Invalid item `{part}`; enter comma-separated 1-{}, choice names, 'all', or 'none'.",
            choices.len()
        ));
    }
    let mut out = Vec::new();
    for (idx, selected) in picked.into_iter().enumerate() {
        if selected && let Some(choice) = choices.get(idx) {
            out.push(choice.clone());
        }
    }
    Ok(out)
}

fn install_json_fns(builder: &mut dyn Installer) {
    builder.scoped_function(
        "__malm_json_decode",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(|scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let text = String::from_lua(val, scope)?;
            let parsed: JsonValue = serde_json::from_str(&text)
                .map_err(|err| RuntimeError::external(format!("ctx.json.decode: {err}")))?;
            json_to_lua(scope, &parsed, 0)?.into_lua_multi(scope)
        }),
    );

    builder.scoped_function(
        "__malm_json_encode",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(|scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let json = lua_to_json(scope, val, 0)?;
            let encoded = serde_json::to_string(&json)
                .map_err(|err| RuntimeError::external(format!("ctx.json.encode: {err}")))?;
            encoded.into_lua_multi(scope)
        }),
    );
}

fn install_style_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let styles: [(&str, &str); 7] = [
        ("__malm_style_bold", "1"),
        ("__malm_style_dim", "2"),
        ("__malm_style_red", "31"),
        ("__malm_style_green", "32"),
        ("__malm_style_yellow", "33"),
        ("__malm_style_blue", "34"),
        ("__malm_style_cyan", "36"),
    ];
    for (name, code) in styles {
        let rt_clone = Arc::clone(rt);
        builder.scoped_function_fn(name, ModuleBinding::Global, move |_scope, text: String| {
            let mode = if rt_clone.json_mode {
                ColorMode::Plain
            } else {
                rt_clone.ui_color_mode()
            };
            Ok(ui::paint(&text, code, mode))
        });
    }
}

fn install_ui_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_hdr = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_ui_header",
        ModuleBinding::Global,
        move |_scope, title: String| {
            let mut rendered = ui::render_header(&title, rt_hdr.ui_color_mode());
            rendered.push('\n');
            rt_hdr.write_ui_block(&rendered);
            Ok(())
        },
    );

    let rt_steps = Arc::clone(rt);
    builder.scoped_function(
        "__malm_ui_steps",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let title = String::from_lua(iter.next().unwrap_or(ScopedValue::Nil), scope)?;
            let items = decode_step_items(scope, iter.next().unwrap_or(ScopedValue::Nil))?;
            let rendered = ui::render_steps(&title, &items, rt_steps.ui_color_mode());
            rt_steps.write_ui_block(&rendered);
            Ok(MultiValue::new())
        }),
    );

    let rt_kv = Arc::clone(rt);
    builder.scoped_function(
        "__malm_ui_kv",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let title_val = iter.next().unwrap_or(ScopedValue::Nil);
            let title = if matches!(title_val, ScopedValue::Nil) {
                None
            } else {
                Some(String::from_lua(title_val, scope)?)
            };
            let rows = decode_kv_rows(scope, iter.next().unwrap_or(ScopedValue::Nil))?;
            let rendered = ui::render_kv(title.as_deref(), &rows, rt_kv.ui_color_mode());
            rt_kv.write_ui_block(&rendered);
            Ok(MultiValue::new())
        }),
    );

    let rt_tbl = Arc::clone(rt);
    builder.scoped_function(
        "__malm_ui_table",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let headers = decode_string_list(
                scope,
                iter.next().unwrap_or(ScopedValue::Nil),
                "ctx.ui.table headers",
            )?;
            let rows = decode_table_rows(scope, iter.next().unwrap_or(ScopedValue::Nil))?;
            let rendered = ui::render_table(&headers, &rows, rt_tbl.ui_color_mode());
            rt_tbl.write_ui_block(&rendered);
            Ok(MultiValue::new())
        }),
    );

    let rt_panel = Arc::clone(rt);
    builder.scoped_function(
        "__malm_ui_panel",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let mut iter = args.into_vec().into_iter();
            let title_val = iter.next().unwrap_or(ScopedValue::Nil);
            let title = if matches!(title_val, ScopedValue::Nil) {
                None
            } else {
                Some(String::from_lua(title_val, scope)?)
            };
            let lines = decode_string_list(
                scope,
                iter.next().unwrap_or(ScopedValue::Nil),
                "ctx.ui.panel lines",
            )?;
            let rendered = ui::render_panel(title.as_deref(), &lines, rt_panel.ui_color_mode());
            rt_panel.write_ui_block(&rendered);
            Ok(MultiValue::new())
        }),
    );
}

fn decode_step_items<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
) -> Result<Vec<StepEntry>, RuntimeError> {
    let ScopedValue::Table(tbl) = val else {
        return Err(RuntimeError::external(format!(
            "ctx.ui.steps items expects table, got {}",
            val.type_name()
        )));
    };
    let mut out = Vec::new();
    let mut idx = 1i64;
    loop {
        let item: ScopedValue<'s> = tbl.get(scope, idx)?;
        if matches!(item, ScopedValue::Nil) {
            break;
        }
        let ScopedValue::Table(entry_tbl) = item else {
            return Err(RuntimeError::external(format!(
                "ctx.ui.steps item {idx} must be table, got {}",
                item.type_name()
            )));
        };
        let status = String::from_lua(entry_tbl.get(scope, "status")?, scope)?;
        if !matches!(status.as_str(), "done" | "next" | "todo" | "warn" | "fail") {
            return Err(RuntimeError::external(format!(
                "ctx.ui.steps item {idx}: invalid status `{status}` (expected done, next, todo, warn, or fail)"
            )));
        }
        let label = String::from_lua(entry_tbl.get(scope, "label")?, scope)?;
        let detail_val: ScopedValue<'s> = entry_tbl.get(scope, "detail")?;
        let detail = if matches!(detail_val, ScopedValue::Nil) {
            None
        } else {
            Some(String::from_lua(detail_val, scope)?)
        };
        out.push(StepEntry {
            status,
            label,
            detail,
        });
        idx += 1;
    }
    Ok(out)
}

fn decode_kv_rows<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
) -> Result<Vec<(String, String)>, RuntimeError> {
    let ScopedValue::Table(tbl) = val else {
        return Err(RuntimeError::external(format!(
            "ctx.ui.kv rows expects table, got {}",
            val.type_name()
        )));
    };
    let mut out = Vec::new();
    let mut idx = 1i64;
    loop {
        let row: ScopedValue<'s> = tbl.get(scope, idx)?;
        if matches!(row, ScopedValue::Nil) {
            break;
        }
        let pair = decode_string_list(scope, row, "ctx.ui.kv row")?;
        if pair.len() != 2 {
            return Err(RuntimeError::external(format!(
                "ctx.ui.kv row {idx} must have exactly 2 elements {{ key, value }}, got {}",
                pair.len()
            )));
        }
        let key = pair.first().cloned().unwrap_or_default();
        let value = pair.get(1).cloned().unwrap_or_default();
        out.push((key, value));
        idx += 1;
    }
    Ok(out)
}

fn decode_table_rows<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
) -> Result<Vec<Vec<String>>, RuntimeError> {
    let ScopedValue::Table(tbl) = val else {
        return Err(RuntimeError::external(format!(
            "ctx.ui.table rows expects table, got {}",
            val.type_name()
        )));
    };
    let mut out = Vec::new();
    let mut idx = 1i64;
    loop {
        let row: ScopedValue<'s> = tbl.get(scope, idx)?;
        if matches!(row, ScopedValue::Nil) {
            break;
        }
        out.push(decode_string_list(scope, row, "ctx.ui.table row")?);
        idx += 1;
    }
    Ok(out)
}

const MAX_JSON_DEPTH: usize = 64;

fn json_to_lua<'s>(
    scope: &Scope<'s>,
    value: &JsonValue,
    depth: usize,
) -> Result<ScopedValue<'s>, RuntimeError> {
    if depth > MAX_JSON_DEPTH {
        return Err(RuntimeError::external(
            "ctx.json.decode: maximum nesting depth exceeded",
        ));
    }
    match value {
        JsonValue::Null => Ok(ScopedValue::Nil),
        JsonValue::Bool(b) => Ok(ScopedValue::Boolean(*b)),
        JsonValue::Number(n) => {
            if let Some(f) = n.as_f64() {
                Ok(ScopedValue::Number(f))
            } else {
                Err(RuntimeError::external(format!(
                    "ctx.json.decode: unsupported JSON number `{n}`"
                )))
            }
        }
        JsonValue::String(s) => s.as_str().into_lua(scope),
        JsonValue::Array(items) => {
            let tbl = scope.create_table()?;
            for (idx, item) in items.iter().enumerate() {
                let lua_item = json_to_lua(scope, item, depth + 1)?;
                tbl.set_index(scope, u64::try_from(idx + 1).unwrap_or(u64::MAX), lua_item)?;
            }
            Ok(ScopedValue::Table(tbl))
        }
        JsonValue::Object(map) => {
            let tbl = scope.create_table()?;
            for (k, v) in map {
                let lua_val = json_to_lua(scope, v, depth + 1)?;
                tbl.set(scope, k.as_str(), lua_val)?;
            }
            Ok(ScopedValue::Table(tbl))
        }
    }
}

fn lua_to_json<'s>(
    scope: &Scope<'s>,
    val: ScopedValue<'s>,
    depth: usize,
) -> Result<JsonValue, RuntimeError> {
    if depth > MAX_JSON_DEPTH {
        return Err(RuntimeError::external(
            "ctx.json.encode: maximum nesting depth exceeded (cyclic table?)",
        ));
    }
    match val {
        ScopedValue::Nil => Ok(JsonValue::Null),
        ScopedValue::Boolean(b) => Ok(JsonValue::Bool(b)),
        ScopedValue::Integer(i) => Ok(JsonValue::Number(Number::from(i))),
        ScopedValue::Number(n) => {
            if !n.is_finite() {
                return Err(RuntimeError::external(format!(
                    "ctx.json.encode: non-finite number `{n}`"
                )));
            }
            // Luau represents all numbers as f64; emit exact integral values as JSON integers.
            if n.fract() == 0.0 && (-9_007_199_254_740_992.0..=9_007_199_254_740_992.0).contains(&n)
            {
                #[expect(
                    clippy::as_conversions,
                    clippy::cast_possible_truncation,
                    reason = "validated finite integral f64 within exact IEEE-754 integer range"
                )]
                let i = if n == 0.0 { 0_i64 } else { n as i64 };
                return Ok(JsonValue::Number(Number::from(i)));
            }
            Number::from_f64(n).map(JsonValue::Number).ok_or_else(|| {
                RuntimeError::external(format!("ctx.json.encode: non-finite number `{n}`"))
            })
        }
        ScopedValue::String(_) => Ok(JsonValue::String(String::from_lua(val, scope)?)),
        ScopedValue::Table(tbl) => lua_table_to_json(scope, tbl, depth),
        ScopedValue::Vector(_)
        | ScopedValue::LightUserdata { .. }
        | ScopedValue::Function(_)
        | ScopedValue::Userdata(_)
        | ScopedValue::Thread(_)
        | ScopedValue::Buffer(_)
        | _ => Err(RuntimeError::external(format!(
            "ctx.json.encode: unsupported Luau type `{}`",
            val.type_name()
        ))),
    }
}

fn lua_table_to_json<'s>(
    scope: &Scope<'s>,
    tbl: Table<'s>,
    depth: usize,
) -> Result<JsonValue, RuntimeError> {
    let pairs = tbl.pairs(scope)?;
    if pairs.is_empty() {
        return Ok(JsonValue::Object(Map::new()));
    }

    let mut int_entries: Vec<(i64, ScopedValue<'s>)> = Vec::with_capacity(pairs.len());
    let mut all_int = true;
    for (k, v) in &pairs {
        if let ScopedValue::Integer(i) = *k
            && i >= 1
        {
            int_entries.push((i, *v));
        } else if let ScopedValue::Number(n) = *k
            && n.fract() == 0.0
            && n >= 1.0
        {
            #[expect(
                clippy::as_conversions,
                clippy::cast_possible_truncation,
                reason = "validated integral positive f64 table index"
            )]
            int_entries.push((n as i64, *v));
        } else {
            all_int = false;
            break;
        }
    }

    if all_int {
        int_entries.sort_by_key(|(k, _)| *k);
        let contiguous = int_entries
            .iter()
            .enumerate()
            .all(|(idx, (k, _))| usize::try_from(*k - 1).ok() == Some(idx));
        if contiguous {
            let mut arr = Vec::with_capacity(int_entries.len());
            for (_, v) in int_entries {
                arr.push(lua_to_json(scope, v, depth + 1)?);
            }
            return Ok(JsonValue::Array(arr));
        }
    }

    let mut map = Map::new();
    for (k, v) in pairs {
        if !matches!(k, ScopedValue::String(_)) {
            return Err(RuntimeError::external(format!(
                "ctx.json.encode: object keys must be strings, got `{}`",
                k.type_name()
            )));
        }
        let key = String::from_lua(k, scope)?;
        map.insert(key, lua_to_json(scope, v, depth + 1)?);
    }
    Ok(JsonValue::Object(map))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmDefault {
    Yes,
    No,
}

pub(crate) fn parse_confirm_answer(input: &str, default: ConfirmDefault) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return default == ConfirmDefault::Yes;
    }
    matches!(trimmed.to_ascii_lowercase().as_str(), "y" | "yes")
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

fn is_effective_root() -> bool {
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

fn install_fs_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_exists = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_exists",
        ModuleBinding::Global,
        move |_scope, path: String| Ok(rt_exists.resolve_path(&path).exists()),
    );

    let rt_file = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_is_file",
        ModuleBinding::Global,
        move |_scope, path: String| Ok(rt_file.resolve_path(&path).is_file()),
    );

    let rt_dir = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_is_dir",
        ModuleBinding::Global,
        move |_scope, path: String| Ok(rt_dir.resolve_path(&path).is_dir()),
    );

    let rt_read = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_read",
        ModuleBinding::Global,
        move |_scope, path: String| {
            let full = rt_read.resolve_path(&path);
            match fs::read_to_string(&full) {
                Ok(text) => Ok(Some(text)),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(RuntimeError::external(format!(
                    "fs.read(`{}`): {err}",
                    full.display()
                ))),
            }
        },
    );

    let rt_write = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_write",
        ModuleBinding::Global,
        move |_scope, (path, content): (String, String)| {
            let full = rt_write.resolve_path(&path);
            fs::write(&full, content).map_err(|err| {
                RuntimeError::external(format!("fs.write(`{}`): {err}", full.display()))
            })
        },
    );

    let rt_mkdir = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_mkdir",
        ModuleBinding::Global,
        move |_scope, path: String| {
            let full = rt_mkdir.resolve_path(&path);
            fs::create_dir_all(&full).map_err(|err| {
                RuntimeError::external(format!("fs.mkdir(`{}`): {err}", full.display()))
            })
        },
    );

    install_fs_dir_and_copy_fns(builder, rt);
}

fn install_fs_dir_and_copy_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_readdir = Arc::clone(rt);
    builder.scoped_function(
        "__malm_fs_read_dir",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let path = String::from_lua(val, scope)?;
            let full = rt_readdir.resolve_path(&path);
            let entries = fs::read_dir(&full).map_err(|err| {
                RuntimeError::external(format!("fs.read_dir(`{}`): {err}", full.display()))
            })?;
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|err| {
                    RuntimeError::external(format!("fs.read_dir(`{}`): {err}", full.display()))
                })?;
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            names.sort();
            encode_string_list(scope, &names)?.into_lua_multi(scope)
        }),
    );

    let rt_remove = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_remove",
        ModuleBinding::Global,
        move |_scope, path: String| {
            let full = rt_remove.resolve_path(&path);
            match fs::remove_file(&full) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(RuntimeError::external(format!(
                    "fs.remove(`{}`): {err}",
                    full.display()
                ))),
            }
        },
    );

    let rt_rmdir = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_remove_dir",
        ModuleBinding::Global,
        move |_scope, path: String| {
            if path.trim().is_empty() {
                return Err(RuntimeError::external(
                    "fs.remove_dir: path cannot be empty",
                ));
            }
            let full = rt_rmdir.resolve_path(&path);
            let normalized = normalize_lexical_path(&full);
            let is_root = normalized.parent().is_none()
                || fs::canonicalize(&full).is_ok_and(|canon| canon.parent().is_none());
            if is_root {
                return Err(RuntimeError::external(format!(
                    "fs.remove_dir: refusing to remove filesystem root `{}`",
                    full.display()
                )));
            }
            match fs::remove_dir_all(&full) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(RuntimeError::external(format!(
                    "fs.remove_dir(`{}`): {err}",
                    full.display()
                ))),
            }
        },
    );

    let rt_copy = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_copy",
        ModuleBinding::Global,
        move |_scope, (src, dst): (String, String)| {
            let src_full = rt_copy.resolve_path(&src);
            let dst_full = rt_copy.resolve_path(&dst);
            atomic_copy(&src_full, &dst_full).map_err(|err| {
                RuntimeError::external(format!(
                    "fs.copy(`{}`, `{}`): {err}",
                    src_full.display(),
                    dst_full.display()
                ))
            })
        },
    );

    let rt_chmod = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_chmod",
        ModuleBinding::Global,
        move |_scope, (path, mode): (String, i64)| {
            let full = rt_chmod.resolve_path(&path);
            chmod_path(&full, mode)
        },
    );
}

fn install_path_fns(builder: &mut dyn Installer) {
    builder.scoped_function(
        "__malm_path_join",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(|scope, args: MultiValue<'_>| {
            let mut buf = PathBuf::new();
            for val in args.into_vec() {
                let s = String::from_lua(val, scope)?;
                buf.push(s);
            }
            buf.to_string_lossy().into_owned().into_lua_multi(scope)
        }),
    );

    builder.scoped_function_fn(
        "__malm_path_basename",
        ModuleBinding::Global,
        |_scope, raw: String| {
            Ok(Path::new(&raw)
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned()))
        },
    );

    builder.scoped_function_fn(
        "__malm_path_dirname",
        ModuleBinding::Global,
        |_scope, raw: String| {
            Ok(Path::new(&raw)
                .parent()
                .map_or_default(|p| p.to_string_lossy().into_owned()))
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

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn atomic_copy(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dst
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{file_name}.malm-tmp.{}", std::process::id()));
    let result = fs::copy(src, &tmp).and_then(|_| fs::rename(&tmp, dst));
    if result.is_err() {
        drop(fs::remove_file(&tmp));
    }
    result
}

#[cfg(unix)]
fn chmod_path(path: &Path, mode: i64) -> Result<(), RuntimeError> {
    use std::os::unix::fs::PermissionsExt as _;
    let bits = u32::try_from(mode)
        .map_err(|_err| RuntimeError::external(format!("invalid file mode: {mode}")))?;
    fs::set_permissions(path, fs::Permissions::from_mode(bits))
        .map_err(|err| RuntimeError::external(format!("fs.chmod(`{}`): {err}", path.display())))
}

#[cfg(not(unix))]
fn chmod_path(_path: &Path, _mode: i64) -> Result<(), RuntimeError> {
    Ok(())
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

#[derive(Clone, Copy)]
enum LogLevel {
    Info,
    Ok,
    Warn,
    Error,
}

fn write_styled_log(rt: &TaskRuntime, level: LogLevel, msg: &str) {
    let to_stderr = rt.json_mode || matches!(level, LogLevel::Warn | LogLevel::Error);
    let stream_tty = if to_stderr {
        io::stderr().is_terminal()
    } else {
        io::stdout().is_terminal()
    };
    let colored = stream_tty && rt.allows_color();
    let (code, prefix) = match level {
        LogLevel::Info => ("1;34", "==>"),
        LogLevel::Ok => ("32", "[ok]"),
        LogLevel::Warn => ("33", "[warn]"),
        LogLevel::Error => ("1;31", "[error]"),
    };
    let line = if colored {
        format!("\x1b[{code}m{prefix}\x1b[0m {msg}")
    } else {
        format!("{prefix} {msg}")
    };
    if to_stderr {
        drop(writeln!(io::stderr(), "{line}"));
    } else {
        drop(writeln!(io::stdout(), "{line}"));
    }
}

const TASK_RUNNER_DRIVER: &str = r#"
local malm = require("@malm")
local ret = require("@project")
if type(ret) == "table" then
    malm.config(ret)
end
local cfg = malm._finalize()
local tasks = cfg and cfg.tasks
local task = tasks and tasks[__malm_task_name]
if type(task) ~= "table" or type(task.run) ~= "function" then
    error("task '" .. __malm_task_name .. "' does not define a Luau run function")
end
local ctx = {
    os = __malm_os,
    arch = __malm_arch,
    cwd = __malm_cwd,
    args = __malm_args(),
    passthrough = __malm_passthrough(),
    env = __malm_env,
    which = __malm_which,
    exec = __malm_exec,
    try_exec = __malm_try_exec,
    capture = __malm_capture,
    try_capture = __malm_try_capture,
    print = __malm_print,
    eprint = __malm_eprint,
    info = __malm_log_info,
    ok = __malm_log_ok,
    warn = __malm_log_warn,
    error = __malm_log_error,
    fs = {
        exists = __malm_fs_exists,
        is_file = __malm_fs_is_file,
        is_dir = __malm_fs_is_dir,
        read = __malm_fs_read,
        write = __malm_fs_write,
        mkdir = __malm_fs_mkdir,
        read_dir = __malm_fs_read_dir,
        remove = __malm_fs_remove,
        remove_dir = __malm_fs_remove_dir,
        copy = __malm_fs_copy,
        chmod = __malm_fs_chmod,
    },
    path = {
        join = __malm_path_join,
        basename = __malm_path_basename,
        dirname = __malm_path_dirname,
    },
    json = {
        decode = __malm_json_decode,
        encode = __malm_json_encode,
    },
    style = {
        bold = __malm_style_bold,
        dim = __malm_style_dim,
        red = __malm_style_red,
        green = __malm_style_green,
        yellow = __malm_style_yellow,
        blue = __malm_style_blue,
        cyan = __malm_style_cyan,
    },
    ui = {
        header = __malm_ui_header,
        steps = __malm_ui_steps,
        kv = __malm_ui_kv,
        table = __malm_ui_table,
        panel = __malm_ui_panel,
    },
    yes = __malm_yes,
    is_tty = __malm_is_tty,
    is_root = __malm_is_root,
    confirm = __malm_confirm,
    prompt = __malm_prompt,
    select = __malm_select,
    multi_select = __malm_multi_select,
}
task.run(ctx)
"#;

/// Executes an imperative Luau task (`run = function(ctx) ... end`) defined in `source`.
///
/// # Errors
///
/// Returns [`ScriptError`] if compilation, loading, or execution fails.
pub fn run_malm_luau_task(
    source: &str,
    filename: &str,
    task_name: &str,
    host_ctx: &HostContext,
    runtime: TaskRuntime,
) -> Result<(), ScriptError> {
    let source_provider = crate::project_source::ProjectSource::new(source, filename);

    let surface = Surface::builder()
        .typed_module(Arc::new(MalmModule::new(host_ctx.clone())), ["@malm"])
        .module(Arc::new(TaskHostModule {
            host_ctx: host_ctx.clone(),
            rt: Arc::new(runtime),
            task_name: task_name.to_owned(),
        }))
        .module_source(Arc::new(source_provider))
        .build()
        .map_err(|err| ScriptError::Init(err.to_string()))?;

    let mut vm = surface
        .vm_builder(&VmConfig::untrusted(
            Ambient::deterministic(1),
            Limits::unlimited(),
        ))
        .build()
        .map_err(|err| ScriptError::Init(err.to_string()))?;

    let chunk = compile_source(TASK_RUNNER_DRIVER, &CompileOptions::default(), None)
        .map_err(|err| ScriptError::Compile(err.to_string()))?;
    let module = vm
        .load_named_module(&chunk, ModuleId::new(filename), filename.as_bytes())
        .map_err(|err| ScriptError::Runtime(err.to_string()))?;
    let res = vm.exec(&module, CallOptions::new());
    vm.unload(module);
    res.map(|_| ())
        .map_err(|err| crate::classify_exec_error(&err))
}
