//! Declarative terminal styling (`ctx.style`) and structured UI rendering (`ctx.ui`).
//!
//! All helpers respect TTY detection, `NO_COLOR`, `TERM=dumb`, and `--json` mode
//! (routing output to stderr in `--json` mode so stdout JSON stays valid).

/// Computes display width of `text` ignoring ANSI CSI escape sequences (`\x1b[...m`).
#[must_use]
pub(crate) fn visible_width(text: &str) -> usize {
    let mut width = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for seq_ch in chars.by_ref() {
                if ('@'..='~').contains(&seq_ch) {
                    break;
                }
            }
            continue;
        }
        width += 1;
    }
    width
}

/// Whether ANSI SGR color sequences should be emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorMode {
    Color,
    Plain,
}

/// Wraps `text` in an ANSI SGR sequence when `mode` is [`ColorMode::Color`].
#[must_use]
pub(crate) fn paint(text: &str, code: &str, mode: ColorMode) -> String {
    if mode == ColorMode::Plain || text.is_empty() {
        return text.to_owned();
    }
    format!("\x1b[{code}m{text}\x1b[0m")
}

/// Pads `text` on the right with spaces to reach `target_width` visible columns.
#[must_use]
fn pad_right(text: &str, target_width: usize) -> String {
    let vis = visible_width(text);
    if vis >= target_width {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + (target_width - vis));
    out.push_str(text);
    for _ in 0..(target_width - vis) {
        out.push(' ');
    }
    out
}

/// Single step entry for [`render_steps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepEntry {
    pub(crate) status: String,
    pub(crate) label: String,
    pub(crate) detail: Option<String>,
}

/// Renders a bold section header with a subtle underline rule.
#[must_use]
pub(crate) fn render_header(title: &str, mode: ColorMode) -> String {
    let rule_len = visible_width(title).max(12);
    let rule = "─".repeat(rule_len);
    format!("\n{}\n{}", paint(title, "1", mode), paint(&rule, "2", mode))
}

/// Renders a status-badged step checklist.
#[must_use]
pub(crate) fn render_steps(title: &str, items: &[StepEntry], mode: ColorMode) -> String {
    let mut out = render_header(title, mode);
    out.push('\n');
    for (idx, item) in items.iter().enumerate() {
        let num = idx + 1;
        let (icon, label_styled) = match item.status.as_str() {
            "done" => (paint("✓", "32", mode), item.label.clone()),
            "next" => (paint("→", "1;33", mode), paint(&item.label, "1", mode)),
            "warn" => (paint("!", "1;33", mode), item.label.clone()),
            "fail" => (paint("✗", "1;31", mode), paint(&item.label, "31", mode)),
            _ => (paint("○", "2", mode), paint(&item.label, "2", mode)),
        };
        let detail = item
            .detail
            .as_deref()
            .filter(|d| !d.is_empty())
            .map_or_else(String::new, |d| {
                format!(" {}", paint(&format!("({d})"), "2", mode))
            });
        let num_str = num.to_string();
        out.push_str("  ");
        out.push_str(&icon);
        out.push(' ');
        out.push_str(&num_str);
        out.push_str(". ");
        out.push_str(&label_styled);
        out.push_str(&detail);
        out.push('\n');
    }
    out
}

/// Renders an aligned key-value summary block.
#[must_use]
pub(crate) fn render_kv(title: Option<&str>, rows: &[(String, String)], mode: ColorMode) -> String {
    let mut out = String::new();
    if let Some(t) = title.filter(|s| !s.is_empty()) {
        out.push_str(&render_header(t, mode));
        out.push('\n');
    }
    let key_width = rows
        .iter()
        .map(|(k, _)| visible_width(k))
        .max()
        .unwrap_or(0);
    for (key, val) in rows {
        let padded = pad_right(key, key_width);
        out.push_str("  ");
        out.push_str(&paint(&padded, "2", mode));
        out.push_str("  ");
        out.push_str(val);
        out.push('\n');
    }
    out
}

/// Renders an aligned multi-column table with headers and string rows.
#[must_use]
pub(crate) fn render_table(headers: &[String], rows: &[Vec<String>], mode: ColorMode) -> String {
    let cols = rows.iter().map(Vec::len).fold(headers.len(), usize::max);
    if cols == 0 {
        return String::new();
    }
    let mut widths = vec![0usize; cols];
    for (idx, h) in headers.iter().enumerate() {
        if let Some(slot) = widths.get_mut(idx) {
            *slot = (*slot).max(visible_width(h));
        }
    }
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            if let Some(slot) = widths.get_mut(idx) {
                *slot = (*slot).max(visible_width(cell));
            }
        }
    }

    let mut out = String::new();
    if !headers.is_empty() {
        let mut head_line = String::from("  ");
        let mut sep_line = String::from("  ");
        for (idx, width) in widths.iter().enumerate() {
            if idx > 0 {
                head_line.push_str("  ");
                sep_line.push_str("  ");
            }
            let raw = headers.get(idx).map_or("", String::as_str);
            let cell = if idx + 1 == cols {
                raw.to_owned()
            } else {
                pad_right(raw, *width)
            };
            head_line.push_str(&paint(&cell, "1", mode));
            sep_line.push_str(&paint(&"─".repeat((*width).max(1)), "2", mode));
        }
        out.push_str(&head_line);
        out.push('\n');
        out.push_str(&sep_line);
        out.push('\n');
    }

    for row in rows {
        let mut line = String::from("  ");
        for (idx, width) in widths.iter().enumerate() {
            if idx > 0 {
                line.push_str("  ");
            }
            let raw = row.get(idx).map_or("", String::as_str);
            if idx + 1 == cols {
                line.push_str(raw);
            } else {
                line.push_str(&pad_right(raw, *width));
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Renders a rounded bordered callout box around `lines` with an optional title.
#[must_use]
pub(crate) fn render_panel(title: Option<&str>, lines: &[String], mode: ColorMode) -> String {
    let title_clean = title.filter(|s| !s.is_empty());
    let title_w = title_clean.map_or(0, |t| visible_width(t) + 2);
    let body_w = lines.iter().map(|l| visible_width(l)).max().unwrap_or(0);
    let inner_w = body_w.max(title_w).max(16);

    let top = match title_clean {
        Some(t) => {
            let fill = inner_w.saturating_sub(visible_width(t) + 1);
            format!(
                "{} {} {}",
                paint("╭─", "2", mode),
                paint(t, "1;34", mode),
                paint(&format!("{}╮", "─".repeat(fill)), "2", mode)
            )
        }
        None => paint(&format!("╭{}╮", "─".repeat(inner_w + 2)), "2", mode),
    };
    let bottom = paint(&format!("╰{}╯", "─".repeat(inner_w + 2)), "2", mode);
    let border = paint("│", "2", mode);

    let mut out = String::new();
    out.push('\n');
    out.push_str(&top);
    out.push('\n');
    for line in lines {
        let padded = pad_right(line, inner_w);
        out.push_str(&border);
        out.push(' ');
        out.push_str(&padded);
        out.push(' ');
        out.push_str(&border);
        out.push('\n');
    }
    out.push_str(&bottom);
    out.push('\n');
    out
}
