//! Imperative Luau task execution runtime (`run = function(ctx) ... end`).
//!
//! Only instantiated during explicit `malm run <task>` execution; never available
//! during config evaluation (`malm check`, `malm install`, `malm tasks`, `hook-env`).

mod exec;
mod fs;
mod json;
mod prompts;
mod ui;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ruau_bytecode::{CompileOptions, compile_source};
use ruau_declaration::DeclarationSource;
use ruau_source::ModuleId;
use ruau_surface::{Surface, VmConfig};
use ruau_vm::{
    Ambient, CallOptions, FromLua as _, IntoLuaMulti as _, Limits, ModuleBinding, ModuleExport,
    MultiValue, NativeModule, RuntimeError, Scope, ScopedValue, Table, borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};

use crate::{HostContext, MalmModule, ScriptError};

#[cfg(all(test, target_os = "linux"))]
pub(crate) use exec::parse_effective_uid_from_proc_status;
#[cfg(test)]
pub(crate) use prompts::{
    ConfirmDefault, PromptOpts, parse_confirm_answer, parse_multi_select_answer,
    parse_select_answer, validate_prompt_answer,
};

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

impl TaskRuntime {
    pub(super) fn resolve_path(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.cwd.join(p)
        }
    }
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
        exec::install_exec_fns(builder, &self.rt);
        ui::install_log_fns(builder, &self.rt);
        prompts::install_io_fns(builder, &self.rt);
        json::install_json_fns(builder);
        ui::install_style_fns(builder, &self.rt);
        ui::install_ui_fns(builder, &self.rt);
        fs::install_fs_fns(builder, &self.rt);
        fs::install_path_fns(builder);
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

pub(super) fn decode_string_list<'s>(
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

pub(super) fn encode_string_list<'s>(
    scope: &Scope<'s>,
    items: &[String],
) -> Result<Table<'s>, RuntimeError> {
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
