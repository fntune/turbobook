//! Interpret Python color and emphasis as Ratatui styles. Only the renderer writes to the terminal.
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use turbobook::protocol::Output;

use super::visible_text;

/// Incremental line buffer normalizing bare `\r` (`tqdm`-style progress) in place
/// while preserving CRLF (`\r\n`) even when split across chunk boundaries.
#[derive(Clone, Debug, Default)]
pub(super) struct StreamBuffer {
    partial: String,
    pending_cr: bool,
}

impl StreamBuffer {
    pub(super) fn push(&mut self, mut text: &str) -> Vec<String> {
        let mut completed = Vec::new();
        while !text.is_empty() {
            if self.pending_cr {
                if let Some(rest) = text.strip_prefix('\n') {
                    self.pending_cr = false;
                    completed.push(std::mem::take(&mut self.partial));
                    text = rest;
                    continue;
                }
                if let Some(rest) = text.strip_prefix('\r') {
                    text = rest;
                    continue;
                }
                self.partial.clear();
                self.pending_cr = false;
            }
            match text.find(['\n', '\r']) {
                Some(idx) => {
                    self.partial.push_str(&text[..idx]);
                    if text.as_bytes()[idx] == b'\n' {
                        completed.push(std::mem::take(&mut self.partial));
                    } else {
                        self.pending_cr = true;
                    }
                    text = &text[idx + 1..];
                }
                None => {
                    self.partial.push_str(text);
                    break;
                }
            }
        }
        completed
    }

    pub(super) fn partial(&self) -> &str {
        &self.partial
    }

    pub(super) fn finish(&mut self) -> Option<String> {
        self.pending_cr = false;
        let tail = std::mem::take(&mut self.partial);
        (!tail.is_empty()).then_some(tail)
    }
}

pub(super) fn normalize_cr_lines(text: &str) -> Vec<String> {
    let mut buffer = StreamBuffer::default();
    let mut lines = buffer.push(text);
    if let Some(tail) = buffer.finish() {
        lines.push(tail);
    }
    lines
}

#[cfg(test)]
pub(super) fn styled_lines(text: &str, base: Style, style: &mut Style) -> Vec<Line<'static>> {
    styled_lines_colored(text, base, style, true)
}

pub(super) fn styled_line_colored(
    line: &str,
    base: Style,
    style: &mut Style,
    colored: bool,
) -> Line<'static> {
    let mut spans = Vec::new();
    let mut rest = line;
    while let Some((plain, escape)) = rest.split_once('\x1b') {
        if !plain.is_empty() {
            spans.push(Span::styled(visible_text(plain), *style));
        }
        if let Some(args) = escape.strip_prefix('[') {
            let end = args
                .find(|c: char| !c.is_ascii_digit() && c != ';')
                .unwrap_or(args.len());
            if end <= 96 && args[end..].starts_with('m') {
                apply_sgr(&args[..end], base, style, colored);
                rest = &args[end + 1..];
                continue;
            }
        }
        spans.push(Span::styled("\\u{1b}", *style));
        rest = escape;
    }
    if !rest.is_empty() {
        spans.push(Span::styled(visible_text(rest), *style));
    }
    Line::from(spans)
}

pub(super) fn styled_lines_colored(
    text: &str,
    base: Style,
    style: &mut Style,
    colored: bool,
) -> Vec<Line<'static>> {
    normalize_cr_lines(text)
        .iter()
        .map(|line| styled_line_colored(line, base, style, colored))
        .collect()
}

