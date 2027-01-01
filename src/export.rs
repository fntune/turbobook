//! Multi-format notebook exporters for `.py`, `.md`, `.html`, and `.ipynb`.
use crate::{
    ipynb,
    protocol::{CellKind, Output},
    storage::{self, Notebook, StoredCell},
};
use anyhow::{Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fmt::{self, Write as _},
    path::{Path, PathBuf},
    str::FromStr,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Py,
    Md,
    Html,
    Ipynb,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Py => "py",
            Self::Md => "md",
            Self::Html => "html",
            Self::Ipynb => "ipynb",
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "py" => Some(Self::Py),
            "md" | "markdown" => Some(Self::Md),
            "html" | "htm" => Some(Self::Html),
            "ipynb" => Some(Self::Ipynb),
            _ => None,
        }
    }
}

impl fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.extension())
    }
}

impl FromStr for ExportFormat {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::from_extension(s).ok_or_else(|| {
            anyhow::anyhow!("unsupported export format {s}; use py, md, html, or ipynb")
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ExportReport {
    pub source: PathBuf,
    pub path: PathBuf,
    pub cells: usize,
    pub format: ExportFormat,
}

pub fn export_notebook(notebook: &Notebook, format: ExportFormat) -> Result<String> {
    match format {
        ExportFormat::Py => Ok(export_py(notebook)),
        ExportFormat::Md => Ok(export_md(notebook)),
        ExportFormat::Html => Ok(export_html(notebook)),
        ExportFormat::Ipynb => ipynb::build_ipynb_string(notebook),
    }
}

pub fn export_file(
    input: &Path,
    output: Option<&Path>,
    format: Option<ExportFormat>,
    force: bool,
) -> Result<ExportReport> {
    let source = storage::absolute(input)?;
    let inferred = format.or_else(|| {
        output
            .and_then(|path| path.extension())
            .and_then(|ext| ext.to_str())
            .and_then(ExportFormat::from_extension)
    });
    let chosen = inferred.unwrap_or(ExportFormat::Ipynb);
    let destination = match output {
        Some(path) => storage::absolute(path)?,
        None => source.with_extension(chosen.extension()),
    };
    let (notebook, _) = storage::read_notebook(&source)?;
    let cell_count = notebook.cells.len();
    let rendered = export_notebook(&notebook, chosen)?;
    if rendered.is_empty() && chosen == ExportFormat::Ipynb {
        bail!("failed to render notebook");
    }
    ipynb::write_output(&destination, rendered.as_bytes(), force)?;
    Ok(ExportReport {
        source,
        path: destination,
        cells: cell_count,
        format: chosen,
    })
}

fn export_py(notebook: &Notebook) -> String {
    let mut blocks = Vec::with_capacity(notebook.cells.len());
    for cell in &notebook.cells {
        let mut block = String::new();
        match cell.kind {
            CellKind::Code => {
                block.push_str("# %%");
                if !cell.source.is_empty() {
                    block.push('\n');
                    block.push_str(cell.source.trim_end_matches('\n'));
                }
            }
            CellKind::Markdown => {
                block.push_str("# %% [markdown]");
                if !cell.source.is_empty() {
                    for line in cell.source.trim_end_matches('\n').split('\n') {
                        block.push('\n');
                        if line.is_empty() {
                            block.push('#');
                        } else {
                            block.push_str("# ");
                            block.push_str(line);
                        }
                    }
                }
            }
            CellKind::Sql => {
                block.push_str("# %% [sql]");
                if let Some(conn) = cell.sql_connection() {
                    let clean: String =
                        conn.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
                    if !clean.is_empty() {
                        let _ = write!(block, " connection={clean}");
                    }
                }
                if let Some(into) = cell.sql_into() {
                    let clean: String =
                        into.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
                    if !clean.is_empty() {
                        let _ = write!(block, " into={clean}");
                    }
                }
                if !cell.source.is_empty() {
                    for line in cell.source.trim_end_matches('\n').split('\n') {
                        block.push('\n');
                        if line.is_empty() {
                            block.push('#');
                        } else {
                            block.push_str("# ");
                            block.push_str(line);
                        }
                    }
                }
            }
        }
        blocks.push(block);
    }
    if blocks.is_empty() {
        return String::new();
    }
    let mut out = blocks.join("\n\n");
    out.push('\n');
    out
}

fn fence_for(text: &str) -> String {
    let mut max_ticks = 0usize;
    let mut current = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            current += 1;
            max_ticks = max_ticks.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat((max_ticks + 1).max(3))
}

fn plain_text_for_output(output: &Output) -> Option<String> {
    match output.kind.as_str() {
        "stream" | "stdout" | "stderr" => output.text.clone().filter(|t| !t.is_empty()),
        "error" => {
            if !output.traceback.is_empty() {
                Some(strip_ansi(&output.traceback.concat()))
            } else if let Some(text) = &output.text {
                Some(strip_ansi(text))
            } else {
                match (&output.ename, &output.evalue) {
                    (Some(name), Some(val)) if !val.is_empty() => Some(format!("{name}: {val}")),
                    (Some(name), _) => Some(name.clone()),
                    _ => None,
                }
            }
        }
        _ => {
            if let Some(text) = output
                .data
                .get("text/plain")
                .or(output.text.as_ref())
                .filter(|t| !t.is_empty())
            {
                Some(text.clone())
            } else if output.data.contains_key("image/png") {
                Some("[image/png]".into())
            } else if output.data.contains_key("image/svg+xml") {
                Some("[image/svg+xml]".into())
            } else {
                None
            }
        }
    }
}

fn export_md(notebook: &Notebook) -> String {
    let mut sections = Vec::new();
    for cell in &notebook.cells {
        match cell.kind {
            CellKind::Markdown => {
                let trimmed = cell.source.trim_end_matches('\n');
                if !trimmed.is_empty() {
                    sections.push(trimmed.to_owned());
                }
            }
            CellKind::Code | CellKind::Sql => {
                let mut section = String::new();
                let lang = if cell.kind == CellKind::Sql {
                    "sql"
                } else {
                    "python"
                };
                if cell.kind == CellKind::Sql {
                    let meta_parts: Vec<String> = [
                        cell.sql_connection().map(|c| format!("connection: `{c}`")),
                        cell.sql_into().map(|v| format!("into: `{v}`")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    if !meta_parts.is_empty() {
                        let _ = writeln!(section, "<!-- sql: {} -->", meta_parts.join(", "));
                    }
                }
                let src = cell.source.trim_end_matches('\n');
                let fence = fence_for(src);
                let _ = writeln!(section, "{fence}{lang}");
                if !src.is_empty() {
                    let _ = writeln!(section, "{src}");
                }
                section.push_str(&fence);

                let text_outputs: Vec<String> = cell
                    .outputs
                    .iter()
                    .filter_map(plain_text_for_output)
                    .collect();
                if !text_outputs.is_empty() {
                    let combined = text_outputs
                        .iter()
                        .map(|part| part.trim_end_matches('\n'))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let out_fence = fence_for(&combined);
                    let _ = write!(section, "\n\n{out_fence}text\n{combined}\n{out_fence}");
                }
                sections.push(section);
            }
        }
    }
    if sections.is_empty() {
        return String::new();
    }
    let mut out = sections.join("\n\n");
    out.push('\n');
    out
}

fn export_html(notebook: &Notebook) -> String {
    let title = notebook
        .cells
        .iter()
        .find(|cell| cell.kind == CellKind::Markdown)
        .and_then(|cell| {
            cell.source
                .lines()
                .find_map(|line| line.trim().strip_prefix("# ").map(str::trim))
        })
        .unwrap_or("Turbobook Notebook");

    let mut body = String::new();
    for (idx, cell) in notebook.cells.iter().enumerate() {
        render_html_cell(&mut body, idx + 1, cell);
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:;">
<title>{title}</title>
<style>
*, *::before, *::after {{ box-sizing: border-box; border-radius: 0; }}
:root {{
  --bg: #ffffff;
  --surface: #f7f7f8;
  --border: #e2e2e6;
  --ink: #16161a;
  --muted: #666670;
  --accent: #0f52ba;
  --err-bg: #fff5f5;
  --err-ink: #b91c1c;
  --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace;
  --sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
}}
body {{
  margin: 0;
  background: var(--bg);
  color: var(--ink);
  font-family: var(--sans);
  font-size: 15px;
  line-height: 1.6;
}}
main {{
  max-width: 920px;
  margin: 0 auto;
  padding: 32px 24px 64px;
}}
.cell {{
  margin-bottom: 20px;
}}
.cell-code, .cell-sql {{
  border: 1px solid var(--border);
  background: var(--bg);
}}
.cell-header {{
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 6px 12px;
  background: var(--surface);
  border-bottom: 1px solid var(--border);
  font-family: var(--mono);
  font-size: 12px;
  color: var(--muted);
}}
.cell-meta {{
  display: flex;
  gap: 10px;
}}
.cell-tag {{
  color: var(--accent);
  font-weight: 600;
}}
pre {{
  margin: 0;
  padding: 12px 14px;
  overflow-x: auto;
  font-family: var(--mono);
  font-size: 13px;
  line-height: 1.5;
}}
pre.source {{
  background: var(--bg);
}}
.outputs {{
  border-top: 1px solid var(--border);
  background: var(--surface);
}}
.output-block {{
  padding: 10px 14px;
  border-bottom: 1px solid var(--border);
}}
.output-block:last-child {{
  border-bottom: none;
}}
.output-block pre {{
  padding: 0;
  background: transparent;
}}
.output-stderr pre {{
  color: var(--err-ink);
}}
.output-error {{
  background: var(--err-bg);
  color: var(--err-ink);
}}
img.plot {{
  display: block;
  max-width: 100%;
  height: auto;
  border: 1px solid var(--border);
  background: #ffffff;
}}
.table-wrap {{
  overflow-x: auto;
}}
table.tb-table {{
  width: 100%;
  border-collapse: collapse;
  font-family: var(--mono);
  font-size: 12px;
  background: var(--bg);
}}
table.tb-table th, table.tb-table td {{
  padding: 6px 10px;
  border: 1px solid var(--border);
  text-align: left;
  vertical-align: top;
  white-space: nowrap;
}}
table.tb-table th {{
  background: var(--surface);
  font-weight: 600;
}}
table.tb-table th .dtype {{
  display: block;
  font-weight: 400;
  font-size: 11px;
  color: var(--muted);
}}
.table-caption {{
  margin-top: 6px;
  font-family: var(--mono);
  font-size: 11px;
  color: var(--muted);
}}
.cell-markdown {{
  padding: 4px 2px;
}}
.cell-markdown h1, .cell-markdown h2, .cell-markdown h3, .cell-markdown h4 {{
  margin: 1em 0 0.45em;
  line-height: 1.25;
}}
.cell-markdown p {{
  margin: 0.5em 0;
}}
.cell-markdown code {{
  font-family: var(--mono);
  font-size: 0.9em;
  background: var(--surface);
  padding: 1px 4px;
  border: 1px solid var(--border);
}}
.cell-markdown pre {{
  background: var(--surface);
  border: 1px solid var(--border);
  margin: 0.75em 0;
}}
.cell-markdown pre code {{
  background: transparent;
  border: none;
  padding: 0;
}}
.cell-markdown blockquote {{
  margin: 0.75em 0;
  padding: 4px 12px;
  border-left: 3px solid var(--border);
  color: var(--muted);
}}
</style>
</head>
<body>
<main>
{body}</main>
</body>
</html>
"#,
        title = escape_html(title),
    )
}

fn render_html_cell(out: &mut String, position: usize, cell: &StoredCell) {
    match cell.kind {
        CellKind::Markdown => {
            let _ = writeln!(out, "<section class=\"cell cell-markdown\">");
            render_markdown_html(out, &cell.source);
            let _ = writeln!(out, "</section>");
        }
        CellKind::Code | CellKind::Sql => {
            let class = if cell.kind == CellKind::Sql {
                "cell cell-sql"
            } else {
                "cell cell-code"
            };
            let _ = writeln!(out, "<section class=\"{class}\">");
            let label = match cell.kind {
                CellKind::Code => match cell.exec_count() {
                    Some(n) => format!("In [{n}]"),
                    None => format!("Cell {position}"),
                },
                CellKind::Sql => {
                    let mut parts = vec!["SQL".to_owned()];
                    if let Some(conn) = cell.sql_connection() {
                        parts.push(conn);
                    }
                    if let Some(into) = cell.sql_into() {
                        parts.push(format!("-> {into}"));
                    }
                    parts.join(" · ")
                }
                CellKind::Markdown => unreachable!(),
            };
            let _ = write!(
                out,
                "<div class=\"cell-header\"><span class=\"cell-tag\">{}</span>",
                escape_html(&label)
            );
            if let Some(ms) = cell.exec_ms() {
                let _ = write!(out, "<span class=\"cell-meta\">{ms} ms</span>");
            }
            let _ = writeln!(out, "</div>");
            let _ = writeln!(
                out,
                "<pre class=\"source\"><code>{}</code></pre>",
                escape_html(&cell.source)
            );
            if !cell.outputs.is_empty() {
                let _ = writeln!(out, "<div class=\"outputs\">");
                for output in &cell.outputs {
                    render_html_output(out, output);
                }
                let _ = writeln!(out, "</div>");
            }
            let _ = writeln!(out, "</section>");
        }
    }
}

fn render_html_output(out: &mut String, output: &Output) {
    match output.kind.as_str() {
        "stream" | "stdout" | "stderr" => {
            let is_err = output.kind == "stderr" || output.name.as_deref() == Some("stderr");
            let class = if is_err {
                "output-block output-stderr"
            } else {
                "output-block output-stdout"
            };
            if let Some(text) = &output.text {
                let _ = writeln!(
                    out,
                    "<div class=\"{class}\"><pre>{}</pre></div>",
                    escape_html(&strip_ansi(text))
                );
            }
        }
        "error" => {
            let text = if !output.traceback.is_empty() {
                strip_ansi(&output.traceback.concat())
            } else if let Some(text) = &output.text {
                strip_ansi(text)
            } else {
                format!(
                    "{}: {}",
                    output.ename.as_deref().unwrap_or("Error"),
                    output.evalue.as_deref().unwrap_or_default()
                )
            };
            let _ = writeln!(
                out,
                "<div class=\"output-block output-error\"><pre>{}</pre></div>",
                escape_html(&text)
            );
        }
        _ => {
            if let Some(table_json) = output.data.get("application/vnd.turbobook.table+json")
                && let Ok(table) = serde_json::from_str::<Value>(table_json)
            {
                let _ = writeln!(out, "<div class=\"output-block output-table\">");
                render_html_table(out, &table);
                let _ = writeln!(out, "</div>");
                return;
            }
            if let Some(png) = output.data.get("image/png") {
                let sanitized: String = png.chars().filter(|c| !c.is_whitespace()).collect();
                let _ = writeln!(
                    out,
                    "<div class=\"output-block output-image\"><img class=\"plot\" src=\"data:image/png;base64,{}\" alt=\"Plot output\"></div>",
                    escape_html(&sanitized)
                );
                return;
            }
            if let Some(svg) = output.data.get("image/svg+xml") {
                let encoded = STANDARD.encode(svg.as_bytes());
                let _ = writeln!(
                    out,
                    "<div class=\"output-block output-image\"><img class=\"plot\" src=\"data:image/svg+xml;base64,{encoded}\" alt=\"SVG output\"></div>"
                );
                return;
            }
            if let Some(md) = output.data.get("text/markdown") {
                let _ = writeln!(out, "<div class=\"output-block cell-markdown\">");
                render_markdown_html(out, md);
                let _ = writeln!(out, "</div>");
                return;
            }
            if let Some(text) = output.data.get("text/plain").or(output.text.as_ref()) {
                let _ = writeln!(
                    out,
                    "<div class=\"output-block\"><pre>{}</pre></div>",
                    escape_html(&strip_ansi(text))
                );
            }
        }
    }
}

fn render_html_table(out: &mut String, table: &Value) {
    let columns = table
        .get("columns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rows = table
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let _ = writeln!(out, "<div class=\"table-wrap\"><table class=\"tb-table\">");
    if !columns.is_empty() {
        let _ = write!(out, "<thead><tr>");
        for col in columns {
            let name = col.get("name").and_then(Value::as_str).unwrap_or_default();
            let dtype = col.get("dtype").and_then(Value::as_str).unwrap_or_default();
            let _ = write!(out, "<th>{}", escape_html(name));
            if !dtype.is_empty() {
                let _ = write!(out, "<span class=\"dtype\">{}</span>", escape_html(dtype));
            }
            let _ = write!(out, "</th>");
        }
        let _ = writeln!(out, "</tr></thead>");
    }
    let _ = writeln!(out, "<tbody>");
    for row in rows {
        let _ = write!(out, "<tr>");
        if let Some(values) = row.as_array() {
            for value in values {
                let cell_text = match value {
                    Value::Null => "null".to_owned(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let _ = write!(out, "<td>{}</td>", escape_html(&cell_text));
            }
        }
        let _ = writeln!(out, "</tr>");
    }
    let _ = writeln!(out, "</tbody></table></div>");

    let total_rows = table.get("total_rows").and_then(Value::as_u64);
    let total_cols = table.get("total_columns").and_then(Value::as_u64);
    let row_count_exact = table.get("row_count_exact").and_then(Value::as_bool);
    let has_more = table
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let truncated = row_count_exact == Some(false) || has_more;
    if let (Some(r), Some(c)) = (total_rows, total_cols) {
        if truncated {
            let shown = rows.len() as u64;
            let count = if r > 0 { r } else { shown };
            let _ = writeln!(
                out,
                "<div class=\"table-caption\">{count}+ rows (preview truncated) &times; {c} columns</div>"
            );
        } else if (rows.len() as u64) < r {
            let shown = rows.len();
            let _ = writeln!(
                out,
                "<div class=\"table-caption\">{r} rows (showing {shown}) &times; {c} columns</div>"
            );
        } else {
            let _ = writeln!(
                out,
                "<div class=\"table-caption\">{r} rows &times; {c} columns</div>"
            );
        }
    }
}

fn render_markdown_html(out: &mut String, source: &str) {
    let mut in_code = false;
    let mut code_lines: Vec<&str> = Vec::new();
    let mut in_ul = false;
    let mut paragraph: Vec<&str> = Vec::new();

    let flush_paragraph = |out: &mut String, paragraph: &mut Vec<&str>| {
        if !paragraph.is_empty() {
            let joined = paragraph.join(" ");
            let _ = writeln!(out, "<p>{}</p>", render_inline_markdown(&joined));
            paragraph.clear();
        }
    };
    let close_ul = |out: &mut String, in_ul: &mut bool| {
        if *in_ul {
            let _ = writeln!(out, "</ul>");
            *in_ul = false;
        }
    };

    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_code {
                let _ = writeln!(
                    out,
                    "<pre><code>{}</code></pre>",
                    escape_html(&code_lines.join("\n"))
                );
                code_lines.clear();
                in_code = false;
            } else {
                flush_paragraph(out, &mut paragraph);
                close_ul(out, &mut in_ul);
                in_code = true;
            }
            continue;
        }
        if in_code {
            code_lines.push(line);
            continue;
        }
        if trimmed.is_empty() {
            flush_paragraph(out, &mut paragraph);
            close_ul(out, &mut in_ul);
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            flush_paragraph(out, &mut paragraph);
            close_ul(out, &mut in_ul);
            let text = trimmed[hashes + 1..].trim();
            let _ = writeln!(
                out,
                "<h{hashes}>{}</h{hashes}>",
                render_inline_markdown(text)
            );
            continue;
        }
        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            flush_paragraph(out, &mut paragraph);
            if !in_ul {
                let _ = writeln!(out, "<ul>");
                in_ul = true;
            }
            let _ = writeln!(out, "<li>{}</li>", render_inline_markdown(item));
            continue;
        }
        if let Some(quote) = trimmed.strip_prefix("> ") {
            flush_paragraph(out, &mut paragraph);
            close_ul(out, &mut in_ul);
            let _ = writeln!(
                out,
                "<blockquote>{}</blockquote>",
                render_inline_markdown(quote)
            );
            continue;
        }
        close_ul(out, &mut in_ul);
        paragraph.push(trimmed);
    }

    if in_code {
        let _ = writeln!(
            out,
            "<pre><code>{}</code></pre>",
            escape_html(&code_lines.join("\n"))
        );
    }
    flush_paragraph(out, &mut paragraph);
    close_ul(out, &mut in_ul);
}

fn render_inline_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            let code: String = chars[i + 1..i + 1 + end].iter().collect();
            let _ = write!(out, "<code>{}</code>", escape_html(&code));
            i += end + 2;
            continue;
        }
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = chars[i + 2..].windows(2).position(|w| w == ['*', '*'])
        {
            let bold: String = chars[i + 2..i + 2 + end].iter().collect();
            let _ = write!(out, "<strong>{}</strong>", escape_html(&bold));
            i += end + 4;
            continue;
        }
        if chars[i] == '*'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '*')
            && end > 0
        {
            let italic: String = chars[i + 1..i + 1 + end].iter().collect();
            let _ = write!(out, "<em>{}</em>", escape_html(&italic));
            i += end + 2;
            continue;
        }
        push_escaped_char(&mut out, chars[i]);
        i += 1;
    }
    out
}

fn push_escaped_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        other => out.push(other),
    }
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        push_escaped_char(&mut out, ch);
    }
    out
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{collections::BTreeMap, fs};

    fn sample_notebook() -> Notebook {
        let mut md = StoredCell::new_with_kind(
            CellKind::Markdown,
            "# Sales Report\n\nSummary with **bold** and `code` & <tag>.".into(),
        );
        md.id = "c-md".into();

        let mut code =
            StoredCell::new_with_kind(CellKind::Code, "x = 1 + 1\nprint('hello')\nx".into());
        code.id = "c-code".into();
        code.meta.insert("exec_count".into(), Value::from(1));
        code.meta.insert("exec_ms".into(), Value::from(14));
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
        let mut png_data = BTreeMap::new();
        png_data.insert("image/png".into(), png.into());
        png_data.insert("text/plain".into(), "<Figure>".into());
        code.outputs = vec![
            Output {
                kind: "stdout".into(),
                name: Some("stdout".into()),
                text: Some("hello\n".into()),
                ..Default::default()
            },
            Output {
                kind: "execute_result".into(),
                text: Some("2".into()),
                data: BTreeMap::from([("text/plain".into(), "2".into())]),
                ..Default::default()
            },
            Output {
                kind: "display_data".into(),
                text: Some("<Figure>".into()),
                data: png_data,
                ..Default::default()
            },
        ];

        let mut sql = StoredCell::new_with_kind(
            CellKind::Sql,
            "SELECT id, name FROM users\nWHERE active = 1".into(),
        );
        sql.id = "c-sql".into();
        sql.set_sql_connection(Some("analytics".into()));
        sql.set_sql_into(Some("users_df".into()));
        let table = json!({
            "total_rows": 2,
            "total_columns": 2,
            "columns": [
                {"name": "id", "dtype": "int64"},
                {"name": "name", "dtype": "string"}
            ],
            "rows": [
                [1, "Alice"],
                [2, "<Bob>"]
            ]
        });
        sql.outputs = vec![Output {
            kind: "execute_result".into(),
            text: Some("2 rows × 2 columns\nid | name\n1 | Alice\n2 | <Bob>".into()),
            data: BTreeMap::from([
                (
                    "application/vnd.turbobook.table+json".into(),
                    table.to_string(),
                ),
                (
                    "text/plain".into(),
                    "2 rows × 2 columns\nid | name\n1 | Alice\n2 | <Bob>".into(),
                ),
            ]),
            ..Default::default()
        }];

        Notebook {
            cells: vec![md, code, sql],
            ..Notebook::default()
        }
    }

    #[test]
    fn export_py_formats_code_markdown_and_sql_percent_cells() -> Result<()> {
        let nb = sample_notebook();
        let py = export_notebook(&nb, ExportFormat::Py)?;
        assert!(py.contains("# %% [markdown]\n# # Sales Report\n#\n# Summary"));
        assert!(py.contains("# %%\nx = 1 + 1\nprint('hello')\nx"));
        assert!(py.contains(
            "# %% [sql] connection=analytics into=users_df\n# SELECT id, name FROM users\n# WHERE active = 1"
        ));
        Ok(())
    }

    #[test]
    fn export_md_formats_markdown_fenced_code_sql_and_plain_outputs() -> Result<()> {
        let nb = sample_notebook();
        let md = export_notebook(&nb, ExportFormat::Md)?;
        assert!(md.contains("# Sales Report"));
        assert!(md.contains("```python\nx = 1 + 1\nprint('hello')\nx\n```"));
        assert!(md.contains("```text\nhello\n2\n<Figure>\n```"));
        assert!(md.contains("```sql\nSELECT id, name FROM users\nWHERE active = 1\n```"));
        assert!(md.contains("1 | Alice"));
        Ok(())
    }

    #[test]
    fn export_html_is_self_contained_zero_radius_with_png_tables_and_escaping() -> Result<()> {
        let nb = sample_notebook();
        let html = export_notebook(&nb, ExportFormat::Html)?;
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:;\">"
        ));
        assert!(html.contains("border-radius: 0;"));
        assert!(html.contains("<h1>Sales Report</h1>"));
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<code>code</code>"));
        assert!(html.contains("&amp; &lt;tag&gt;"));
        assert!(html.contains("data:image/png;base64,iVBORw0KGgo"));
        assert!(html.contains("<table class=\"tb-table\">"));
        assert!(html.contains("<th>id<span class=\"dtype\">int64</span></th>"));
        assert!(html.contains("<td>&lt;Bob&gt;</td>"));
        assert!(html.contains("SQL · analytics · -&gt; users_df"));
        assert!(html.contains("14 ms"));
        Ok(())
    }

    #[test]
    fn export_html_distinguishes_exact_100_rows_from_101_truncated_sql_preview() -> Result<()> {
        let make_sql_notebook = |row_count_exact: Option<bool>, has_more: Option<bool>| {
            let mut cell = StoredCell::new_with_kind(CellKind::Sql, "SELECT n FROM nums".into());
            cell.id = "c-sql-count".into();
            let rows: Vec<Value> = (1..=100).map(|n| json!([n])).collect();
            let mut table = json!({
                "total_rows": 100,
                "total_columns": 1,
                "columns": [{"name": "n", "dtype": "int64"}],
                "rows": rows,
            });
            if let Some(exact) = row_count_exact {
                table["row_count_exact"] = Value::Bool(exact);
            }
            if let Some(more) = has_more {
                table["has_more"] = Value::Bool(more);
            }
            cell.outputs = vec![Output {
                kind: "execute_result".into(),
                data: BTreeMap::from([(
                    "application/vnd.turbobook.table+json".into(),
                    table.to_string(),
                )]),
                ..Default::default()
            }];
            Notebook {
                cells: vec![cell],
                ..Notebook::default()
            }
        };

        // 100 exact rows: must NOT display truncated indicator.
        let exact_html = export_notebook(
            &make_sql_notebook(Some(true), Some(false)),
            ExportFormat::Html,
        )?;
        assert!(
            exact_html.contains("<div class=\"table-caption\">100 rows &times; 1 columns</div>"),
            "exact 100 rows should show exact caption: {exact_html}"
        );
        assert!(
            !exact_html.contains("preview truncated") && !exact_html.contains("100+ rows"),
            "exact 100 rows must not look truncated"
        );

        // 101 rows truncated to 100 preview rows (row_count_exact=false, has_more=true).
        let truncated_html = export_notebook(
            &make_sql_notebook(Some(false), Some(true)),
            ExportFormat::Html,
        )?;
        assert!(
            truncated_html.contains(
                "<div class=\"table-caption\">100+ rows (preview truncated) &times; 1 columns</div>"
            ),
            "truncated 101-row SQL preview must indicate partial count: {truncated_html}"
        );

        // Also handle has_more=true without row_count_exact, and row_count_exact=false without has_more.
        let has_more_only =
            export_notebook(&make_sql_notebook(None, Some(true)), ExportFormat::Html)?;
        assert!(has_more_only.contains("100+ rows (preview truncated)"));

        let exact_false_only =
            export_notebook(&make_sql_notebook(Some(false), None), ExportFormat::Html)?;
        assert!(exact_false_only.contains("100+ rows (preview truncated)"));
        Ok(())
    }

    #[test]
    fn export_file_writes_all_formats_and_respects_noclobber() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tb_path = dir.path().join("demo.tb");
        let mut nb = sample_notebook();
        storage::write_notebook(&tb_path, &mut nb)?;

        for fmt in [
            ExportFormat::Py,
            ExportFormat::Md,
            ExportFormat::Html,
            ExportFormat::Ipynb,
        ] {
            let report = export_file(&tb_path, None, Some(fmt), false)?;
            assert_eq!(report.format, fmt);
            assert_eq!(report.cells, 3);
            assert_eq!(
                report.path.extension().and_then(|e| e.to_str()),
                Some(fmt.extension())
            );
            assert!(!fs::read_to_string(&report.path)?.is_empty());
            // Without force, overwriting must fail
            assert!(export_file(&tb_path, Some(&report.path), Some(fmt), false).is_err());
            assert!(export_file(&tb_path, Some(&report.path), Some(fmt), true).is_ok());
        }
        Ok(())
    }
}
