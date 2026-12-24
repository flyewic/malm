//! Sandboxed, type-checked Luau scripting runtime for `malm.luau` powered by `ruau`.
//!
//! Evaluates `malm.luau` inside a pure-Rust sandboxed Luau VM with static type checking
//! against the shared `@malm` module surface before execution, returning a standard
//! [`malm_core::config::ConfigFile`], and runs imperative Luau task callbacks
//! (`run = function(ctx) ... end`) during explicit `malm run`.

#![forbid(unsafe_code)]

mod project_source;
mod task_rt;
mod types;
mod ui;

use std::sync::Arc;
use std::time::{Duration, Instant};

use malm_core::config::ConfigFile;
use ruau_bytecode::{CompileOptions, compile_source};
use ruau_declaration::DeclarationSource;
use ruau_source::{ModuleId, Source, SourceMetadata};
use ruau_surface::{PrepareGraphError, PrepareOptions, Surface, VmConfig};
use ruau_vm::{
    Ambient, CallOptions, Deadline, ExecError, Limits, ModuleBinding, ModuleExport, NativeModule,
    StopReason, ValueSnapshot, module::Installer, run_local,
};
use serde::Serialize;
use serde_json::{Map, Number, Value as JsonValue};
use thiserror::Error;

pub use task_rt::{TaskRuntime, run_malm_luau_task};
pub use types::{
    DEFAULT_LUAURC, EDITOR_MODULE_REL_PATH, LUAURC_FILENAME, malm_editor_module, malm_shared_types,
};

/// Default instruction/gas cap per `malm.luau` config evaluation.
pub const DEFAULT_GAS: u64 = 50_000_000;

/// Default VM heap memory limit per `malm.luau` config evaluation (16 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 16 * 1024 * 1024;

/// Default wall-clock timeout per `malm.luau` config evaluation.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(200);

/// Read-only host context exposed on the `@malm` module (`malm.os`, `malm.arch`, `malm.profile`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostContext {
    /// Host operating system (`"linux"`, `"macos"`, `"windows"`, etc.).
    pub os: String,
    /// Host CPU architecture (`"x86_64"`, `"aarch64"`, etc.).
    pub arch: String,
    /// Active profile name (defaults to `"default"`).
    pub profile: String,
}

impl HostContext {
    /// Builds a [`HostContext`] for the current host machine and given profile name.
    pub fn current(profile: impl Into<String>) -> Self {
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            profile: profile.into(),
        }
    }
}

impl Default for HostContext {
    fn default() -> Self {
        Self::current("default")
    }
}

/// Native `@malm` module exposed to `malm.luau` via `local malm = require("@malm")`.
pub(crate) struct MalmModule {
    ctx: HostContext,
    decl: String,
}

impl MalmModule {
    pub(crate) fn new(ctx: HostContext) -> Self {
        Self {
            ctx,
            decl: types::malm_native_decl(),
        }
    }
}

impl NativeModule for MalmModule {
    fn name(&self) -> &'static str {
        "malm"
    }

    fn declaration(&self) -> DeclarationSource<'_> {
        DeclarationSource::Text(&self.decl)
    }

    fn export(&self) -> ModuleExport {
        ModuleExport::Globals
    }

    fn install(&self, builder: &mut dyn Installer) {
        let os = luau_quote(&self.ctx.os);
        let arch = luau_quote(&self.ctx.arch);
        let profile = luau_quote(&self.ctx.profile);
        let src = format!(
            "local M = {{ os = {os}, arch = {arch}, profile = {profile} }}\n{MALM_MODULE_BODY}"
        );
        builder.source_value("malm", ModuleBinding::Global, src.as_bytes());
    }
}

const MALM_MODULE_BODY: &str = r##"
local _state = {
    settings = {},
    tools = {},
    libraries = {},
    env = {},
    tasks = {},
}

local function parse_pkg(name, version, opts)
    if type(opts) == "table" and opts.flake ~= nil then
        local spec = { flake = opts.flake }
        if version ~= nil then
            spec.version = version
        end
        if opts.backend ~= nil then
            spec.backend = opts.backend
        end
        return name, spec
    end
    local pkg_name = name
    local pkg_ver = version
    if pkg_ver == nil then
        local at = string.find(name, "@", 1, true)
        if at ~= nil then
            pkg_name = string.sub(name, 1, at - 1)
            pkg_ver = string.sub(name, at + 1)
        else
            pkg_ver = "latest"
        end
    end
    if type(opts) == "table" and opts.backend ~= nil then
        return pkg_name, { version = pkg_ver, backend = opts.backend }
    end
    return pkg_name, pkg_ver
end

