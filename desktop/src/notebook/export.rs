use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use turbobook::{
    client::Client,
    protocol::{CellKind, Output, OutputRange},
    storage::{Notebook as ExportNotebook, StoredCell},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExportFormat {
    Ipynb,
    Py,
    Md,
    Html,
}

impl ExportFormat {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Ipynb => "ipynb",
            Self::Py => "py",
            Self::Md => "md",
            Self::Html => "html",
        }
    }
}

pub(super) struct ExportCellSpec {
    pub(super) stored: StoredCell,
    pub(super) output_range: Option<OutputRange>,
    pub(super) inline_outputs: Vec<Output>,
}

pub(super) struct ExportSpec {
    pub(super) title: String,
    pub(super) local_source: Option<PathBuf>,
    pub(super) client: Option<Client>,
    pub(super) cells: Vec<ExportCellSpec>,
}

const MANAGED_CELL_META_KEYS: &[&str] = &[
    "exec_count",
    "exec_ms",
    "turbobook_result_actor",
    "turbobook_result_revision",
    "turbobook_source_revision",
    "connection",
    "into",
    "collapsed",
    "output_collapsed",
];

fn hydrate_export_notebook(spec: ExportSpec, format: ExportFormat) -> Result<ExportNotebook> {
    let include_outputs = matches!(format, ExportFormat::Ipynb | ExportFormat::Html);
    if !include_outputs {
        return Ok(ExportNotebook {
            cells: spec.cells.into_iter().map(|cell| cell.stored).collect(),
            ..ExportNotebook::default()
        });
    }
    let mut notebook = ExportNotebook::default();
    let mut disk_cells: HashMap<String, StoredCell> = HashMap::new();
    if let Some(src) = spec.local_source.as_deref()
        && let Ok((disk, _)) = turbobook::storage::read_notebook(src)
    {
        notebook.metadata = disk.metadata;
        notebook.extra = disk.extra;
        for cell in disk.cells {
            disk_cells.insert(cell.id.clone(), cell);
        }
    }
    let mut hydrated_cells = Vec::with_capacity(spec.cells.len());
    for mut cell_spec in spec.cells {
        let disk_match = disk_cells.remove(&cell_spec.stored.id);
        if let Some(ref disk_cell) = disk_match {
            for (k, v) in &disk_cell.meta {
                if MANAGED_CELL_META_KEYS.contains(&k.as_str()) {
                    continue;
                }
                if k == "ipynb"
                    && let Some(disk_ipynb) = v.as_object()
                {
                    let unmanaged_ipynb: serde_json::Map<String, serde_json::Value> = disk_ipynb
                        .iter()
                        .filter(|(key, _)| key.as_str() != "cellView")
                        .map(|(key, val)| (key.clone(), val.clone()))
                        .collect();
                    if !unmanaged_ipynb.is_empty() {
                        let target = cell_spec
                            .stored
                            .meta
                            .entry("ipynb".to_owned())
                            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
                        if let Some(obj) = target.as_object_mut() {
                            for (key, val) in unmanaged_ipynb {
                                obj.entry(key).or_insert(val);
                            }
                        }
                    }
                    continue;
                }
                cell_spec
                    .stored
                    .meta
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
            for (k, v) in &disk_cell.extra {
                cell_spec
                    .stored
                    .extra
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
        }
        let outputs = match cell_spec.output_range.as_ref() {
            // An authoritative session output count of 0 means outputs were cleared:
            // never fall back to stale disk outputs.
            Some(range) if range.count == 0 => Vec::new(),
            Some(range) => {
                if let Some(client) = spec.client.as_ref() {
                    let mut fetched = Vec::with_capacity(range.count);
                    for index in 0..range.count {
                        fetched.push(client.fetch_output(range, index)?);
                    }
                    fetched
                } else if !cell_spec.inline_outputs.is_empty() {
                    cell_spec.inline_outputs
                } else {
                    bail!(
                        "Cannot export full cell outputs while disconnected from Python. Reconnect to the session and try exporting again."
                    );
                }
            }
            None => cell_spec.inline_outputs,
        };
        cell_spec.stored.outputs = outputs;
        hydrated_cells.push(cell_spec.stored);
    }
    notebook.cells = hydrated_cells;
    Ok(notebook)
}

pub(super) fn write_export_file(dest: &Path, format: ExportFormat, spec: ExportSpec) -> Result<()> {
    let title = spec.title.clone();
    let notebook = hydrate_export_notebook(spec, format)?;
    match format {
        ExportFormat::Ipynb => {
            let bytes = turbobook::ipynb::build_ipynb_bytes(&notebook)?;
            turbobook::write_atomic(dest, &bytes)?;
        }
        ExportFormat::Py => {
            let text = export_cells_py(&notebook.cells);
            turbobook::write_atomic(dest, text.as_bytes())?;
        }
        ExportFormat::Md => {
            let text = export_cells_md(&notebook.cells);
            turbobook::write_atomic(dest, text.as_bytes())?;
        }
        ExportFormat::Html => {
            let text = export_cells_html(&title, &notebook.cells);
            turbobook::write_atomic(dest, text.as_bytes())?;
        }
    }
    Ok(())
}

pub(crate) fn export_cells_py(cells: &[StoredCell]) -> String {
    let mut out = String::new();
    for (idx, StoredCell { kind, source, .. }) in cells.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        match kind {
            CellKind::Code => {
                out.push_str("# %%\n");
                out.push_str(source);
                if !source.ends_with('\n') {
                    out.push('\n');
                }
            }
            CellKind::Markdown => {
                out.push_str("# %% [markdown]\n");
                for line in source.lines() {
                    if line.is_empty() {
                        out.push_str("#\n");
                    } else {
                        out.push_str("# ");
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
            CellKind::Sql => {
                out.push_str("# %% [sql]\n");
                for line in source.lines() {
                    if line.is_empty() {
                        out.push_str("#\n");
                    } else {
                        out.push_str("# ");
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn export_cells_md(cells: &[StoredCell]) -> String {
    let mut out = String::new();
    for (idx, StoredCell { kind, source, .. }) in cells.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        match kind {
            CellKind::Markdown => out.push_str(source.trim_end()),
            CellKind::Code => {
                out.push_str("```python\n");
                out.push_str(source.trim_end());
                out.push_str("\n```");
            }
            CellKind::Sql => {
                out.push_str("```sql\n");
                out.push_str(source.trim_end());
                out.push_str("\n```");
            }
        }
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_inline_markdown_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
        {
            out.push_str("<code>");
            out.push_str(&escape_html(&after[..end]));
            out.push_str("</code>");
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
            && end > 0
        {
            out.push_str("<strong>");
            out.push_str(&render_inline_markdown_html(&after[..end]));
            out.push_str("</strong>");
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('*')
            && !after.starts_with('*')
            && let Some(end) = after.find('*')
            && end > 0
        {
            out.push_str("<em>");
            out.push_str(&render_inline_markdown_html(&after[..end]));
            out.push_str("</em>");
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('[')
            && let Some(mid) = after.find("](")
            && let Some(close) = after[mid + 2..].find(')')
        {
            let label = &after[..mid];
            let url = after[mid + 2..mid + 2 + close].trim();
            let is_external_http = url.starts_with("https://") || url.starts_with("http://");
            let safe_url = !url.chars().any(char::is_control)
                && !url.contains('\\')
                && !url.starts_with("//")
                && (is_external_http
                    || url.starts_with("mailto:")
                    || url.starts_with('#')
                    || (!url.is_empty() && !url.contains(':')));
            if safe_url {
                out.push_str("<a href=\"");
                out.push_str(&escape_html(url));
                if is_external_http {
                    out.push_str("\" target=\"_blank\" rel=\"noopener noreferrer\">");
                } else {
                    out.push_str("\" rel=\"noopener noreferrer\">");
                }
                out.push_str(&escape_html(label));
                out.push_str("</a>");
                rest = &after[mid + 2 + close + 1..];
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn render_markdown_html(source: &str) -> String {
    let mut out = String::new();
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim();
            i += 1;
            let mut code = String::new();
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                if !code.is_empty() {
                    code.push('\n');
                }
                code.push_str(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            if lang.is_empty() {
                out.push_str("<pre><code>");
            } else {
                out.push_str("<pre><code class=\"language-");
                out.push_str(&escape_html(lang));
                out.push_str("\">");
            }
            out.push_str(&escape_html(&code));
            out.push_str("</code></pre>\n");
            continue;
        }
        if matches!(trimmed, "---" | "***" | "___") {
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let text = trimmed[hashes + 1..].trim();
            out.push_str(&format!(
                "<h{hashes}>{}</h{hashes}>\n",
                render_inline_markdown_html(text)
            ));
            i += 1;
            continue;
        }
        if trimmed.starts_with("> ") || trimmed == ">" {
            out.push_str("<blockquote><p>");
            let mut first = true;
            while i < lines.len() {
                let t = lines[i].trim();
                let Some(content) = t.strip_prefix("> ").or_else(|| (t == ">").then_some(""))
                else {
                    break;
                };
                if !first {
                    out.push_str("<br>");
                }
                out.push_str(&render_inline_markdown_html(content));
                first = false;
                i += 1;
            }
            out.push_str("</p></blockquote>\n");
            continue;
        }
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
            out.push_str("<ul>\n");
            while i < lines.len() {
                let t = lines[i].trim();
                let Some(item) = t
                    .strip_prefix("- ")
                    .or_else(|| t.strip_prefix("* "))
                    .or_else(|| t.strip_prefix("+ "))
                else {
                    break;
                };
                out.push_str("<li>");
                out.push_str(&render_inline_markdown_html(item));
                out.push_str("</li>\n");
                i += 1;
            }
            out.push_str("</ul>\n");
            continue;
        }
        fn ordered_item(s: &str) -> Option<&str> {
            let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 && s[digits..].starts_with(". ") {
                Some(&s[digits + 2..])
            } else {
                None
            }
        }
        if ordered_item(trimmed).is_some() {
            out.push_str("<ol>\n");
            while i < lines.len() {
                let Some(item) = ordered_item(lines[i].trim()) else {
                    break;
                };
                out.push_str("<li>");
                out.push_str(&render_inline_markdown_html(item));
                out.push_str("</li>\n");
                i += 1;
            }
            out.push_str("</ol>\n");
            continue;
        }
        out.push_str("<p>");
        let mut first = true;
        while i < lines.len() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with("```")
                || t.starts_with("> ")
                || t.starts_with("- ")
                || t.starts_with("* ")
                || t.starts_with("+ ")
                || ordered_item(t).is_some()
                || matches!(t, "---" | "***" | "___")
                || {
                    let h = t.bytes().take_while(|&b| b == b'#').count();
                    (1..=6).contains(&h) && t.as_bytes().get(h) == Some(&b' ')
                }
            {
                break;
            }
            if !first {
                out.push_str("<br>");
            }
            out.push_str(&render_inline_markdown_html(t));
            first = false;
            i += 1;
        }
        out.push_str("</p>\n");
    }
    out
}

fn render_output_html(output: &Output) -> String {
    if let Some(widget_json) = output.data.get("application/vnd.turbobook.widget+json")
        && let Some(spec) = crate::widgets::WidgetSpec::parse(widget_json)
    {
        return format!(
            "<div class=\"out widget\">{}</div>\n",
            escape_html(&spec.plain_summary())
        );
    }
    if let Some(table_json) = output.data.get("application/vnd.turbobook.table+json")
        && let Some(preview) = crate::output::Preview::parse(table_json)
    {
        let mut html = String::from("<div class=\"out table-wrap\"><table><thead><tr>");
        for col in &preview.columns {
            html.push_str("<th>");
            html.push_str(&escape_html(&col.name));
            html.push_str("</th>");
        }
        html.push_str("</tr></thead><tbody>");
        for (row_ix, row) in preview.rows.iter().enumerate() {
            html.push_str("<tr>");
            for (col_ix, cell) in row.iter().enumerate() {
                let shown = preview
                    .columns
                    .get(col_ix)
                    .map(|c| c.display(row_ix, cell))
                    .unwrap_or_else(|| cell.clone());
                html.push_str("<td>");
                html.push_str(&escape_html(shown.as_ref()));
                html.push_str("</td>");
            }
            html.push_str("</tr>");
        }
        html.push_str("</tbody></table>");
        let caption = preview.caption();
        if !caption.is_empty() {
            html.push_str("<div class=\"out-caption\">");
            html.push_str(&escape_html(&caption));
            html.push_str("</div>");
        }
        html.push_str("</div>\n");
        return html;
    }
    if let Some(png_b64) = output.data.get("image/png") {
        let cleaned: String = png_b64
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !cleaned.is_empty() {
            return format!(
                "<div class=\"out image\"><img src=\"data:image/png;base64,{}\" alt=\"Cell output image\"></div>\n",
                escape_html(&cleaned)
            );
        }
    }
    if let Some(svg) = output.data.get("image/svg+xml")
        && !svg.trim().is_empty()
    {
        let encoded = BASE64_STANDARD.encode(svg.as_bytes());
        return format!(
            "<div class=\"out image\"><img src=\"data:image/svg+xml;base64,{encoded}\" alt=\"Cell output SVG\"></div>\n"
        );
    }
    if let Some(md) = output.data.get("text/markdown")
        && !md.trim().is_empty()
    {
        return format!("<div class=\"out md\">{}</div>\n", render_markdown_html(md));
    }
    if let Some(latex) = output.data.get("text/latex")
        && !latex.trim().is_empty()
    {
        return format!("<pre class=\"out latex\">{}</pre>\n", escape_html(latex));
    }
    if let Some(json_str) = output.data.get("application/json") {
        let pretty = serde_json::from_str::<serde_json::Value>(json_str)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or_else(|| json_str.clone());
        return format!("<pre class=\"out json\">{}</pre>\n", escape_html(&pretty));
    }
    if output.kind == "error" || !output.traceback.is_empty() || output.ename.is_some() {
        let text = if !output.traceback.is_empty() {
            crate::output::strip_ansi(&output.traceback.concat())
        } else if let (Some(name), Some(val)) = (&output.ename, &output.evalue) {
            format!("{name}: {val}")
        } else {
            output
                .ename
                .clone()
                .or_else(|| output.text.clone())
                .unwrap_or_else(|| "Error".into())
        };
        return format!("<pre class=\"out error\">{}</pre>\n", escape_html(&text));
    }
    let text = output
        .text
        .as_deref()
        .or_else(|| output.data.get("text/plain").map(String::as_str))
        .unwrap_or_default();
    if text.is_empty() {
        return String::new();
    }
    let clean = crate::output::strip_ansi(text);
    let class = match (output.kind.as_str(), output.name.as_deref()) {
        ("stderr", _) | ("stream", Some("stderr")) => "out stream stderr",
        ("stdout", _) | ("stream", Some("stdout")) => "out stream stdout",
        _ => "out text",
    };
    format!("<pre class=\"{class}\">{}</pre>\n", escape_html(&clean))
}

pub(crate) fn export_cells_html(title: &str, cells: &[StoredCell]) -> String {
    let mut body = String::new();
    for cell in cells {
        match cell.kind {
            CellKind::Markdown => {
                body.push_str("<section class=\"cell md\"><div class=\"md-body\">\n");
                body.push_str(&render_markdown_html(&cell.source));
                body.push_str("</div></section>\n");
            }
            CellKind::Code | CellKind::Sql => {
                let is_sql = cell.kind == CellKind::Sql;
                let class = if is_sql { "cell code sql" } else { "cell code" };
                body.push_str(&format!("<section class=\"{class}\">"));
                let mut meta_parts = Vec::new();
                if let Some(count) = cell.exec_count() {
                    meta_parts.push(format!("[{count}]"));
                }
                if is_sql {
                    meta_parts.push("SQL".into());
                    if let Some(conn) = cell.sql_connection() {
                        meta_parts.push(format!("connection: {conn}"));
                    }
                    if let Some(into) = cell.sql_into() {
                        meta_parts.push(format!("into: {into}"));
                    }
                }
                if !meta_parts.is_empty() {
                    body.push_str("<div class=\"cell-meta\">");
                    body.push_str(&escape_html(&meta_parts.join(" · ")));
                    body.push_str("</div>");
                }
                body.push_str("<pre class=\"source\"><code>");
                body.push_str(&escape_html(&cell.source));
                body.push_str("</code></pre>");
                if !cell.outputs.is_empty() {
                    let is_stale_output = cell
                        .result_revision()
                        .is_some_and(|res_rev| res_rev != cell.source_revision());
                    let mut rendered_outputs = String::new();
                    for out in &cell.outputs {
                        rendered_outputs.push_str(&render_output_html(out));
                    }
                    if !rendered_outputs.is_empty() {
                        if is_stale_output {
                            body.push_str("<div class=\"outputs stale\">\n");
                            body.push_str("<div class=\"stale-warning\" role=\"note\">Stale output: cell source was edited after this output was produced.</div>\n");
                        } else {
                            body.push_str("<div class=\"outputs\">\n");
                        }
                        body.push_str(&rendered_outputs);
                        body.push_str("</div>");
                    }
                }
                body.push_str("</section>\n");
            }
        }
    }
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:;\">\n<title>{}</title>\n<style>body{{font-family:-apple-system,system-ui,sans-serif;max-width:900px;margin:2rem auto;padding:0 1.5rem;color:#1f1f22;background:#fff;line-height:1.55}}.cell{{margin:0 0 14px;border:1px solid rgba(0,0,0,.1);border-radius:0}}.cell-meta{{padding:6px 12px;font:11px/1.3 ui-monospace,SFMono-Regular,Menlo,monospace;color:#666;border-bottom:1px solid rgba(0,0,0,.08);background:#f2f2f4}}pre{{margin:0;padding:12px;overflow:auto;font:13px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace}}.cell.code>.source{{background:#f7f7f8}}.md-body{{padding:12px 16px}}.md-body h1,.md-body h2,.md-body h3{{margin:.6em 0 .35em}}.md-body p{{margin:.45em 0}}.md-body code{{background:#f2f2f4;padding:1px 4px;font:12.5px ui-monospace,SFMono-Regular,Menlo,monospace}}.md-body pre{{background:#f7f7f8;border:1px solid rgba(0,0,0,.08);margin:.5em 0}}.md-body blockquote{{margin:.5em 0;padding-left:12px;border-left:3px solid rgba(0,0,0,.18);color:#555}}.outputs{{border-top:1px solid rgba(0,0,0,.08);background:#fff}}.stale-warning{{padding:6px 12px;font:11.5px/1.35 -apple-system,system-ui,sans-serif;color:#8a4b00;background:#fff8e6;border-bottom:1px solid rgba(138,75,0,.18)}}.out{{padding:10px 12px;border-top:1px solid rgba(0,0,0,.05)}}.out:first-child{{border-top:none}}.out.stderr{{color:#8a4b00;background:#fffaf0}}.out.error{{color:#a81c1c;background:#fff5f5}}.out.image img{{max-width:100%;height:auto;display:block}}.out.table-wrap{{overflow:auto}}.out.table-wrap table{{border-collapse:collapse;font:12px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace;width:100%}}.out.table-wrap th,.out.table-wrap td{{border:1px solid rgba(0,0,0,.1);padding:4px 8px;text-align:left}}.out.table-wrap th{{background:#f5f5f7}}.out-caption{{font-size:11px;color:#666;margin-top:6px}}.out.widget{{font-size:12.5px;color:#333;background:#f9f9fb}}</style>\n</head>\n<body>\n{body}</body>\n</html>\n",
        escape_html(title)
    )
}