pub(super) fn traceback_lines(
    traceback: &[String],
    ename: Option<&str>,
    evalue: Option<&str>,
    colored: bool,
) -> Vec<Line<'static>> {
    let joined = if !traceback.is_empty() {
        traceback.join("")
    } else {
        match (ename, evalue) {
            (Some(name), Some(val)) if !val.is_empty() => format!("{name}: {val}"),
            (Some(name), _) => name.to_owned(),
            (None, Some(val)) => val.to_owned(),
            (None, None) => return Vec::new(),
        }
    };

    let base = if colored {
        Style::new().fg(Color::Red)
    } else {
        Style::default()
    };

    // Preserve explicit ANSI SGR sequences if Python/rich emitted them.
    if joined.contains("\x1b[") {
        let mut style = base;
        return styled_lines_colored(&joined, base, &mut style, colored);
    }

    let dim = if colored {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().add_modifier(Modifier::DIM)
    };
    let file_style = if colored {
        Style::new().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let line_num_style = if colored {
        Style::new().fg(Color::Yellow)
    } else {
        Style::default()
    };
    let err_head = if colored {
        Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    };
    let err_msg = if colored {
        Style::new().fg(Color::LightRed)
    } else {
        Style::default()
    };
    let caret_style = if colored {
        Style::new()
            .fg(Color::LightRed)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    };

    let raw_lines: Vec<&str> = joined.split_terminator('\n').collect();
    let last_non_empty = raw_lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .unwrap_or(0);

    raw_lines
        .iter()
        .enumerate()
        .map(|(idx, raw)| {
            let line = visible_text(raw);
            if line.starts_with("Traceback (most recent call last):") {
                return Line::styled(line, dim);
            }
            if let Some(spans) = format_frame_line(&line, dim, file_style, line_num_style) {
                return Line::from(spans);
            }
            let trimmed = line.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| matches!(b, b'^' | b'~' | b' ')) {
                return Line::styled(line, caret_style);
            }
            if idx == last_non_empty && !line.starts_with(' ') {
                if let Some((kind, rest)) = line.split_once(':') {
                    return Line::from(vec![
                        Span::styled(kind.to_owned(), err_head),
                        Span::styled(":", dim),
                        Span::styled(rest.to_owned(), err_msg),
                    ]);
                }
                return Line::styled(line, err_head);
            }
            if line.starts_with("    ") {
                return Line::styled(line, Style::default());
            }
            Line::styled(line, base)
        })
        .collect()
}

fn format_frame_line(
    line: &str,
    dim: Style,
    file_style: Style,
    num_style: Style,
) -> Option<Vec<Span<'static>>> {
    let rest = line.strip_prefix("  File \"")?;
    let end_quote = rest.find('"')?;
    let file_part = &rest[..end_quote];
    let after_file = &rest[end_quote + 1..];
    let mut spans = vec![
        Span::styled("  File ", dim),
        Span::styled(format!("\"{file_part}\""), file_style),
    ];
    if let Some(after_line_kw) = after_file.strip_prefix(", line ") {
        let digits = after_line_kw.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            spans.push(Span::styled(", line ", dim));
            spans.push(Span::styled(after_line_kw[..digits].to_owned(), num_style));
            if !after_line_kw[digits..].is_empty() {
                spans.push(Span::styled(after_line_kw[digits..].to_owned(), dim));
            }
            return Some(spans);
        }
    }
    if !after_file.is_empty() {
        spans.push(Span::styled(after_file.to_owned(), dim));
    }
    Some(spans)
}

pub(super) fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        let mins = ms / 60_000;
        let secs = (ms % 60_000) / 1000;
        format!("{mins}m {secs}s")
    }
}

pub(super) fn summarize_output(output: &Output) -> Option<(bool, String)> {
    if output.kind == "error" || !output.traceback.is_empty() {
        let summary = match (&output.ename, &output.evalue) {
            (Some(name), Some(val)) if !val.is_empty() => format!("{name}: {val}"),
            (Some(name), _) => name.clone(),
            _ => output
                .traceback
                .join("")
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(str::trim)
                .unwrap_or("Error")
                .to_owned(),
        };
        return Some((true, truncate_preview(&visible_text(&summary), 64)));
    }
    let is_stderr = output.kind == "stderr" || output.name.as_deref() == Some("stderr");
    if let Some(text) = output
        .text
        .as_deref()
        .or_else(|| output.data.get("text/plain").map(String::as_str))
    {
        let stripped = strip_sgr(text);
        if let Some(line) = normalize_cr_lines(&stripped)
            .into_iter()
            .find(|l| !l.trim().is_empty())
        {
            return Some((is_stderr, truncate_preview(&visible_text(line.trim()), 64)));
        }
    }
    if output.data.contains_key("image/png") {
        return Some((false, "PNG image".into()));
    }
    None
}