local function add_pkg_batch(target, specs)
    for k, v in pairs(specs) do
        if type(k) == "number" and type(v) == "string" then
            local pkg_name, pkg_spec = parse_pkg(v, nil, nil)
            target[pkg_name] = pkg_spec
        elseif type(k) == "string" then
            target[k] = v
        end
    end
end

local function make_task_builder(spec)
    return {
        desc = function(text)
            spec.desc = text
        end,
        depends = function(...)
            if spec.depends == nil then
                spec.depends = {}
            end
            for i = 1, select("#", ...) do
                table.insert(spec.depends, select(i, ...))
            end
        end,
        env = function(key, value)
            if spec.env == nil then
                spec.env = {}
            end
            spec.env[key] = value
        end,
        dir = function(path)
            spec.dir = path
        end,
        arg = function(name, opts)
            if spec.args == nil then
                spec.args = {}
            end
            local entry = { name = name }
            if type(opts) == "table" then
                entry.default = opts.default
                entry.desc = opts.desc
                if type(opts.choices) == "table" and #opts.choices > 0 then
                    entry.choices = opts.choices
                end
            end
            table.insert(spec.args, entry)
        end,
        confirm = function(enabled)
            if enabled == nil then
                spec.confirm = true
            else
                spec.confirm = enabled
            end
        end,
        private = function(enabled)
            if enabled == nil then
                spec.private = true
            else
                spec.private = enabled
            end
        end,
        run = function(cmd)
            spec.run = cmd
        end,
        on_run = function(fn)
            spec.run = fn
        end,
    }
end

function M.is_os(name)
    return string.lower(M.os) == string.lower(name)
end

function M.is_arch(name)
    return string.lower(M.arch) == string.lower(name)
end

function M.set_backend(name)
    _state.settings.default_backend = name
end

function M.set_default_task(name)
    _state.settings.default_task = name
end

function M.use_flake(dev_shell, opts)
    local spec = { dev_shell = dev_shell }
    if type(opts) == "table" then
        if type(opts.watch) == "table" then
            spec.watch = opts.watch
        end
        if opts.shell_hook ~= nil then
            spec.shell_hook = opts.shell_hook
        end
    end
    _state.flake = spec
end

function M.add_tool(name, version, opts)
    local pkg_name, pkg_spec = parse_pkg(name, version, opts)
    _state.tools[pkg_name] = pkg_spec
end

function M.add_tools(specs)
    add_pkg_batch(_state.tools, specs)
end

function M.add_library(name, version, opts)
    local pkg_name, pkg_spec = parse_pkg(name, version, opts)
    _state.libraries[pkg_name] = pkg_spec
end

function M.add_libraries(specs)
    add_pkg_batch(_state.libraries, specs)
end

function M.set_env(key, value)
    _state.env[key] = value
end

function M.set_envs(vars)
    for k, v in pairs(vars) do
        _state.env[k] = v
    end
end

function M.task(name, spec_or_fn)
    if type(spec_or_fn) == "function" then
        local spec = {}
        spec_or_fn(make_task_builder(spec))
        _state.tasks[name] = spec
    else
        _state.tasks[name] = spec_or_fn
    end
end

function M.config(cfg)
    if type(cfg) ~= "table" then
        return cfg
    end
    if type(cfg.settings) == "table" then
        for k, v in pairs(cfg.settings) do
            _state.settings[k] = v
        end
    end
    if type(cfg.flake) == "table" then
        _state.flake = cfg.flake
    end
    if type(cfg.tools) == "table" then
        add_pkg_batch(_state.tools, cfg.tools)
    end
    if type(cfg.libraries) == "table" then
        add_pkg_batch(_state.libraries, cfg.libraries)
    end
    if type(cfg.env) == "table" then
        for k, v in pairs(cfg.env) do
            _state.env[k] = v
        end
    end
    if type(cfg.tasks) == "table" then
        for k, v in pairs(cfg.tasks) do
            _state.tasks[k] = v
        end
    end
    return cfg
end

function M._finalize()
    return _state
end

return M
"##;

fn luau_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Errors produced while typechecking, compiling, evaluating, or executing `malm.luau`.
#[derive(Debug, Error)]
pub enum ScriptError {
    /// Static Luau typecheck failed before execution.
    #[error("typecheck failed:\n{0}")]
    TypeCheck(String),
    /// Luau syntax or bytecode compilation failed.
    #[error("compile failed:\n{0}")]
    Compile(String),
    /// Script exceeded its wall-clock timeout, gas, or memory budget.
    #[error("script exceeded resource budget:\n{0}")]
    BudgetExceeded(String),
    /// Runtime error raised by the script.
    #[error("runtime error:\n{0}")]
    Runtime(String),
    /// Script returned nothing instead of a `MalmConfig` table.
    #[error("`{0}` did not return a `MalmConfig` table")]
    MissingReturn(String),
    /// Returned Luau table could not be converted into a [`ConfigFile`].
    #[error("invalid `MalmConfig` value in `{filename}`: {source}")]
    Deserialize {
        /// Script filename.
        filename: String,
        /// Underlying JSON deserialization error.
        #[source]
        source: serde_json::Error,
    },
    /// Failed to initialize the Luau surface or host runtime.
    #[error("failed to initialize Luau runtime: {0}")]
    Init(String),
}

