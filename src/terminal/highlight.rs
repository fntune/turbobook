//! Zero-dependency Python syntax highlighter and terminal Markdown renderer.
use std::ops::Range;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::visible_text;

const PYTHON_KEYWORDS: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "case", "class", "continue", "def", "del",
    "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is",
    "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with",
    "yield",
];

const PYTHON_CONSTANTS: &[&str] = &["False", "None", "True"];

const PYTHON_BUILTINS: &[&str] = &[
    "ArithmeticError",
    "AssertionError",
    "AttributeError",
    "BaseException",
    "EOFError",
    "Exception",
    "FileNotFoundError",
    "ImportError",
    "IndexError",
    "KeyError",
    "KeyboardInterrupt",
    "LookupError",
    "MemoryError",
    "ModuleNotFoundError",
    "NameError",
    "NotImplementedError",
    "OSError",
    "OverflowError",
    "PermissionError",
    "RuntimeError",
    "StopIteration",
    "SyntaxError",
    "SystemExit",
    "TimeoutError",
    "TypeError",
    "ValueError",
    "ZeroDivisionError",
    "abs",
    "all",
    "any",
    "ascii",
    "bin",
    "bool",
    "breakpoint",
    "bytearray",
    "bytes",
    "callable",
    "chr",
    "classmethod",
    "cls",
    "compile",
    "complex",
    "delattr",
    "dict",
    "dir",
    "divmod",
    "enumerate",
    "eval",
    "exec",
    "filter",
    "float",
    "format",
    "frozenset",
    "getattr",
    "globals",
    "hasattr",
    "hash",
    "help",
    "hex",
    "id",
    "input",
    "int",
    "isinstance",
    "issubclass",
    "iter",
    "len",
    "list",
    "locals",
    "map",
    "max",
    "memoryview",
    "min",
    "next",
    "object",
    "oct",
    "open",
    "ord",
    "pow",
    "print",
    "property",
    "range",
    "repr",
    "reversed",
    "round",
    "self",
    "set",
    "setattr",
    "slice",
    "sorted",
    "staticmethod",
    "str",
    "sum",
    "super",
    "tuple",
    "type",
    "vars",
    "zip",
];

#[derive(Clone, Copy)]
struct Palette {
    keyword: Style,
    constant: Style,
    builtin: Style,
    def_name: Style,
    string: Style,
    number: Style,
    comment: Style,
    decorator: Style,
    operator: Style,
    md_heading: Style,
    md_sub_heading: Style,
    md_marker: Style,
    md_code: Style,
    md_quote: Style,
    md_rule: Style,
}

impl Palette {
    fn for_mode(colored: bool) -> Self {
        if !colored {
            return Self {
                keyword: Style::default(),
                constant: Style::default(),
                builtin: Style::default(),
                def_name: Style::default(),
                string: Style::default(),
                number: Style::default(),
                comment: Style::default(),
                decorator: Style::default(),
                operator: Style::default(),
                md_heading: Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                md_sub_heading: Style::new().add_modifier(Modifier::BOLD),
                md_marker: Style::new().add_modifier(Modifier::DIM),
                md_code: Style::new().add_modifier(Modifier::BOLD),
                md_quote: Style::new().add_modifier(Modifier::DIM | Modifier::ITALIC),
                md_rule: Style::new().add_modifier(Modifier::DIM),
            };
        }
        Self {
            keyword: Style::new().fg(Color::Magenta),
            constant: Style::new().fg(Color::Yellow),
            builtin: Style::new().fg(Color::Cyan),
            def_name: Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
            string: Style::new().fg(Color::Green),
            number: Style::new().fg(Color::Yellow),
            comment: Style::new()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            decorator: Style::new().fg(Color::Yellow),
            operator: Style::new().fg(Color::DarkGray),
            md_heading: Style::new()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            md_sub_heading: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            md_marker: Style::new().fg(Color::DarkGray),
            md_code: Style::new().fg(Color::Yellow),
            md_quote: Style::new()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            md_rule: Style::new().fg(Color::DarkGray),
        }
    }
}

