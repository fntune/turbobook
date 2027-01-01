use std::{ops::Range, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_kit::{
    FontStyle, FontWeight, HighlightStyle, Hsla, RenderImage, SharedString, UnderlineStyle, px, rgb,
};
use image::{Frame, ImageFormat};
use serde::Deserialize;
use turbobook::protocol::Output;

const TABLE_MIME: &str = "application/vnd.turbobook.table+json";
const WIDGET_MIME: &str = "application/vnd.turbobook.widget+json";
const PNG_MIME: &str = "image/png";
const SVG_MIME: &str = "image/svg+xml";
const MARKDOWN_MIME: &str = "text/markdown";
const LATEX_MIME: &str = "text/latex";
const JSON_MIME: &str = "application/json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamChannel {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SortOrder {
    Ascending,
    Descending,
}

pub(crate) enum PresentedOutput {
    Stream(StreamChannel, SharedString),
    Text(SharedString),
    Error {
        summary: SharedString,
        traceback: SharedString,
    },
    Table(Arc<Preview>),
    Chart(Arc<crate::chart::Chart>, Option<Png>),
    Plot(Plot),
    Svg {
        source: SharedString,
        image: Option<Arc<gpui_kit::Image>>,
    },
    Markdown(SharedString),
    Latex(SharedString),
    Json(Arc<serde_json::Value>),
    Widget(Arc<crate::widgets::WidgetSpec>),
}