/// Starter `malm.luau` template written by `malm init --luau`.
pub const STARTER_LUAU: &str = r#"--!strict
-- Editor autocomplete works automatically via `.luaurc` + `.malm/malm.luau` (`malm types --setup`).
-- Run `malm check` to typecheck and validate, `malm tasks` to list tasks.

local malm = require("@malm")

-- malm.add_tool("ripgrep", "15.2")
-- malm.add_library("openssl", "3.6")
-- malm.set_env("RUST_LOG", "info")

malm.task("hello", function(t)
    t.desc("Example Luau task")
    t.on_run(function(ctx)
        ctx.print(`hello from malm.luau on {ctx.os}/{ctx.arch}`)
    end)
end)
"#;

const EVAL_DRIVER: &str = r#"
local malm = require("@malm")
local ret = require("@project")
if type(ret) == "table" then
    malm.config(ret)
end
return malm._finalize()
"#;

/// Typechecks and evaluates a `malm.luau` source string inside the sandboxed Luau VM,
/// returning a validated [`ConfigFile`].
///
/// # Errors
///
/// Returns [`ScriptError`] if typechecking, compilation, execution, budget limits, or
/// deserialization fails.
pub fn eval_malm_luau(
    source: &str,
    filename: &str,
    ctx: &HostContext,
) -> Result<ConfigFile, ScriptError> {
    eval_malm_luau_with_limits(
        source,
        filename,
        ctx,
        DEFAULT_TIMEOUT,
        Limits::metered(DEFAULT_GAS, DEFAULT_MAX_MEMORY_BYTES),
    )
}

/// Like [`eval_malm_luau`] with explicit timeout and VM resource limits.
///
/// # Errors
///
/// Returns [`ScriptError`] if typechecking, compilation, execution, budget limits, or
/// deserialization fails.
pub fn eval_malm_luau_with_limits(
    source: &str,
    filename: &str,
    ctx: &HostContext,
    timeout: Duration,
    limits: Limits,
) -> Result<ConfigFile, ScriptError> {
    let source_provider = project_source::ProjectSource::new(source, filename);

    let surface = Surface::builder()
        .typed_module(Arc::new(MalmModule::new(ctx.clone())), ["@malm"])
        .module_source(Arc::new(source_provider))
        .build()
        .map_err(|err| ScriptError::Init(err.to_string()))?;

    let root = Source::text(ModuleId::new(filename), source.to_owned())
        .with_metadata(SourceMetadata::new(filename));

    // Statically typecheck `malm.luau` against `@malm` before executing anything.
    drop(
        run_local(surface.prepare_graph_with_options(root, PrepareOptions::new()))
            .map_err(|err| ScriptError::Init(err.to_string()))?
            .map_err(|err| match err {
                PrepareGraphError::DiagnosticsRejected { ref graph, .. } => {
                    let items: Vec<(String, u32, u32, String)> = graph
                        .diagnostics()
                        .entries()
                        .iter()
                        .map(|entry| {
                            let view = entry.view();
                            let begin = view.diagnostic.primary_location.begin;
                            (
                                view.display_name.to_owned(),
                                begin.line,
                                begin.column,
                                view.diagnostic.message,
                            )
                        })
                        .collect();
                    let formatted = format_typecheck_diagnostics(filename, source, &items);
                    ScriptError::TypeCheck(if formatted.is_empty() {
                        err.to_string()
                    } else {
                        formatted
                    })
                }
                PrepareGraphError::Compile { .. } | PrepareGraphError::DependencyCompile { .. } => {
                    ScriptError::Compile(err.to_string())
                }
                PrepareGraphError::MissingSourceObservation { .. }
                | PrepareGraphError::SourceSeal { .. }
                | PrepareGraphError::GraphCheck { .. } => ScriptError::Init(err.to_string()),
            })?,
    );

    let mut effective_limits = limits;
    effective_limits.deadline = Instant::now().checked_add(timeout).map(Deadline::Wall);

    let mut vm = surface
        .vm_builder(&VmConfig::untrusted(
            Ambient::production(1),
            effective_limits,
        ))
        .build()
        .map_err(|err| ScriptError::Init(err.to_string()))?;

    let driver_chunk = compile_source(EVAL_DRIVER, &CompileOptions::default(), None)
        .map_err(|err| ScriptError::Compile(err.to_string()))?;
    let driver_module = vm
        .load_named_module(&driver_chunk, ModuleId::new(filename), filename.as_bytes())
        .map_err(|err| ScriptError::Runtime(err.to_string()))?;
    let results = vm
        .exec(&driver_module, CallOptions::new())
        .map_err(|err| classify_exec_error(&err));
    vm.unload(driver_module);
    let results = results?;

    let Some(first) = results.first() else {
        return Err(ScriptError::MissingReturn(filename.to_owned()));
    };

    let json = snapshot_to_json(first, filename)?;
    serde_json::from_value::<ConfigFile>(json).map_err(|err| ScriptError::Deserialize {
        filename: filename.to_owned(),
        source: err,
    })
}

