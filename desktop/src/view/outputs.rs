use std::{collections::HashSet, sync::Arc};

use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, ElementId, Focusable as _,
    FontWeight, Hsla, Image, ImageFormat, InteractiveElement as _, IntoElement, MouseButton,
    ObjectFit, ParentElement as _, Render, RenderOnce, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, StyledText, WeakEntity, Window,
    assets::IconName,
    base::TestSupportExt as _,
    component::{
        ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        clipboard::Clipboard,
        dialog::{DialogClose, DialogFooter},
        input::{Input, InputEvent, InputState},
        table::{Column, ColumnSort, DataTable, TableDelegate, TableState},
        text::TextView,
        tooltip::Tooltip,
    },
    div, img,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::protocol::{OutputOwner, OutputRange};

use crate::{
    appearance::Colors,
    notebook::{Notebook, OutputItem, OutputView},
    output::{
        Plot, PresentedOutput, Preview, SortOrder, StreamChannel, highlight_traceback, parse_ansi,
    },
    transcript::{Pane, Transcript},
    ui_primitives::{output_button, row},
};

use super::{COLUMN_WIDTH, MAX_OUTPUT_HEIGHT, TABLE_HEADER_HEIGHT, column, label};

pub(super) struct PreviewRows {
    pub(super) preview: Arc<Preview>,
    pub(super) visible_rows: Vec<usize>,
    filter: String,
    pub(super) sort: Option<(usize, SortOrder)>,
    #[cfg(test)]
    pub(super) rendered_cells: Vec<(usize, usize)>,
}

impl PreviewRows {
    fn new(preview: Arc<Preview>) -> Self {
        let visible_rows = (0..preview.rows.len()).collect();
        Self {
            preview,
            visible_rows,
            filter: String::new(),
            sort: None,
            #[cfg(test)]
            rendered_cells: Vec::new(),
        }
    }

    pub(super) fn set_filter(&mut self, filter: String) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.recompute();
    }

    fn recompute(&mut self) {
        self.visible_rows = self.preview.filtered_sorted_rows(&self.filter, self.sort);
    }

    pub(super) fn visible_csv(&self) -> String {
        self.preview.csv_rows(self.visible_rows.iter().copied())
    }

    fn filtered_caption(&self) -> String {
        if self.filter.trim().is_empty() {
            self.preview.caption()
        } else {
            format!(
                "{} / {} shown · {} columns",
                self.visible_rows.len(),
                self.preview.rows.len(),
                self.preview.columns.len()
            )
        }
    }

    fn order_label(&self) -> String {
        match self.sort {
            None => "original order".into(),
            Some((index, order)) => {
                let direction = match order {
                    SortOrder::Ascending => "ascending",
                    SortOrder::Descending => "descending",
                };
                format!("{} {direction}", self.preview.columns[index].name)
            }
        }
    }
}

impl TableDelegate for PreviewRows {
    fn columns_count(&self, _: &App) -> usize {
        self.preview.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.visible_rows.len()
    }

    fn column(&self, index: usize, _: &App) -> Column {
        let mut col = Column::new(index.to_string(), self.preview.columns[index].name.clone())
            .width(px(COLUMN_WIDTH));
        col = match self.sort {
            Some((col_ix, SortOrder::Ascending)) if col_ix == index => col.ascending(),
            Some((col_ix, SortOrder::Descending)) if col_ix == index => col.descending(),
            _ => col.sortable(),
        };
        col
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let next = match sort {
            ColumnSort::Ascending => Some((col_ix, SortOrder::Ascending)),
            ColumnSort::Descending => Some((col_ix, SortOrder::Descending)),
            ColumnSort::Default => None,
        };
        if next == self.sort {
            return;
        }
        self.sort = next;
        self.recompute();
        cx.notify();
    }

    fn render_th(
        &mut self,
        index: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let column = &self.preview.columns[index];
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .when(column.numeric(), |el| el.items_end())
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Colors::from(cx).foreground)
                    .truncate()
                    .child(column.name.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .child(column.dtype.clone()),
            )
    }

    fn render_td(
        &mut self,
        row: usize,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        #[cfg(test)]
        self.rendered_cells.push((row, column));
        let source_row = self.visible_rows[row];
        let raw = self.preview.rows[source_row][column].clone();
        let field = &self.preview.columns[column];
        let text = field.display(source_row, &raw);
        div()
            .w_full()
            .when(field.numeric(), |el| {
                el.text_right()
                    .font_family(cx.theme().mono_font_family.clone())
            })
            .text_sm()
            .truncate()
            .child(text)
            .id((
                "preview-value",
                source_row * self.preview.columns.len() + column,
            ))
            .tooltip(move |w, cx| Tooltip::new(raw.clone()).build(w, cx))
    }

    fn cell_label(&self, row: usize, column: usize, _: &App) -> Option<SharedString> {
        let source_row = self.visible_rows.get(row).copied()?;
        self.preview.rows[source_row].get(column).cloned()
    }
}

