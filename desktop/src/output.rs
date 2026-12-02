use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_kit::{RenderImage, SharedString};
use image::{Frame, ImageFormat};
use serde::Deserialize;
use turbobook::protocol::Output;

const TABLE_MIME: &str = "application/vnd.turbobook.table+json";
const PNG_MIME: &str = "image/png";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamChannel {
    Stdout,
    Stderr,
}

pub(crate) enum PresentedOutput {
    Stream(StreamChannel, SharedString),
    Text(SharedString),
    Table(Arc<Preview>),
    Plot(Plot),
}

pub(crate) struct Plot {
    pub image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
}

#[derive(Deserialize)]
struct RawPreview {
    total_rows: usize,
    total_columns: usize,
    columns: Vec<PreviewColumn>,
    rows: Vec<Vec<serde_json::Value>>,
    truncated_values: usize,
}

pub(crate) struct Preview {
    pub total_rows: usize,
    pub total_columns: usize,
    pub columns: Vec<PreviewColumn>,
    pub rows: Vec<Vec<SharedString>>,
    pub truncated_values: usize,
}

#[derive(Deserialize)]
pub(crate) struct PreviewColumn {
    pub name: String,
    pub dtype: String,
}

impl PresentedOutput {
    pub fn prepare(mut output: Output) -> Self {
        if let Some(json) = output.data.remove(TABLE_MIME)
            && let Ok(preview) = serde_json::from_str::<RawPreview>(&json)
        {
            return Self::Table(Arc::new(preview.into()));
        }
        if let Some(png) = output.data.remove(PNG_MIME)
            && let Some(plot) = prepare_plot(&png)
        {
            return Self::Plot(plot);
        }
        let text = if output.traceback.is_empty() {
            output
                .text
                .or_else(|| output.data.remove("text/plain"))
                .or_else(|| {
                    output
                        .ename
                        .map(|name| format!("{name}: {}", output.evalue.unwrap_or_default()))
                })
                .unwrap_or_default()
        } else {
            output.traceback.concat()
        };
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
}

impl From<RawPreview> for Preview {
    fn from(raw: RawPreview) -> Self {
        Self {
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
        }
    }
}

impl Preview {
    pub fn caption(&self) -> String {
        let rows = self.rows.len();
        let columns = self.columns.len();
        let row_count = if rows == self.total_rows {
            format!("{rows} rows")
        } else {
            format!("{rows} of {} rows captured", self.total_rows)
        };
        let column_count = if columns == self.total_columns {
            format!("{columns} columns")
        } else {
            format!("{columns} of {} columns captured", self.total_columns)
        };
        let caption = format!("{row_count} · {column_count}");
        if self.truncated_values == 0 {
            caption
        } else {
            format!("{caption} · {} values shortened", self.truncated_values)
        }
    }
}

fn prepare_plot(encoded: &str) -> Option<Plot> {
    const MAX_IMAGE_PIXELS: u64 = 2560 * 2560;
    if encoded.len() > 2_796_204 {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    let header = bytes.get(..24)?;
    if !header.starts_with(b"\x89PNG\r\n\x1a\n") || &header[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(header[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(header[20..24].try_into().ok()?);
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let mut pixels = image::load_from_memory_with_format(&bytes, ImageFormat::Png)
        .ok()?
        .into_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Plot {
        image: Arc::new(RenderImage::new([Frame::new(pixels)])),
        width,
        height,
    })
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
            "1 of 104 rows captured · 1 of 2 columns captured"
        );
    }
}