const MAX_DISPLAYED_DIAGNOSTICS: usize = 5;

fn format_typecheck_diagnostics(
    root_name: &str,
    source: &str,
    entries: &[(String, u32, u32, String)],
) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let total = entries.len();
    let mut out = Vec::new();

    for (module_name, line_no, col_no, message) in entries.iter().take(MAX_DISPLAYED_DIAGNOSTICS) {
        let is_root = module_name == root_name;
        if is_root {
            out.push(format!("  line {line_no}:{col_no}: {message}"));
            if let Some(src_line) = usize::try_from(*line_no)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|idx| lines.get(idx))
            {
                let gutter = format!("{line_no}");
                let pad = " ".repeat(gutter.len());
                let caret_pad = " ".repeat(usize::try_from(*col_no).unwrap_or(1).saturating_sub(1));
                out.push(format!("    {gutter} | {src_line}"));
                out.push(format!("    {pad} | {caret_pad}^"));
            }
        } else {
            let display = module_name.strip_prefix("@local/").unwrap_or(module_name);
            out.push(format!("  {display}:{line_no}:{col_no}: {message}"));
        }
    }

    if total > MAX_DISPLAYED_DIAGNOSTICS {
        let remaining = total - MAX_DISPLAYED_DIAGNOSTICS;
        out.push(format!("  ... and {remaining} more error(s)"));
    }

    out.join("\n")
}

pub(crate) fn classify_exec_error(err: &ExecError) -> ScriptError {
    match err {
        ExecError::Stopped(StopReason::Deadline | StopReason::Cancelled) => {
            ScriptError::BudgetExceeded(err.to_string())
        }
        ExecError::Script(script_err) => {
            let value_msg = script_err.value().display_lua();
            let full = match script_err.traceback() {
                Some(tb) if !tb.trim().is_empty() => format!("{value_msg}\n{tb}"),
                _ => value_msg.clone(),
            };
            let lower = value_msg.to_ascii_lowercase();
            if lower.contains("budget") || lower.contains("gas") || lower.contains("memory") {
                ScriptError::BudgetExceeded(full)
            } else {
                ScriptError::Runtime(full)
            }
        }
        ExecError::PanicPoison | ExecError::Entry { .. } | ExecError::Marshal { .. } => {
            ScriptError::Runtime(err.to_string())
        }
    }
}

fn snapshot_to_json(val: &ValueSnapshot, filename: &str) -> Result<JsonValue, ScriptError> {
    match val {
        ValueSnapshot::Nil => Ok(JsonValue::Null),
        ValueSnapshot::Boolean(b) => Ok(JsonValue::Bool(*b)),
        ValueSnapshot::Integer(i) => Ok(JsonValue::Number(Number::from(*i))),
        ValueSnapshot::Number(n) => Number::from_f64(*n).map(JsonValue::Number).ok_or_else(|| {
            ScriptError::Runtime(format!(
                "`{filename}`: non-finite number `{n}` in MalmConfig"
            ))
        }),
        ValueSnapshot::String(bytes) => {
            let s = String::from_utf8(bytes.clone()).map_err(|err| {
                ScriptError::Runtime(format!(
                    "`{filename}`: non-UTF-8 string in MalmConfig: {err}"
                ))
            })?;
            Ok(JsonValue::String(s))
        }
        ValueSnapshot::Opaque("function") => {
            let mut m = Map::new();
            m.insert("__malm_script".to_owned(), JsonValue::Bool(true));
            Ok(JsonValue::Object(m))
        }
        ValueSnapshot::Table(pairs) => table_snapshot_to_json(pairs, filename),
        other @ (ValueSnapshot::Vector(_)
        | ValueSnapshot::LightUserdata { .. }
        | ValueSnapshot::Buffer(_)
        | ValueSnapshot::Opaque(_)) => Err(ScriptError::Runtime(format!(
            "`{filename}`: unsupported value `{}` in MalmConfig",
            other.type_name()
        ))),
    }
}