/// Produce contiguous, non-overlapping byte-range styles covering `0..source.len()` for Python code.
pub(super) fn highlight_python_spans(source: &str, colored: bool) -> Vec<(Range<usize>, Style)> {
    if source.is_empty() {
        return Vec::new();
    }
    if !colored {
        return vec![(0..source.len(), Style::default())];
    }
    let palette = Palette::for_mode(true);
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out: Vec<(Range<usize>, Style)> = Vec::new();
    let mut i = 0usize;
    let mut line_start = true;
    let mut expect_def_name = false;

    while i < len {
        let b = bytes[i];

        if b == b'\n' {
            push_span(&mut out, i..i + 1, Style::default());
            i += 1;
            line_start = true;
            expect_def_name = false;
            continue;
        }

        if b == b' ' || b == b'\t' || b == b'\r' {
            let start = i;
            while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r') {
                i += 1;
            }
            push_span(&mut out, start..i, Style::default());
            continue;
        }

        // Comment
        if b == b'#' {
            let start = i;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            push_span(&mut out, start..i, palette.comment);
            line_start = false;
            continue;
        }

        // Decorator at beginning of line
        if b == b'@' && line_start {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            push_span(&mut out, start..i, palette.decorator);
            line_start = false;
            expect_def_name = false;
            continue;
        }

        // String literal (optionally prefixed with r/f/b/u/fr/rf/br/rb)
        if let Some((prefix_len, quote)) = string_start(bytes, i) {
            let start = i;
            let raw = bytes[i..i + prefix_len]
                .iter()
                .any(|c| matches!(c, b'r' | b'R'));
            i += prefix_len;
            let triple = i + 2 < len && bytes[i + 1] == quote && bytes[i + 2] == quote;
            i += if triple { 3 } else { 1 };
            while i < len {
                let ch = bytes[i];
                if ch == b'\\' && i + 1 < len {
                    // Even in raw strings, \" escapes a quote so it doesn't close the literal.
                    if !raw || bytes[i + 1] == quote || bytes[i + 1] == b'\\' {
                        i += 2;
                        continue;
                    }
                }
                if triple {
                    if ch == quote && i + 2 < len && bytes[i + 1] == quote && bytes[i + 2] == quote
                    {
                        i += 3;
                        break;
                    }
                } else if ch == quote {
                    i += 1;
                    break;
                } else if ch == b'\n' {
                    break;
                }
                i += 1;
            }
            // Ensure char-boundary safety for non-ASCII content inside strings
            while i < len && !source.is_char_boundary(i) {
                i += 1;
            }
            push_span(&mut out, start..i, palette.string);
            line_start = false;
            expect_def_name = false;
            continue;
        }

        // Number literal
        if b.is_ascii_digit() || (b == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            i = scan_number(bytes, i);
            push_span(&mut out, start..i, palette.number);
            line_start = false;
            expect_def_name = false;
            continue;
        }

        // Identifier / keyword / builtin
        if is_ident_start(source, i) {
            let start = i;
            while i < len {
                let ch = source[i..].chars().next().expect("valid utf8");
                if ch == '_' || ch.is_alphanumeric() {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            let word = &source[start..i];
            let style = if expect_def_name {
                expect_def_name = false;
                palette.def_name
            } else if PYTHON_KEYWORDS.binary_search(&word).is_ok() {
                if word == "def" || word == "class" {
                    expect_def_name = true;
                }
                palette.keyword
            } else if PYTHON_CONSTANTS.binary_search(&word).is_ok() {
                palette.constant
            } else if PYTHON_BUILTINS.binary_search(&word).is_ok() {
                palette.builtin
            } else {
                Style::default()
            };
            push_span(&mut out, start..i, style);
            line_start = false;
            continue;
        }

        // Punctuation / operators
        let ch = source[i..].chars().next().expect("valid utf8");
        let next = i + ch.len_utf8();
        let style = if matches!(
            b,
            b'+' | b'-'
                | b'*'
                | b'/'
                | b'%'
                | b'='
                | b'!'
                | b'<'
                | b'>'
                | b'&'
                | b'|'
                | b'^'
                | b'~'
                | b':'
                | b';'
                | b','
        ) {
            palette.operator
        } else {
            Style::default()
        };
        push_span(&mut out, i..next, style);
        i = next;
        line_start = false;
        expect_def_name = false;
    }

    out
}

/// Highlight Python source into Ratatui `Line`s for terminal scrollback.
pub(super) fn highlight_python_lines(source: &str, colored: bool) -> Vec<Line<'static>> {
    if source.is_empty() {
        return Vec::new();
    }
    let spans = highlight_python_spans(source, colored);
    spans_to_lines(source, &spans)
}

