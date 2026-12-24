//! JSON encoding and decoding bridge (`ctx.json.decode`, `ctx.json.encode`) for `malm.luau` tasks.

use ruau_vm::{
    FromLua as _, IntoLua as _, IntoLuaMulti as _, ModuleBinding, MultiValue, RuntimeError, Scope,
    ScopedValue, Table, borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};
use serde_json::{Map, Number, Value as JsonValue};

const MAX_JSON_DEPTH: usize = 64;

pub(super) fn install_json_fns(builder: &mut dyn Installer) {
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