pub(super) fn preview_state(
    preview: Arc<Preview>,
    window: &mut Window,
    cx: &mut Context<TableState<PreviewRows>>,
) -> TableState<PreviewRows> {
    let has_cells = !preview.rows.is_empty() && !preview.columns.is_empty();
    let mut state = TableState::new(PreviewRows::new(preview), window, cx)
        .col_resizable(false)
        .col_movable(false)
        .sortable(true)
        .cell_selectable(true)
        .row_header(false)
        .loop_selection(false);
    if has_cells {
        state.set_selected_cell(0, 0, cx);
    }
    state
}

pub(super) struct TableOutputView {
    pub(super) table: gpui_kit::Entity<TableState<PreviewRows>>,
    pub(super) filter_input: gpui_kit::Entity<InputState>,
    notebook: WeakEntity<Notebook>,
    _subscriptions: Vec<gpui_kit::Subscription>,
}

impl TableOutputView {
    fn cycle_sort(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            let Some((_, index)) = table.selected_cell() else {
                return;
            };
            // Keep the cycle identical to the table's pointer-operated sort icon.
            let order = match table.delegate().sort {
                Some((i, SortOrder::Descending)) if i == index => ColumnSort::Ascending,
                Some((i, SortOrder::Ascending)) if i == index => ColumnSort::Default,
                _ => ColumnSort::Descending,
            };
            table.delegate_mut().perform_sort(index, order, window, cx);
            table.refresh(cx);
        });
    }

    pub(super) fn new(
        preview: Arc<Preview>,
        notebook: WeakEntity<Notebook>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let table = cx.new(|cx| preview_state(preview, window, cx));
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter rows…"));
        let table_for_filter = table.clone();
        let sub_input = cx.subscribe_in(
            &filter_input,
            window,
            move |_, input_state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = input_state.read(cx).value().to_string();
                    table_for_filter.update(cx, |table, cx| {
                        table.delegate_mut().set_filter(query);
                        table.refresh(cx);
                        cx.notify();
                    });
                    cx.notify();
                }
            },
        );
        let sub_table = cx.observe(&table, |_, _, cx| cx.notify());
        Self {
            table,
            filter_input,
            notebook,
            _subscriptions: vec![sub_input, sub_table],
        }
    }
}

impl Render for TableOutputView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::from(cx);
        let state = self.table.read(cx);
        let delegate = state.delegate();
        let rows = delegate.visible_rows.len();
        let caption = delegate.filtered_caption();
        let order = delegate.order_label();
        let table_label =
            format!("{caption}, {order}. Use arrow keys to choose a column. Press S to sort.");
        let sort_label = state.selected_cell().map(|(_, index)| {
            format!(
                "Sort by {}, currently {order}. Press S in the table.",
                delegate.preview.columns[index].name
            )
        });
        let row_count = if rows == 1 {
            "1 row".to_owned()
        } else {
            format!("{rows} rows")
        };
        let copy_label = format!("Copy CSV, {row_count}");
        let export_label = format!("Export CSV, {row_count}");
        let table_for_copy = self.table.clone();
        let table_for_export = self.table.clone();
        let mono = cx.theme().mono_font_family.clone();
        let action = |id: &'static str, label: String| {
            output_button(id, label.clone(), colors)
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(4.))
                .rounded(px(9.))
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.plate_fill(false))
                .font_family(mono.clone())
                .text_size(px(10.))
                .text_color(colors.muted)
                .hover(|s| s.bg(colors.ink(0.10)).text_color(colors.foreground))
                .tooltip(move |w, cx| Tooltip::new(label.clone()).build(w, cx))
        };
        let weak_export = self.notebook.clone();
        column()
            .min_w_0()
            .gap(px(6.))
            .child(
                row()
                    .justify_between()
                    .flex_wrap()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("table-caption")
                            .test_support()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(colors.muted)
                            .child(caption.clone()),
                    )
                    .child(
                        row()
                            .flex_wrap()
                            .gap(px(4.))
                            .child(
                                div().w(px(136.)).child(
                                    Input::new(&self.filter_input)
                                        .small()
                                        .bg(colors.surface)
                                        .aria_label("Filter table rows"),
                                ),
                            )
                            .child(
                                action("table-copy-csv", copy_label)
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            table_for_copy.read(cx).delegate().visible_csv(),
                                        ));
                                    })
                                    .child(Icon::new(IconName::Copy).size(px(11.)))
                                    .child("Copy CSV")
                                    .test_support(),
                            )
                            .child(
                                action("table-export-csv", export_label)
                                    .on_click(move |_, window, cx| {
                                        let bytes = table_for_export
                                            .read(cx)
                                            .delegate()
                                            .visible_csv()
                                            .into_bytes();
                                        let _ = weak_export.update(cx, |this, cx| {
                                            this.save_bytes_dialog(
                                                "table.csv".into(),
                                                bytes,
                                                window,
                                                cx,
                                            );
                                        });
                                    })
                                    .child("Export CSV…")
                                    .test_support(),
                            )
                            .when_some(sort_label, |actions, label| {
                                actions.child(
                                    action("table-sort", label)
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.cycle_sort(window, cx)
                                        }))
                                        .child("Sort")
                                        .child(
                                            div()
                                                .text_color(colors.muted)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child("S"),
                                        )
                                        .test_support(),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.stroke())
                    .overflow_hidden()
                    .on_key_down(
                        cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                            let key = &event.keystroke;
                            if key.key == "s"
                                && key.modifiers == gpui_kit::Modifiers::none()
                                && view.table.focus_handle(cx).is_focused(window)
                            {
                                cx.stop_propagation();
                                if !event.is_held {
                                    view.cycle_sort(window, cx);
                                }
                            }
                        }),
                    )
                    .child(preview_table(&self.table, table_label, rows.max(1))),
            )
    }
}