/// Produce contiguous byte-range styles covering `0..source.len()` for live Markdown editing.
pub(super) fn highlight_markdown_spans(source: &str, colored: bool) -> Vec<(Range<usize>, Style)> {
    if source.is_empty() {
        return Vec::new();
    }
    if !colored {
        return vec![(0..source.len(), Style::default())];
    }
    let palette = Palette::for_mode(true);
    let mut out: Vec<(Range<usize>, Style)> = Vec::new();
    let mut offset = 0usize;
    let mut in_fence = false;

    for raw_line in source.split_inclusive('\n') {
        let (line, has_nl) = match raw_line.strip_suffix('\n') {
            Some(stripped) => (stripped, true),
            None => (raw_line, false),
        };
        let trimmed = line.trim_start();
        let lead = line.len() - trimmed.len();

        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            push_span(&mut out, offset..offset + line.len(), palette.md_marker);
        } else if in_fence {
            push_span(&mut out, offset..offset + line.len(), palette.md_code);
        } else if trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if hashes <= 6 && trimmed[hashes..].starts_with(' ') {
                let marker_end = offset + lead + hashes + 1;
                push_span(&mut out, offset..marker_end, palette.md_marker);
                let style = if hashes == 1 {
                    palette.md_heading
                } else {
                    palette.md_sub_heading
                };
                push_span(&mut out, marker_end..offset + line.len(), style);
            } else {
                highlight_markdown_inline_spans(line, offset, palette, &mut out);
            }
        } else if trimmed.starts_with('>') {
            let marker_end = offset + lead + 1;
            push_span(&mut out, offset..marker_end, palette.md_marker);
            push_span(&mut out, marker_end..offset + line.len(), palette.md_quote);
        } else if is_unordered_bullet(trimmed) {
            let marker_end = offset + lead + 2;
            push_span(&mut out, offset..marker_end, palette.builtin);
            highlight_markdown_inline_spans(&line[lead + 2..], marker_end, palette, &mut out);
        } else if is_horizontal_rule(trimmed) {
            push_span(&mut out, offset..offset + line.len(), palette.md_rule);
        } else {
            highlight_markdown_inline_spans(line, offset, palette, &mut out);
        }

        if has_nl {
            let nl = offset + line.len();
            push_span(&mut out, nl..nl + 1, Style::default());
        }
        offset += raw_line.len();
    }

    out
}

fn highlight_markdown_inline_spans(
    line: &str,
    base: usize,
    palette: Palette,
    out: &mut Vec<(Range<usize>, Style)>,
) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'`' {
            let start = i;
            i += 1;
            while i < len && bytes[i] != b'`' {
                i += 1;
            }
            if i < len {
                i += 1;
            }
            push_span(out, base + start..base + i, palette.md_code);
            continue;
        }
        if i + 1 < len
            && bytes[i] == b'*'
            && bytes[i + 1] == b'*'
            && let Some(rel_end) = line[i + 2..].find("**")
        {
            let end = i + 2 + rel_end + 2;
            push_span(
                out,
                base + i..base + end,
                Style::new().add_modifier(Modifier::BOLD),
            );
            i = end;
            continue;
        }
        let ch = line[i..].chars().next().expect("valid utf8");
        let next = i + ch.len_utf8();
        push_span(out, base + i..base + next, Style::default());
        i = next;
    }
}

