//! Shared Luau type definitions for `@malm` (used by `ruau`, `malm types`, and `.luaurc`).

/// Core Luau type aliases shared between `ruau`'s `@malm` native module, `.malm/malm.luau`,
/// and `malm explain`.
const MALM_SHARED_TYPES: &str = r#"--- Project settings table for declarative `malm.config({ settings = ... })`.
export type SettingsSpec = {
    --- Default backend name for packages without an explicit backend (default: `nix`).
    default_backend: string?,
    --- Task run when `malm run` is invoked without a task name.
    default_task: string?,
}

--- Package version string (`15.2`, `latest`) or table with explicit backend or Nix flake ref.
export type ToolSpec = string | {
    --- Version prefix or `latest` (see `malm explain versions`). Mutually exclusive with `flake`.
    version: string?,
    --- Explicit backend name override (e.g. `nix`, `aqua`).
    backend: string?,
    --- Explicit Nix flake reference (e.g. `nixpkgs#nixfmt`, `.#dev-rust`).
    flake: string?,
}

--- Optional settings passed as the third argument to `malm.add_tool` / `malm.add_library`.
export type ToolOpts = {
    --- Explicit backend name override (e.g. `nix`, `aqua`).
    backend: string?,
    --- Explicit Nix flake reference (e.g. `nixpkgs#nixfmt`, `.#dev-rust`).
    flake: string?,
}

--- Optional settings passed as the second argument to `malm.use_flake`.
export type FlakeOpts = {
    --- Extra project-relative files hashed into the cache key (e.g. `{ "rust-toolchain.toml" }`).
    watch: { string }?,
    --- Evaluate `shellHook` once at build time and capture its exported env diff (default: `false`).
    shell_hook: boolean?,
}

--- Declarative `[flake]` table used inside `malm.config({ flake = ... })`.
export type FlakeSpec = {
    --- Nix flake devShell reference (e.g. `".#default"`, `"."`).
    dev_shell: string,
    --- Extra project-relative files hashed into the cache key.
    watch: { string }?,
    --- Evaluate `shellHook` once at build time and capture its exported env diff (default: `false`).
    shell_hook: boolean?,
}

--- Options passed to `t.arg(name, opts?)` inside `malm.task`.
export type TaskArgOpts = {
    --- Default value when the argument is omitted on the CLI.
    default: string?,
    --- Short description of the argument.
    desc: string?,
    --- Optional list of allowed values validated before running the task.
    choices: { string }?,
}

--- Declarative task argument entry used inside `TaskSpec.args`.
export type TaskArgSpec = {
    --- Argument name (bound via positional arg or `name=value`).
    name: string,
    --- Default value when omitted on the CLI.
    default: string?,
    --- Short description of the argument.
    desc: string?,
    --- Optional list of allowed values validated before running the task.
    choices: { string }?,
}

--- Options table accepted by `ctx.exec`, `ctx.try_exec`, `ctx.capture`, and `ctx.try_capture`.
export type ExecOpts = {
    --- Shell command string or argv list.
    cmd: string | { string },
    --- Working directory override (relative paths resolve from `ctx.cwd`).
    cwd: string?,
    --- Extra environment variables merged into the task environment for this call.
    env: { [string]: string }?,
    --- Optional UTF-8 string piped to the subprocess standard input.
    stdin: string?,
}

--- Process output returned by `ctx.capture(cmd)` and `ctx.try_capture(cmd)`.
export type ExecResult = {
    --- Process exit code (0 on success).
    code: number,
    --- Captured UTF-8 standard output.
    stdout: string,
    --- Captured UTF-8 standard error.
    stderr: string,
}

--- Filesystem helpers available on `ctx.fs` inside `t.on_run(function(ctx) ... end)`.
export type FsApi = {
    --- True if path exists (relative paths resolve from `ctx.cwd`).
    exists: (path: string) -> boolean,
    --- True if path is a regular file.
    is_file: (path: string) -> boolean,
    --- True if path is a directory.
    is_dir: (path: string) -> boolean,
    --- Read UTF-8 file contents, or `nil` if the file does not exist.
    read: (path: string) -> string?,
    --- Write UTF-8 text to a file (preserves existing symlinks).
    write: (path: string, content: string) -> (),
    --- Create a directory and missing parents (`mkdir -p`).
    mkdir: (path: string) -> (),
    --- List sorted entry names inside a directory.
    read_dir: (path: string) -> { string },
    --- Remove a file if present (no-op if missing).
    remove: (path: string) -> (),
    --- Recursively remove a directory if present (no-op if missing; refuses `/`).
    remove_dir: (path: string) -> (),
    --- Atomic file copy via sibling temp file + rename (safe for live binaries).
    copy: (src: string, dst: string) -> (),
    --- Set Unix file permissions (e.g. `0x1ed` for 0755).
    chmod: (path: string, mode: number) -> (),
}