#[derive(Clone)]
pub(crate) struct Plot {
    pub image: Arc<RenderImage>,
    pub png_bytes: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub(crate) struct Png {
    bytes: Arc<Vec<u8>>,
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
struct RawPreview {
    total_rows: usize,
    total_columns: usize,
    columns: Vec<PreviewColumn>,
    rows: Vec<Vec<serde_json::Value>>,
    truncated_values: usize,
    #[serde(default)]
    row_count_exact: Option<bool>,
    #[serde(default)]
    has_more: bool,
}

pub(crate) struct Preview {
    pub total_rows: usize,
    pub total_columns: usize,
    pub columns: Vec<PreviewColumn>,
    pub rows: Vec<Vec<SharedString>>,
    pub truncated_values: usize,
    pub row_count_exact: bool,
}

#[derive(Deserialize)]
pub(crate) struct PreviewColumn {
    pub name: String,
    pub dtype: String,
    #[serde(skip)]
    keys: ColumnKeys,
}

#[derive(Default)]
enum ColumnKeys {
    #[default]
    Empty,
    Integers(Vec<Option<i128>>),
    Numbers(Vec<Option<(f64, SharedString)>>),
    Text(Vec<Option<SharedString>>),
}

pub(crate) fn compact_number(v: f64) -> String {
    if v != 0. && !(0.000001..1e6).contains(&v.abs()) {
        format!("{v:.4e}")
    } else {
        format!("{v:.6}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

impl PreviewColumn {
    pub fn display(&self, row: usize, raw: &SharedString) -> SharedString {
        if let ColumnKeys::Numbers(keys) = &self.keys
            && let Some((_, text)) = &keys[row]
        {
            return text.clone();
        }
        raw.clone()
    }

    pub fn numeric(&self) -> bool {
        matches!(self.keys, ColumnKeys::Numbers(_) | ColumnKeys::Integers(_))
    }

    // Classify once across all rows. A pairwise numeric fallback is not transitive
    // for mixed data, and converting integer IDs through f64 loses low bits.
    fn index(&mut self, column: usize, rows: &[Vec<serde_json::Value>]) {
        let dtype = self.dtype.to_ascii_lowercase();
        let numeric_type = [
            "int", "uint", "float", "double", "decimal", "bigint", "numeric",
        ]
        .iter()
        .any(|prefix| dtype.starts_with(prefix));
        let values = rows.iter().map(|row| &row[column]);
        let present = values.clone().filter(|v| !v.is_null());
        if present.clone().next().is_none() {
            return;
        }
        if numeric_type || present.clone().all(serde_json::Value::is_number) {
            let as_integer = |v: &serde_json::Value| {
                if v.is_null() {
                    Some(None)
                } else {
                    v.as_i64()
                        .map(i128::from)
                        .or_else(|| v.as_u64().map(i128::from))
                        .or_else(|| v.as_str()?.parse().ok())
                        .map(Some)
                }
            };
            if let Some(keys) = values.clone().map(as_integer).collect::<Option<Vec<_>>>() {
                self.keys = ColumnKeys::Integers(keys);
                return;
            }
            let as_float = |v: &serde_json::Value| {
                if v.is_null() {
                    Some(None)
                } else {
                    v.as_f64()
                        .or_else(|| v.as_str()?.parse().ok())
                        .filter(|n| n.is_finite())
                        .map(Some)
                }
            };
            if let Some(keys) = values.map(as_float).collect::<Option<Vec<_>>>() {
                self.keys = ColumnKeys::Numbers(
                    keys.into_iter()
                        .map(|key| key.map(|n| (n, compact_number(n).into())))
                        .collect(),
                );
                return;
            }
        }
        self.keys = ColumnKeys::Text(
            rows.iter()
                .map(|row| match &row[column] {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.to_ascii_lowercase().into()),
                    other => Some(other.to_string().to_ascii_lowercase().into()),
                })
                .collect(),
        );
    }

    fn sort(&self, indices: &mut [usize], order: SortOrder) {
        fn by_key<T>(
            indices: &mut [usize],
            order: SortOrder,
            keys: &[Option<T>],
            compare: impl Fn(&T, &T) -> std::cmp::Ordering,
        ) {
            use std::cmp::Ordering;
            indices.sort_by(|&a, &b| match (&keys[a], &keys[b]) {
                (Some(a), Some(b)) => match order {
                    SortOrder::Ascending => compare(a, b),
                    SortOrder::Descending => compare(b, a),
                },
                (None, None) => Ordering::Equal,
                (None, _) => Ordering::Greater,
                (_, None) => Ordering::Less,
            });
        }
        match &self.keys {
            ColumnKeys::Empty => {}
            ColumnKeys::Integers(keys) => by_key(indices, order, keys, Ord::cmp),
            ColumnKeys::Numbers(keys) => by_key(indices, order, keys, |a, b| a.0.total_cmp(&b.0)),
            ColumnKeys::Text(keys) => by_key(indices, order, keys, Ord::cmp),
        }
    }
}

impl PresentedOutput {
    pub(crate) fn prepare_saved(mut output: Output) -> Self {
        let widget_fallback = output
            .data
            .remove(WIDGET_MIME)
            .and_then(|json| crate::widgets::WidgetSpec::parse(&json))
            .map(|spec| spec.plain_summary());
        if output.text.as_deref().is_none_or(str::is_empty)
            && output
                .data
                .get("text/plain")
                .is_none_or(|t| t.trim().is_empty())
            && let Some(summary) = widget_fallback
        {
            output.text = Some(summary);
        }
        Self::prepare(output)
    }

    pub fn prepare(mut output: Output) -> Self {
        if let Some(widget_json) = output.data.remove(WIDGET_MIME)
            && let Some(spec) = crate::widgets::WidgetSpec::parse(&widget_json)
        {
            return Self::Widget(Arc::new(spec));
        }
        if let Some(json) = output.data.remove(TABLE_MIME)
            && let Some(preview) = Preview::parse(&json)
        {
            return Self::Table(Arc::new(preview));
        }
        let png_raw = output.data.remove(PNG_MIME);
        let parsed_png = png_raw.as_deref().map(Png::parse_checked);
        if let Some(chart_raw) = output.data.remove(crate::chart::MIME) {
            if let Some(chart) = crate::chart::Chart::parse(&chart_raw) {
                let original = parsed_png.and_then(Result::ok);
                return Self::Chart(Arc::new(chart), original);
            }
            if parsed_png.is_none()
                && !output.data.contains_key(SVG_MIME)
                && output.text.as_deref().is_none_or(str::is_empty)
                && output
                    .data
                    .get("text/plain")
                    .is_none_or(|t| t.trim().is_empty())
            {
                return Self::Text(
                    "[Chart omitted: chart data could not be rendered and no fallback image was provided.]"
                        .into(),
                );
            }
        }
        if let Some(png_result) = parsed_png {
            match png_result {
                Ok(original) => {
                    if let Some(plot) = original.decode() {
                        return Self::Plot(plot);
                    }
                    if !output.data.contains_key(SVG_MIME) {
                        return Self::Text(
                            "[Image omitted: PNG image could not be decoded.]".into(),
                        );
                    }
                }
                Err(PngReject::TooLargeBytes) => {
                    if !output.data.contains_key(SVG_MIME) {
                        return Self::Text(
                            "[Image omitted: PNG exceeds the 2 MiB display size limit.]".into(),
                        );
                    }
                }
                Err(PngReject::TooLargePixels { width, height }) => {
                    if !output.data.contains_key(SVG_MIME) {
                        return Self::Text(
                            format!(
                                "[Image omitted: PNG dimensions ({width}×{height}) exceed the 2560×2560 px display limit.]"
                            )
                            .into(),
                        );
                    }
                }
                Err(PngReject::Invalid) => {
                    if !output.data.contains_key(SVG_MIME)
                        && output.text.as_deref().is_none_or(str::is_empty)
                        && output
                            .data
                            .get("text/plain")
                            .is_none_or(|t| t.trim().is_empty())
                    {
                        return Self::Text(
                            "[Image omitted: PNG data was invalid or unreadable.]".into(),
                        );
                    }
                }
            }
        }
        if let Some(svg) = output.data.remove(SVG_MIME)
            && !svg.trim().is_empty()
        {
            let image = svg.contains("<svg").then(|| {
                Arc::new(gpui_kit::Image::from_bytes(
                    gpui_kit::ImageFormat::Svg,
                    svg.as_bytes().to_vec(),
                ))
            });
            return Self::Svg {
                source: svg.into(),
                image,
            };
        }
        if let Some(json_str) = output.data.remove(JSON_MIME)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&json_str)
        {
            return Self::Json(Arc::new(value));
        }
        if let Some(latex) = output.data.remove(LATEX_MIME)
            && !latex.trim().is_empty()
        {
            return Self::Latex(latex.into());
        }
        if let Some(markdown) = output.data.remove(MARKDOWN_MIME)
            && !markdown.trim().is_empty()
        {
            return Self::Markdown(markdown.into());
        }
        if output.kind == "error" || !output.traceback.is_empty() || output.ename.is_some() {
            let traceback = if !output.traceback.is_empty() {
                output.traceback.concat()
            } else {
                output.text.clone().unwrap_or_default()
            };
            let summary = match (output.ename, output.evalue) {
                (Some(name), Some(value)) if !value.is_empty() => format!("{name}: {value}"),
                (Some(name), _) => name,
                (None, _) => {
                    let stripped = strip_ansi(&traceback);
                    stripped
                        .lines()
                        .rev()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or("Error")
                        .trim()
                        .to_owned()
                }
            };
            return Self::Error {
                summary: summary.into(),
                traceback: traceback.into(),
            };
        }
        let text = output
            .text
            .or_else(|| output.data.remove("text/plain"))
            .unwrap_or_default();
        let channel = match (output.kind.as_str(), output.name.as_deref()) {
            ("stdout", _) | ("stream", Some("stdout")) => Some(StreamChannel::Stdout),
            ("stderr", _) | ("stream", Some("stderr")) => Some(StreamChannel::Stderr),
            _ => None,
        };
        match channel {
            Some(channel) => Self::Stream(channel, text.into()),
            None => Self::Text(text.into()),
        }
    }

    pub(crate) fn widget_id(&self) -> Option<&str> {
        match self {
            Self::Widget(spec) => spec.widget_id(),
            _ => None,
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        match self {
            Self::Stream(_, text) | Self::Text(text) | Self::Markdown(text) | Self::Latex(text) => {
                text.len()
            }
            Self::Error { summary, traceback } => summary.len() + traceback.len(),
            Self::Table(preview) => {
                preview
                    .columns
                    .iter()
                    .map(|c| c.name.len() + c.dtype.len())
                    .sum::<usize>()
                    + preview
                        .rows
                        .iter()
                        .map(|r| r.iter().map(|s| s.len()).sum::<usize>())
                        .sum::<usize>()
            }
            Self::Chart(chart, original) => {
                chart.estimated_bytes() + original.as_ref().map_or(0, Png::byte_len)
            }
            Self::Plot(plot) => {
                let rgba = (plot.width as usize)
                    .saturating_mul(plot.height as usize)
                    .saturating_mul(4);
                plot.png_bytes.len().saturating_add(rgba)
            }
            Self::Svg { source, .. } => source.len().saturating_mul(2),
            Self::Json(value) => value.to_string().len(),
            Self::Widget(spec) => spec.plain_summary().len() + 128,
        }
    }

    pub(crate) fn has_copyable_text(&self) -> bool {
        match self {
            Self::Table(_) | Self::Json(_) => true,
            _ => self.copyable_text().is_some_and(|text| !text.is_empty()),
        }
    }

    pub fn copyable_text(&self) -> Option<String> {
        match self {
            Self::Stream(_, text)
            | Self::Text(text)
            | Self::Svg { source: text, .. }
            | Self::Markdown(text)
            | Self::Latex(text) => Some(strip_ansi(text)),
            Self::Error { summary, traceback } => {
                if traceback.trim().is_empty() {
                    Some(summary.to_string())
                } else {
                    Some(strip_ansi(traceback))
                }
            }
            Self::Table(preview) => Some(preview.to_csv()),
            Self::Json(value) => serde_json::to_string_pretty(value.as_ref()).ok(),
            Self::Widget(spec) => Some(spec.plain_summary()),
            Self::Chart(..) | Self::Plot(_) => None,
        }
    }
}

pub(crate) fn strip_ansi(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_owned();
    }
    let (plain, _) = parse_ansi(text, Hsla::default(), false);
    plain.into()
}

#[derive(Clone, Copy, Default, PartialEq)]
struct AnsiState {
    fg: Option<Hsla>,
    bg: Option<Hsla>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
}

impl AnsiState {
    fn is_plain(self) -> bool {
        self.fg.is_none()
            && self.bg.is_none()
            && !self.bold
            && !self.dim
            && !self.italic
            && !self.underline
    }

    fn style(self, base: Hsla) -> HighlightStyle {
        let mut color = self.fg;
        if self.dim {
            color = Some(color.unwrap_or(base).opacity(0.65));
        }
        HighlightStyle {
            color,
            background_color: self.bg,
            font_weight: self.bold.then_some(FontWeight::BOLD),
            font_style: self.italic.then_some(FontStyle::Italic),
            underline: self.underline.then(|| UnderlineStyle {
                thickness: px(1.),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

pub(crate) fn parse_ansi(
    text: &str,
    base: Hsla,
    dark: bool,
) -> (SharedString, Vec<(Range<usize>, HighlightStyle)>) {
    if !text.contains('\x1b') {
        return (SharedString::from(text.to_owned()), Vec::new());
    }
    let bytes = text.as_bytes();
    let mut plain = String::with_capacity(text.len());
    let mut highlights = Vec::new();
    let mut state = AnsiState::default();
    let mut index = 0;

    while index < bytes.len() {
        let Some(offset) = text[index..].find('\x1b') else {
            let chunk = &text[index..];
            let start = plain.len();
            plain.push_str(chunk);
            if !state.is_plain() && start < plain.len() {
                highlights.push((start..plain.len(), state.style(base)));
            }
            break;
        };
        if offset > 0 {
            let chunk = &text[index..index + offset];
            let start = plain.len();
            plain.push_str(chunk);
            if !state.is_plain() && start < plain.len() {
                highlights.push((start..plain.len(), state.style(base)));
            }
        }
        let esc = index + offset;
        if bytes.get(esc + 1) == Some(&b'[') {
            let mut end = esc + 2;
            while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                end += 1;
            }
            if end < bytes.len() {
                if bytes[end] == b'm' {
                    apply_sgr(&text[esc + 2..end], &mut state, dark);
                }
                index = end + 1;
            } else {
                index = bytes.len();
            }
        } else {
            // Skip stray ESC and optional single-byte sequence introducer.
            index = (esc + 2).min(bytes.len());
            while index < bytes.len() && !text.is_char_boundary(index) {
                index += 1;
            }
        }
    }

    (SharedString::from(plain), highlights)
}

/// Produce highlighted traceback text, honoring ANSI escape codes when present
/// and applying readable Python traceback syntax accents otherwise.
pub(crate) fn highlight_traceback(
    text: &str,
    foreground: Hsla,
    muted: Hsla,
    accent: Hsla,
    danger: Hsla,
    dark: bool,
) -> (SharedString, Vec<(Range<usize>, HighlightStyle)>) {
    if text.contains('\x1b') {
        return parse_ansi(text, foreground, dark);
    }
    let mut highlights = Vec::new();
    let mut offset = 0;
    let total_lines = text.lines().count();
    let last_non_empty = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, _)| index)
        .last();

    for (line_index, raw_line) in text.split_inclusive('\n').enumerate() {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let end = offset + line.len();
        let trimmed = line.trim();
        if trimmed.starts_with("Traceback (most recent call last):") {
            highlights.push((
                offset..end,
                HighlightStyle {
                    color: Some(muted),
                    ..Default::default()
                },
            ));
        } else if trimmed.starts_with("File \"") {
            highlights.push((
                offset..end,
                HighlightStyle {
                    color: Some(accent),
                    ..Default::default()
                },
            ));
        } else if (!trimmed.is_empty()
            && trimmed
                .chars()
                .all(|ch| ch == '^' || ch == '~' || ch == ' ')
            && (trimmed.contains('^') || trimmed.contains('~')))
            || (Some(line_index) == last_non_empty && total_lines > 0 && !trimmed.is_empty())
        {
            highlights.push((
                offset..end,
                HighlightStyle {
                    color: Some(danger),
                    font_weight: Some(FontWeight::BOLD),
                    ..Default::default()
                },
            ));
        }
        offset += raw_line.len();
    }

    (SharedString::from(text.to_owned()), highlights)
}

fn apply_sgr(params: &str, state: &mut AnsiState, dark: bool) {
    if params.is_empty() {
        *state = AnsiState::default();
        return;
    }
    let codes: Vec<u16> = params
        .split(';')
        .map(|part| part.parse::<u16>().unwrap_or(0))
        .collect();
    let mut i = 0;
    while i < codes.len() {
        match codes[i] {
            0 => *state = AnsiState::default(),
            1 => state.bold = true,
            2 => state.dim = true,
            3 => state.italic = true,
            4 => state.underline = true,
            22 => {
                state.bold = false;
                state.dim = false;
            }
            23 => state.italic = false,
            24 => state.underline = false,
            30..=37 => state.fg = Some(ansi_basic_color((codes[i] - 30) as u8, false, dark)),
            39 => state.fg = None,
            40..=47 => {
                state.bg = Some(ansi_basic_color((codes[i] - 40) as u8, false, dark).opacity(0.24))
            }
            49 => state.bg = None,
            90..=97 => state.fg = Some(ansi_basic_color((codes[i] - 90) as u8, true, dark)),
            100..=107 => {
                state.bg = Some(ansi_basic_color((codes[i] - 100) as u8, true, dark).opacity(0.24))
            }
            38 | 48 => {
                let foreground = codes[i] == 38;
                let parsed = match codes.get(i + 1).copied() {
                    Some(5) => {
                        let color = codes.get(i + 2).map(|&n| ansi_256_color(n as u8, dark));
                        i += 2;
                        color
                    }
                    Some(2) => {
                        let color = match (codes.get(i + 2), codes.get(i + 3), codes.get(i + 4)) {
                            (Some(&r), Some(&g), Some(&b)) => {
                                Some(rgb_u8(r as u8, g as u8, b as u8))
                            }
                            _ => None,
                        };
                        i += 4;
                        color
                    }
                    _ => None,
                };
                if let Some(color) = parsed {
                    if foreground {
                        state.fg = Some(color);
                    } else {
                        state.bg = Some(color.opacity(0.24));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

fn rgb_u8(r: u8, g: u8, b: u8) -> Hsla {
    Hsla::from(rgb(((r as u32) << 16) | ((g as u32) << 8) | (b as u32)))
}

fn ansi_basic_color(index: u8, bright: bool, dark: bool) -> Hsla {
    let hex = match (dark, bright, index) {
        // Dark mode palette: readable high-contrast ANSI colors
        (true, false, 0) => 0x5c5c66,
        (true, false, 1) => 0xff7b72,
        (true, false, 2) => 0x7ee787,
        (true, false, 3) => 0xf2cc60,
        (true, false, 4) => 0x79c0ff,
        (true, false, 5) => 0xd2a8ff,
        (true, false, 6) => 0x76e3ea,
        (true, false, 7) => 0xd4d4d8,
        (true, true, 0) => 0x8e8e98,
        (true, true, 1) => 0xffa198,
        (true, true, 2) => 0x9ef5a7,
        (true, true, 3) => 0xfae17d,
        (true, true, 4) => 0xa5d6ff,
        (true, true, 5) => 0xe2c5ff,
        (true, true, 6) => 0xa0f0f5,
        (true, true, 7) => 0xf4f4f5,
        // Light mode palette: crisp readable ANSI colors
        (false, false, 0) => 0x24292f,
        (false, false, 1) => 0xb42318,
        (false, false, 2) => 0x116329,
        (false, false, 3) => 0x9a6700,
        (false, false, 4) => 0x0969da,
        (false, false, 5) => 0x8250df,
        (false, false, 6) => 0x1b7c83,
        (false, false, 7) => 0x57606a,
        (false, true, 0) => 0x57606a,
        (false, true, 1) => 0xd92d20,
        (false, true, 2) => 0x1a7f37,
        (false, true, 3) => 0xbf8700,
        (false, true, 4) => 0x218bff,
        (false, true, 5) => 0xa475f9,
        (false, true, 6) => 0x3192aa,
        (false, true, 7) => 0x6e7781,
        _ => 0x888888,
    };
    Hsla::from(rgb(hex))
}

fn ansi_256_color(code: u8, dark: bool) -> Hsla {
    match code {
        0..=7 => ansi_basic_color(code, false, dark),
        8..=15 => ansi_basic_color(code - 8, true, dark),
        16..=231 => {
            let n = code - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let channel = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            rgb_u8(channel(r), channel(g), channel(b))
        }
        232..=255 => {
            let level = 8 + (code - 232) * 10;
            rgb_u8(level, level, level)
        }
    }
}

impl Preview {
    pub(crate) fn parse(data: &str) -> Option<Self> {
        let mut raw = serde_json::from_str::<RawPreview>(data).ok()?;
        if raw.rows.iter().any(|row| row.len() != raw.columns.len()) {
            return None;
        }
        for (i, column) in raw.columns.iter_mut().enumerate() {
            column.index(i, &raw.rows);
        }
        let row_count_exact = match raw.row_count_exact {
            Some(exact) => exact,
            None => !raw.has_more,
        };
        Some(Self {
            total_rows: raw.total_rows,
            total_columns: raw.total_columns,
            columns: raw.columns,
            rows: raw
                .rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|value| match value {
                            serde_json::Value::String(text) => text.into(),
                            other => other.to_string().into(),
                        })
                        .collect()
                })
                .collect(),
            truncated_values: raw.truncated_values,
            row_count_exact,
        })
    }

    pub fn caption(&self) -> String {
        let rows = self.rows.len();
        let columns = self.columns.len();
        let row_count = if !self.row_count_exact {
            format!("{rows} rows shown, more available")
        } else if rows == self.total_rows {
            format!("{rows} rows")
        } else {
            format!("{rows} of {} rows shown", self.total_rows)
        };
        let column_count = if columns == self.total_columns {
            format!("{columns} columns")
        } else {
            format!("{columns} of {} columns shown", self.total_columns)
        };
        let caption = format!("{row_count} · {column_count}");
        if self.truncated_values == 0 {
            caption
        } else {
            format!("{caption} · {} values shortened", self.truncated_values)
        }
    }

    pub fn to_csv(&self) -> String {
        self.csv_rows(0..self.rows.len())
    }

    pub(crate) fn csv_rows(&self, indices: impl IntoIterator<Item = usize>) -> String {
        let mut out = String::new();
        self.write_csv(indices, &mut out)
            .expect("writing to a String cannot fail");
        out
    }

    pub(crate) fn write_csv(
        &self,
        indices: impl IntoIterator<Item = usize>,
        out: &mut impl std::fmt::Write,
    ) -> std::fmt::Result {
        for (i, col) in self.columns.iter().enumerate() {
            if i > 0 {
                out.write_char(',')?;
            }
            push_csv_field(out, &col.name)?;
        }
        out.write_char('\n')?;
        for index in indices {
            for (i, cell) in self.rows[index].iter().enumerate() {
                if i > 0 {
                    out.write_char(',')?;
                }
                push_csv_field(out, cell.as_ref())?;
            }
            out.write_char('\n')?;
        }
        Ok(())
    }

    pub fn filtered_sorted_rows(
        &self,
        filter: &str,
        sort: Option<(usize, SortOrder)>,
    ) -> Vec<usize> {
        let needle = filter.trim().to_ascii_lowercase();
        let mut indices: Vec<usize> = (0..self.rows.len())
            .filter(|&row_ix| {
                if needle.is_empty() {
                    return true;
                }
                self.columns.iter().enumerate().any(|(col_ix, col)| {
                    let raw = &self.rows[row_ix][col_ix];
                    match &col.keys {
                        ColumnKeys::Text(keys) => {
                            keys[row_ix].as_ref().unwrap_or(raw).contains(&needle)
                        }
                        ColumnKeys::Numbers(keys) => {
                            raw.contains(&needle)
                                || keys[row_ix]
                                    .as_ref()
                                    .is_some_and(|(_, shown)| shown.contains(&needle))
                        }
                        _ => raw.contains(&needle),
                    }
                })
            })
            .collect();
        if let Some((col_ix, order)) = sort {
            self.columns[col_ix].sort(&mut indices, order);
        }
        indices
    }
}

fn push_csv_field(out: &mut impl std::fmt::Write, field: &str) -> std::fmt::Result {
    if field.contains([',', '"', '\n', '\r']) {
        out.write_char('"')?;
        for ch in field.chars() {
            if ch == '"' {
                out.write_char('"')?;
            }
            out.write_char(ch)?;
        }
        out.write_char('"')
    } else {
        out.write_str(field)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PngReject {
    TooLargeBytes,
    TooLargePixels { width: u32, height: u32 },
    Invalid,
}

impl Png {
    pub(crate) fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    fn parse_checked(encoded: &str) -> Result<Self, PngReject> {
        const MAX_IMAGE_PIXELS: u64 = 2560 * 2560;
        if encoded.len() > 2_796_204 {
            return Err(PngReject::TooLargeBytes);
        }
        let bytes = STANDARD.decode(encoded).map_err(|_| PngReject::Invalid)?;
        let header = bytes.get(..24).ok_or(PngReject::Invalid)?;
        if !header.starts_with(b"\x89PNG\r\n\x1a\n") || &header[12..16] != b"IHDR" {
            return Err(PngReject::Invalid);
        }
        let width = u32::from_be_bytes(header[16..20].try_into().map_err(|_| PngReject::Invalid)?);
        let height = u32::from_be_bytes(header[20..24].try_into().map_err(|_| PngReject::Invalid)?);
        if width == 0 || height == 0 {
            return Err(PngReject::Invalid);
        }
        if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
            return Err(PngReject::TooLargePixels { width, height });
        }
        Ok(Self {
            bytes: Arc::new(bytes),
            width,
            height,
        })
    }

    pub fn decode(self) -> Option<Plot> {
        let mut pixels = image::load_from_memory_with_format(&self.bytes, ImageFormat::Png)
            .ok()?
            .into_rgba8();
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        Some(Plot {
            image: Arc::new(RenderImage::new([Frame::new(pixels)])),
            png_bytes: self.bytes,
            width: self.width,
            height: self.height,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_preview_preserves_captured_counts_and_types() {
        let raw = r#"{"total_rows":104,"total_columns":2,"columns":[{"name":"id","dtype":"Int64"}],"rows":[[42]],"omitted_rows":103,"omitted_columns":1,"truncated_values":0}"#;
        let output = Output {
            data: [(TABLE_MIME.into(), raw.into())].into(),
            ..Output::default()
        };
        let PresentedOutput::Table(preview) = PresentedOutput::prepare(output) else {
            panic!("expected table")
        };
        assert_eq!(preview.columns[0].dtype, "Int64");
        assert_eq!(preview.rows[0][0].as_ref(), "42");
        assert_eq!(
            preview.caption(),
            "1 of 104 rows shown · 1 of 2 columns shown"
        );
    }

    #[test]
    fn error_output_extracts_summary_and_traceback() {
        let output = Output {
            kind: "error".into(),
            ename: Some("ZeroDivisionError".into()),
            evalue: Some("division by zero".into()),
            traceback: vec![
                "Traceback (most recent call last):\n".into(),
                "  File \"<cell>\", line 1, in <module>\n".into(),
                "ZeroDivisionError: division by zero\n".into(),
            ],
            ..Output::default()
        };
        let PresentedOutput::Error { summary, traceback } = PresentedOutput::prepare(output) else {
            panic!("expected error output")
        };
        assert_eq!(summary.as_ref(), "ZeroDivisionError: division by zero");
        assert!(traceback.contains("File \"<cell>\""));
    }

    #[test]
    fn ansi_parser_strips_escapes_and_records_highlights() {
        let base = Hsla::from(rgb(0xffffff));
        let (plain, spans) = parse_ansi(
            "plain \x1b[1;31mbold red\x1b[0m and \x1b[38;2;10;20;30mrgb\x1b[m",
            base,
            true,
        );
        assert_eq!(plain.as_ref(), "plain bold red and rgb");
        assert_eq!(spans.len(), 2);
        assert_eq!(&plain[spans[0].0.clone()], "bold red");
        assert_eq!(spans[0].1.font_weight, Some(FontWeight::BOLD));
        assert!(spans[0].1.color.is_some());
        assert_eq!(&plain[spans[1].0.clone()], "rgb");
        assert!(spans[1].1.color.is_some());
    }

    #[test]
    fn plain_traceback_highlights_file_and_exception_lines() {
        let fg = Hsla::from(rgb(0xe7e7e6));
        let muted = Hsla::from(rgb(0xb0b0b5));
        let accent = Hsla::from(rgb(0x9dbffc));
        let danger = Hsla::from(rgb(0xffa3a3));
        let tb = "Traceback (most recent call last):\n  File \"<cell>\", line 2, in <module>\n    1 / 0\n    ~~^~~\nZeroDivisionError: division by zero\n";
        let (plain, spans) = highlight_traceback(tb, fg, muted, accent, danger, true);
        assert_eq!(plain.as_ref(), tb);
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[0].1.color, Some(muted));
        assert_eq!(spans[1].1.color, Some(accent));
        assert_eq!(spans[2].1.color, Some(danger));
        assert_eq!(spans[3].1.color, Some(danger));
        assert_eq!(spans[3].1.font_weight, Some(FontWeight::BOLD));
    }

    #[test]
    fn prepares_rich_mime_outputs_svg_markdown_latex_json_and_widget() {
        let svg_out = Output {
            data: [(
                SVG_MIME.into(),
                "<svg width=\"10\" height=\"10\"></svg>".into(),
            )]
            .into(),
            ..Output::default()
        };
        assert!(
            matches!(PresentedOutput::prepare(svg_out), PresentedOutput::Svg { source, image } if source.contains("<svg") && image.is_some())
        );

        let md_out = Output {
            data: [(MARKDOWN_MIME.into(), "# Title\n**bold**".into())].into(),
            ..Output::default()
        };
        assert!(
            matches!(PresentedOutput::prepare(md_out), PresentedOutput::Markdown(m) if m.contains("**bold**"))
        );

        let latex_out = Output {
            data: [(LATEX_MIME.into(), r"$$E = mc^2$$".into())].into(),
            ..Output::default()
        };
        assert!(
            matches!(PresentedOutput::prepare(latex_out), PresentedOutput::Latex(l) if l.contains("mc^2"))
        );

        let json_out = Output {
            data: [(JSON_MIME.into(), r#"{"answer":42,"tags":["a","b"]}"#.into())].into(),
            ..Output::default()
        };
        let PresentedOutput::Json(val) = PresentedOutput::prepare(json_out) else {
            panic!("expected JSON output")
        };
        assert_eq!(val["answer"], 42);
        assert_eq!(val["tags"][1], "b");

        let widget_out = Output {
            data: [(
                WIDGET_MIME.into(),
                r#"{"widget_id":"w_1","kind":"checkbox","label":"Active","value":true}"#.into(),
            )]
            .into(),
            ..Output::default()
        };
        assert!(matches!(
            PresentedOutput::prepare(widget_out),
            PresentedOutput::Widget(_)
        ));
    }

    #[test]
    fn table_order_is_consistent_across_numeric_missing_and_mixed_values() {
        let p = Preview::parse(
            &serde_json::json!({
                "total_rows": 4, "total_columns": 4, "truncated_values":0,
                "columns":[
                    {"name":"loss","dtype":"Float64"}, {"name":"label","dtype":"object"},
                    {"name":"counter","dtype":"UInt64"}, {"name":"id","dtype":"str"}
                ],
                "rows":[[null,10,"9007199254740993","10"],[-0.01,"Alpha","9007199254740992","2"],
                        [1.5,2,null,"001"],[-4,null,"20","null"]]
            })
            .to_string(),
        )
        .unwrap();
        assert!(p.columns[0].numeric() && p.columns[2].numeric());
        assert!(!p.columns[1].numeric() && !p.columns[3].numeric());
        let asc = |i| p.filtered_sorted_rows("", Some((i, SortOrder::Ascending)));
        assert_eq!(asc(0), [3, 1, 2, 0]);
        assert_eq!(
            p.filtered_sorted_rows("", Some((0, SortOrder::Descending))),
            [2, 1, 3, 0]
        );
        assert_eq!(asc(1), [0, 2, 1, 3]);
        assert_eq!(asc(2), [3, 1, 0, 2]);
        assert_eq!(asc(3), [2, 0, 1, 3]);
        assert_eq!(p.filtered_sorted_rows("aLP", None), [1]);
    }

    #[test]
    fn compact_cells_keep_the_original_values_for_export_and_sorting() {
        let p = Preview::parse(
            r#"{"total_rows":2,"total_columns":1,"truncated_values":0,
            "columns":[{"name":"loss","dtype":"Float64"}],
            "rows":[[0.07124943],[0.07124893]]}"#,
        )
        .unwrap();
        for row in 0..2 {
            assert_eq!(
                p.columns[0].display(row, &p.rows[row][0]).as_ref(),
                "0.071249"
            );
        }
        assert_eq!(
            p.filtered_sorted_rows("", Some((0, SortOrder::Ascending))),
            [1, 0]
        );
        assert_eq!(p.filtered_sorted_rows("0.071249", None), [0, 1]);
        assert_eq!(p.filtered_sorted_rows("0.07124893", None), [1]);
        assert_eq!(p.to_csv().trim_end(), "loss\n0.07124943\n0.07124893");
    }

    #[test]
    fn table_csv_export_and_numeric_sorting_filter_work() {
        let preview = Preview::parse(
            &serde_json::json!({
                "total_rows":3,"total_columns":2,"truncated_values":0,
                "columns":[{"name":"city","dtype":"str"},{"name":"score","dtype":"int64"}],
                "rows":[["Austin, TX",100],["Boston \"MA\"",9],["Chicago",25]]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            preview.to_csv(),
            "city,score\n\"Austin, TX\",100\n\"Boston \"\"MA\"\"\",9\nChicago,25\n"
        );
        assert_eq!(
            preview.filtered_sorted_rows("", Some((1, SortOrder::Ascending))),
            vec![1, 2, 0]
        );
        assert_eq!(
            preview.filtered_sorted_rows("", Some((1, SortOrder::Descending))),
            vec![0, 2, 1]
        );
        assert_eq!(preview.filtered_sorted_rows("bo", None), vec![1]);
    }

    #[test]
    fn oversized_png_and_chart_only_outputs_render_or_show_explicit_placeholder() {
        let huge_png = Output {
            data: [(PNG_MIME.into(), "A".repeat(2_796_205))].into(),
            ..Output::default()
        };
        assert!(
            matches!(PresentedOutput::prepare(huge_png), PresentedOutput::Text(msg) if msg.contains("2 MiB"))
        );

        // Minimal PNG header claiming 3000x3000 (> 2560x2560 pixel cap).
        let mut header = Vec::from(*b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
        header.extend_from_slice(&3000_u32.to_be_bytes());
        header.extend_from_slice(&3000_u32.to_be_bytes());
        let big_dims = Output {
            data: [(PNG_MIME.into(), STANDARD.encode(&header))].into(),
            ..Output::default()
        };
        assert!(
            matches!(PresentedOutput::prepare(big_dims), PresentedOutput::Text(msg) if msg.contains("3000×3000"))
        );

        // Valid chart JSON without any PNG still renders as a native chart.
        let chart_only = Output {
            data: [(
                crate::chart::MIME.into(),
                serde_json::json!({
                    "version": 1,
                    "title": "Loss",
                    "xlabel": "step",
                    "ylabel": "loss",
                    "x": [1.0, 2.0, 3.0],
                    "series": [{"name": "train", "values": [0.9, 0.5, 0.2]}]
                })
                .to_string(),
            )]
            .into(),
            ..Output::default()
        };
        assert!(matches!(
            PresentedOutput::prepare(chart_only),
            PresentedOutput::Chart(_, None)
        ));

        // Corrupt chart-only output with no PNG/text fallback produces an explicit placeholder.
        let bad_chart = Output {
            data: [(crate::chart::MIME.into(), "{not valid json".into())].into(),
            ..Output::default()
        };
        assert!(
            matches!(PresentedOutput::prepare(bad_chart), PresentedOutput::Text(msg) if msg.contains("Chart omitted"))
        );
    }

    #[test]
    fn preview_caption_handles_inexact_and_exact_row_counts() {
        let inexact_flag = Preview::parse(
            &serde_json::json!({
                "total_rows": 101,
                "total_columns": 1,
                "truncated_values": 0,
                "row_count_exact": false,
                "columns": [{"name": "x", "dtype": "int"}],
                "rows": [[1], [2]]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            inexact_flag.caption(),
            "2 rows shown, more available · 1 columns"
        );

        let has_more_only = Preview::parse(
            &serde_json::json!({
                "total_rows": 101,
                "total_columns": 1,
                "truncated_values": 0,
                "has_more": true,
                "columns": [{"name": "x", "dtype": "int"}],
                "rows": [[1], [2]]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            has_more_only.caption(),
            "2 rows shown, more available · 1 columns"
        );

        let exact_partial = Preview::parse(
            &serde_json::json!({
                "total_rows": 250,
                "total_columns": 1,
                "truncated_values": 0,
                "row_count_exact": true,
                "has_more": true,
                "columns": [{"name": "x", "dtype": "int"}],
                "rows": [[1], [2]]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(exact_partial.caption(), "2 of 250 rows shown · 1 columns");

        let exact_all = Preview::parse(
            &serde_json::json!({
                "total_rows": 2,
                "total_columns": 1,
                "truncated_values": 0,
                "columns": [{"name": "x", "dtype": "int"}],
                "rows": [[1], [2]]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(exact_all.caption(), "2 rows · 1 columns");
    }
}
