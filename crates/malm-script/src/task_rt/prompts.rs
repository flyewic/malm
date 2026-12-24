//! Interactive terminal prompts, selection menus, and answer parsers for `malm.luau` tasks.

use std::io::{self, IsTerminal as _, Write as _};
use std::sync::Arc;

use ruau_vm::{
    FromLua as _, IntoLuaMulti as _, ModuleBinding, MultiValue, RuntimeError, Scope, ScopedValue,
    borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};

use super::exec::is_effective_root;
use super::{TaskRuntime, decode_string_list, encode_string_list};

pub(super) fn install_io_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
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
