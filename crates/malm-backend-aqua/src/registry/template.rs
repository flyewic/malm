//! Go `text/template` expression rendering for Aqua registry assets.

use malm_backend::BackendError;

use super::constraint::parse_quoted;

pub(super) struct TemplateVars<'a> {
    pub(super) version: &'a str,
    pub(super) semver: &'a str,
    pub(super) os: &'a str,
    pub(super) arch: &'a str,
    pub(super) goos: &'a str,
    pub(super) goarch: &'a str,
    pub(super) format: &'a str,
    pub(super) owner: &'a str,
    pub(super) repo: &'a str,
    pub(super) asset: &'a str,
    pub(super) asset_without_ext: &'a str,
    pub(super) file_name: &'a str,
}

/// Renders the subset of Go `text/template` expressions used across `aquaproj/aqua-registry`.
pub(super) fn render_template(
    tpl: &str,
    v: &TemplateVars<'_>,
    package_name: &str,
) -> Result<String, BackendError> {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        if let Some(prefix) = rest.get(..start) {
            out.push_str(prefix);
        }
        let after_open = rest.get(start + 2..).unwrap_or("");
        let Some(end) = after_open.find("}}") else {
            return Err(BackendError::Index(format!(
                "unclosed Aqua template expression in `{package_name}`"
            )));
        };
        let expr = after_open.get(..end).unwrap_or("").trim();
        let expanded = eval_template_expr(expr, v).map_err(|message| {
            BackendError::Index(format!(
                "unsupported Aqua template expression `{expr}` in `{package_name}`: {message}"
            ))
        })?;
        out.push_str(&expanded);
        rest = after_open.get(end + 2..).unwrap_or("");
    }
    out.push_str(rest);
    Ok(out)
}

fn eval_template_expr(expr: &str, v: &TemplateVars<'_>) -> Result<String, String> {
    let pipeline_parts = split_pipeline(expr);
    let Some((first, rest)) = pipeline_parts.split_first() else {
        return Err("empty expression".to_owned());
    };
    let mut value = eval_template_function_or_atom(first.trim(), v, None)?;
    for part in rest {
        value = eval_template_function_or_atom(part.trim(), v, Some(&value))?;
    }
    Ok(value)
}

