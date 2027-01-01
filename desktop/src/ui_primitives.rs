//! Shared leaf UI primitives and formatting helpers used across views, widgets, and panels.

use gpui_kit::{
    Div, ElementId, InteractiveElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use turbobook::protocol::VarInfo;

use crate::appearance::Colors;

pub(crate) fn row() -> Div {
    div().flex().items_center().gap(px(8.))
}

pub(crate) fn output_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    colors: Colors,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui_kit::Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .rounded(px(4.))
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .focus_visible(|s| s.border_color(colors.accent))
}

pub(crate) fn format_type_badge(var: &VarInfo) -> String {
    match var.shape.as_deref().filter(|s| !s.is_empty()) {
        Some(shape) => format!("{} {shape}", var.type_name),
        None => var.type_name.clone(),
    }
}

pub(crate) fn format_size_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}