/// Render Markdown cell source into clean, readable Ratatui lines for terminal scrollback.
pub(super) fn render_markdown_lines(source: &str, colored: bool) -> Vec<Line<'static>> {
    let palette = Palette::for_mode(colored);
    let mut lines = Vec::new();
    let mut in_fence = false;
    let mut fence_lang = String::new();
    let mut fence_buf = String::new();

    for raw_line in source.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                in_fence = true;
                fence_lang = rest.trim().to_ascii_lowercase();
                fence_buf.clear();
            } else {
                flush_code_fence(&fence_buf, &fence_lang, colored, palette, &mut lines);
                fence_buf.clear();
                fence_lang.clear();
                in_fence = false;
            }
            continue;
        }
        if in_fence {
            if !fence_buf.is_empty() {
                fence_buf.push('\n');
            }
            fence_buf.push_str(raw_line);
            continue;
        }

        if trimmed.is_empty() {
            lines.push(Line::raw(""));
            continue;
        }

        if is_horizontal_rule(trimmed) {
            lines.push(Line::styled("────────────────────────", palette.md_rule));
            continue;
        }

        // Headings (# .. ######)
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            let content = trimmed[hashes + 1..].trim();
            let style = match hashes {
                1 => palette.md_heading,
                2 => palette.md_sub_heading,
                _ => Style::new().add_modifier(Modifier::BOLD),
            };
            lines.push(render_inline_markdown(content, style, palette));
            continue;
        }

        // Blockquotes
        if let Some(rest) = trimmed.strip_prefix('>') {
            let content = rest.strip_prefix(' ').unwrap_or(rest);
            let mut spans = vec![Span::styled("│ ", palette.md_marker)];
            spans.extend(render_inline_markdown(content, palette.md_quote, palette).spans);
            lines.push(Line::from(spans));
            continue;
        }

        // Unordered bullet list
        let indent = raw_line.len() - trimmed.len();
        if is_unordered_bullet(trimmed) {
            let prefix = " ".repeat((indent / 2) * 2 + 2);
            let content = &trimmed[2..];
            let mut spans = vec![Span::styled(format!("{prefix}• "), palette.builtin)];
            spans.extend(render_inline_markdown(content, Style::default(), palette).spans);
            lines.push(Line::from(spans));
            continue;
        }

        // Ordered list (e.g. "1. item")
        if let Some((num, rest)) = ordered_list_item(trimmed) {
            let prefix = " ".repeat((indent / 2) * 2 + 2);
            let mut spans = vec![Span::styled(format!("{prefix}{num}. "), palette.builtin)];
            spans.extend(render_inline_markdown(rest, Style::default(), palette).spans);
            lines.push(Line::from(spans));
            continue;
        }

        lines.push(render_inline_markdown(raw_line, Style::default(), palette));
    }

    if in_fence {
        flush_code_fence(&fence_buf, &fence_lang, colored, palette, &mut lines);
    }

    lines
}

fn flush_code_fence(
    code: &str,
    lang: &str,
    colored: bool,
    palette: Palette,
    lines: &mut Vec<Line<'static>>,
) {
    let is_python = matches!(lang, "" | "py" | "python" | "python3");
    let body = if is_python {
        highlight_python_lines(code, colored)
    } else {
        code.lines()
            .map(|l| Line::styled(visible_text(l), palette.md_code))
            .collect()
    };
    for line in body {
        let mut spans = vec![Span::styled("  │ ", palette.md_marker)];
        spans.extend(line.spans);
        lines.push(Line::from(spans));
    }
}