--- Path manipulation helpers available on `ctx.path` inside `t.on_run(function(ctx) ... end)`.
export type PathApi = {
    --- Join path segments cleanly using the OS separator.
    join: (...string) -> string,
    --- Return the final path component (or empty string).
    basename: (path: string) -> string,
    --- Return the parent directory (or empty string).
    dirname: (path: string) -> string,
}

--- Options passed as the second argument to `ctx.prompt(prompt, opts?)`.
export type PromptOpts = {
    --- Default value returned when input is empty (or non-interactive).
    default: string?,
    --- Allow empty input when no default is set (default: `false`; re-prompts if empty).
    allow_empty: boolean?,
    --- Optional list of allowed values (re-prompts until input matches one of them).
    choices: { string }?,
}

--- JSON helpers available on `ctx.json` inside `t.on_run(function(ctx) ... end)`.
export type JsonApi = {
    --- Parse a UTF-8 JSON string into a Luau value (`nil`, boolean, number, string, or table).
    decode: (text: string) -> any,
    --- Serialize a Luau value into a compact UTF-8 JSON string.
    encode: (value: any) -> string,
}

--- Inline ANSI styling helpers available on `ctx.style` (automatically plain text when piped, under `NO_COLOR`, or `--json`).
export type StyleApi = {
    --- Bold text.
    bold: (text: string) -> string,
    --- Dimmed/muted text.
    dim: (text: string) -> string,
    --- Red text.
    red: (text: string) -> string,
    --- Green text.
    green: (text: string) -> string,
    --- Yellow text.
    yellow: (text: string) -> string,
    --- Blue text.
    blue: (text: string) -> string,
    --- Cyan text.
    cyan: (text: string) -> string,
}

--- Single step entry passed to `ctx.ui.steps(title, items)`.
export type StepItem = {
    --- Step state: `"done"`, `"next"`, `"todo"`, `"warn"`, or `"fail"`.
    status: "done" | "next" | "todo" | "warn" | "fail",
    --- Short human-readable label for the step.
    label: string,
    --- Optional muted detail shown beside the label.
    detail: string?,
}

--- Declarative terminal UI helpers available on `ctx.ui` inside `t.on_run(function(ctx) ... end)`.
export type UiApi = {
    --- Print a bold section heading with a subtle divider.
    header: (title: string) -> (),
    --- Print a status-badged checklist (`done`, `next`, `todo`, `warn`, `fail`).
    steps: (title: string, items: { StepItem }) -> (),
    --- Print an aligned key-value summary block (`title` optional; rows are `{ key, value }` pairs).
    kv: (title: string?, rows: { { string } }) -> (),
    --- Print an aligned multi-column table with headers and rows.
    table: (headers: { string }, rows: { { string } }) -> (),
    --- Print a bordered callout box around `lines` with an optional `title`.
    panel: (title: string?, lines: { string }) -> (),
}

