//! Imperative Luau task execution runtime (`run = function(ctx) ... end`).
//!
//! Only instantiated during explicit `malm run <task>` execution; never available
//! during config evaluation (`malm check`, `malm install`, `malm tasks`, `hook-env`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use ruau_bytecode::{CompileOptions, compile_source};
use ruau_declaration::DeclarationSource;
use ruau_source::{InMemorySource, ModuleId};
use ruau_surface::{Surface, VmConfig};
use ruau_vm::{
    Ambient, CallOptions, FromLua as _, IntoLuaMulti as _, Limits, ModuleBinding, ModuleExport,
    MultiValue, NativeModule, RuntimeError, Scope, ScopedValue, Table, borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};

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

    fn build_command(&self, cmd: &CommandInput) -> Result<Command, RuntimeError> {
        let mut command = match cmd {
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
        command.current_dir(&self.cwd);
        command.env_clear();
        command.envs(&self.env);
        Ok(command)
    }

    fn exec(&self, cmd: &CommandInput, mode: FailureMode) -> Result<i64, RuntimeError> {
        let mut command = self.build_command(cmd)?;
        if self.json_mode {
            command.stdout(Stdio::from(io::stderr()));
        }
        let status = command
            .status()
            .map_err(|err| RuntimeError::external(format!("failed to spawn command: {err}")))?;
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
        cmd: &CommandInput,
        mode: FailureMode,
    ) -> Result<(i64, String, String), RuntimeError> {
        let mut command = self.build_command(cmd)?;
        let output = command
            .output()
            .map_err(|err| RuntimeError::external(format!("failed to spawn command: {err}")))?;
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
}

enum CommandInput {
    Shell(String),
    Argv(Vec<String>),
}

fn decode_cmd<'s>(scope: &Scope<'s>, val: ScopedValue<'s>) -> Result<CommandInput, RuntimeError> {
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
        "exec expects string or {{ string }}, got {}",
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
declare __malm_exec: (cmd: any) -> number
declare __malm_try_exec: (cmd: any) -> number
declare __malm_capture: (cmd: any) -> { code: number, stdout: string, stderr: string }
declare __malm_try_capture: (cmd: any) -> { code: number, stdout: string, stderr: string }
declare __malm_print: (msg: string) -> ()
declare __malm_eprint: (msg: string) -> ()
declare __malm_fs_exists: (path: string) -> boolean
declare __malm_fs_is_file: (path: string) -> boolean
declare __malm_fs_is_dir: (path: string) -> boolean
declare __malm_fs_read: (path: string) -> string?
declare __malm_fs_write: (path: string, content: string) -> ()
declare __malm_fs_mkdir: (path: string) -> ()
declare __malm_fs_remove: (path: string) -> ()
declare __malm_fs_copy: (src: string, dst: string) -> ()
declare __malm_fs_chmod: (path: string, mode: number) -> ()
declare __malm_path_join: (...string) -> string
declare __malm_path_basename: (path: string) -> string
declare __malm_path_dirname: (path: string) -> string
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
    exec = __malm_exec,
    try_exec = __malm_try_exec,
    capture = __malm_capture,
    try_capture = __malm_try_capture,
    print = __malm_print,
    eprint = __malm_eprint,
    fs = {
        exists = __malm_fs_exists,
        is_file = __malm_fs_is_file,
        is_dir = __malm_fs_is_dir,
        read = __malm_fs_read,
        write = __malm_fs_write,
        mkdir = __malm_fs_mkdir,
        remove = __malm_fs_remove,
        copy = __malm_fs_copy,
        chmod = __malm_fs_chmod,
    },
    path = {
        join = __malm_path_join,
        basename = __malm_path_basename,
        dirname = __malm_path_dirname,
    },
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
    let mut mem = InMemorySource::new();
    mem.insert(ModuleId::new("@project"), source);

    let surface = Surface::builder()
        .typed_module(Arc::new(MalmModule::new(host_ctx.clone())), ["@malm"])
        .module(Arc::new(TaskHostModule {
            host_ctx: host_ctx.clone(),
            rt: Arc::new(runtime),
            task_name: task_name.to_owned(),
        }))
        .module_source(Arc::new(mem))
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