#[derive(IntoElement)]
pub(super) struct TableOutput {
    preview: Arc<Preview>,
    notebook: WeakEntity<Notebook>,
    document: Option<gpui_kit::ListState>,
}

impl RenderOnce for TableOutput {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let preview = self.preview;
        let notebook = self.notebook;
        let view = window.use_state(cx, |window, cx| {
            TableOutputView::new(preview, notebook, window, cx)
        });
        let Some(document) = self.document else {
            return view.into_any_element();
        };
        let table = view.read(cx).table.read(cx);
        let rows = table.vertical_scroll_handle.0.borrow().base_handle.clone();
        div()
            .relative()
            .min_w_0()
            .child(output_wheel(document, table.focus_handle(cx), Some(rows)))
            .child(view)
            .into_any_element()
    }
}

// Claim vertical input before a nested output can consume it. A focused
// text view already chains at its edges. DataTable consumes events even
// at its limits, so check its row range before handing it the event.
fn output_wheel(
    document: gpui_kit::ListState,
    focus: gpui_kit::FocusHandle,
    rows: Option<gpui_kit::ScrollHandle>,
) -> impl IntoElement {
    gpui_kit::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let owner = window.current_view();
            window.on_mouse_event(move |event: &gpui_kit::ScrollEvent, phase, window, cx| {
                if !phase.capture() || !hitbox.should_handle_scroll(window) {
                    return;
                }
                let delta = event.delta.pixel_delta(px(20.));
                if delta.y == px(0.) || delta.x.abs() > delta.y.abs() {
                    return;
                }
                if focus.contains_focused(window, cx)
                    && rows.as_ref().is_none_or(|handle| {
                        let limit = handle.max_offset().y;
                        let y = handle.offset().y.clamp(-limit, px(0.));
                        (y + delta.y).clamp(-limit, px(0.)) != y
                    })
                {
                    return;
                }
                let before = document.logical_scroll_top();
                document.scroll_by(-delta.y);
                if before != document.logical_scroll_top() {
                    cx.notify(owner);
                }
                cx.stop_propagation();
            });
        },
    )
    .absolute()
    .inset_0()
}

#[derive(IntoElement)]
struct ScrollableCellText {
    document: gpui_kit::ListState,
    content: AnyElement,
}

impl RenderOnce for ScrollableCellText {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focus = window
            .use_state(cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let highlight = Colors::from(cx).accent.opacity(0.06);
        div()
            .id("cell-output-text")
            .track_focus(&focus)
            .focus(|style| style.bg(highlight))
            .relative()
            .min_w_0()
            .child(output_wheel(self.document, focus, None))
            .child(self.content)
    }
}

pub(super) struct JsonTreeView {
    value: Arc<serde_json::Value>,
    pub(super) collapsed: HashSet<String>,
}

impl JsonTreeView {
    pub(super) fn new(value: Arc<serde_json::Value>) -> Self {
        let mut collapsed = HashSet::new();
        collect_initial_collapsed(&value, "$", 0, &mut collapsed);
        Self { value, collapsed }
    }

    pub(super) fn toggle(&mut self, path: &str) {
        if !self.collapsed.remove(path) {
            self.collapsed.insert(path.to_owned());
        }
    }
}

fn collect_initial_collapsed(
    value: &serde_json::Value,
    path: &str,
    depth: usize,
    collapsed: &mut HashSet<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            if depth >= 2 && !map.is_empty() {
                collapsed.insert(path.to_owned());
            }
            for (k, v) in map {
                collect_initial_collapsed(v, &json_key_path(path, k), depth + 1, collapsed);
            }
        }
        serde_json::Value::Array(arr) => {
            if depth >= 2 && !arr.is_empty() {
                collapsed.insert(path.to_owned());
            }
            for (i, v) in arr.iter().enumerate() {
                collect_initial_collapsed(v, &format!("{path}[{i}]"), depth + 1, collapsed);
            }
        }
        _ => {}
    }
}

