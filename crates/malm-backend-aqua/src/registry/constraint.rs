//! Aqua version/platform constraint and semver expression evaluation.

use malm_backend::BackendError;
use malm_core::version::ParsedVersion;

pub(super) struct ConstraintCtx<'a> {
    pub(super) raw: &'a str,
    pub(super) stripped: &'a str,
    pub(super) semver: &'a str,
}

pub(super) fn eval_constraint(expr: &str, ctx: &ConstraintCtx<'_>) -> Result<bool, BackendError> {
    let expr = strip_outer_parens(expr.trim());
    if expr.is_empty() {
        return Err(BackendError::Index(
            "empty Aqua version constraint".to_owned(),
        ));
    }
    if let Some(parts) = split_top_level(expr, &[" or ", "||"]) {
        for part in parts {
            if eval_constraint(part, ctx)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(parts) = split_top_level(expr, &[" and ", "&&"]) {
        for part in parts {
            if !eval_constraint(part, ctx)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if let Some(rest) = expr.strip_prefix("not ") {
        return Ok(!eval_constraint(rest, ctx)?);
    }
    if expr == "true" {
        return Ok(true);
    }
    if expr == "false" {
        return Ok(false);
    }
    eval_constraint_atom(expr, ctx)
}

fn strip_outer_parens(mut expr: &str) -> &str {
    loop {
        let trimmed = expr.trim();
        if trimmed.len() < 2 || !trimmed.starts_with('(') || !trimmed.ends_with(')') {
            return trimmed;
        }
        let Some(body) = trimmed.get(1..trimmed.len().saturating_sub(1)) else {
            return trimmed;
        };
        if balanced_parens(body) {
            expr = body;
        } else {
            return trimmed;
        }
    }
}

fn balanced_parens(expr: &str) -> bool {
    let mut depth = 0i32;
    let mut quote = false;
    let mut escape = false;
    for ch in expr.chars() {
        if escape {
            escape = false;
            continue;
        }
        if quote {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                quote = false;
            }
            continue;
        }
        match ch {
            '"' => quote = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0 && !quote
}

fn split_top_level<'a>(expr: &'a str, ops: &[&str]) -> Option<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote = false;
    let mut escape = false;
    let mut idx = 0usize;
    let mut found = false;
    'scan: while let Some(slice) = expr.get(idx..) {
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
        if ch == '(' || ch == '[' {
            depth += 1;
        } else if ch == ')' || ch == ']' {
            depth -= 1;
        }
        if depth == 0 {
            for op in ops {
                if slice.starts_with(op) {
                    if let Some(part) = expr.get(start..idx) {
                        parts.push(part.trim());
                    }
                    idx = idx.saturating_add(op.len());
                    start = idx;
                    found = true;
                    continue 'scan;
                }
            }
        }
        idx = idx.saturating_add(ch.len_utf8());
    }
    if !found {
        return None;
    }
    if let Some(part) = expr.get(start..) {
        parts.push(part.trim());
    }
    Some(parts)
}

fn eval_constraint_atom(expr: &str, ctx: &ConstraintCtx<'_>) -> Result<bool, BackendError> {
    let expr = expr.trim();
    if let Some(inner) = expr
        .strip_prefix("semver(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let comparator = parse_quoted(inner).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua semver constraint `{expr}`"))
        })?;
        return compare_semver(ctx.semver, &comparator);
    }
    if let Some(inner) = expr
        .strip_prefix("semverWithVersion(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts = split_top_level(inner, &[","]).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua semverWithVersion `{expr}`"))
        })?;
        let (Some(comparator_raw), Some(version_expr)) = (parts.first(), parts.get(1)) else {
            return Err(BackendError::Index(format!(
                "invalid Aqua semverWithVersion `{expr}`"
            )));
        };
        let comparator = parse_quoted(comparator_raw).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua semverWithVersion `{expr}`"))
        })?;
        let version = eval_string_expr(version_expr, ctx)?;
        return compare_semver(&version, &comparator);
    }
    if let Some(rest) = expr.strip_prefix("SemVer") {
        let rest = rest.trim_start();
        if let Some(arg) = rest.strip_prefix("==") {
            let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                BackendError::Index(format!("invalid Aqua SemVer comparison `{expr}`"))
            })?;
            return Ok(ctx.semver == rhs || ctx.stripped == rhs || ctx.raw == rhs);
        }
        if let Some(arg) = rest.strip_prefix("!=") {
            let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                BackendError::Index(format!("invalid Aqua SemVer comparison `{expr}`"))
            })?;
            return Ok(ctx.semver != rhs && ctx.stripped != rhs && ctx.raw != rhs);
        }
        return Err(BackendError::Index(format!(
            "unsupported Aqua SemVer constraint `{expr}`"
        )));
    }
    if let Some(rest) = expr.strip_prefix("Version") {
        let rest = rest.trim_start();
        if let Some(arg) = rest.strip_prefix("in") {
            let arg = arg.trim();
            let Some(inner) = arg.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
                return Err(BackendError::Index(format!(
                    "invalid Aqua Version membership constraint `{expr}`"
                )));
            };
            let items = split_top_level(inner, &[","]).unwrap_or_else(|| vec![inner]);
            for item in items {
                let rhs = parse_quoted(item).ok_or_else(|| {
                    BackendError::Index(format!(
                        "invalid Aqua Version membership constraint `{expr}`"
                    ))
                })?;
                if version_matches(ctx, &rhs) {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        for (op, negate) in [("==", false), ("!=", true)] {
            if let Some(arg) = rest.strip_prefix(op) {
                let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                    BackendError::Index(format!("invalid Aqua Version comparison `{expr}`"))
                })?;
                let matched = version_matches(ctx, &rhs);
                return Ok(if negate { !matched } else { matched });
            }
        }
        for op in ["startsWith", "contains", "matches"] {
            if let Some(arg) = rest.strip_prefix(op) {
                let rhs = parse_quoted(arg.trim()).ok_or_else(|| {
                    BackendError::Index(format!("invalid Aqua Version comparison `{expr}`"))
                })?;
                return match op {
                    "startsWith" => Ok(ctx.raw.starts_with(&rhs) || ctx.stripped.starts_with(&rhs)),
                    "contains" => Ok(ctx.raw.contains(&rhs) || ctx.stripped.contains(&rhs)),
                    _ => Err(BackendError::Index(format!(
                        "unsupported Aqua regex constraint `{expr}`"
                    ))),
                };
            }
        }
        return Err(BackendError::Index(format!(
            "unsupported Aqua Version constraint `{expr}`"
        )));
    }
    Err(BackendError::Index(format!(
        "unsupported Aqua version constraint `{expr}`"
    )))
}