fn split_pipeline(expr: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut quote = false;
    let mut escape = false;
    let mut depth = 0i32;
    let mut idx = 0usize;
    while let Some(slice) = expr.get(idx..) {
        let Some(ch) = slice.chars().next() else {
            break;
        };
        if escape {
            escape = false;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if quote {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                quote = false;
            }
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '"' {
            quote = true;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
        if ch == '|' && depth == 0 {
            if let Some(part) = expr.get(start..idx)
                && !part.trim().is_empty()
            {
                parts.push(part.trim());
            }
            start = idx.saturating_add(1);
        }
        idx = idx.saturating_add(ch.len_utf8());
    }
    if let Some(last) = expr.get(start..)
        && !last.trim().is_empty()
    {
        parts.push(last.trim());
    }
    if parts.is_empty() { vec![expr] } else { parts }
}

fn eval_template_function_or_atom(
    expr: &str,
    v: &TemplateVars<'_>,
    piped: Option<&str>,
) -> Result<String, String> {
    let expr = expr.trim();
    match expr {
        ".Version" => Ok(v.version.to_owned()),
        "trimV .Version" => Ok(v.version.strip_prefix('v').unwrap_or(v.version).to_owned()),
        ".SemVer" => Ok(v.semver.to_owned()),
        "trimV .SemVer" => Ok(v.semver.strip_prefix('v').unwrap_or(v.semver).to_owned()),
        ".OS" => Ok(v.os.to_owned()),
        ".Arch" => Ok(v.arch.to_owned()),
        ".GOOS" => Ok(v.goos.to_owned()),
        ".GOARCH" => Ok(v.goarch.to_owned()),
        ".Format" => Ok(v.format.to_owned()),
        ".RepoOwner" => Ok(v.owner.to_owned()),
        ".RepoName" => Ok(v.repo.to_owned()),
        ".Asset" => Ok(v.asset.to_owned()),
        ".AssetWithoutExt" => Ok(v.asset_without_ext.to_owned()),
        ".FileName" => Ok(v.file_name.to_owned()),
        _ => eval_template_call(expr, v, piped),
    }
}

fn eval_template_call(
    expr: &str,
    v: &TemplateVars<'_>,
    piped: Option<&str>,
) -> Result<String, String> {
    let expr = expr.trim();
    if let Some(inner) = expr.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return eval_template_expr(inner, v);
    }
    let tokens = split_go_args(expr);
    let Some((raw_name, rest)) = tokens.split_first() else {
        return Err("empty function call".to_owned());
    };
    let (name, arg_tokens): (&str, Vec<&str>) = if rest.is_empty()
        && let Some(open) = raw_name.find('(')
        && let Some(inner) = raw_name.get(open + 1..).and_then(|s| s.strip_suffix(')'))
    {
        (
            raw_name.get(..open).unwrap_or("").trim(),
            split_go_args(inner),
        )
    } else {
        (*raw_name, rest.to_vec())
    };
    let mut values: Vec<String> = arg_tokens
        .iter()
        .map(|arg| resolve_template_arg(arg, v))
        .collect::<Result<_, _>>()?;
    if let Some(piped) = piped {
        values.push(piped.to_owned());
    }
    match name.trim() {
        "trimV" => {
            let Some(value) = values.first() else {
                return Err("trimV expects one argument".to_owned());
            };
            Ok(value.strip_prefix('v').unwrap_or(value).to_owned())
        }
        "trimPrefix" => {
            let (Some(prefix), Some(value)) = (values.first(), values.get(1)) else {
                return Err("trimPrefix expects two arguments".to_owned());
            };
            Ok(value
                .strip_prefix(prefix.as_str())
                .unwrap_or(value.as_str())
                .to_owned())
        }
        "trimSuffix" => {
            let (Some(suffix), Some(value)) = (values.first(), values.get(1)) else {
                return Err("trimSuffix expects two arguments".to_owned());
            };
            Ok(value
                .strip_suffix(suffix.as_str())
                .unwrap_or(value.as_str())
                .to_owned())
        }
        "replace" => {
            let (Some(old), Some(new), Some(value)) =
                (values.first(), values.get(1), values.get(2))
            else {
                return Err("replace expects three arguments".to_owned());
            };
            Ok(value.replace(old.as_str(), new.as_str()))
        }
        "title" => {
            let Some(value) = values.first() else {
                return Err("title expects one argument".to_owned());
            };
            let mut chars = value.chars();
            let Some(first) = chars.next() else {
                return Ok(String::new());
            };
            let mut out = first.to_uppercase().collect::<String>();
            out.push_str(&chars.as_str().to_ascii_lowercase());
            Ok(out)
        }
        other => Err(format!("unsupported function `{other}`")),
    }
}

fn split_go_args(inner: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote = false;
    let mut escape = false;
    let mut idx = 0usize;
    while let Some(slice) = inner.get(idx..) {
        let Some(ch) = slice.chars().next() else {
            break;
        };
        if escape {
            escape = false;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if quote {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                quote = false;
            }
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '"' {
            quote = true;
            idx = idx.saturating_add(ch.len_utf8());
            continue;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
        }
        if ch.is_whitespace()
            && depth == 0
            && let Some(part) = inner.get(start..idx)
            && !part.trim().is_empty()
        {
            args.push(part.trim());
        }
        if ch.is_whitespace() && depth == 0 {
            start = idx.saturating_add(ch.len_utf8());
        }
        idx = idx.saturating_add(ch.len_utf8());
    }
    if let Some(part) = inner.get(start..)
        && !part.trim().is_empty()
    {
        args.push(part.trim());
    }
    args
}

fn resolve_template_arg(arg: &str, v: &TemplateVars<'_>) -> Result<String, String> {
    let arg = arg.trim();
    if let Some(inner) = arg.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return eval_template_expr(inner, v);
    }
    if arg.starts_with('"') {
        return parse_quoted(arg).ok_or_else(|| "invalid string literal".to_owned());
    }
    eval_template_function_or_atom(arg, v, None)
}