fn json_key_path(path: &str, key: &str) -> String {
    if key.contains(['.', '[', ']']) {
        format!("{path}[{}]", serde_json::json!(key))
    } else {
        format!("{path}.{key}")
    }
}

impl Render for JsonTreeView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::from(cx);
        let mono = cx.theme().mono_font_family.clone();
        let copy_value = self.value.clone();
        let mut rows = Vec::new();
        render_json_node(
            None,
            &self.value,
            "$",
            0,
            &self.collapsed,
            colors,
            &mono,
            cx,
            &mut rows,
        );

        column()
            .gap_0()
            .rounded(px(9.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                row()
                    .h(px(24.))
                    .px_2()
                    .justify_between()
                    .border_b_1()
                    .border_color(colors.hairline())
                    .bg(colors.ink(0.03))
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.muted)
                            .child("JSON"),
                    )
                    .child(
                        output_button("copy-json-output", "Copy JSON", colors)
                            .px(px(5.))
                            .py(px(1.))
                            .font_family(mono)
                            .text_size(px(10.))
                            .text_color(colors.muted)
                            .hover(|s| s.bg(colors.ink(0.08)).text_color(colors.foreground))
                            .on_click(move |_, _, cx| {
                                if let Ok(pretty) =
                                    serde_json::to_string_pretty(copy_value.as_ref())
                                {
                                    cx.write_to_clipboard(ClipboardItem::new_string(pretty));
                                }
                            })
                            .child("Copy")
                            .test_support(),
                    ),
            )
            .child(
                div()
                    .id("json-tree-scroll")
                    .max_h(px(MAX_OUTPUT_HEIGHT))
                    .overflow_y_scroll()
                    .px_2()
                    .py_1()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
    }
}

#[derive(IntoElement)]
pub(super) struct JsonTreeOutput {
    value: Arc<serde_json::Value>,
}

impl RenderOnce for JsonTreeOutput {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let value = self.value;
        window.use_state(cx, |_, _| JsonTreeView::new(value))
    }
}

#[allow(clippy::too_many_arguments)]
fn render_json_node(
    key: Option<&str>,
    value: &serde_json::Value,
    path: &str,
    depth: usize,
    collapsed: &HashSet<String>,
    colors: Colors,
    mono: &SharedString,
    cx: &mut Context<JsonTreeView>,
    out: &mut Vec<AnyElement>,
) {
    if out.len() >= 250 {
        return;
    }
    let indent = px((depth as f32) * 14.);
    let key_element = || {
        key.map(|k| {
            div()
                .font_family(mono.clone())
                .text_size(px(11.))
                .text_color(colors.accent)
                .child(format!("\"{k}\": "))
        })
    };
    let is_collapsed = collapsed.contains(path);
    let disclosure = |kind, summary: String| {
        let toggle_path = path.to_owned();
        output_button(
            (
                ElementId::from("json-node"),
                SharedString::from(toggle_path.clone()),
            ),
            format!("{kind} {path}"),
            colors,
        )
        .role(gpui_kit::Role::DisclosureTriangle)
        .aria_expanded(!is_collapsed)
        .pl(indent)
        .h(px(20.))
        .flex()
        .items_center()
        .gap(px(4.))
        .hover(|s| s.bg(colors.ink(0.04)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle(&toggle_path);
            cx.notify();
        }))
        .child(
            div()
                .font_family(mono.clone())
                .text_size(px(10.))
                .text_color(colors.muted)
                .child(if is_collapsed { "▸" } else { "▾" }),
        )
        .children(key_element())
        .child(
            div()
                .font_family(mono.clone())
                .text_size(px(11.))
                .text_color(colors.muted)
                .child(summary),
        )
        .test_support()
        .into_any_element()
    };
    match value {
        serde_json::Value::Object(map) => {
            let summary = if is_collapsed {
                format!("{{… {} keys}}", map.len())
            } else {
                format!("{{}} ({})", map.len())
            };
            out.push(disclosure("Object", summary));
            if !is_collapsed {
                for (k, v) in map {
                    let child_path = json_key_path(path, k);
                    render_json_node(
                        Some(k),
                        v,
                        &child_path,
                        depth + 1,
                        collapsed,
                        colors,
                        mono,
                        cx,
                        out,
                    );
                }
            }
        }
        serde_json::Value::Array(arr) => {
            let summary = if is_collapsed {
                format!("[… {} items]", arr.len())
            } else {
                format!("[] ({})", arr.len())
            };
            out.push(disclosure("Array", summary));
            if !is_collapsed {
                for (idx, v) in arr.iter().enumerate() {
                    let child_path = format!("{path}[{idx}]");
                    render_json_node(
                        None,
                        v,
                        &child_path,
                        depth + 1,
                        collapsed,
                        colors,
                        mono,
                        cx,
                        out,
                    );
                }
            }
        }
        scalar => {
            let (text, color) = match scalar {
                serde_json::Value::String(s) => (format!("\"{s}\""), colors.success),
                serde_json::Value::Number(n) => (n.to_string(), colors.warning),
                serde_json::Value::Bool(b) => (b.to_string(), colors.accent),
                serde_json::Value::Null => ("null".to_owned(), colors.muted),
                _ => (scalar.to_string(), colors.foreground),
            };
            out.push(
                div()
                    .pl(indent + px(12.))
                    .min_h(px(20.))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .children(key_element())
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .text_color(color)
                            .truncate()
                            .child(text),
                    )
                    .into_any_element(),
            );
        }
    }
}