--- Runtime context (`ctx`) passed to `t.on_run(function(ctx) ... end)` during `malm run`.
export type TaskContext = {
    --- Host OS (`linux`, `macos`, `windows`).
    os: string,
    --- Host CPU architecture (`x86_64`, `aarch64`).
    arch: string,
    --- Resolved absolute working directory for this task.
    cwd: string,
    --- Bound task arguments (`ctx.args.name`).
    args: { [string]: string },
    --- Trailing arguments passed after `--`.
    passthrough: { string },
    --- Read an environment variable from the resolved task environment (`nil` if unset).
    env: (name: string) -> string?,
    --- Locate an executable on the task's resolved `PATH` (`nil` if not found).
    which: (program: string) -> string?,
    --- Run a command (shell string, argv list, or `ExecOpts`) with inherited stdio; fails task on non-zero exit.
    exec: (cmd: string | { string } | ExecOpts) -> number,
    --- Run a command with inherited stdio and return its exit code without failing.
    try_exec: (cmd: string | { string } | ExecOpts) -> number,
    --- Run a command and capture `{ code, stdout, stderr }`; fails task on non-zero exit.
    capture: (cmd: string | { string } | ExecOpts) -> ExecResult,
    --- Run a command and capture `{ code, stdout, stderr }` without failing on non-zero exit.
    try_capture: (cmd: string | { string } | ExecOpts) -> ExecResult,
    --- Filesystem helpers (see `malm explain ctx.fs`).
    fs: FsApi,
    --- Path manipulation helpers (see `malm explain ctx.path`).
    path: PathApi,
    --- JSON encode/decode helpers (see `malm explain ctx.json`).
    json: JsonApi,
    --- Inline ANSI text styling helpers (see `malm explain ctx.style`).
    style: StyleApi,
    --- Declarative terminal UI helpers (see `malm explain ctx.ui`).
    ui: UiApi,
    --- True when `--yes` / `-y` was passed to `malm run`.
    yes: boolean,
    --- True when standard input is attached to an interactive terminal.
    is_tty: () -> boolean,
    --- True when the effective user ID is root (0 on Unix, always false on Windows).
    is_root: () -> boolean,
    --- Prompt `[y/N]` (or `[Y/n]` when `default` is true) on stderr; returns true immediately under `--yes`.
    confirm: (prompt: string, default: boolean?) -> boolean,
    --- Read a line of text from stdin (`opts` may be a default string or `PromptOpts` table with `default`, `allow_empty`, `choices`).
    prompt: (prompt: string, opts: (string | PromptOpts)?) -> string,
    --- Display a numbered menu on stderr and return the selected choice (`default` may be a choice string or 1-based index).
    select: (prompt: string, choices: { string }, default: (string | number)?) -> string,
    --- Display a numbered multi-select menu on stderr (comma-separated numbers/names, `all`, `none`) and return selected choices.
    multi_select: (prompt: string, choices: { string }, defaults: { string }?) -> { string },
    --- Write a line to stdout (or stderr under `--json`).
    print: (msg: string) -> (),
    --- Write a line to stderr.
    eprint: (msg: string) -> (),
    --- Print a styled info message (respects TTY, `NO_COLOR`, and `--json`).
    info: (msg: string) -> (),
    --- Print a styled success message (respects TTY, `NO_COLOR`, and `--json`).
    ok: (msg: string) -> (),
    --- Print a styled warning message to stderr (respects TTY and `NO_COLOR`).
    warn: (msg: string) -> (),
    --- Print a styled error message to stderr (respects TTY and `NO_COLOR`).
    error: (msg: string) -> (),
}

--- Task builder passed to `malm.task(name, function(t) ... end)`.
export type TaskBuilder = {
    --- Short description shown in `malm tasks`.
    desc: (text: string) -> (),
    --- DAG dependencies executed before this task.
    depends: (...string) -> (),
    --- Per-task environment variable override.
    env: (key: string, value: string) -> (),
    --- Relative working directory under project root (no `..` traversal).
    dir: (path: string) -> (),
    --- Declare a positional or `name=value` task argument.
    arg: (name: string, opts: TaskArgOpts?) -> (),
    --- Prompt `[y/N]` before running (skip with `--yes`).
    confirm: (enabled: boolean?) -> (),
    --- Hide from `malm tasks` unless `--all` is passed.
    private: (enabled: boolean?) -> (),
    --- Shell command(s) with POSIX-quoted `{{arg}}` placeholders.
    run: (cmd: string | { string }) -> (),
    --- Imperative Luau callback executed during `malm run` (see `malm explain ctx`).
    on_run: (fn: (ctx: TaskContext) -> ()) -> (),
}

--- Declarative table form for `malm.task(name, spec)` and `malm.config({ tasks = ... })`.
export type TaskSpec = {
    --- Short description shown in `malm tasks`.
    desc: string?,
    --- DAG dependencies executed before this task.
    depends: { string }?,
    --- Shell command, list of shell commands, or `function(ctx)` callback.
    run: string | { string } | ((ctx: TaskContext) -> ()),
    --- Per-task environment variable overrides.
    env: { [string]: string }?,
    --- Relative working directory under project root.
    dir: string?,
    --- Declared task arguments.
    args: { TaskArgSpec }?,
    --- Prompt `[y/N]` before running.
    confirm: boolean?,
    --- Hide from `malm tasks` unless `--all` is passed.
    private: boolean?,
}