fn table_snapshot_to_json(
    pairs: &[ruau_vm::MarshaledPair],
    filename: &str,
) -> Result<JsonValue, ScriptError> {
    if pairs.is_empty() {
        return Ok(JsonValue::Object(Map::new()));
    }

    // Check if the table is a 1-based contiguous integer array (1..=N).
    let mut int_entries: Vec<(i64, &ValueSnapshot)> = Vec::with_capacity(pairs.len());
    let mut all_int = true;
    for pair in pairs {
        if let ValueSnapshot::Integer(i) = pair.key
            && i >= 1
        {
            int_entries.push((i, &pair.value));
        } else if let ValueSnapshot::Number(n) = pair.key
            && n.fract() == 0.0
            && n >= 1.0
        {
            #[expect(
                clippy::as_conversions,
                clippy::cast_possible_truncation,
                reason = "validated integral positive f64 table index"
            )]
            int_entries.push((n as i64, &pair.value));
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
                arr.push(snapshot_to_json(v, filename)?);
            }
            return Ok(JsonValue::Array(arr));
        }
    }

    let mut map = Map::new();
    for pair in pairs {
        let key = if let ValueSnapshot::String(ref bytes) = pair.key {
            String::from_utf8(bytes.clone()).map_err(|err| {
                ScriptError::Runtime(format!(
                    "`{filename}`: non-UTF-8 table key in MalmConfig: {err}"
                ))
            })?
        } else {
            return Err(ScriptError::Runtime(format!(
                "`{filename}`: expected string table key, got `{}`",
                pair.key.type_name()
            )));
        };
        map.insert(key, snapshot_to_json(&pair.value, filename)?);
    }
    Ok(JsonValue::Object(map))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use malm_core::config::ToolSpec;
    use malm_core::task::TaskRun;

    #[test]
    fn evaluates_starter_template_cleanly() {
        let cfg = eval_malm_luau(STARTER_LUAU, "malm.luau", &HostContext::default()).unwrap();
        assert!(cfg.tasks.contains_key("hello"));
        assert!(cfg.tasks["hello"].run.is_script());
    }

    #[test]
    fn supports_os_branching_and_mixed_shell_and_luau_tasks() {
        let script = r#"
--!strict
local malm = require("@malm")

local libs: { [string]: malm.ToolSpec } = {
    openssl = "3.6",
}
if malm.os == "linux" then
    libs.alsa = "1.2"
end

return malm.config({
    settings = { default_backend = "nix" },
    tools = {
        ripgrep = "15.2",
        fd = { version = "10.2", backend = "nix" },
    },
    libraries = libs,
    env = {
        RUST_LOG = if malm.profile == "release" then "warn" else "debug",
    },
    tasks = {
        check = {
            desc = "Run checks",
            run = { "cargo fmt --check", "cargo test" },
            env = { RUST_BACKTRACE = "1" },
        },
        scripted = {
            desc = "Luau callback",
            run = function(ctx)
                ctx.print(ctx.os)
            end,
        },
    },
})
"#;
        let linux_ctx = HostContext {
            os: "linux".into(),
            arch: "x86_64".into(),
            profile: "release".into(),
        };
        let cfg = eval_malm_luau(script, "malm.luau", &linux_ctx).unwrap();
        assert_eq!(cfg.tools["ripgrep"], ToolSpec::Simple("15.2".into()));
        assert!(cfg.libraries.contains_key("alsa"));
        assert_eq!(cfg.env["RUST_LOG"], "warn");
        assert_eq!(
            cfg.tasks["check"].run,
            TaskRun::Multiple(vec!["cargo fmt --check".into(), "cargo test".into()])
        );
        assert!(cfg.tasks["scripted"].run.is_script());
    }

    #[test]
    fn catches_type_errors_before_execution() {
        let bad = r#"
--!strict
local malm = require("@malm")
return malm.config({
    tools = { ripgrep = 123 },
})
"#;
        let err = eval_malm_luau(bad, "malm.luau", &HostContext::default()).unwrap_err();
        assert!(matches!(err, ScriptError::TypeCheck(_)), "got: {err:?}");
    }

    #[test]
    fn stops_infinite_loops_via_budget() {
        let hang = r#"
--!strict
local malm = require("@malm")
while true do end
return malm.config({})
"#;
        let err = eval_malm_luau_with_limits(
            hang,
            "hang.luau",
            &HostContext::default(),
            Duration::from_millis(40),
            Limits::metered(1_000_000, 8 * 1024 * 1024),
        )
        .unwrap_err();
        assert!(
            matches!(err, ScriptError::BudgetExceeded(_)),
            "got: {err:?}"
        );
    }

    #[test]
    fn supports_xmake_style_builder_calls_without_return() {
        let script = r#"
--!strict
local malm = require("@malm")

malm.set_backend("nix")
malm.set_default_task("build")
malm.add_tool("ripgrep", "15.2")
malm.add_tools({ "fd@latest" })
malm.add_library("openssl", "3.6")
if malm.is_os("linux") then
    malm.add_libraries({ "alsa@1.2" })
end
malm.set_env("RUST_LOG", "debug")

malm.task("fmt", function(t)
    t.desc("Format")
    t.run("cargo fmt --all -- --check")
end)

malm.task("build", function(t)
    t.desc("Build")
    t.depends("fmt")
    t.arg("profile", { default = "debug" })
    t.on_run(function(ctx)
        ctx.print(ctx.args.profile)
    end)
end)
"#;
        let linux_ctx = HostContext {
            os: "linux".into(),
            arch: "x86_64".into(),
            profile: "default".into(),
        };
        let cfg = eval_malm_luau(script, "malm.luau", &linux_ctx).unwrap();
        assert_eq!(cfg.settings.default_backend.as_deref(), Some("nix"));
        assert_eq!(cfg.settings.default_task.as_deref(), Some("build"));
        assert_eq!(cfg.tools["ripgrep"], ToolSpec::Simple("15.2".into()));
        assert_eq!(cfg.tools["fd"], ToolSpec::Simple("latest".into()));
        assert_eq!(cfg.libraries["openssl"], ToolSpec::Simple("3.6".into()));
        assert_eq!(cfg.libraries["alsa"], ToolSpec::Simple("1.2".into()));
        assert_eq!(cfg.env["RUST_LOG"], "debug");
        assert_eq!(cfg.tasks["build"].depends, vec!["fmt"]);
        assert!(cfg.tasks["build"].run.is_script());
    }

    #[test]
    fn runs_imperative_luau_task_with_fs_and_args() {
        let dir = std::env::temp_dir().join(format!("malm-script-rt-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();

        let script = r#"
--!strict
local malm = require("@malm")
return malm.config({
    tasks = {
        greet = {
            args = { { name = "who", default = "world" } },
            run = function(ctx)
                local out = ctx.path.join(ctx.cwd, "out.txt")
                ctx.fs.write(out, "hi " .. ctx.args.who .. " from " .. (ctx.env("CUSTOM") or ""))
            end,
        },
    },
})
"#;
        let mut env = BTreeMap::new();
        env.insert("CUSTOM".into(), "malm".into());
        let mut args = BTreeMap::new();
        args.insert("who".into(), "flye".into());

        run_malm_luau_task(
            script,
            "malm.luau",
            "greet",
            &HostContext::default(),
            TaskRuntime {
                cwd: dir.clone(),
                env,
                args,
                passthrough: Vec::new(),
                json_mode: false,
                auto_yes: false,
            },
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join("out.txt")).unwrap(),
            "hi flye from malm"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn confirm_answer_parsing_handles_defaults_and_cases() {
        use task_rt::ConfirmDefault;
        assert!(!task_rt::parse_confirm_answer("", ConfirmDefault::No));
        assert!(task_rt::parse_confirm_answer("", ConfirmDefault::Yes));
        assert!(task_rt::parse_confirm_answer("y\n", ConfirmDefault::No));
        assert!(task_rt::parse_confirm_answer(
            "  YES \r\n",
            ConfirmDefault::No
        ));
        assert!(!task_rt::parse_confirm_answer("n\n", ConfirmDefault::Yes));
        assert!(!task_rt::parse_confirm_answer("nope", ConfirmDefault::Yes));
    }

    #[test]
    fn prompt_select_and_multi_select_parsers_validate_choices_and_defaults() {
        let opts = task_rt::PromptOpts {
            default: Some("kolbo".into()),
            allow_empty: false,
            choices: vec!["kolbo".into(), "laptop".into(), "bropor".into()],
        };
        assert_eq!(
            task_rt::validate_prompt_answer("\n", &opts).unwrap(),
            "kolbo"
        );
        assert_eq!(
            task_rt::validate_prompt_answer("laptop\n", &opts).unwrap(),
            "laptop"
        );
        assert!(task_rt::validate_prompt_answer("invalid\n", &opts).is_err());

        let choices = vec!["limine".into(), "tpm2".into(), "cleanup".into()];
        assert_eq!(
            task_rt::parse_select_answer("", &choices, Some(1)).unwrap(),
            "tpm2"
        );
        assert_eq!(
            task_rt::parse_select_answer("3", &choices, None).unwrap(),
            "cleanup"
        );
        assert_eq!(
            task_rt::parse_select_answer("limine", &choices, None).unwrap(),
            "limine"
        );
        assert!(task_rt::parse_select_answer("9", &choices, None).is_err());

        assert_eq!(
            task_rt::parse_multi_select_answer("3, 1, 1", &choices, None).unwrap(),
            vec!["limine", "cleanup"]
        );
        assert_eq!(
            task_rt::parse_multi_select_answer("all", &choices, None).unwrap(),
            choices
        );
        assert_eq!(
            task_rt::parse_multi_select_answer("none", &choices, None).unwrap(),
            Vec::<String>::new()
        );
        assert!(task_rt::parse_multi_select_answer("bogus", &choices, None).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_effective_uid_from_proc_status() {
        let sample = "Name:\tmalm\nUid:\t1000\t0\t0\t0\nGid:\t100\t100\t100\t100\n";
        assert_eq!(
            task_rt::parse_effective_uid_from_proc_status(sample),
            Some(0)
        );
        let user = "Name:\tmalm\nUid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(
            task_rt::parse_effective_uid_from_proc_status(user),
            Some(1000)
        );
    }

    #[test]
    fn runs_imperative_luau_task_with_json_confirm_prompt_and_runtime_probes() {
        let dir = std::env::temp_dir().join(format!("malm-script-rt-io-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();

        let script = r#"
--!strict
local malm = require("@malm")
malm.task("probe", function(t)
    t.on_run(function(ctx)
        local decoded = ctx.json.decode('{"installed":true,"vendors":["microsoft","builtin-db"],"count":2}')
        assert(decoded.installed == true)
        assert(decoded.vendors[1] == "microsoft")
        assert(decoded.count == 2)
        assert(ctx.yes == true)
        assert(ctx.confirm("Proceed?", false) == true)
        assert(type(ctx.is_tty()) == "boolean")
        assert(type(ctx.is_root()) == "boolean")
        local fallback = ctx.prompt("Host", { default = "kolbo", choices = { "kolbo", "laptop" } })
        local picked = ctx.select("Loader", { "systemd-boot", "limine" }, 2)
        local feats = ctx.multi_select("Features", { "sb", "tpm2" }, { "sb", "tpm2" })
        local encoded = ctx.json.encode({ host = fallback, loader = picked, feats = feats, ok = true, count = 2 })
        assert(string.find(encoded, '"count":2', 1, true) ~= nil)
        ctx.fs.write(ctx.path.join(ctx.cwd, "result.json"), encoded)
    end)
end)
"#;

        run_malm_luau_task(
            script,
            "malm.luau",
            "probe",
            &HostContext::default(),
            TaskRuntime {
                cwd: dir.clone(),
                env: BTreeMap::new(),
                args: BTreeMap::new(),
                passthrough: Vec::new(),
                json_mode: true,
                auto_yes: true,
            },
        )
        .unwrap();

        let written = std::fs::read_to_string(dir.join("result.json")).unwrap();
        let parsed: JsonValue = serde_json::from_str(&written).unwrap();
        assert_eq!(parsed["host"], "kolbo");
        assert_eq!(parsed["loader"], "limine");
        assert_eq!(parsed["feats"], serde_json::json!(["sb", "tpm2"]));
        assert_eq!(parsed["ok"], true);
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn ui_helpers_align_ansi_text_and_render_cleanly() {
        use ui::ColorMode;
        let green = ui::paint("enabled", "32", ColorMode::Color);
        assert_eq!(ui::visible_width(&green), 7);
        assert_eq!(ui::paint("plain", "32", ColorMode::Plain), "plain");

        let steps = ui::render_steps(
            "Setup",
            &[
                ui::StepEntry {
                    status: "done".into(),
                    label: "First".into(),
                    detail: None,
                },
                ui::StepEntry {
                    status: "next".into(),
                    label: "Second".into(),
                    detail: Some("ready".into()),
                },
            ],
            ColorMode::Plain,
        );
        assert!(steps.contains("✓ 1. First"));
        assert!(steps.contains("→ 2. Second (ready)"));

        let kv = ui::render_kv(
            Some("Probes"),
            &[("Boot".into(), green), ("Secure Boot".into(), "yes".into())],
            ColorMode::Plain,
        );
        assert!(kv.contains("Boot         \x1b[32menabled\x1b[0m"));

        let tbl = ui::render_table(
            &["Host".into(), "Loader".into()],
            &[vec!["kolbo".into(), "limine".into()]],
            ColorMode::Plain,
        );
        assert!(tbl.contains("kolbo"));
        assert!(tbl.contains("limine"));

        let panel = ui::render_panel(
            Some("BIOS"),
            &["1. Enable Secure Boot".into()],
            ColorMode::Plain,
        );
        assert!(panel.contains("╭─ BIOS"));
        assert!(panel.contains("│ 1. Enable Secure Boot"));
    }

    #[test]
    fn supports_relative_require_and_blocks_parent_escape() {
        let dir = std::env::temp_dir().join(format!("malm-script-req-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("malm-script-outside-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        drop(std::fs::remove_dir_all(&outside));
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        std::fs::write(
            dir.join("scripts/helper.luau"),
            r#"
--!strict
local M = {}
function M.greeting(name: string): string
    return "hello " .. name
end
return M
"#,
        )
        .unwrap();

        std::fs::write(outside.join("secret.luau"), "return { secret = true }\n").unwrap();

        let main_path = dir.join("malm.luau");
        let main_src = r#"
--!strict
local malm = require("@malm")
local helper = require("./scripts/helper")

malm.task("hi", function(t)
    t.arg("who", { default = "kolbo", choices = { "kolbo", "laptop" } })
    t.on_run(function(ctx)
        ctx.fs.mkdir("sub")
        ctx.fs.write("sub/a.txt", helper.greeting(ctx.args.who))
        local names = ctx.fs.read_dir("sub")
        assert(names[1] == "a.txt")
        local cap = ctx.capture({ cmd = { "cat" }, stdin = "piped-ok" })
        assert(cap.stdout == "piped-ok")
        assert(ctx.which("sh") ~= nil)
        ctx.info("checked")
        ctx.fs.write("out.txt", helper.greeting(ctx.args.who) .. ":" .. cap.stdout)
        ctx.fs.remove_dir("sub")
        assert(not ctx.fs.exists("sub"))
    end)
end)
"#;
        std::fs::write(&main_path, main_src).unwrap();

        let filename = main_path.to_string_lossy().into_owned();
        let cfg = eval_malm_luau(main_src, &filename, &HostContext::default()).unwrap();
        assert_eq!(cfg.tasks["hi"].args[0].choices, vec!["kolbo", "laptop"]);

        let mut env = BTreeMap::new();
        if let Ok(path_val) = std::env::var("PATH") {
            env.insert("PATH".into(), path_val);
        }
        let mut args = BTreeMap::new();
        args.insert("who".into(), "kolbo".into());
        run_malm_luau_task(
            main_src,
            &filename,
            "hi",
            &HostContext::default(),
            TaskRuntime {
                cwd: dir.clone(),
                env,
                args,
                passthrough: Vec::new(),
                json_mode: true,
                auto_yes: true,
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("out.txt")).unwrap(),
            "hello kolbo:piped-ok"
        );

        let escape_src = format!(
            "local _ = require(\"../{}/secret\")\nreturn {{}}\n",
            outside.file_name().unwrap().to_string_lossy()
        );
        assert!(eval_malm_luau(&escape_src, &filename, &HostContext::default()).is_err());

        drop(std::fs::remove_dir_all(&dir));
        drop(std::fs::remove_dir_all(&outside));
    }

    #[test]
    fn supports_flake_tool_specs_in_luau_and_preserves_version_conflict() {
        let script = r#"
--!strict
local malm = require("@malm")
malm.add_tool("nixfmt", nil, { flake = "nixpkgs#nixfmt" })
malm.add_tools({ rust = { flake = ".#dev-rust" } })
"#;
        let cfg = eval_malm_luau(script, "malm.luau", &HostContext::default()).unwrap();
        assert_eq!(cfg.tools["nixfmt"].flake_ref(), Some("nixpkgs#nixfmt"));
        assert_eq!(cfg.tools["rust"].flake_ref(), Some(".#dev-rust"));

        let conflict = r#"
--!strict
local malm = require("@malm")
malm.add_tool("nixfmt", "1.0", { flake = "nixpkgs#nixfmt" })
"#;
        let conflict_cfg = eval_malm_luau(conflict, "malm.luau", &HostContext::default()).unwrap();
        assert!(malm_core::config::ResolvedConfig::merge(None, &[conflict_cfg]).is_err());
    }

    #[test]
    fn supports_use_flake_and_config_flake_in_luau() {
        let script = r#"
--!strict
local malm = require("@malm")
malm.use_flake(".#default", {
    watch = { "rust-toolchain.toml" },
    shell_hook = true,
})
"#;
        let cfg = eval_malm_luau(script, "malm.luau", &HostContext::default()).unwrap();
        assert_eq!(cfg.flake.dev_shell.as_deref(), Some(".#default"));
        assert_eq!(cfg.flake.watch, ["rust-toolchain.toml"]);
        assert!(cfg.flake.shell_hook);

        let decl = r#"
--!strict
local malm = require("@malm")
return malm.config({
    flake = {
        dev_shell = ".#dev",
    },
})
"#;
        let decl_cfg = eval_malm_luau(decl, "malm.luau", &HostContext::default()).unwrap();
        assert_eq!(decl_cfg.flake.dev_shell.as_deref(), Some(".#dev"));
        assert!(!decl_cfg.flake.shell_hook);
    }
}