pub(super) fn preview_table(
    state: &gpui_kit::Entity<TableState<PreviewRows>>,
    caption: String,
    rows: usize,
) -> Div {
    let row_height = gpui_kit::component::Size::Small.table_row_height();
    let height = px(TABLE_HEADER_HEIGHT + 2.) + row_height * rows as f32;
    div()
        .w_full()
        .min_w_0()
        .h(height.min(px(MAX_OUTPUT_HEIGHT)))
        .child(
            DataTable::new(state)
                .small()
                .scroll_bounce(false)
                .stripe(true)
                .header_row_height(px(TABLE_HEADER_HEIGHT))
                .accessibility_label(caption),
        )
}

pub(super) fn output_text(text: impl Into<SharedString>, colors: Colors, cx: &App) -> AnyElement {
    output_text_colored(text, colors.foreground, colors, cx)
}

fn output_text_colored(
    text: impl Into<SharedString>,
    base_color: Hsla,
    colors: Colors,
    cx: &App,
) -> AnyElement {
    let text: SharedString = text.into();
    if text.contains('\x1b') {
        let (plain, highlights) = parse_ansi(&text, base_color, cx.theme().is_dark());
        code_region("text-output", colors, cx)
            .text_color(base_color)
            .role(gpui_kit::Role::Label)
            .aria_label(plain.clone())
            .child(StyledText::new(plain).with_highlights(highlights))
            .into_any_element()
    } else {
        code_region("text-output", colors, cx)
            .text_color(base_color)
            .role(gpui_kit::Role::Label)
            .aria_label(text.clone())
            .child(text)
            .into_any_element()
    }
}

fn stderr_section(content: AnyElement, colors: Colors) -> AnyElement {
    column()
        .gap_1()
        .pl_3()
        .pr_3()
        .py_2()
        .rounded(px(9.))
        .border_1()
        .border_color(colors.danger.opacity(0.22))
        .border_l_2()
        .bg(colors.danger.opacity(0.06))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.danger)
                .child("stderr"),
        )
        .child(content)
        .into_any_element()
}

pub(super) fn code_region(id: &'static str, colors: Colors, cx: &App) -> gpui_kit::Stateful<Div> {
    div()
        .id(id)
        .max_h(px(MAX_OUTPUT_HEIGHT))
        .overflow_y_scroll()
        .font_family(cx.theme().mono_font_family.clone())
        .text_sm()
        .text_color(colors.foreground)
}

pub(crate) fn technical_details(
    title: &'static str,
    details: String,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title(title)
            .w(px(520.))
            .child(
                code_region("technical-details-text", Colors::from(cx), cx)
                    .role(gpui_kit::Role::Label)
                    .aria_label(details.clone())
                    .child(details.clone()),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Clipboard::new("copy-technical-details")
                            .small()
                            .value(details.clone())
                            .tooltip("Copy technical details")
                            .accessibility_label("Copy technical details"),
                    )
                    .child(DialogClose::new().trigger(|button| button.label("Done"))),
            )
    });
}

