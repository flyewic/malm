//! `malm explain [topic]`: reference documentation driven from `@malm` Luau types and `docs/*.md`.

use std::fmt::Write as _;
use std::process::ExitCode;

use malm_script::malm_shared_types;
use serde::Serialize;

use crate::output::{AppError, OutputMode, Result, cyan, dim, green_bold, print_json, print_out};

include!(concat!(env!("OUT_DIR"), "/docs_index.rs"));

#[derive(Debug, Clone, Serialize)]
struct FieldDoc {
    name: String,
    ty: String,
    desc: String,
}

#[derive(Debug, Clone, Serialize)]
struct TopicDoc {
    name: String,
    source: String,
    aliases: Vec<String>,
    summary: String,
    fields: Vec<FieldDoc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    example: Option<String>,
}

#[derive(Debug, Serialize)]
struct TopicIndexEntry<'a> {
    name: &'a str,
    source: &'a str,
    aliases: &'a [String],
    summary: &'a str,
}

/// Maps a Luau `export type` name to `(topic_name, extra_aliases, primary_in_index)`.
fn luau_type_mapping(type_name: &str) -> (&str, &'static [&'static str], bool) {
    match type_name {
        "MalmApi" => ("malm.luau", &["luau", "MalmApi"], true),
        "TaskBuilder" => ("malm.luau.task", &["task", "tasks", "TaskBuilder"], true),
        "TaskContext" => ("malm.luau.ctx", &["ctx", "TaskContext"], true),
        "FsApi" => ("malm.luau.ctx.fs", &["ctx.fs", "fs", "FsApi"], true),
        "PathApi" => ("malm.luau.ctx.path", &["ctx.path", "path", "PathApi"], true),
        "JsonApi" => ("malm.luau.ctx.json", &["ctx.json", "json", "JsonApi"], true),
        "StyleApi" => (
            "malm.luau.ctx.style",
            &["ctx.style", "style", "StyleApi"],
            true,
        ),
        "UiApi" => ("malm.luau.ctx.ui", &["ctx.ui", "ui", "UiApi"], true),
        other => (other, &[], false),
    }
}

/// Parses `---` doc comments and `export type <Name> = { ... }` blocks from `malm_shared_types()`.
fn parse_luau_type_topics(source: &str) -> Vec<(TopicDoc, bool)> {
    let mut topics = Vec::new();
    let mut pending_docs: Vec<String> = Vec::new();
    let mut current: Option<(String, String, Vec<FieldDoc>)> = None;

    for raw_line in source.lines() {
        let line = raw_line.trim();
        if let Some(doc) = line.strip_prefix("---") {
            let trimmed = doc.trim();
            if !trimmed.is_empty() {
                pending_docs.push(trimmed.to_owned());
            }
            continue;
        }

        if line.is_empty() {
            if current.is_none() {
                pending_docs.clear();
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("export type ") {
            let Some((type_name, rhs)) = rest.split_once('=') else {
                pending_docs.clear();
                continue;
            };
            let type_name = type_name.trim().to_owned();
            let summary = pending_docs.join(" ");
            pending_docs.clear();
            if rhs.trim().ends_with('{') {
                current = Some((type_name, summary, Vec::new()));
            }
            continue;
        }

        if line == "}" {
            if let Some((type_name, summary, fields)) = current.take() {
                let (topic_name, aliases, is_primary) = luau_type_mapping(&type_name);
                let topic_name = topic_name.to_owned();
                let mut alias_vec: Vec<String> = aliases.iter().map(|s| (*s).to_owned()).collect();
                if topic_name != type_name
                    && !alias_vec.iter().any(|a| a.eq_ignore_ascii_case(&type_name))
                {
                    alias_vec.push(type_name);
                }
                topics.push((
                    TopicDoc {
                        name: topic_name,
                        source: "crates/malm-script/src/types.rs".to_owned(),
                        aliases: alias_vec,
                        summary,
                        fields,
                        example: None,
                    },
                    is_primary,
                ));
            }
            pending_docs.clear();
            continue;
        }

        if let Some((_, _, ref mut fields)) = current
            && let Some((field_name, field_ty)) = line.split_once(':')
        {
            let name = field_name.trim().to_owned();
            let ty = field_ty.trim().trim_end_matches(',').trim().to_owned();
            let desc = pending_docs.join(" ");
            pending_docs.clear();
            fields.push(FieldDoc { name, ty, desc });
        } else {
            pending_docs.clear();
        }
    }

    topics
}

/// Parses a `docs/<topic>.md` file into a [`TopicDoc`].
fn parse_markdown_topic(stem: &str, rel_path: &str, content: &str) -> TopicDoc {
    let mut name = stem.to_owned();
    let mut aliases = Vec::new();
    let mut summary = String::new();
    let mut fields = Vec::new();
    let mut example_lines: Vec<String> = Vec::new();

    let mut section = Section::Preamble;
    let mut in_code_fence = false;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();

        if in_code_fence {
            if trimmed.starts_with("```") {
                in_code_fence = false;
            } else {
                example_lines.push(raw_line.to_owned());
            }
            continue;
        }

        if let Some(comment) = trimmed
            .strip_prefix("<!--")
            .and_then(|s| s.strip_suffix("-->"))
        {
            if let Some(raw_aliases) = comment.trim().strip_prefix("aliases:") {
                aliases = raw_aliases
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
            }
            continue;
        }

        if let Some(title) = trimmed.strip_prefix("# ")
            && section == Section::Preamble
            && summary.is_empty()
        {
            title.trim().clone_into(&mut name);
            continue;
        }

        if let Some(heading) = trimmed.strip_prefix("## ") {
            section = match heading.trim().to_ascii_lowercase().as_str() {
                "fields" => Section::Fields,
                "example" | "examples" => Section::Example,
                _ => Section::Other,
            };
            continue;
        }

        match section {
            Section::Preamble => {
                if trimmed.is_empty() {
                    continue;
                }
                if !summary.is_empty() {
                    summary.push(' ');
                }
                summary.push_str(trimmed);
            }
            Section::Fields => {
                if let Some(row) = parse_md_table_row(trimmed) {
                    fields.push(row);
                }
            }
            Section::Example => {
                if trimmed.starts_with("```") {
                    in_code_fence = true;
                }
            }
            Section::Other => {}
        }
    }

    let example = if example_lines.is_empty() {
        None
    } else {
        Some(example_lines.join("\n"))
    };

    TopicDoc {
        name,
        source: rel_path.to_owned(),
        aliases,
        summary,
        fields,
        example,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Preamble,
    Fields,
    Example,
    Other,
}

fn parse_md_table_row(line: &str) -> Option<FieldDoc> {
    let inner = line.strip_prefix('|')?.strip_suffix('|')?;
    let cells = split_md_table_cells(inner);
    let [first, second, third, ..] = cells.as_slice() else {
        return None;
    };
    // Skip header separator (`| --- | --- | --- |`) and header row (`| Field | Type | Description |`).
    if cells
        .iter()
        .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':'))
    {
        return None;
    }
    if third.eq_ignore_ascii_case("description") {
        return None;
    }
    Some(FieldDoc {
        name: strip_inline_code(first).to_owned(),
        ty: strip_inline_code(second).to_owned(),
        desc: third.clone(),
    })
}

