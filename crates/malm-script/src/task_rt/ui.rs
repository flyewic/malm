//! Styled logging, ANSI text styling, and structured UI widgets for `malm.luau` tasks.

use std::io::{self, IsTerminal as _, Write as _};
use std::sync::Arc;

use ruau_vm::{
    FromLua as _, ModuleBinding, MultiValue, RuntimeError, Scope, ScopedValue,
    borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};

use crate::ui::{self, ColorMode, StepEntry};

use super::{TaskRuntime, decode_string_list};

impl TaskRuntime {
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

pub(super) fn install_log_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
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

pub(super) fn install_style_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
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

pub(super) fn install_ui_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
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