fn render_inline_markdown(text: &str, base: Style, palette: Palette) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain = String::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let flush_plain = |plain: &mut String, spans: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            spans.push(Span::styled(visible_text(plain), base));
            plain.clear();
        }
    };

    while i < len {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(rel) = text[i + 1..].find('`')
        {
            flush_plain(&mut plain, &mut spans);
            let inner = &text[i + 1..i + 1 + rel];
            spans.push(Span::styled(visible_text(inner), palette.md_code));
            i = i + 1 + rel + 1;
            continue;
        }
        // Bold: **...**
        if i + 1 < len
            && bytes[i] == b'*'
            && bytes[i + 1] == b'*'
            && let Some(rel) = text[i + 2..].find("**")
            && rel > 0
        {
            flush_plain(&mut plain, &mut spans);
            let inner = &text[i + 2..i + 2 + rel];
            spans.push(Span::styled(
                visible_text(inner),
                base.add_modifier(Modifier::BOLD),
            ));
            i = i + 2 + rel + 2;
            continue;
        }
        // Italic: *...*
        if bytes[i] == b'*'
            && (i + 1 >= len || bytes[i + 1] != b'*')
            && let Some(rel) = text[i + 1..].find('*')
            && rel > 0
        {
            flush_plain(&mut plain, &mut spans);
            let inner = &text[i + 1..i + 1 + rel];
            spans.push(Span::styled(
                visible_text(inner),
                base.add_modifier(Modifier::ITALIC),
            ));
            i = i + 1 + rel + 1;
            continue;
        }
        // Link: [label](url)
        if bytes[i] == b'['
            && let Some(close_bracket) = text[i + 1..].find("](")
        {
            let url_start = i + 1 + close_bracket + 2;
            if let Some(close_paren) = text[url_start..].find(')') {
                flush_plain(&mut plain, &mut spans);
                let label = &text[i + 1..i + 1 + close_bracket];
                let url = &text[url_start..url_start + close_paren];
                spans.push(Span::styled(
                    visible_text(label),
                    base.add_modifier(Modifier::UNDERLINED),
                ));
                if !url.is_empty() {
                    spans.push(Span::styled(
                        format!(" ({})", visible_text(url)),
                        palette.md_marker,
                    ));
                }
                i = url_start + close_paren + 1;
                continue;
            }
        }

        let ch = text[i..].chars().next().expect("valid utf8");
        plain.push(ch);
        i += ch.len_utf8();
    }

    flush_plain(&mut plain, &mut spans);
    Line::from(spans)
}

fn spans_to_lines(source: &str, ranges: &[(Range<usize>, Style)]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    for (range, style) in ranges {
        let piece = &source[range.clone()];
        let mut rest = piece;
        while let Some((before, after)) = rest.split_once('\n') {
            if !before.is_empty() {
                push_styled_text(&mut current, visible_text(before), *style);
            }
            lines.push(Line::from(std::mem::take(&mut current)));
            rest = after;
        }
        if !rest.is_empty() {
            push_styled_text(&mut current, visible_text(rest), *style);
        }
    }
    if !current.is_empty() || !source.ends_with('\n') {
        lines.push(Line::from(current));
    }
    lines
}

fn push_styled_text(spans: &mut Vec<Span<'static>>, text: String, style: Style) {
    if let Some(last) = spans.last_mut().filter(|s| s.style == style) {
        last.content.to_mut().push_str(&text);
    } else {
        spans.push(Span::styled(text, style));
    }
}

fn push_span(out: &mut Vec<(Range<usize>, Style)>, range: Range<usize>, style: Style) {
    if range.is_empty() {
        return;
    }
    if let Some((last_range, last_style)) = out.last_mut()
        && *last_style == style
        && last_range.end == range.start
    {
        last_range.end = range.end;
        return;
    }
    out.push((range, style));
}

fn string_start(bytes: &[u8], i: usize) -> Option<(usize, u8)> {
    let len = bytes.len();
    if bytes[i] == b'\'' || bytes[i] == b'"' {
        return Some((0, bytes[i]));
    }
    let is_prefix_char = |b: u8| matches!(b, b'r' | b'R' | b'f' | b'F' | b'b' | b'B' | b'u' | b'U');
    if i + 1 < len && is_prefix_char(bytes[i]) && matches!(bytes[i + 1], b'\'' | b'"') {
        return Some((1, bytes[i + 1]));
    }
    if i + 2 < len
        && is_prefix_char(bytes[i])
        && is_prefix_char(bytes[i + 1])
        && matches!(bytes[i + 2], b'\'' | b'"')
    {
        return Some((2, bytes[i + 2]));
    }
    None
}