pub(crate) fn render_output_item(
    notebook: &mut Notebook,
    data: Arc<PresentedOutput>,
    cell_id: Option<&str>,
    item_index: usize,
    colors: Colors,
    window: &mut Window,
    cx: &mut Context<Notebook>,
) -> AnyElement {
    render_output_item_with_generation(
        notebook, data, cell_id, item_index, None, colors, window, cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_output_item_with_generation(
    notebook: &mut Notebook,
    data: Arc<PresentedOutput>,
    cell_id: Option<&str>,
    item_index: usize,
    interactive_generation: Option<Option<u64>>,
    colors: Colors,
    window: &mut Window,
    cx: &mut Context<Notebook>,
) -> AnyElement {
    let mono = cx.theme().mono_font_family.clone();
    match data.as_ref() {
        PresentedOutput::Stream(StreamChannel::Stderr, text) => stderr_section(
            output_text_colored(text.clone(), colors.danger, colors, cx),
            colors,
        ),
        PresentedOutput::Stream(StreamChannel::Stdout, text) | PresentedOutput::Text(text) => {
            output_text(text.clone(), colors, cx)
        }
        PresentedOutput::Error { summary, traceback } => {
            let (plain, highlights) = highlight_traceback(
                traceback,
                colors.foreground,
                colors.muted,
                colors.accent,
                colors.danger,
                cx.theme().is_dark(),
            );
            let show_body = !plain.trim().is_empty() && plain.trim() != summary.as_ref();
            let fix_btn = cell_id.map(|cid| {
                let cid = cid.to_owned();
                let sum = summary.to_string();
                let tb = plain.to_string();
                output_button(
                    (
                        ElementId::from("fix-with-agent"),
                        SharedString::from(format!("{cid}-{item_index}")),
                    ),
                    "Fix this error with Agent",
                    colors,
                )
                .flex_shrink_0()
                .h(px(22.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(5.))
                .rounded(px(9.))
                .border_1()
                .border_color(colors.danger.opacity(0.38))
                .bg(colors.surface)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.foreground)
                .hover(|s| {
                    s.bg(colors.accent.opacity(0.14))
                        .border_color(colors.accent.opacity(0.6))
                })
                .tooltip(|w, cx| Tooltip::new("Fix this error with Agent").build(w, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.fix_cell_error(&cid, &sum, &tb, window, cx);
                }))
                .child(Icon::new(IconName::Bot).xsmall())
                .child("Fix with Agent")
            });
            column()
                .id("error-output")
                .gap_1()
                .px_3()
                .py_2()
                .rounded(px(9.))
                .border_1()
                .border_color(colors.danger.opacity(0.24))
                .border_l_2()
                .bg(colors.danger.opacity(0.08))
                .child(
                    row()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("error-summary")
                                .role(gpui_kit::Role::Label)
                                .aria_label(summary.clone())
                                .test_support()
                                .min_w_0()
                                .flex_1()
                                .font_family(mono)
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.danger)
                                .child(summary.clone()),
                        )
                        .children(fix_btn),
                )
                .when(show_body, |box_el| {
                    box_el.child(
                        code_region("error-traceback", colors, cx)
                            .role(gpui_kit::Role::Label)
                            .aria_label(plain.clone())
                            .child(StyledText::new(plain).with_highlights(highlights)),
                    )
                })
                .into_any_element()
        }
        PresentedOutput::Table(preview) => TableOutput {
            preview: preview.clone(),
            notebook: cx.weak_entity(),
            document: cell_id.map(|_| notebook.scroll.clone()),
        }
        .into_any_element(),
        PresentedOutput::Chart(chart, original) => crate::chart::ChartOutput {
            chart: chart.clone(),
            original: original.clone(),
            notebook: cx.weak_entity(),
        }
        .into_any_element(),
        PresentedOutput::Plot(plot) => {
            let ratio = plot.width as f32 / plot.height as f32;
            let width = (MAX_OUTPUT_HEIGHT * ratio).min(plot.width as f32);
            let zoom_plot = plot.clone();
            let img_zoom_plot = plot.clone();
            let copy_bytes = plot.png_bytes.clone();
            let save_bytes = plot.png_bytes.clone();
            div()
                .id(("plot-card", item_index))
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .p_2()
                .rounded(px(9.))
                .border_1()
                .border_color(colors.stroke())
                .bg(gpui_kit::rgb(0xffffff))
                .max_w_full()
                .child(
                    div()
                        .id("plot-output")
                        .role(gpui_kit::Role::Image)
                        .aria_label("Python plot")
                        .cursor_pointer()
                        .w(px(width))
                        .max_w_full()
                        .aspect_ratio(ratio)
                        .max_h(px(MAX_OUTPUT_HEIGHT))
                        .overflow_hidden()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_plot_lightbox(img_zoom_plot.clone(), window, cx);
                        }))
                        .child(
                            img(plot.image.clone())
                                .size_full()
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    row()
                        .gap(px(2.))
                        .flex_wrap()
                        .self_end()
                        .p(px(2.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.overlay)
                        .child(
                            output_button(("plot-zoom", item_index), "Zoom plot", colors)
                                .h(px(20.))
                                .px(px(6.))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.foreground)
                                .hover(|s| s.bg(colors.ink(0.10)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_plot_lightbox(zoom_plot.clone(), window, cx);
                                }))
                                .child(Icon::new(IconName::Maximize).size(px(10.)))
                                .child("Zoom"),
                        )
                        .child(
                            output_button(("plot-copy", item_index), "Copy PNG", colors)
                                .h(px(20.))
                                .px(px(6.))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.foreground)
                                .hover(|s| s.bg(colors.ink(0.10)))
                                .on_click(move |_, _, cx| {
                                    let image =
                                        Image::from_bytes(ImageFormat::Png, (*copy_bytes).clone());
                                    cx.write_to_clipboard(ClipboardItem::new_image(&image));
                                })
                                .child(Icon::new(IconName::Copy).size(px(10.)))
                                .child("Copy PNG")
                                .test_support(),
                        )
                        .child(
                            output_button(("plot-save", item_index), "Save PNG", colors)
                                .h(px(20.))
                                .px(px(6.))
                                .flex()
                                .items_center()
                                .font_family(mono)
                                .text_size(px(10.))
                                .text_color(colors.foreground)
                                .hover(|s| s.bg(colors.ink(0.10)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.save_bytes_dialog(
                                        "plot.png".into(),
                                        (*save_bytes).clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child("Save PNG…"),
                        ),
                )
                .into_any_element()
        }
        PresentedOutput::Svg {
            source: svg_text,
            image: svg_image,
        } => {
            let copy_svg = svg_text.to_string();
            let save_svg = svg_text.to_string();
            let svg_image = svg_image.clone();
            column()
                .gap_0()
                .rounded(px(9.))
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.card_fill(false))
                .child(
                    row()
                        .h(px(24.))
                        .px_2()
                        .justify_between()
                        .border_b_1()
                        .border_color(colors.hairline())
                        .bg(colors.ink(0.03))
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.muted)
                                .child("SVG"),
                        )
                        .child(
                            row()
                                .gap(px(4.))
                                .child(
                                    output_button(("copy-svg", item_index), "Copy SVG", colors)
                                        .px(px(5.))
                                        .py(px(1.))
                                        .font_family(mono.clone())
                                        .text_size(px(10.))
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.08)).text_color(colors.foreground)
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_svg.clone(),
                                            ));
                                        })
                                        .child("Copy SVG"),
                                )
                                .child(
                                    output_button(("save-svg", item_index), "Save SVG", colors)
                                        .px(px(5.))
                                        .py(px(1.))
                                        .font_family(mono.clone())
                                        .text_size(px(10.))
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.08)).text_color(colors.foreground)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_bytes_dialog(
                                                "output.svg".into(),
                                                save_svg.as_bytes().to_vec(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child("Save…"),
                                ),
                        ),
                )
                .child(if let Some(svg_image) = svg_image {
                    div()
                        .p_2()
                        .bg(gpui_kit::rgb(0xffffff))
                        .max_h(px(MAX_OUTPUT_HEIGHT))
                        .overflow_hidden()
                        .child(
                            img(svg_image)
                                .max_w_full()
                                .max_h(px(MAX_OUTPUT_HEIGHT - 16.))
                                .object_fit(ObjectFit::Contain),
                        )
                        .into_any_element()
                } else {
                    div()
                        .p_2()
                        .child(output_text(svg_text.clone(), colors, cx))
                        .into_any_element()
                })
                .into_any_element()
        }
        PresentedOutput::Markdown(markdown) => div()
            .px_2()
            .py_1()
            .child(TextView::markdown(
                ("md-output", item_index),
                markdown.clone(),
            ))
            .into_any_element(),
        PresentedOutput::Latex(latex) => {
            let trimmed = latex.trim();
            let display = trimmed
                .strip_prefix("$$")
                .and_then(|s| s.strip_suffix("$$"))
                .or_else(|| trimmed.strip_prefix('$').and_then(|s| s.strip_suffix('$')))
                .unwrap_or(trimmed)
                .trim()
                .to_owned();
            let copy_tex = latex.to_string();
            column()
                .relative()
                .gap(px(4.))
                .px_3()
                .py_2()
                .rounded(px(9.))
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.card_fill(false))
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(2.))
                        .bg(colors.accent.opacity(0.65)),
                )
                .child(
                    row()
                        .justify_between()
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.accent)
                                .child("LaTeX"),
                        )
                        .child(
                            output_button(("copy-latex", item_index), "Copy LaTeX", colors)
                                .px(px(5.))
                                .py(px(1.))
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.muted)
                                .hover(|s| s.bg(colors.ink(0.08)).text_color(colors.foreground))
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_tex.clone(),
                                    ));
                                })
                                .child("Copy"),
                        ),
                )
                .child(
                    div()
                        .font_family(mono)
                        .text_size(px(14.))
                        .text_color(colors.foreground)
                        .py_1()
                        .child(display),
                )
                .into_any_element()
        }
        PresentedOutput::Json(value) => JsonTreeOutput {
            value: value.clone(),
        }
        .into_any_element(),
        PresentedOutput::Widget(spec) => match interactive_generation {
            Some(producing_generation) => notebook.render_widget_output_for_generation(
                spec,
                producing_generation,
                colors,
                window,
                cx,
            ),
            None => Notebook::render_static_widget_output(spec, colors, cx),
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn output_list(
    notebook: &mut Notebook,
    range: &OutputRange,
    view: OutputView,
    pane: Pane,
    cell_id: Option<&str>,
    colors: Colors,
    window: &mut Window,
    cx: &mut Context<Notebook>,
) -> gpui_kit::Stateful<Div> {
    let interactive_generation = notebook.output_owner_interactive_generation(&range.owner);
    let identity = match &range.owner {
        OutputOwner::Cell { id, generation } => format!("cell-{id}-{generation}"),
        OutputOwner::Run { id } => format!("run-{id}"),
    };
    let children: Vec<AnyElement> = view
        .values
        .into_iter()
        .enumerate()
        .map(|(index, data)| {
            let scrollable_text = match &data {
                OutputItem::Stream(..) => true,
                OutputItem::Result(value) => matches!(
                    value.as_ref(),
                    PresentedOutput::Text(_)
                        | PresentedOutput::Json(_)
                        | PresentedOutput::Error { .. }
                ),
            };
            let element = match data {
                OutputItem::Result(value) => render_output_item_with_generation(
                    notebook,
                    value,
                    cell_id,
                    index,
                    interactive_generation,
                    colors,
                    window,
                    cx,
                ),
                OutputItem::Stream(StreamChannel::Stderr, transcript) => stderr_section(
                    Transcript::pane(&transcript, pane, cx).into_any_element(),
                    colors,
                ),
                OutputItem::Stream(StreamChannel::Stdout, transcript) => {
                    Transcript::pane(&transcript, pane, cx).into_any_element()
                }
            };
            let element = if scrollable_text && matches!(pane, Pane::Cell) {
                ScrollableCellText {
                    document: notebook.scroll.clone(),
                    content: element,
                }
                .into_any_element()
            } else {
                element
            };
            div().id(index).min_w_0().child(element).into_any_element()
        })
        .collect();
    let can_retry_error = !matches!(
        &range.owner,
        OutputOwner::Run { id } if notebook.is_run_output_expired(id)
    );
    let retry_range = range.clone();
    let retry_id = SharedString::from(format!("retry-{identity}"));
    column()
        .id(SharedString::from(identity))
        .min_w_0()
        .children(children)
        .when(view.loading, |column| {
            column.child(label("Loading output…", colors.muted))
        })
        .children(view.error.map(|error| {
            row()
                .justify_between()
                .gap_2()
                .child(div().flex_1().min_w_0().child(label(error, colors.warning)))
                .when(can_retry_error, |r| {
                    r.child(
                        Button::new(retry_id.clone())
                            .xsmall()
                            .ghost()
                            .label("Retry")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.retry_failed_output(retry_range.clone(), window, cx);
                            })),
                    )
                })
        }))
}