fn version_matches(ctx: &ConstraintCtx<'_>, rhs: &str) -> bool {
    ctx.raw == rhs
        || ctx.stripped == rhs
        || ctx.semver == rhs
        || format!("v{}", ctx.semver) == rhs
        || ctx.raw.trim_start_matches('v') == rhs.trim_start_matches('v')
}

fn compare_semver(version: &str, comparator: &str) -> Result<bool, BackendError> {
    let clauses: Vec<&str> = comparator
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if clauses.is_empty() {
        return Err(BackendError::Index(format!(
            "invalid Aqua semver comparator `{comparator}`"
        )));
    }
    let candidate = ParsedVersion::parse(version.trim().trim_start_matches('v'));
    for clause in clauses {
        if !compare_semver_clause(&candidate, clause)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn compare_semver_clause(
    candidate: &ParsedVersion,
    comparator: &str,
) -> Result<bool, BackendError> {
    let (op, bound) = if let Some(rest) = comparator.strip_prefix("<=") {
        ("<=", rest)
    } else if let Some(rest) = comparator.strip_prefix(">=") {
        (">=", rest)
    } else if let Some(rest) = comparator.strip_prefix("==") {
        ("==", rest)
    } else if let Some(rest) = comparator.strip_prefix("!=") {
        ("!=", rest)
    } else if let Some(rest) = comparator.strip_prefix('=') {
        ("==", rest)
    } else if let Some(rest) = comparator.strip_prefix('<') {
        ("<", rest)
    } else if let Some(rest) = comparator.strip_prefix('>') {
        (">", rest)
    } else {
        ("==", comparator)
    };
    let bound = bound.trim().trim_start_matches('v');
    if bound.is_empty() {
        return Err(BackendError::Index(format!(
            "invalid Aqua semver comparator `{comparator}`"
        )));
    }
    let target = ParsedVersion::parse(bound);
    let ord = cmp_semver_normalized(candidate, &target);
    let matches = match op {
        "<=" => ord.is_le(),
        ">=" => ord.is_ge(),
        "<" => ord.is_lt(),
        ">" => ord.is_gt(),
        "==" => ord.is_eq(),
        "!=" => ord.is_ne(),
        _ => false,
    };
    Ok(matches)
}

/// Compares two parsed versions semantically (zero-padded numeric tuples + prerelease/patch)
/// without `ParsedVersion`'s raw-string tie-breaker.
fn cmp_semver_normalized(a: &ParsedVersion, b: &ParsedVersion) -> std::cmp::Ordering {
    let max_len = a.numbers.len().max(b.numbers.len());
    for idx in 0..max_len {
        let lhs = a.numbers.get(idx).copied().unwrap_or(0);
        let rhs = b.numbers.get(idx).copied().unwrap_or(0);
        let ord = lhs.cmp(&rhs);
        if ord.is_ne() {
            return ord;
        }
    }
    match (&a.prerelease, &b.prerelease) {
        (None, None) => a.patch.cmp(&b.patch),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(lhs), Some(rhs)) => lhs.cmp(rhs),
    }
}

fn eval_string_expr(expr: &str, ctx: &ConstraintCtx<'_>) -> Result<String, BackendError> {
    let expr = expr.trim();
    if expr.starts_with('"') {
        return parse_quoted(expr)
            .ok_or_else(|| BackendError::Index(format!("invalid Aqua string literal `{expr}`")));
    }
    match expr {
        "Version" => return Ok(ctx.raw.to_owned()),
        "SemVer" => return Ok(ctx.semver.to_owned()),
        _ => {}
    }
    if let Some(inner) = expr
        .strip_prefix("trimPrefix(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts = split_top_level(inner, &[","])
            .ok_or_else(|| BackendError::Index(format!("invalid Aqua trimPrefix call `{expr}`")))?;
        let (Some(value_expr), Some(prefix_raw)) = (parts.first(), parts.get(1)) else {
            return Err(BackendError::Index(format!(
                "invalid Aqua trimPrefix call `{expr}`"
            )));
        };
        let value = eval_string_expr(value_expr, ctx)?;
        let prefix = parse_quoted(prefix_raw).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua trimPrefix prefix in `{expr}`"))
        })?;
        return Ok(value.strip_prefix(&prefix).unwrap_or(&value).to_owned());
    }
    if let Some(inner) = expr
        .strip_prefix("trimSuffix(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts = split_top_level(inner, &[","])
            .ok_or_else(|| BackendError::Index(format!("invalid Aqua trimSuffix call `{expr}`")))?;
        let (Some(value_expr), Some(suffix_raw)) = (parts.first(), parts.get(1)) else {
            return Err(BackendError::Index(format!(
                "invalid Aqua trimSuffix call `{expr}`"
            )));
        };
        let value = eval_string_expr(value_expr, ctx)?;
        let suffix = parse_quoted(suffix_raw).ok_or_else(|| {
            BackendError::Index(format!("invalid Aqua trimSuffix suffix in `{expr}`"))
        })?;
        return Ok(value.strip_suffix(&suffix).unwrap_or(&value).to_owned());
    }
    if let Some(rest) = expr.strip_prefix("trimV ") {
        let value = eval_string_expr(rest, ctx)?;
        return Ok(value.strip_prefix('v').unwrap_or(&value).to_owned());
    }
    Err(BackendError::Index(format!(
        "unsupported Aqua string expression `{expr}`"
    )))
}

pub(super) fn parse_quoted(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let inner = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}