fn scan_number(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    if bytes[i] == b'0'
        && i + 1 < len
        && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
    {
        i += 2;
        while i < len && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if i < len && bytes[i] == b'.' && (i + 1 >= len || bytes[i + 1] != b'.') {
        i += 1;
        while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if i < len && matches!(bytes[i], b'e' | b'E') {
        let save = i;
        i += 1;
        if i < len && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        if i < len && bytes[i].is_ascii_digit() {
            while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
        } else {
            i = save;
        }
    }
    if i < len && matches!(bytes[i], b'j' | b'J') {
        i += 1;
    }
    i
}

fn is_ident_start(source: &str, i: usize) -> bool {
    source[i..]
        .chars()
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
}

fn is_unordered_bullet(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1] == b' '
}

fn ordered_list_item(trimmed: &str) -> Option<(&str, &str)> {
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = trimmed[digits..].strip_prefix(". ")?;
    Some((&trimmed[..digits], rest))
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let mut kind = None;
    let mut count = 0usize;
    for b in trimmed.bytes() {
        if b == b' ' {
            continue;
        }
        if matches!(b, b'-' | b'*' | b'_') {
            if kind.is_some_and(|k| k != b) {
                return false;
            }
            kind = Some(b);
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_and_builtin_tables_are_sorted() {
        assert!(PYTHON_KEYWORDS.is_sorted());
        assert!(PYTHON_CONSTANTS.is_sorted());
        assert!(PYTHON_BUILTINS.is_sorted());
    }

    #[test]
    fn python_highlighter_covers_full_source_and_tokens() {
        let src = "@dec\ndef greet(x: int = 42):\n    \"\"\"doc\n    line\"\"\"\n    return f'hi {x}' # note\n";
        let spans = highlight_python_spans(src, true);
        let mut cursor = 0;
        for (range, _) in &spans {
            assert_eq!(range.start, cursor);
            assert!(src.is_char_boundary(range.start));
            assert!(src.is_char_boundary(range.end));
            cursor = range.end;
        }
        assert_eq!(cursor, src.len());

        let find_style = |needle: &str| {
            let pos = src.find(needle).unwrap();
            spans
                .iter()
                .find(|(r, _)| r.contains(&pos))
                .map(|(_, s)| *s)
                .unwrap()
        };
        assert_eq!(find_style("@dec").fg, Some(Color::Yellow));
        assert_eq!(find_style("def").fg, Some(Color::Magenta));
        assert_eq!(find_style("greet").fg, Some(Color::Blue));
        assert_eq!(find_style("int").fg, Some(Color::Cyan));
        assert_eq!(find_style("42").fg, Some(Color::Yellow));
        assert_eq!(find_style("doc").fg, Some(Color::Green));
        assert_eq!(find_style("line").fg, Some(Color::Green));
        assert_eq!(find_style("# note").fg, Some(Color::DarkGray));
    }

    #[test]
    fn python_highlighter_respects_no_color() {
        let src = "def f():\n    return 1\n";
        let spans = highlight_python_spans(src, false);
        assert_eq!(spans, vec![(0..src.len(), Style::default())]);
    }

    #[test]
    fn python_highlighter_handles_unicode_identifiers_and_comments() {
        let src = "print('ready 🙂')\n# сохранено";
        let lines = highlight_python_lines(src, true);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].to_string(), "print('ready 🙂')");
        assert_eq!(lines[1].to_string(), "# сохранено");
    }

    #[test]
    fn markdown_renderer_formats_headings_bullets_quotes_and_inline_code() {
        let md = "# Title\n- item with `code` and **bold**\n> quoted note\n```python\nx = 1\n```";
        let lines = render_markdown_lines(md, true);
        assert_eq!(lines[0].to_string(), "Title");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(lines[1].to_string(), "  • item with code and bold");
        assert_eq!(lines[2].to_string(), "│ quoted note");
        assert_eq!(lines[3].to_string(), "  │ x = 1");
    }
}