pub(super) fn render_plot_lightbox(
    plot: Plot,
    focus: &gpui_kit::FocusHandle,
    colors: Colors,
    cx: &mut Context<Notebook>,
) -> AnyElement {
    let mono = cx.theme().mono_font_family.clone();
    let copy_bytes = plot.png_bytes.clone();
    let save_bytes = plot.png_bytes.clone();
    div()
        .id("plot-lightbox-backdrop")
        .track_focus(focus)
        .absolute()
        .inset_0()
        .occlude()
        .bg(gpui_kit::black().opacity(0.72))
        .p_6()
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_plot_lightbox(window, cx);
            }),
        )
        .child(
            div()
                .id("plot-lightbox-modal")
                .w_full()
                .h_full()
                .max_w(px(1080.))
                .max_h(px(780.))
                .flex()
                .flex_col()
                .rounded(px(9.))
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.overlay)
                .shadow_lg()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    row()
                        .h(px(34.))
                        .px_3()
                        .justify_between()
                        .border_b_1()
                        .border_color(colors.stroke())
                        .bg(colors.frame)
                        .flex_shrink_0()
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(colors.muted)
                                .child(format!("{}×{} PNG", plot.width, plot.height)),
                        )
                        .child(
                            row()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id("lightbox-copy-png")
                                        .h(px(22.))
                                        .px_2()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .rounded(px(9.))
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .cursor_pointer()
                                        .font_family(mono.clone())
                                        .text_xs()
                                        .text_color(colors.foreground)
                                        .hover(|s| s.bg(colors.ink(0.08)))
                                        .on_click(move |_, _, cx| {
                                            let image = Image::from_bytes(
                                                ImageFormat::Png,
                                                (*copy_bytes).clone(),
                                            );
                                            cx.write_to_clipboard(ClipboardItem::new_image(&image));
                                        })
                                        .child(Icon::new(IconName::Copy).size(px(11.)))
                                        .child("Copy PNG"),
                                )
                                .child(
                                    div()
                                        .id("lightbox-save-png")
                                        .h(px(22.))
                                        .px_2()
                                        .flex()
                                        .items_center()
                                        .rounded(px(9.))
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .cursor_pointer()
                                        .font_family(mono)
                                        .text_xs()
                                        .text_color(colors.foreground)
                                        .hover(|s| s.bg(colors.ink(0.08)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_bytes_dialog(
                                                "plot.png".into(),
                                                (*save_bytes).clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child("Save PNG…"),
                                )
                                .child(
                                    div()
                                        .id("lightbox-close")
                                        .size(px(22.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(9.))
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .cursor_pointer()
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.10)).text_color(colors.foreground)
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_plot_lightbox(window, cx);
                                        }))
                                        .child(Icon::new(IconName::Close).xsmall()),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .p_4()
                        .bg(gpui_kit::rgb(0xffffff))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(img(plot.image).size_full().object_fit(ObjectFit::Contain)),
                ),
        )
        .into_any_element()
}