fn split_md_table_cells(inner: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if !in_code && chars.peek() == Some(&'|') => {
                let _ = chars.next();
                cur.push('|');
            }
            '`' => {
                in_code = !in_code;
                cur.push(ch);
            }
            '|' if !in_code => {
                cells.push(cur.trim().to_owned());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    cells.push(cur.trim().to_owned());
    cells
}

fn strip_inline_code(s: &str) -> &str {
    s.strip_prefix('`')
        .and_then(|rest| rest.strip_suffix('`'))
        .unwrap_or(s)
}

fn load_all_topics() -> (Vec<TopicDoc>, Vec<TopicDoc>) {
    let mut primary = Vec::new();
    let mut secondary = Vec::new();

    // Primary Luau API topics in canonical order: malm.luau, task, ctx, ctx.fs, ctx.path.
    let mut luau_primary = Vec::new();
    for (topic, is_primary) in parse_luau_type_topics(malm_shared_types()) {
        if is_primary {
            luau_primary.push(topic);
        } else {
            secondary.push(topic);
        }
    }
    let priority = [
        "malm.luau",
        "malm.luau.task",
        "malm.luau.ctx",
        "malm.luau.ctx.fs",
        "malm.luau.ctx.path",
        "malm.luau.ctx.json",
        "malm.luau.ctx.style",
        "malm.luau.ctx.ui",
    ];
    for wanted in priority {
        if let Some(pos) = luau_primary.iter().position(|t| t.name == wanted) {
            primary.push(luau_primary.remove(pos));
        }
    }
    primary.extend(luau_primary);

    for &(stem, rel_path, content) in DOC_FILES {
        primary.push(parse_markdown_topic(stem, rel_path, content));
    }

    (primary, secondary)
}

pub(crate) fn cmd_explain(topic: Option<&str>, mode: OutputMode) -> Result<ExitCode> {
    let (primary, secondary) = load_all_topics();

    let Some(query) = topic else {
        return render_topic_index(&primary, &secondary, mode);
    };

    let lower = query.to_ascii_lowercase();
    let found = primary.iter().chain(secondary.iter()).find(|t| {
        t.name.eq_ignore_ascii_case(&lower)
            || t.aliases.iter().any(|a| a.eq_ignore_ascii_case(&lower))
    });

    let Some(found) = found else {
        let names: Vec<&str> = primary.iter().map(|t| t.name.as_str()).collect();
        return Err(AppError::msg(format!(
            "unknown explain topic `{query}` (available: {})",
            names.join(", ")
        )));
    };

    if mode == OutputMode::Json {
        print_json(found)?;
        return Ok(ExitCode::SUCCESS);
    }

    render_topic(found)
}

fn render_topic_index(
    primary: &[TopicDoc],
    secondary: &[TopicDoc],
    mode: OutputMode,
) -> Result<ExitCode> {
    if mode == OutputMode::Json {
        let entries: Vec<TopicIndexEntry<'_>> = primary
            .iter()
            .chain(secondary.iter())
            .map(|t| TopicIndexEntry {
                name: &t.name,
                source: &t.source,
                aliases: &t.aliases,
                summary: &t.summary,
            })
            .collect();
        print_json(&entries)?;
        return Ok(ExitCode::SUCCESS);
    }

    let c = cyan();
    let d = dim();
    let g = green_bold();
    let max_name = primary
        .iter()
        .map(|t| t.name.chars().count())
        .max()
        .unwrap_or(0);

    let mut out = String::new();
    writeln!(out, "{g}TOPICS{g:#}")?;
    for topic in primary {
        let pad = " ".repeat(max_name.saturating_sub(topic.name.chars().count()) + 2);
        writeln!(
            out,
            "  {c}{}{c:#}{pad}{d}{}{d:#}",
            topic.name, topic.summary
        )?;
    }

    if !secondary.is_empty() {
        let type_names: Vec<&str> = secondary.iter().map(|t| t.name.as_str()).collect();
        writeln!(out, "\n{g}TYPES{g:#}")?;
        writeln!(out, "  {d}{}{d:#}", type_names.join(", "))?;
    }

    writeln!(
        out,
        "\n{d}Run `malm explain <topic>` (e.g. `malm explain task` or `malm explain ctx.fs`).{d:#}"
    )?;
    print_out(&out)
}

fn render_topic(topic: &TopicDoc) -> Result<ExitCode> {
    let c = cyan();
    let d = dim();
    let g = green_bold();

    let mut out = String::new();
    writeln!(out, "{g}{}{g:#}  {d}({}){d:#}", topic.name, topic.source)?;
    if !topic.summary.is_empty() {
        writeln!(out, "  {}", topic.summary)?;
    }

    if !topic.fields.is_empty() {
        writeln!(out, "\n{g}FIELDS{g:#}")?;
        let name_w = topic
            .fields
            .iter()
            .map(|f| f.name.chars().count())
            .max()
            .unwrap_or(0);
        let ty_w = topic
            .fields
            .iter()
            .map(|f| f.ty.chars().count())
            .max()
            .unwrap_or(0);
        for field in &topic.fields {
            let name_pad = " ".repeat(name_w.saturating_sub(field.name.chars().count()) + 2);
            let ty_pad = " ".repeat(ty_w.saturating_sub(field.ty.chars().count()) + 2);
            writeln!(
                out,
                "  {c}{}{c:#}{name_pad}{d}{}{d:#}{ty_pad}{}",
                field.name, field.ty, field.desc,
            )?;
        }
    }

    if let Some(ref example) = topic.example {
        writeln!(out, "\n{g}EXAMPLE{g:#}")?;
        for line in example.lines() {
            writeln!(out, "  {d}{line}{d:#}")?;
        }
    }

    print_out(&out)
}

#[cfg(test)]
mod tests {
    use super::load_all_topics;

    #[test]
    fn loads_luau_types_and_markdown_docs_with_fields() {
        let (primary, secondary) = load_all_topics();
        assert!(
            primary.iter().any(|t| t.name == "malm.luau"),
            "missing malm.luau parsed from types.rs"
        );
        assert!(
            primary.iter().any(|t| t.name == "malm.luau.ctx.fs"),
            "missing malm.luau.ctx.fs parsed from types.rs"
        );
        assert!(
            primary.iter().any(|t| t.name == "malm.toml"),
            "missing malm.toml parsed from docs/"
        );
        assert!(
            secondary.iter().any(|t| t.name == "ExecResult"),
            "missing ExecResult parsed from types.rs"
        );

        for topic in primary.iter().chain(secondary.iter()) {
            assert!(
                !topic.summary.is_empty(),
                "topic `{}` is missing a summary doc comment",
                topic.name
            );
            assert!(
                !topic.fields.is_empty(),
                "topic `{}` has no parsed fields",
                topic.name
            );
            for field in &topic.fields {
                assert!(
                    !field.desc.is_empty(),
                    "field `{}.{}` is missing a doc comment",
                    topic.name,
                    field.name
                );
            }
        }
    }
}