fn strip_sgr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((plain, escape)) = rest.split_once('\x1b') {
        out.push_str(plain);
        if let Some(args) = escape.strip_prefix('[') {
            let end = args
                .find(|c: char| !c.is_ascii_digit() && c != ';')
                .unwrap_or(args.len());
            if end <= 96 && args[end..].starts_with('m') {
                rest = &args[end + 1..];
                continue;
            }
        }
        rest = escape;
    }
    out.push_str(rest);
    out
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn apply_sgr(parameters: &str, base: Style, style: &mut Style, colored: bool) {
    let mut params = parameters.split(';').map(|p| {
        if p.is_empty() {
            Some(0)
        } else {
            p.parse::<u16>().ok()
        }
    });
    while let Some(Some(code)) = params.next() {
        match code {
            0 => *style = base,
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            30..=37 if colored => style.fg = Some(Color::Indexed((code - 30) as u8)),
            40..=47 if colored => style.bg = Some(Color::Indexed((code - 40) as u8)),
            90..=97 if colored => style.fg = Some(Color::Indexed((code - 90 + 8) as u8)),
            100..=107 if colored => style.bg = Some(Color::Indexed((code - 100 + 8) as u8)),
            39 if colored => style.fg = base.fg,
            49 if colored => style.bg = base.bg,
            38 | 48 => {
                let mode = params.next().flatten();
                let mut component = || params.next().flatten().and_then(|n| u8::try_from(n).ok());
                let color = match mode {
                    Some(5) => component().map(Color::Indexed),
                    Some(2) => match (component(), component(), component()) {
                        (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r, g, b)),
                        _ => None,
                    },
                    _ => return,
                };
                if colored && let Some(color) = color {
                    if code == 38 {
                        style.fg = Some(color)
                    } else {
                        style.bg = Some(color)
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_span_lines_and_other_control_sequences_remain_text() {
        let base = Style::new();
        let mut style = base;
        let lines = styled_lines(
            "\x1b[31mfirst\nsecond\x1b[0m!\x1b]52;c;x\x07",
            base,
            &mut style,
        );
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Indexed(1)));
        assert_eq!(lines[1].spans[1].style.fg, None);
        assert_eq!(lines[1].to_string(), "second!\\u{1b}]52;c;x\\u{7}");
    }

    #[test]
    fn no_color_strips_sgr_colors_without_leaking_escapes() {
        let base = Style::new();
        let mut style = base;
        let lines = styled_lines_colored("\x1b[31mred\x1b[0m ok", base, &mut style, false);
        assert_eq!(lines[0].to_string(), "red ok");
        assert_eq!(lines[0].spans[0].style.fg, None);
    }

    #[test]
    fn traceback_styles_frames_carets_and_exception_summary() {
        let tb = vec![
            "Traceback (most recent call last):\n".into(),
            "  File \"<cell>\", line 2, in <module>\n".into(),
            "    1 / 0\n".into(),
            "    ~~^~~\n".into(),
            "ZeroDivisionError: division by zero\n".into(),
        ];
        let lines = traceback_lines(
            &tb,
            Some("ZeroDivisionError"),
            Some("division by zero"),
            true,
        );
        assert_eq!(lines.len(), 5);
        assert_eq!(
            lines[1].to_string(),
            "  File \"<cell>\", line 2, in <module>"
        );
        assert_eq!(lines[4].to_string(), "ZeroDivisionError: division by zero");
        assert_eq!(lines[4].spans[0].style.fg, Some(Color::Red));
        assert!(
            lines[4].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn formats_durations_cleanly() {
        assert_eq!(format_duration(12), "12ms");
        assert_eq!(format_duration(1250), "1.25s");
        assert_eq!(format_duration(65_000), "1m 5s");
    }

    #[test]
    fn stream_buffer_normalizes_cr_progress_and_preserves_split_crlf() {
        let mut buf = StreamBuffer::default();
        assert!(buf.push("0% [    ]\r").is_empty());
        assert_eq!(buf.partial(), "0% [    ]");
        assert!(buf.push("50% [==  ]\r").is_empty());
        assert_eq!(buf.partial(), "50% [==  ]");
        assert_eq!(buf.push("100% [====]\n"), vec!["100% [====]"]);
        assert_eq!(buf.partial(), "");

        // Split CRLF across chunk boundaries commits the line instead of overwriting.
        assert!(buf.push("line one\r").is_empty());
        assert_eq!(buf.push("\nline two\r\n"), vec!["line one", "line two"]);

        // Trailing carriage return without subsequent overwrite keeps the last progress line.
        assert!(buf.push("step 1\rstep 2\r").is_empty());
        assert_eq!(buf.finish().as_deref(), Some("step 2"));
    }

    #[test]
    fn styled_lines_and_summary_collapse_tqdm_carriage_returns() {
        let base = Style::new();
        let mut style = base;
        let lines = styled_lines("10%\r50%\r100% done\n", base, &mut style);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].to_string(), "100% done");

        let out = Output {
            kind: "stdout".into(),
            name: Some("stdout".into()),
            text: Some("0/3\r1/3\r3/3 complete\n".into()),
            ..Default::default()
        };
        assert_eq!(summarize_output(&out), Some((false, "3/3 complete".into())));
    }
}