--- Declarative config table returned by `malm.config(...)` (alternative to builder calls).
export type MalmConfig = {
    --- Project settings (e.g. `default_backend`).
    settings: SettingsSpec?,
    --- Optional Nix flake `devShell` base environment.
    flake: FlakeSpec?,
    --- CLI tools to install into `PATH`.
    tools: { [string]: ToolSpec }?,
    --- Native libraries to expose via `PKG_CONFIG_PATH` / compiler flags.
    libraries: { [string]: ToolSpec }?,
    --- Project environment variables.
    env: { [string]: string }?,
    --- Declared project tasks.
    tasks: { [string]: TaskSpec }?,
}

--- Top-level `@malm` module API imported via `local malm = require("@malm")`.
export type MalmApi = {
    --- Host OS (`linux`, `macos`, `windows`).
    os: string,
    --- Host CPU architecture (`x86_64`, `aarch64`).
    arch: string,
    --- Active build profile (`default`).
    profile: string,
    --- True when host OS matches (case-insensitive).
    is_os: (os: string) -> boolean,
    --- True when host CPU architecture matches (case-insensitive).
    is_arch: (arch: string) -> boolean,
    --- Set the default backend for this file (e.g. `nix`).
    set_backend: (name: string) -> (),
    --- Select the task run by bare `malm run` (equivalent to `settings.default_task`).
    set_default_task: (name: string) -> (),
    --- Use a Nix flake `devShell` as the base environment (e.g. `use_flake(".#default")`).
    use_flake: (dev_shell: string, opts: FlakeOpts?) -> (),
    --- Declare a single tool (`add_tool("ripgrep", "15.2")` or `add_tool("ripgrep@15.2")`).
    add_tool: (name: string, version: string?, opts: ToolOpts?) -> (),
    --- Declare multiple tools via list (`{ "rg@15.2" }`) or map (`{ rg = "15.2" }`).
    add_tools: (specs: { [string]: ToolSpec } | { string }) -> (),
    --- Declare a native library (`PKG_CONFIG_PATH`, headers, link flags).
    add_library: (name: string, version: string?, opts: ToolOpts?) -> (),
    --- Declare multiple native libraries via list or map.
    add_libraries: (specs: { [string]: ToolSpec } | { string }) -> (),
    --- Set a project environment variable (blocked/reserved names rejected).
    set_env: (key: string, value: string) -> (),
    --- Set multiple project environment variables at once.
    set_envs: (vars: { [string]: string }) -> (),
    --- Declare a project task using a builder callback or `TaskSpec` table.
    task: (name: string, spec: TaskSpec | ((t: TaskBuilder) -> ())) -> (),
    --- Return a declarative `MalmConfig` table (optional legacy/hybrid style).
    config: (cfg: MalmConfig) -> MalmConfig,
}
"#;

/// Returns the raw `@malm` Luau type definitions with `---` doc comments.
#[must_use]
pub const fn malm_shared_types() -> &'static str {
    MALM_SHARED_TYPES
}

/// Declaration passed to `ruau_surface::Surface::builder().typed_module(...)` for `@malm`.
pub(crate) fn malm_native_decl() -> String {
    format!("{MALM_SHARED_TYPES}\ndeclare malm: MalmApi\nreturn malm\n")
}

/// Returns the `.malm/malm.luau` module file for editors (`luau-lsp` in Zed, VS Code, Neovim).
///
/// Paired with `.luaurc` (`"aliases": { "malm": ".malm/malm.luau" }`), `local malm = require("@malm")`
/// gives full `--!strict` autocomplete and type checking with zero editor-specific setup.
pub fn malm_editor_module() -> String {
    format!(
        "--!strict\n-- Generated by `malm types --setup`. Referenced by `.luaurc` as `@malm`.\n\n{MALM_SHARED_TYPES}\nlocal api: MalmApi = (nil :: any)\nreturn api\n"
    )
}

/// Relative path inside a project where `malm types --setup` writes the `@malm` type stub.
pub const EDITOR_MODULE_REL_PATH: &str = ".malm/malm.luau";

/// Standard `.luaurc` filename read by `luau-lsp` (Zed, VS Code, Neovim).
pub const LUAURC_FILENAME: &str = ".luaurc";

/// Default `.luaurc` content mapping `@malm` to `.malm/malm.luau`.
pub const DEFAULT_LUAURC: &str = r#"{
  "languageMode": "strict",
  "aliases": {
    "malm": ".malm/malm.luau"
  }
}
"#;
