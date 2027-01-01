use std::{collections::HashSet, sync::Arc};

use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, ElementId, Focusable as _,
    FontWeight, HighlightStyle, Hsla, Image, ImageFormat, InteractiveElement as _, IntoElement,
    MouseButton, ObjectFit, ParentElement as _, Render, RenderOnce, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, StyledText, WeakEntity, Window,
    assets::IconName,
    base::TestSupportExt as _,
    base::input::RopeExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, TitleBar,
        WindowExt as _,
        button::{Button, ButtonVariants as _},
        clipboard::Clipboard,
        dialog::{DialogClose, DialogFooter},
        input::{Editor as NativeEditor, Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        table::{Column, ColumnSort, DataTable, TableDelegate, TableState},
        text::TextView,
        tooltip::Tooltip,
    },
    div, img, list,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::{
    editor::Mode,
    lsp::LspSeverity,
    protocol::{
        ActorKind, Cell, CellKind, MoveTarget, Outcome, OutputOwner, OutputRange, Pause,
        PauseReason, Request, Resolution, Run, RunScope,
    },
};

use crate::{
    AskActiveAgent, ClearAllOutputs, CloseNotebook, ExportAsHtml, ExportAsIpynb, ExportAsMd,
    ExportAsPy, FindNext, FindPrevious, MergeCellBelow, OpenCommandPalette, OpenFind,
    OpenFindReplace, OpenProject, OpenQuickOpen, RestartAndRunAll, RestartKernel, RunAllCells,
    SaveNotebook, SaveNotebookAs, SaveNotebookClean, ShowProjectAgents, ShowSessionDetails,
    SplitCellAtCursor, ToggleOutline, ToggleRightPane,
    agent_ui::ThreadId,
    appearance::{Colors, PANE_HEADER_HEIGHT, PANE_INSET, PaneTab, Shell, SidebarResize},
    command_palette::PaletteMode,
    completion::cell_diagnostic_summary,
    notebook::{
        BranchCommand, Destination, ExportFormat, Inspector, Notebook, OutputItem, OutputView,
        RunView,
    },
    output::{
        Plot, PresentedOutput, Preview, SortOrder, StreamChannel, highlight_traceback, parse_ansi,
    },
    preferences::{EditingMode, Preferences},
    transcript::{Pane, Transcript},
};

fn reveal_find_match(book: &Notebook, id: &str, window: &mut Window, cx: &App) {
    let Some(bar) = &book.find_bar else { return };
    let Some(matched) = bar.current_match().filter(|matched| matched.cell_id == id) else {
        return;
    };
    if !bar.reveal_pending.get() {
        return;
    }
    let input = book.fields[id].input.read(cx);
    if let Some(mut bounds) = input.display_row_bounds_for_range(&matched.byte_range)
        && let Some(line) = input.line_height()
    {
        bar.reveal_pending.set(false);
        bounds.origin.y -= line;
        bounds.size.height += line * 2;
        window.request_autoscroll(bounds);
    }
}

// Track the native layout in the same paint pass. A wheel gesture can
// leave the caret off screen. Only a changed caret should bring it back.
fn editor_cursor(notebook: WeakEntity<Notebook>, color: Hsla) -> impl IntoElement {
    gpui_kit::canvas(
        |_, _, _| (),
        move |_, _, window, cx| {
            let Some(entity) = notebook.upgrade() else {
                return;
            };
            let book = entity.read(cx);
            let Some(field) = book.fields.get(&book.active) else {
                return;
            };
            let input = field.input.read(cx);
            if !input.focus_handle(cx).is_focused(window) {
                field.painted_cursor.set(None);
                return;
            }
            let offset = input.cursor();
            if field
                .painted_cursor
                .replace(Some(offset))
                .is_some_and(|old| old != offset)
                && let Some(caret) = input.prepaint_caret_geometry()
            {
                let top = caret.cursor_bounds().top() + caret.scroll_offset().y;
                let bottom = top + caret.line_height();
                let viewport = book.scroll.viewport_bounds();
                let dy = if top < viewport.top() {
                    top - viewport.top() - caret.line_height()
                } else if bottom > viewport.bottom() {
                    bottom - viewport.bottom() + caret.line_height()
                } else {
                    px(0.)
                };
                if dy != px(0.) && viewport.size.height > caret.line_height() {
                    let scroll = book.scroll.clone();
                    let content = book.content_view.clone();
                    cx.defer(move |cx| {
                        scroll.scroll_by(dy);
                        if let Some(view) = content {
                            view.update(cx, |_, cx| cx.notify());
                        }
                    });
                    return;
                }
            }
            if book.editing_mode != EditingMode::Vim {
                return;
            }
            let Some(editor) = book.active_editor() else {
                return;
            };
            let mode = editor.mode();
            // Vim's inclusive head may be at either end of a half-open selection.
            let offset = match mode {
                Mode::Normal if input.selected_range().is_empty() => offset,
                Mode::Visual => editor.cursor(),
                _ => return,
            };
            let end = offset + input.text().char_at(offset).map_or(0, char::len_utf8);
            let Some(mut bounds) = input.range_to_bounds(&(offset..end)) else {
                return;
            };
            let Some(line) = input.line_height() else {
                return;
            };
            if bounds.size.height > line || bounds.size.width <= px(0.) {
                let font = gpui_kit::font(cx.theme().mono_font_family.clone());
                let system = window.text_system();
                bounds.size.width =
                    system.layout_width(system.resolve_font(&font), cx.theme().mono_font_size, 'm');
            }
            bounds.origin += input.scroll_offset();
            if mode == Mode::Visual {
                bounds.origin.y += line - px(3.);
                bounds.size.height = px(2.);
                window.paint_quad(gpui_kit::fill(bounds, color));
            } else {
                bounds.origin.y += px(1.);
                bounds.size.height = line - px(2.);
                window.paint_quad(gpui_kit::fill(bounds, color.opacity(0.36)).corner_radii(px(1.)));
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full()
}

// Match the line-number gutter and horizontal text inset of NativeEditor.
const SOURCE_INSET: f32 = 54.;
const MAX_OUTPUT_HEIGHT: f32 = 300.;
const COLUMN_WIDTH: f32 = 156.;
const TABLE_HEADER_HEIGHT: f32 = 42.;
const TITLE_BAR_HEIGHT: f32 = 40.;
const SPACE: f32 = 12.;
const TIGHT_SPACE: f32 = 8.;

fn label(text: impl Into<SharedString>, color: Hsla) -> Div {
    div().text_sm().text_color(color).child(text.into())
}

fn row() -> Div {
    div().flex().items_center().gap(px(TIGHT_SPACE))
}

fn column() -> Div {
    div().flex().flex_col().gap(px(TIGHT_SPACE))
}

fn make_button(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    action: impl Fn(&mut Notebook, &mut Window, &mut Context<Notebook>) + 'static,
    cx: &mut Context<Notebook>,
) -> Button {
    Button::new(id)
        .small()
        .label(title)
        .on_click(cx.listener(move |this, _, window, cx| {
            action(this, window, cx);
        }))
}

fn icon_button(id: impl Into<ElementId>, icon: IconName, title: &'static str) -> Button {
    Button::new(id)
        .small()
        .ghost()
        .icon(icon)
        .accessibility_label(title)
        .tooltip(title)
}

fn dismiss_button(id: &'static str, title: &'static str) -> Button {
    Button::new(id)
        .small()
        .ghost()
        .label("×")
        .accessibility_label(title)
        .tooltip(title)
}

fn command_button(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    request: Request,
    cx: &mut Context<Notebook>,
) -> Button {
    make_button(
        id,
        title,
        move |this, window, cx| this.command(request.clone(), window, cx),
        cx,
    )
}

fn result_provenance(
    cell: Option<&str>,
    actor: Option<&str>,
    run: Option<&str>,
    revision: Option<u64>,
) -> String {
    let mut details = Vec::with_capacity(4);
    if let Some(id) = cell {
        details.push(format!("Cell ID: {id}"));
    }
    if let Some(id) = run {
        details.push(format!("Run ID: {id}"));
    }
    details.push(format!("Actor ID: {}", actor.unwrap_or("Unknown")));
    details.push(format!(
        "Source revision: {}",
        revision.map_or_else(|| "Unknown".into(), |rev| rev.to_string())
    ));
    details.join("\n")
}

fn run_status(run: &Run) -> &'static str {
    match run.outcome {
        Some(Outcome::Succeeded) => "Completed",
        Some(Outcome::Failed) => "Failed",
        Some(Outcome::Interrupted) => "Interrupted",
        Some(Outcome::Canceled) => "Canceled",
        Some(Outcome::Unknown) => "Outcome unknown",
        None if run.started => "Running",
        None => "Queued",
    }
}

struct PreviewRows {
    preview: Arc<Preview>,
    visible_rows: Vec<usize>,
    filter: String,
    sort: Option<(usize, SortOrder)>,
    #[cfg(test)]
    rendered_cells: Vec<(usize, usize)>,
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

    fn set_filter(&mut self, filter: String) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.recompute();
    }

    fn recompute(&mut self) {
        self.visible_rows = self.preview.filtered_sorted_rows(&self.filter, self.sort);
    }

    fn visible_csv(&self) -> String {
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

fn preview_state(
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

struct TableOutputView {
    table: gpui_kit::Entity<TableState<PreviewRows>>,
    filter_input: gpui_kit::Entity<InputState>,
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

    fn new(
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
struct TableOutput {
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

struct JsonTreeView {
    value: Arc<serde_json::Value>,
    collapsed: HashSet<String>,
}

impl JsonTreeView {
    fn new(value: Arc<serde_json::Value>) -> Self {
        let mut collapsed = HashSet::new();
        collect_initial_collapsed(&value, "$", 0, &mut collapsed);
        Self { value, collapsed }
    }

    fn toggle(&mut self, path: &str) {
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
struct JsonTreeOutput {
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

pub(crate) fn output_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    colors: Colors,
) -> gpui_kit::Stateful<Div> {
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

fn preview_table(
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

pub(crate) fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        let tenths = (ms + 50) / 100;
        format!("{}.{} s", tenths / 10, tenths % 10)
    } else {
        let secs = ms / 1_000;
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

fn interpreter_label(path: &std::path::Path) -> String {
    if path.as_os_str().is_empty() {
        return "Python".into();
    }
    let env_name = path
        .parent()
        .filter(|dir| {
            dir.file_name()
                .is_some_and(|name| name == "bin" || name == "Scripts")
        })
        .and_then(|bin| bin.parent())
        .and_then(|env| env.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| {
            !matches!(
                name.as_str(),
                "usr" | "local" | "opt" | "Library" | "System"
            )
        });
    if let Some(env) = env_name {
        format!("Python · {env}")
    } else if let Some(name) = path.file_name() {
        format!("Python · {}", name.to_string_lossy())
    } else {
        "Python".into()
    }
}

fn output_text(text: impl Into<SharedString>, colors: Colors, cx: &App) -> AnyElement {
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

fn code_region(id: &'static str, colors: Colors, cx: &App) -> gpui_kit::Stateful<Div> {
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
fn output_list(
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

fn source_change(
    run: Option<&Run>,
    pause: &Pause,
    current: Option<&Cell>,
    colors: Colors,
    cx: &mut Context<Notebook>,
) -> Div {
    let token = pause.id.clone();
    let original = run.map(|run| run.source.as_str());
    let current_source = current.map(|cell| cell.source.as_str());
    let (original_view, updated_view) =
        if let (Some(original), Some(updated)) = (original, current_source) {
            let diff = similar::TextDiff::configure()
                .timeout(std::time::Duration::from_millis(8))
                .diff_lines(original, updated);
            (
                code_diff(&diff, true, colors, cx),
                code_diff(&diff, false, colors, cx),
            )
        } else {
            (
                original.map_or_else(
                    || label("Original code is unavailable.", colors.muted).into_any_element(),
                    |code| output_text(code.to_owned(), colors, cx),
                ),
                current_source.map_or_else(
                    || label("The cell was deleted.", colors.muted).into_any_element(),
                    |code| output_text(code.to_owned(), colors, cx),
                ),
            )
        };
    let submitted = column()
        .child(label("Original code", colors.foreground))
        .child(original_view);
    let runnable_revision = current
        .filter(|cell| cell.kind.is_executable())
        .and(pause.current_revision);
    let current = column()
        .child(label("Updated code", colors.foreground))
        .child(updated_view)
        .children(runnable_revision.map(|revision| {
            row().child(command_button(
                "run-current",
                "Run updated code",
                Request::Resolve {
                    pause: token.clone(),
                    choice: Resolution::Current,
                    revision: Some(revision),
                },
                cx,
            ))
        }));
    column()
        .p_3()
        .bg(colors.panel)
        .child(label("Cell changed while waiting to run", colors.warning))
        .child(
            row()
                .items_start()
                .gap(px(SPACE))
                .child(
                    div()
                        .id("submitted-source")
                        .flex_1()
                        .min_w_0()
                        .child(submitted),
                )
                .child(div().id("current-source").flex_1().min_w_0().child(current)),
        )
        .child(row().child(command_button(
            "cancel-paused-run",
            "Cancel Run",
            Request::Resolve {
                pause: token,
                choice: Resolution::Cancel,
                revision: None,
            },
            cx,
        )))
}

fn code_diff<'source>(
    diff: &similar::TextDiff<'source, 'source, 'source, str>,
    original: bool,
    colors: Colors,
    cx: &App,
) -> AnyElement {
    use similar::ChangeTag::{Delete, Equal, Insert};

    let (changed, prefix, color) = if original {
        (Delete, "− ", colors.danger)
    } else {
        (Insert, "+ ", cx.theme().success)
    };
    let mut highlights = Vec::new();
    let mut text = String::new();
    for change in diff
        .iter_all_changes()
        .filter(|line| matches!(line.tag(), Equal) || line.tag() == changed)
    {
        let start = text.len();
        if change.tag() == changed {
            text.push_str(prefix);
        } else {
            text.push_str("  ");
        }
        text.push_str(change.value());
        if change.tag() == changed {
            highlights.push((
                start..text.len(),
                HighlightStyle {
                    color: Some(color),
                    background_color: Some(color.opacity(0.12)),
                    ..Default::default()
                },
            ));
        }
    }
    code_region("queue-code", colors, cx)
        .child(StyledText::new(text).with_highlights(highlights))
        .into_any_element()
}

#[derive(Clone)]
enum AttentionTarget {
    Cell(String),
    Run(String),
    Permission(ThreadId),
    RecoveredDraft,
}

impl Notebook {
    fn status_actions(&self, window: &Window, colors: Colors, cx: &Context<Self>) -> Div {
        let vim = self.editing_mode == EditingMode::Vim;
        let named = window.viewport_size().width >= px(840.);
        let shortcut =
            |id: &'static str, name: SharedString, keys: &'static str, title: SharedString| {
                Button::new(id)
                    .small()
                    .ghost()
                    .px(px(5.))
                    .rounded(px(6.))
                    .tooltip(format!("{title}  {keys}"))
                    .accessibility_label(title)
                    .text_color(colors.muted)
                    .when(named, |b| b.child(div().text_size(px(11.)).child(name)))
                    .child(
                        div()
                            .rounded(px(4.))
                            .bg(colors.ink(0.06))
                            .px(px(4.))
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .child(keys),
                    )
            };
        let selected = self.selection().count();
        let (run_label, run_description) = if selected > 1 {
            (
                SharedString::from(format!("Run selected ({selected})")),
                SharedString::from(format!("Run selection, {selected} cells")),
            )
        } else {
            ("Run".into(), "Run selected cell".into())
        };
        row()
            .flex_shrink_0()
            .gap(px(2.))
            .child(
                Button::new("status-editing-mode")
                    .small()
                    .ghost()
                    .px(px(6.))
                    .rounded(px(6.))
                    .toggled(vim)
                    .accessibility_label("Vim editing")
                    .tooltip(if vim {
                        "Switch to standard editing"
                    } else {
                        "Switch to Vim editing"
                    })
                    .text_color(colors.muted)
                    .child(Icon::new(IconName::Keyboard).with_size(px(14.)))
                    .child(
                        div()
                            .text_size(px(11.))
                            .child(if vim { "Vim" } else { "Standard" }),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let mut prefs = Preferences::current(cx);
                        prefs.editing_mode = match prefs.editing_mode {
                            EditingMode::Vim => EditingMode::Standard,
                            EditingMode::Standard => EditingMode::Vim,
                        };
                        match prefs.save(cx) {
                            Ok(outcome) => {
                                if let Some(warning) = outcome.into_durability_warning() {
                                    this.message = Some(warning);
                                }
                            }
                            Err(error) => {
                                this.message = Some(error.to_string());
                            }
                        }
                        this.refresh_editing_mode(cx);
                        cx.notify();
                    })),
            )
            .child(div().mx(px(4.)).w(px(1.)).h(px(12.)).bg(colors.border))
            .child(
                shortcut("status-run", run_label, "⌘↩", run_description)
                    .disabled(!self.connected() || self.inherited_selection())
                    .on_click(cx.listener(|n, _, w, cx| n.run_selected(Destination::Stay, w, cx))),
            )
            .child(
                shortcut(
                    "status-ask",
                    "Ask".into(),
                    "⌘K",
                    "Ask about this cell".into(),
                )
                .on_click(cx.listener(|n, _, w, cx| n.ask_active_agent(w, cx))),
            )
            .child(
                shortcut(
                    "status-palette",
                    "Commands".into(),
                    "⇧⌘P",
                    "Command palette".into(),
                )
                .on_click(cx.listener(|n, _, w, cx| n.open_palette(PaletteMode::Commands, w, cx))),
            )
    }

    pub(crate) fn toggle_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shell.pane_open {
            self.close_pane(window, cx);
        } else {
            self.open_pane(window, cx);
        }
    }

    pub(crate) fn open_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !Shell::navigator_pinned(window) && self.project_picker_open() {
            self.show_project_picker(window, cx);
        }
        self.shell.pane_return_focus = Some(self.active_cell_focus_handle(cx));
        self.shell.pane_open = true;
        if self.shell.tab == PaneTab::Vars {
            self.maybe_refresh_variables(window, cx);
        }
        self.shell
            .pane_focus
            .get_or_insert_with(|| cx.focus_handle())
            .focus(window, cx);
        self.persist_workspace_chrome(cx);
        cx.notify();
    }

    pub(crate) fn close_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shell.pane_open = false;
        let previous = self
            .shell
            .pane_return_focus
            .take()
            .filter(|focus| self.focus.contains(focus, window));
        if self
            .shell
            .pane_focus
            .as_ref()
            .is_some_and(|pane| pane.contains_focused(window, cx))
        {
            if let Some(focus) = previous {
                focus.focus(window, cx);
            } else {
                self.focus_active_cell(window, cx);
            }
        }
        self.persist_workspace_chrome(cx);
        cx.notify();
    }

    fn handle_sidebar_resize_move(
        &mut self,
        event: &gpui_kit::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(side) = self.shell.resizing else {
            return;
        };
        if !event.dragging() {
            self.end_sidebar_resize(cx);
            return;
        }
        let viewport = f32::from(window.viewport_size().width);
        let x = f32::from(event.position.x);
        let from_project_edge = if crate::preferences::AgentSide::on_left(cx) {
            viewport - x
        } else {
            x
        };
        let changed = match side {
            SidebarResize::Left => {
                let next = crate::workspace_state::clamp_left_width(from_project_edge);
                let changed = (self.shell.left_width - next).abs() > 0.5;
                self.shell.left_width = next;
                changed
            }
            SidebarResize::Right => {
                let next = crate::workspace_state::clamp_right_width(viewport - from_project_edge);
                let changed = (self.shell.right_width - next).abs() > 0.5;
                self.shell.right_width = next;
                changed
            }
        };
        if changed {
            cx.notify();
        }
    }

    fn end_sidebar_resize(&mut self, cx: &mut Context<Self>) {
        if self.shell.resizing.take().is_some() {
            let left = self.shell.left_width;
            let right = self.shell.right_width;
            if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
                cx.defer(move |cx| {
                    workspace.update(cx, |ws, cx| ws.set_sidebar_widths(left, right, cx));
                });
            } else if crate::workspace_state::WorkspaceState::has_persistence(cx) {
                let mut state = crate::workspace_state::WorkspaceState::current(cx);
                state.left_sidebar_width = left;
                state.right_sidebar_width = right;
                let _ = state.save(cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn reveal_notebook_cell(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Shell::pane_pinned(window) && self.shell.pane_open {
            self.close_pane(window, cx);
        }
        self.reveal_row(id, cx);
    }

    pub(crate) fn session_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.state.as_ref() else {
            self.interpreter_help(window, cx);
            return;
        };
        let mut details = format!(
            "Python path: {}\nSession ID: {}\nNotebook revision: {}\nConnected windows: {}",
            state.python.display(),
            state.id,
            state.revision,
            state.editor_count
        );
        if let Some(version) = &state.python_version {
            details.push_str(&format!("\nPython version: {version}"));
        }
        if let Some(pid) = state.kernel_pid {
            details.push_str(&format!("\nKernel PID: {pid}"));
        }
        if let Some(rss) = state.kernel_rss_bytes {
            let mb = rss as f64 / (1024.0 * 1024.0);
            details.push_str(&format!("\nKernel memory: {mb:.1} MB"));
        }
        for run in &state.unknown_runs {
            details.push_str(&format!("\nRun ID with unknown outcome: {run}"));
        }
        technical_details("Python technical details", details, window, cx);
    }

    fn attention_items(&mut self, cx: &App) -> Vec<(String, AttentionTarget)> {
        let mut items = Vec::new();
        if let Some(state) = &self.state {
            if let Some(pause) = &state.pause {
                let cell = self
                    .runs
                    .get(&pause.run)
                    .and_then(|run| run.run.cell.as_ref())
                    .filter(|id| self.cell(id).is_some());
                let subject = self
                    .runs
                    .get(&pause.run)
                    .map_or_else(|| "Queue".into(), |view| self.run_title(&view.run));
                let reason = match pause.reason {
                    PauseReason::SourceChanged => "Code changed before running",
                    PauseReason::RunFailed => "Paused after error",
                    PauseReason::WorkerLost => "Python disconnected",
                };
                let target = cell
                    .filter(|_| pause.reason != PauseReason::WorkerLost)
                    .map_or_else(
                        || AttentionTarget::Run(pause.run.clone()),
                        |id| AttentionTarget::Cell(id.clone()),
                    );
                items.push((format!("{subject} · {reason}"), target));
            }
            for run in &state.unknown_runs {
                if state.pause.as_ref().is_some_and(|pause| pause.run == *run) {
                    continue;
                }
                let title = self
                    .runs
                    .get(run)
                    .map_or_else(|| "Previous run".into(), |view| self.run_title(&view.run));
                items.push((
                    format!("{title} · Outcome unknown"),
                    AttentionTarget::Run(run.clone()),
                ));
            }
            if !state.recovered_drafts.is_empty() {
                items.push((
                    format!("Recovered edits ({})", state.recovered_drafts.len()),
                    AttentionTarget::RecoveredDraft,
                ));
            }
        }
        let mut conflicts: Vec<_> = self
            .fields
            .iter()
            .filter(|(id, field)| {
                field.conflict.is_some()
                    || (!id.is_empty() && self.cell(id).is_none() && self.has_cell_draft(id))
            })
            .map(|(id, _)| (self.row(id), id))
            .collect();
        conflicts.sort_unstable();
        for (row, id) in conflicts {
            items.push((
                if self.cell(id).is_some() {
                    format!("Cell {} · Edit conflict", row + 1)
                } else {
                    "Deleted cell · Unsaved edits".into()
                },
                AttentionTarget::Cell(id.clone()),
            ));
        }
        for (target, title) in self.permission_requests(cx) {
            items.push((
                format!("Permission · {title}"),
                AttentionTarget::Permission(target.clone()),
            ));
        }
        items
    }

    fn show_attention(
        &mut self,
        target: &AttentionTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            AttentionTarget::Cell(id) => self.reveal_notebook_cell(id, window, cx),
            AttentionTarget::Run(id) => {
                self.open_pane(window, cx);
                self.shell.tab = PaneTab::Activity;
                self.shell.selected_run = Some(id.clone());
                cx.notify();
            }
            AttentionTarget::Permission(agent) => self.activate_agent(agent.clone(), window, cx),
            AttentionTarget::RecoveredDraft => self.choose_recovered_draft(0, window, cx),
        }
    }

    fn attention_control(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let items = self.attention_items(cx);
        if items.is_empty() {
            return None;
        }
        let multiple = items.len() > 1;
        let count = items.len().to_string();
        let colors = Colors::from(cx);
        let button = Button::new("attention")
            .accessibility_id("attention")
            .small()
            .warning()
            .dropdown_caret(multiple)
            .accessibility_label(format!("Needs attention, {count} items"))
            .child(
                row()
                    .gap_1()
                    .child("Needs attention")
                    .child(div().px_1().bg(colors.warning.opacity(0.16)).child(count)),
            );
        if !multiple {
            let (label, target) = items.into_iter().next().unwrap();
            return Some(
                button
                    .tooltip(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_attention(&target, window, cx);
                    }))
                    .into_any_element(),
            );
        }
        let weak = cx.weak_entity();
        Some(
            button
                .dropdown_menu(move |menu, _, _| {
                    items.iter().fold(menu, |menu, (label, target)| {
                        let target = target.clone();
                        let weak = weak.clone();
                        menu.item(PopupMenuItem::new(label.clone()).on_click(move |_, w, cx| {
                            let _ = weak.update(cx, |this, cx| this.show_attention(&target, w, cx));
                        }))
                    })
                })
                .into_any_element(),
        )
    }

    fn actor_label(&self, id: &str, kind: ActorKind) -> Option<&'static str> {
        if self.connected() && id == self.actor() {
            return None;
        }
        Some(match kind {
            ActorKind::Mac => "Mac app",
            ActorKind::Terminal => "Terminal",
            ActorKind::Editor => "Another editor",
            ActorKind::Cli => match id {
                "vscode" => "VS Code",
                "zed" => "Zed",
                id if id.starts_with("agent:") => "Agent",
                _ => "Command line",
            },
        })
    }

    fn run_details(&self, run: &Run) -> String {
        let mut text = result_provenance(
            run.cell.as_deref(),
            Some(&run.actor),
            Some(&run.id),
            run.revision,
        );
        if let Some(pause) = self
            .state
            .as_ref()
            .and_then(|state| state.pause.as_ref())
            .filter(|pause| pause.run == run.id && pause.reason == PauseReason::SourceChanged)
        {
            if let Some(revision) = pause.submitted_revision {
                text.push_str(&format!("\nOriginal code revision: {revision}"));
            }
            if let Some(revision) = pause.current_revision {
                text.push_str(&format!("\nUpdated code revision: {revision}"));
            }
        }
        text
    }

    fn details_button(
        &self,
        id: &'static str,
        title: &'static str,
        details: String,
        cx: &mut Context<Self>,
    ) -> Button {
        icon_button(id, IconName::Info, title).on_click(cx.listener(move |_, _, window, cx| {
            technical_details(title, details.clone(), window, cx);
        }))
    }

    fn run_summary(
        &self,
        view: &RunView,
        pane: Pane,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Div {
        let run = &view.run;
        let by = self.actor_label(&run.actor, view.kind);
        let status = run_status(run);
        let color = match run.outcome {
            Some(Outcome::Failed) => colors.danger,
            Some(Outcome::Interrupted | Outcome::Unknown) => colors.warning,
            _ => colors.muted,
        };
        let mut summary = row()
            .child(label(status, color))
            .children(run.duration_ms.map(|ms| {
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .text_color(colors.muted)
                    .child(format_duration(ms))
            }))
            .children(by.map(|by| {
                div()
                    .px_2()
                    .bg(colors.panel)
                    .text_xs()
                    .text_color(colors.muted)
                    .child(by)
            }));
        if matches!(pane, Pane::Activity) {
            summary = summary.child(div().flex_1()).child(self.details_button(
                "run-result-details",
                "Run technical details",
                self.run_details(run),
                cx,
            ));
        }
        let resolving = self
            .state
            .as_ref()
            .and_then(|state| state.pause.as_ref())
            .is_some_and(|pause| pause.reason == PauseReason::SourceChanged && pause.run == run.id);
        if run.outcome.is_none() && !resolving && (!run.started || matches!(pane, Pane::Activity)) {
            let id = run.id.clone();
            let (title, request) = if run.started {
                ("Interrupt", Request::Interrupt { id: id.clone() })
            } else {
                ("Cancel", Request::Cancel { id: id.clone() })
            };
            summary = summary.child(command_button(
                (SharedString::from(id), 0),
                title,
                request,
                cx,
            ));
        }
        summary
    }

    fn render_cell(
        &mut self,
        index: usize,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = self.rows[index].clone();
        self.render_field(&id, window, cx);
        let active = self.active == id;
        let inherited = self.inherited_cell(&id);
        let selected = self.focus.is_focused(window) && self.selection().contains(&index);
        let compact = self.controls.compact.contains(&id);
        let position = index + 1;
        let cell_count = self.state.as_ref().map_or(0, |state| state.cells.len());
        let cell_collapsed = self.is_cell_collapsed(&id);
        let output_collapsed = self.is_output_collapsed(&id);
        let is_markdown = self
            .cell(&id)
            .is_some_and(|cell| cell.kind == CellKind::Markdown);
        let is_sql = self
            .cell(&id)
            .is_some_and(|cell| cell.kind == CellKind::Sql);
        let sql_connection = self.cell(&id).and_then(|cell| cell.sql_connection.clone());
        let sql_into = self.cell(&id).and_then(|cell| cell.sql_into.clone());
        let sql_connections = if is_sql {
            self.available_sql_connections(window, cx)
        } else {
            Vec::new()
        };
        let markdown_editing = is_markdown && self.is_markdown_editing(&id) && !cell_collapsed;
        let lines = if !cell_collapsed && (!is_markdown || markdown_editing) {
            self.sync_visual_lines(&id, window, cx)
        } else {
            self.fields[&id].lines
        };
        let diag_info = if !is_markdown && !is_sql {
            self.lsp
                .diagnostics
                .get(&id)
                .filter(|d| !d.is_empty())
                .map(|d| {
                    let has_error = d.iter().any(|item| item.severity == LspSeverity::Error);
                    let (errors, warnings, tip) = cell_diagnostic_summary(d);
                    (has_error, errors, warnings, tip)
                })
        } else {
            None
        };
        let field = &self.fields[&id];
        let cell = self.cell(&id);
        let deleted = !id.is_empty() && cell.is_none();
        let mode = match field.mode() {
            Mode::Normal => "Normal",
            Mode::Insert => "Insert",
            Mode::Visual => "Visual",
            Mode::Other => "Command",
        };
        let focused = field.focus.contains_focused(window, cx);
        let group = SharedString::from(format!("cell-tools-{id}"));
        let secondary = |control: Button| {
            control.when(!active && !focused, |item| {
                item.opacity(0.)
                    .group_hover(group.clone(), |item| item.opacity(1.))
                    .focus(|item| item.opacity(1.))
            })
        };
        let mut tools = row().gap(px(2.));
        let hint: SharedString = if active && self.pending_delete {
            "d again to delete".into()
        } else if active && self.pending_yank {
            "y again to yank".into()
        } else if active && self.pending_fold {
            "zc / zo".into()
        } else if field.conflict.is_some() || deleted {
            "Conflict".into()
        } else if active && self.focus.is_focused(window) {
            if compact {
                format!("{} · Space", self.result_status(&id)).into()
            } else {
                "Cell · ↩ Edit".into()
            }
        } else if compact {
            format!("{} · Space", self.result_status(&id)).into()
        } else if markdown_editing {
            if self.editing_mode == EditingMode::Vim {
                format!("{mode} · ⇧↩").into()
            } else {
                "⇧↩".into()
            }
        } else if active && self.editing_mode == EditingMode::Vim && !is_markdown && focused {
            mode.into()
        } else {
            "".into()
        };
        if let Some(cell) = cell.filter(|_| !inherited) {
            let target = cell.id.clone();
            let revision = cell.revision;
            let cell_kind = cell.kind;
            let can_move_up = index > self.inherited_count();
            let can_move_down = index + 1 < cell_count;
            let can_merge_below = index + 1 < cell_count;
            let weak = cx.weak_entity();
            let toggle_id = target.clone();
            let next_kind = match cell_kind {
                CellKind::Code => CellKind::Markdown,
                CellKind::Markdown => CellKind::Code,
                CellKind::Sql => CellKind::Code,
            };
            tools = tools.child(
                secondary(
                    Button::new("toggle-cell-kind")
                        .small()
                        .ghost()
                        .label(match cell_kind {
                            CellKind::Code => "Py",
                            CellKind::Markdown => "MD",
                            CellKind::Sql => "SQL",
                        })
                        .accessibility_label(match cell_kind {
                            CellKind::Code => "Convert to Markdown",
                            CellKind::Markdown | CellKind::Sql => "Convert to Code",
                        })
                        .tooltip(match cell_kind {
                            CellKind::Code => "Convert to Markdown (m)",
                            CellKind::Markdown | CellKind::Sql => "Convert to Code (c)",
                        }),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_cell_kind(&toggle_id, next_kind, window, cx);
                })),
            );
            tools = tools.child(
                secondary(icon_button(
                    "cell-actions",
                    IconName::Ellipsis,
                    "Cell actions",
                ))
                .dropdown_menu_with_anchor(
                    gpui_kit::Anchor::TopRight,
                    move |menu, _, cx| {
                        let insert_above = target.clone();
                        let insert_below = target.clone();
                        let move_up = target.clone();
                        let move_down = target.clone();
                        let duplicate = target.clone();
                        let split_id = target.clone();
                        let merge_id = target.clone();
                        let collapse_id = target.clone();
                        let convert_code = target.clone();
                        let convert_md = target.clone();
                        let convert_sql = target.clone();
                        let run_above = target.clone();
                        let run_below = target.clone();
                        let clear = target.clone();
                        let ask = target.clone();
                        let delete = target.clone();
                        let w1 = weak.clone();
                        let w2 = weak.clone();
                        let w3 = weak.clone();
                        let w4 = weak.clone();
                        let w5 = weak.clone();
                        let w6_code = weak.clone();
                        let w6_md = weak.clone();
                        let w6_sql = weak.clone();
                        let w7 = weak.clone();
                        let w8 = weak.clone();
                        let w9 = weak.clone();
                        let w10 = weak.clone();
                        let w11 = weak.clone();
                        let w12 = weak.clone();
                        let w13 = weak.clone();
                        let w14 = weak.clone();
                        let collapse_label = if cell_collapsed {
                            "Expand Cell"
                        } else {
                            "Collapse Cell"
                        };
                        let mut menu = menu
                            .item(PopupMenuItem::new("Insert Cell Above").on_click(
                                move |_, window, cx| {
                                    let _ = w1.update(cx, |this, cx| {
                                        this.insert_cell_above(&insert_above, window, cx)
                                    });
                                },
                            ))
                            .item(PopupMenuItem::new("Insert Cell Below").on_click(
                                move |_, window, cx| {
                                    let _ = w2.update(cx, |this, cx| {
                                        this.insert_cell_below(&insert_below, window, cx)
                                    });
                                },
                            ))
                            .separator()
                            .item(
                                PopupMenuItem::new("Move Cell Up")
                                    .disabled(!can_move_up)
                                    .on_click(move |_, window, cx| {
                                        let _ = w3.update(cx, |this, cx| {
                                            this.move_cell(
                                                move_up.clone(),
                                                MoveTarget::Up,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .item(
                                PopupMenuItem::new("Move Cell Down")
                                    .disabled(!can_move_down)
                                    .on_click(move |_, window, cx| {
                                        let _ = w4.update(cx, |this, cx| {
                                            this.move_cell(
                                                move_down.clone(),
                                                MoveTarget::Down,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .item(PopupMenuItem::new("Duplicate Cell").on_click(
                                move |_, window, cx| {
                                    let _ = w5.update(cx, |this, cx| {
                                        this.duplicate_cell(duplicate.clone(), window, cx)
                                    });
                                },
                            ))
                            .item(PopupMenuItem::new("Split Cell at Cursor").on_click(
                                move |_, window, cx| {
                                    let _ = w12.update(cx, |this, cx| {
                                        this.split_cell(&split_id, window, cx)
                                    });
                                },
                            ))
                            .item(
                                PopupMenuItem::new("Merge Cell Below")
                                    .disabled(!can_merge_below)
                                    .on_click(move |_, window, cx| {
                                        let _ = w13.update(cx, |this, cx| {
                                            this.merge_cell_below(&merge_id, window, cx)
                                        });
                                    }),
                            )
                            .item(
                                PopupMenuItem::new(collapse_label)
                                    .disabled(
                                        weak.read_with(cx, |this, _| {
                                            this.pending_destructive_pull.is_some()
                                        })
                                        .unwrap_or(false),
                                    )
                                    .on_click(move |_, _, cx| {
                                        let _ = w14.update(cx, |this, cx| {
                                            this.toggle_cell_collapsed(&collapse_id, cx)
                                        });
                                    }),
                            )
                            .separator();
                        if cell_kind != CellKind::Code {
                            menu = menu.item(PopupMenuItem::new("Convert to Code").on_click(
                                move |_, window, cx| {
                                    let _ = w6_code.update(cx, |this, cx| {
                                        this.set_cell_kind(
                                            &convert_code,
                                            CellKind::Code,
                                            window,
                                            cx,
                                        )
                                    });
                                },
                            ));
                        }
                        if cell_kind != CellKind::Markdown {
                            menu = menu.item(PopupMenuItem::new("Convert to Markdown").on_click(
                                move |_, window, cx| {
                                    let _ = w6_md.update(cx, |this, cx| {
                                        this.set_cell_kind(
                                            &convert_md,
                                            CellKind::Markdown,
                                            window,
                                            cx,
                                        )
                                    });
                                },
                            ));
                        }
                        if cell_kind != CellKind::Sql {
                            menu = menu.item(PopupMenuItem::new("Convert to SQL").on_click(
                                move |_, window, cx| {
                                    let _ = w6_sql.update(cx, |this, cx| {
                                        this.set_cell_kind(&convert_sql, CellKind::Sql, window, cx)
                                    });
                                },
                            ));
                        }
                        if cell_kind.is_executable() {
                            menu = menu.separator();
                            for command in [
                                BranchCommand::Mark,
                                BranchCommand::Save,
                                BranchCommand::Fork,
                            ] {
                                let weak = weak.clone();
                                let cell = target.clone();
                                menu = menu.item(PopupMenuItem::new(command.label()).on_click(
                                    move |_, window, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            this.branch_command(command, cell.clone(), window, cx)
                                        });
                                    },
                                ));
                            }
                        }
                        let menu = if cell_kind.is_executable() {
                            menu.separator()
                                .item(PopupMenuItem::new("Run Above").on_click(
                                    move |_, window, cx| {
                                        let _ = w7.update(cx, |this, cx| {
                                            this.run_range(
                                                RunScope::Above,
                                                Some(run_above.clone()),
                                                window,
                                                cx,
                                            )
                                        });
                                    },
                                ))
                                .item(PopupMenuItem::new("Run Below").on_click(
                                    move |_, window, cx| {
                                        let _ = w8.update(cx, |this, cx| {
                                            this.run_range(
                                                RunScope::Below,
                                                Some(run_below.clone()),
                                                window,
                                                cx,
                                            )
                                        });
                                    },
                                ))
                                .item(PopupMenuItem::new("Clear Output").on_click(
                                    move |_, window, cx| {
                                        let _ = w9.update(cx, |this, cx| {
                                            this.clear_outputs(Some(clear.clone()), window, cx)
                                        });
                                    },
                                ))
                        } else {
                            menu
                        };
                        menu.separator()
                            .item(PopupMenuItem::new("Ask Agent…").on_click(
                                move |_, window, cx| {
                                    let _ = w10
                                        .update(cx, |this, cx| this.open_inline(&ask, window, cx));
                                },
                            ))
                            .separator()
                            .item(PopupMenuItem::new("Delete Cell…").on_click(
                                move |_, window, cx| {
                                    let _ = w11.update(cx, |this, cx| {
                                        this.delete_cell(delete.clone(), revision, window, cx)
                                    });
                                },
                            ))
                    },
                ),
            );
        }
        let click_target = id.clone();
        let code = if cell_collapsed {
            let source = field.input.read(cx).text();
            let total_lines = source.lines_len().max(1);
            let preview_line = source
                .iter_lines()
                .find_map(|line| {
                    let mut chars = line.chars().skip_while(|c| c.is_whitespace()).peekable();
                    chars.peek()?;
                    Some(chars.take(120).collect::<String>())
                })
                .unwrap_or_else(|| "Empty cell".into());
            let line_badge = if total_lines == 1 {
                "1 line".to_owned()
            } else {
                format!("{total_lines} lines")
            };
            let expand_id = id.clone();
            let pull_blocking = self.pending_destructive_pull.is_some();
            div()
                .id((
                    ElementId::from("collapsed-cell-preview"),
                    SharedString::from(id.clone()),
                ))
                .min_w_0()
                .flex_1()
                .h(px(26.))
                .pl(px(SOURCE_INSET))
                .pr(px(PANE_INSET))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .when(pull_blocking, |el| el.opacity(0.6))
                .when(!pull_blocking, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(colors.ink(0.04)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_cell_collapsed(&expand_id, false, cx);
                        }))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child(preview_line),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(5.))
                        .py(px(1.))
                        .bg(colors.ink(0.05))
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(px(10.))
                        .text_color(colors.muted)
                        .child(line_badge),
                )
                .into_any_element()
        } else if is_markdown && !markdown_editing {
            let source = field.input.read(cx).value();
            let preview: AnyElement = if source.trim().is_empty() {
                div()
                    .text_sm()
                    .text_color(colors.muted)
                    .child("Markdown…")
                    .into_any_element()
            } else {
                TextView::markdown(
                    (
                        ElementId::from("md-preview"),
                        SharedString::from(id.clone()),
                    ),
                    source,
                )
                .selectable(false)
                .into_any_element()
            };
            div()
                .id((
                    ElementId::from("md-preview-box"),
                    SharedString::from(id.clone()),
                ))
                .min_w_0()
                .flex_1()
                .px_2()
                .py_1()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        if inherited {
                            this.select_cell_command_mode(&click_target, window, cx);
                        } else {
                            this.edit_markdown(&click_target, true, window, cx);
                        }
                    }),
                )
                .child(preview)
                .into_any_element()
        } else {
            let line_height = field
                .input
                .read(cx)
                .line_height()
                .unwrap_or_else(|| (cx.theme().mono_font_size * 1.5).round());
            let editor_height = line_height * (lines as f32) + px(18.);
            div()
                .relative()
                .min_w_0()
                .overflow_hidden()
                .flex_1()
                .capture_any_mouse_down(cx.listener(
                    move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                        if event.button == MouseButton::Left {
                            this.click_source(&click_target, window, cx);
                            if inherited {
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                        }
                    },
                ))
                .child(
                    NativeEditor::new(&field.input)
                        .appearance(false)
                        .bordered(false)
                        .readonly(self.source_readonly(&id))
                        .h(editor_height)
                        .aria_label(if is_markdown {
                            format!("Markdown source for cell {position}")
                        } else if is_sql {
                            format!("SQL source for cell {position}")
                        } else {
                            format!("Python source for cell {position}")
                        }),
                )
                .when(active && !self.source_readonly(&id), |el| {
                    el.child(editor_cursor(cx.weak_entity(), colors.accent))
                })
                .when(
                    self.find_bar
                        .as_ref()
                        .and_then(|bar| bar.current_match())
                        .is_some_and(|matched| matched.cell_id == id),
                    |el| {
                        let notebook = cx.weak_entity();
                        let id = id.clone();
                        el.on_children_prepainted(move |_, window, cx| {
                            if let Some(book) = notebook.upgrade() {
                                reveal_find_match(book.read(cx), &id, window, cx);
                            }
                        })
                    },
                )
                .into_any_element()
        };
        let has_body = deleted
            || field.conflict.is_some()
            || (active && self.editing_mode == EditingMode::Vim && self.active_prompt().is_some());
        let mut body = column().min_w_0();
        if active
            && self.editing_mode == EditingMode::Vim
            && let Some((prompt, search)) = self.active_prompt()
        {
            body = body.child(label(format!("{prompt}{search}"), colors.foreground).px_2());
        }
        if deleted || field.conflict.is_some() {
            let keep = id.clone();
            let discard = id.clone();
            let published = field
                .conflict
                .as_ref()
                .and_then(|conflict| conflict.published.clone());
            let note = if deleted {
                "This cell was deleted in another window."
            } else {
                "Edit conflict"
            };
            let keep_btn_id = (
                ElementId::from("keep-draft"),
                SharedString::from(id.clone()),
            );
            let discard_btn_id = (
                ElementId::from("discard-draft"),
                SharedString::from(id.clone()),
            );
            let actions = row()
                .child(
                    make_button(
                        keep_btn_id,
                        if deleted {
                            "Keep as new cell"
                        } else {
                            "Keep my edits"
                        },
                        move |this, window, cx| this.resolve_draft(&keep, true, window, cx),
                        cx,
                    )
                    .disabled(!self.connected()),
                )
                .child(make_button(
                    discard_btn_id,
                    if deleted {
                        "Discard edits"
                    } else {
                        "Use latest"
                    },
                    move |this, window, cx| this.resolve_draft(&discard, false, window, cx),
                    cx,
                ));
            body = body.child(
                column()
                    .p_3()
                    .bg(colors.panel)
                    .child(label(note, colors.warning))
                    .children(published.map(|source| {
                        column()
                            .child(label("Latest version", colors.muted))
                            .child(output_text(source, colors, cx))
                    }))
                    .child(actions),
            );
        }

        let indexed = self.runs_by_cell.get(&id);
        let running = self
            .state
            .as_ref()
            .and_then(|state| state.active.as_ref())
            .and_then(|id| self.runs.get(id))
            .filter(|run| run.run.cell.as_deref() == Some(&id));
        let latest = indexed
            .and_then(|index| index.latest.as_ref())
            .and_then(|id| self.runs.get(id));
        let result = cell.filter(|cell| {
            cell.result_revision.is_some()
                || cell.previous_session
                || self
                    .cell_outputs
                    .get(&id)
                    .is_some_and(|range| range.count != 0)
        });
        let earlier_source = self.has_cell_draft(&id)
            || field.conflict.is_some()
            || result.is_some_and(|cell| {
                cell.result_revision
                    .is_some_and(|revision| cell.revision != revision)
            });
        let matching_run = latest.filter(|view| {
            result.is_some_and(|cell| {
                !cell.previous_session
                    && cell.result_revision.is_some()
                    && view.run.revision == cell.result_revision
                    && cell
                        .result_actor
                        .as_ref()
                        .is_some_and(|actor| actor.id == view.run.actor)
            })
        });
        let latest_problem = latest.filter(|view| {
            matches!(
                view.run.outcome,
                Some(Outcome::Failed | Outcome::Interrupted | Outcome::Unknown)
            )
        });
        let run = running
            .or(latest_problem)
            .or_else(|| latest.filter(|_| result.is_none()));
        let details = if let Some(cell) = result.filter(|_| running.is_none()) {
            let mut text = result_provenance(
                Some(&id),
                cell.result_actor.as_ref().map(|actor| actor.id.as_str()),
                matching_run.map(|view| view.run.id.as_str()),
                cell.result_revision,
            );
            if let Some(problem) = latest_problem.filter(|_| matching_run.is_none()) {
                text = format!(
                    "Displayed result\n{text}\n\nLatest run\n{}",
                    self.run_details(&problem.run)
                );
            }
            Some(text)
        } else {
            run.map(|view| self.run_details(&view.run))
        };
        if let Some(details) = details {
            tools = tools.child(secondary(self.details_button(
                "result-details",
                "Result technical details",
                details,
                cx,
            )));
        }
        let is_stale = (!is_markdown) && running.is_none() && result.is_some() && earlier_source;
        let is_saved_session =
            (!is_markdown) && running.is_none() && result.is_some_and(|cell| cell.previous_session);
        let elapsed_label = (!is_markdown && running.is_none())
            .then(|| {
                cell.and_then(|c| c.exec_ms)
                    .or_else(|| matching_run.and_then(|view| view.run.duration_ms))
                    .map(format_duration)
            })
            .flatten();
        // The header owns transient state. A separate running row changes
        // the height of every result when Python finishes.
        let run_summary = (!is_markdown && running.is_none())
            .then(|| run.map(|run| self.run_summary(run, Pane::Cell, colors, cx)))
            .flatten();
        let old_range = self.cell_outputs.get(&id).filter(|r| r.count > 0).cloned();
        let previous_result = running.is_some_and(|r| r.outputs.count == 0) && old_range.is_some();
        let range = self.current_cell_output_range(&id);
        let stdin_prompt = running.and_then(|r| {
            self.state
                .as_ref()
                .and_then(|s| s.stdin_prompt.as_ref())
                .filter(|p| p.run == r.run.id)
                .cloned()
        });
        let mut activity = column();
        let mut has_activity = false;
        for run in indexed
            .into_iter()
            .flat_map(|index| &index.waiting)
            .filter_map(|id| self.runs.get(id))
        {
            has_activity = true;
            let run_id = SharedString::from(run.run.id.clone());
            activity = activity.child(
                div()
                    .id((ElementId::from("waiting"), run_id))
                    .child(self.run_summary(run, Pane::Cell, colors, cx)),
            );
        }
        if let Some(pause) = self.state.as_ref().and_then(|state| state.pause.as_ref())
            && let Some(run) = self
                .runs
                .get(&pause.run)
                .filter(|view| view.run.cell.as_deref() == Some(&id))
        {
            if pause.reason == PauseReason::SourceChanged {
                has_activity = true;
                activity = activity.child(source_change(Some(&run.run), pause, cell, colors, cx));
            } else if pause.reason == PauseReason::RunFailed {
                has_activity = true;
                activity = activity.child(
                    row()
                        .child(label("Paused after error", colors.warning))
                        .child(command_button(
                            "resume",
                            "Resume Queue",
                            Request::Resume {
                                pause: pause.id.clone(),
                            },
                            cx,
                        )),
                );
            }
        }
        let interrupt = running.map(|view| view.run.id.clone());
        let exec_count = cell.and_then(|c| c.exec_count);
        let mut output_copy_range = range.filter(|r| r.count != 0);
        let mut showing_previous = previous_result;
        let output = if !compact
            && !output_collapsed
            && let Some(mut range) = output_copy_range.clone()
        {
            let mut view = self.output(&range, window, cx);
            if interrupt.is_none()
                && let OutputOwner::Run { id: run_id } = &range.owner
                && self.is_run_output_expired(run_id)
                && let Some(fallback) = self.cell_fallback_range_for_run(&id, run_id)
            {
                range = fallback;
                view = self.output(&range, window, cx);
                output_copy_range = Some(range.clone());
            }
            if view.loading
                && interrupt.is_some()
                && let Some(old) = &old_range
                && old.owner != range.owner
            {
                range = old.clone();
                view = self.output(&range, window, cx);
                showing_previous = true;
                output_copy_range = Some(range.clone());
            }
            let prior_lines = if interrupt.is_some() {
                old_range
                    .as_ref()
                    .and_then(|r| self.stream_lines.get(&r.owner))
                    .copied()
                    .unwrap_or(0)
            } else {
                0
            };
            let same_log = matches!(view.values.as_slice(), [OutputItem::Stream(..)]);
            Some(
                output_list(
                    self,
                    &range,
                    view,
                    Pane::Cell,
                    (!id.is_empty()).then_some(id.as_str()),
                    colors,
                    window,
                    cx,
                )
                .when(same_log && prior_lines > 0, |list| {
                    list.min_h(Transcript::visible_height(prior_lines))
                }),
            )
        } else {
            None
        };
        let stdin_bar = stdin_prompt.map(|prompt| {
            let input_entity = self.ensure_stdin_input(
                &prompt.run,
                prompt.sequence,
                &prompt.prompt,
                prompt.password,
                window,
                cx,
            );
            let run_id = prompt.run.clone();
            let prompt_seq = prompt.sequence;
            let prompt_key = SharedString::from(format!("{}:{}", prompt.run, prompt.sequence));
            let mono = cx.theme().mono_font_family.clone();
            let prompt_label = if prompt.prompt.trim().is_empty() {
                if prompt.password {
                    "getpass".to_owned()
                } else {
                    "stdin".to_owned()
                }
            } else {
                prompt.prompt.trim().to_owned()
            };
            div()
                .id((ElementId::from("stdin-prompt-bar"), prompt_key.clone()))
                .flex()
                .items_center()
                .gap(px(8.))
                .px_2()
                .py(px(6.))
                .rounded(px(9.))
                .border_1()
                .border_color(colors.accent.opacity(0.55))
                .bg(colors.surface)
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.accent)
                        .flex_shrink_0()
                        .child(prompt_label),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&input_entity)
                            .small()
                            .bg(colors.card_fill(false))
                            .aria_label("Standard input"),
                    ),
                )
                .child(
                    div()
                        .id((ElementId::from("stdin-submit"), prompt_key))
                        .h(px(24.))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.accent.opacity(0.6))
                        .bg(colors.accent.opacity(0.14))
                        .cursor_pointer()
                        .font_family(mono)
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.accent)
                        .hover(|s| s.bg(colors.accent.opacity(0.24)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.submit_stdin_reply(run_id.clone(), prompt_seq, window, cx);
                        }))
                        .child("Send ↩"),
                )
        });
        let gutter_label = if is_markdown {
            format!("{position:02}")
        } else if interrupt.is_some() {
            "[*]".into()
        } else if let Some(count) = exec_count {
            format!("[{count}]")
        } else {
            format!("{position:02}")
        };
        let mono = cx.theme().mono_font_family.clone();
        let gutter_target = id.clone();
        let collapse_target = id.clone();
        let pull_active = self.pending_destructive_pull.is_some();
        let mut header_left = row()
            .gap(px(5.))
            .min_w_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.select_cell_command_mode(&gutter_target, window, cx);
                }),
            )
            .when(!id.is_empty(), |r| {
                r.child(
                    div()
                        .id((
                            ElementId::from("toggle-cell-collapse"),
                            SharedString::from(id.clone()),
                        ))
                        .role(gpui_kit::Role::Button)
                        .aria_label(if pull_active {
                            "Waiting for Google Drive pull to finish"
                        } else if cell_collapsed {
                            "Expand cell source"
                        } else {
                            "Fold cell source"
                        })
                        .size(px(22.))
                        .rounded(px(5.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(if cell_collapsed {
                            colors.accent
                        } else {
                            colors.muted
                        })
                        .when(pull_active, |el| el.opacity(0.45))
                        .when(!pull_active, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(colors.ink(0.09)).text_color(colors.foreground))
                        })
                        .tooltip(move |w, cx| {
                            Tooltip::new(if pull_active {
                                "Waiting for Google Drive pull to finish"
                            } else if cell_collapsed {
                                "Expand cell (zo)"
                            } else {
                                "Collapse cell (zc)"
                            })
                            .build(w, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when(!pull_active, |el| {
                            el.on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_cell_collapsed(&collapse_target, cx);
                            }))
                        })
                        .child(
                            Icon::new(if cell_collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .xsmall(),
                        )
                        .test_support(),
                )
            })
            .child(
                div()
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .when(selected || active || interrupt.is_some(), |badge| {
                        badge.bg(if selected {
                            colors.accent.opacity(0.24)
                        } else if interrupt.is_some() {
                            colors.accent.opacity(0.14)
                        } else {
                            colors.ink(0.07)
                        })
                    })
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(if interrupt.is_some() {
                        colors.accent
                    } else if active {
                        colors.foreground
                    } else {
                        colors.muted
                    })
                    .child(gutter_label),
            );
        if inherited {
            header_left = header_left.child(label("Inherited · Read only", colors.muted));
        } else if let Some(badge) = self.checkpoint_badge(&id) {
            let cell = id.clone();
            header_left = header_left.child(
                Button::new("checkpoint-badge")
                    .small()
                    .ghost()
                    .label(badge)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.branch_command(BranchCommand::Fork, cell.clone(), window, cx)
                    })),
            );
        }
        if !is_markdown && !deleted && !inherited {
            let run = id.clone();
            let pull_blocking = interrupt.is_none() && self.pending_destructive_pull.is_some();
            let (icon, title) = if interrupt.is_some() {
                (IconName::Square, "Interrupt cell")
            } else if pull_blocking {
                (IconName::Play, "Waiting for Google Drive pull to finish")
            } else {
                (IconName::Play, "Run cell (⇧↩ or ⌘↩)")
            };
            header_left = header_left.child(
                icon_button("run", icon, title)
                    .disabled(pull_blocking)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(id) = &interrupt {
                            this.command(Request::Interrupt { id: id.clone() }, window, cx);
                        } else {
                            this.run_cell(&run, window, cx);
                        }
                    })),
            );
        }
        if is_sql && !inherited {
            let active_conn = sql_connection.clone().unwrap_or_else(|| "local".to_owned());
            let sql_cell_id = id.clone();
            let weak_sql = cx.weak_entity();
            header_left = header_left
                .child(
                    div()
                        .id((ElementId::from("sql-badge"), SharedString::from(id.clone())))
                        .test_support()
                        .px(px(5.))
                        .py(px(1.))
                        .bg(colors.accent.opacity(0.14))
                        .font_family(mono.clone())
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.accent)
                        .child("SQL"),
                )
                .child(
                    div()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            Button::new((
                                ElementId::from("sql-conn-picker"),
                                SharedString::from(id.clone()),
                            ))
                            .small()
                            .ghost()
                            .h(px(20.))
                            .px(px(5.))
                            .rounded(px(9.))
                            .border_1()
                            .border_color(colors.stroke())
                            .bg(colors.ink(0.04))
                            .dropdown_caret(true)
                            .disabled(pull_active)
                            .label(format!("@{active_conn}"))
                            .tooltip(if pull_active {
                                "Waiting for Google Drive pull to finish"
                            } else {
                                "SQL connection"
                            })
                            .dropdown_menu_with_anchor(
                                gpui_kit::Anchor::TopLeft,
                                move |menu, _, _| {
                                    sql_connections.iter().fold(menu, |menu, name| {
                                        let is_cur = *name == active_conn;
                                        let cid = sql_cell_id.clone();
                                        let conn_val = name.clone();
                                        let wk = weak_sql.clone();
                                        menu.item(
                                            PopupMenuItem::new(if is_cur {
                                                format!("✓ @{name}")
                                            } else {
                                                format!("@{name}")
                                            })
                                            .on_click(move |_, window, cx| {
                                                let _ = wk.update(cx, |this, cx| {
                                                    this.set_sql_connection(
                                                        cid.clone(),
                                                        conn_val.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                        )
                                    })
                                },
                            ),
                        ),
                );
            if let Some(into_input) = self
                .sql_into_edit
                .as_ref()
                .filter(|edit| edit.cell_id == id)
                .map(|edit| edit.input.clone())
            {
                header_left = header_left.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.muted)
                                .child("→"),
                        )
                        .child(
                            div().w(px(90.)).child(
                                Input::new(&into_input)
                                    .small()
                                    .bg(colors.surface)
                                    .aria_label("SQL target variable"),
                            ),
                        ),
                );
            } else {
                let edit_cell_id = id.clone();
                let current_into = sql_into.clone();
                let chip_text = match sql_into.as_deref().filter(|s| !s.is_empty()) {
                    Some(var) => format!("→ {var}"),
                    None => "→ var".to_owned(),
                };
                let has_into = sql_into.as_deref().is_some_and(|s| !s.is_empty());
                header_left = header_left.child(
                    div()
                        .id((
                            ElementId::from("sql-into-chip"),
                            SharedString::from(id.clone()),
                        ))
                        .h(px(20.))
                        .px(px(6.))
                        .flex()
                        .items_center()
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.hairline())
                        .bg(colors.ink(0.04))
                        .font_family(mono.clone())
                        .text_size(px(10.))
                        .text_color(if has_into {
                            colors.foreground
                        } else {
                            colors.muted
                        })
                        .when(pull_active, |el| el.opacity(0.45))
                        .when(!pull_active, |el| {
                            el.cursor_pointer().hover(|s| {
                                s.bg(colors.ink(0.09))
                                    .border_color(colors.stroke())
                                    .text_color(colors.foreground)
                            })
                        })
                        .tooltip(move |w, cx| {
                            Tooltip::new(if pull_active {
                                "Waiting for Google Drive pull to finish"
                            } else {
                                "Assign query result to Python variable"
                            })
                            .build(w, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when(!pull_active, |el| {
                            el.on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.start_edit_sql_into(
                                    &edit_cell_id,
                                    current_into.as_deref(),
                                    window,
                                    cx,
                                );
                            }))
                        })
                        .child(chip_text),
                );
            }
        }
        if showing_previous && !compact {
            header_left = header_left.child(label("Previous result", colors.muted));
        }
        if is_stale {
            header_left = header_left.child(
                div()
                    .id((
                        ElementId::from("stale-output-dot"),
                        SharedString::from(id.clone()),
                    ))
                    .flex_shrink_0()
                    .child(label("Earlier code", colors.warning))
                    .tooltip(|w, cx| Tooltip::new("Source edited since last run").build(w, cx)),
            );
        }
        if is_saved_session {
            header_left = header_left.child(
                div()
                    .px(px(4.))
                    .py(px(1.))
                    .rounded_full()
                    .bg(colors.ink(0.05))
                    .font_family(mono.clone())
                    .text_size(px(10.))
                    .text_color(colors.muted)
                    .child("saved"),
            );
        }
        if let Some(ms) = elapsed_label {
            header_left = header_left.child(
                div()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(colors.muted)
                    .truncate()
                    .child(ms),
            );
        }
        if let Some((has_err, errs, warns, tip)) = &diag_info {
            let badge_color = if *has_err {
                colors.danger
            } else {
                colors.warning
            };
            let diag_label = match (*errs, *warns) {
                (e, w) if e > 0 && w > 0 => format!("E:{e} W:{w}"),
                (e, _) if e > 0 => format!("E:{e}"),
                (_, w) if w > 0 => format!("W:{w}"),
                _ => "LSP".to_owned(),
            };
            let tip_text = tip.clone();
            header_left = header_left.child(
                div()
                    .id((
                        ElementId::from("lsp-diag-badge"),
                        SharedString::from(id.clone()),
                    ))
                    .px(px(5.))
                    .py(px(1.))
                    .bg(badge_color.opacity(0.14))
                    .font_family(mono.clone())
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(badge_color)
                    .tooltip(move |w, cx| Tooltip::new(tip_text.clone()).build(w, cx))
                    .child(diag_label),
            );
        }
        if !hint.is_empty() {
            header_left = header_left.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if active && self.pending_delete {
                        colors.warning.opacity(0.14)
                    } else if focused {
                        colors.accent.opacity(0.10)
                    } else {
                        colors.ink(0.05)
                    })
                    .text_size(px(11.))
                    .text_color(if active && self.pending_delete {
                        colors.warning
                    } else if focused {
                        colors.foreground
                    } else {
                        colors.muted
                    })
                    .child(hint),
            );
        }
        let plain_markdown_preview =
            is_markdown && !markdown_editing && !active && !focused && !cell_collapsed;
        let (header, preview_tools) = if plain_markdown_preview {
            (None, Some(tools))
        } else {
            (
                Some(
                    row()
                        .h(px(PANE_HEADER_HEIGHT))
                        .pl(px(16.))
                        .pr(px(PANE_INSET))
                        .justify_between()
                        .child(header_left)
                        .child(tools),
                ),
                None,
            )
        };
        let has_output_well = run_summary.is_some()
            || output.is_some()
            || output_collapsed && output_copy_range.is_some()
            || has_activity
            || stdin_bar.is_some();
        let output_copy_range = output_copy_range.filter(|range| self.has_cell_output_text(range));
        let output_toggle_id = id.clone();
        let output_clear_id = id.clone();
        let edits = self.render_edits(&id, window, cx);
        let completion_popover = (!cell_collapsed && active)
            .then(|| self.render_completion_popover(&id, colors, cx))
            .flatten();
        let hover_popup = (!cell_collapsed && active)
            .then(|| self.render_hover_popup(&id, colors, cx))
            .flatten();
        let colab_form = (!cell_collapsed)
            .then(|| self.colab_form_for_cell(&id, cx))
            .flatten();
        let colab_form_mode = colab_form
            .as_ref()
            .map(|form| self.colab_forms.effective_mode(&id, form));
        let show_code_editor =
            colab_form_mode != Some(turbobook::colab_forms::FormDisplayMode::Form);
        let colab_form_card = colab_form
            .as_ref()
            .zip(colab_form_mode)
            .map(|(form, mode)| self.render_colab_form_card(&id, form, mode, colors, window, cx));
        let diag_rail_color = diag_info.as_ref().map(|(has_err, _, _, _)| {
            if *has_err {
                colors.danger
            } else {
                colors.warning
            }
        });
        let card = column()
            .relative()
            .gap_0()
            .min_w_0()
            .border_b_1()
            .border_color(colors.stroke())
            .when(active || selected, |cell| {
                cell.bg(colors.accent.opacity(if selected {
                    0.10
                } else if colors.dark {
                    0.055
                } else {
                    0.035
                }))
            })
            .when(!active && !selected, |cell| {
                cell.hover(|s| s.bg(colors.ink(0.018)))
            })
            .children(header)
            .children(colab_form_card)
            .when(show_code_editor, |card| {
                card.child(
                    div()
                        .flex()
                        .items_start()
                        .when(cell_collapsed, |body| body.py_0())
                        .when(
                            !cell_collapsed && is_markdown && !markdown_editing,
                            |body| body.px_2().py_1(),
                        )
                        .child(code)
                        .children(preview_tools.map(|t| div().pt_1().child(t))),
                )
            })
            .when(
                completion_popover.is_some() || hover_popup.is_some(),
                |card| {
                    card.child(
                        column()
                            .px_3()
                            .pb_2()
                            .gap(px(4.))
                            .children(completion_popover)
                            .children(hover_popup),
                    )
                },
            )
            .when(has_body, |card| card.child(div().px_3().pb_2().child(body)))
            .when(
                has_output_well && (!compact || stdin_bar.is_some()),
                |card| {
                    if output_collapsed && stdin_bar.is_none() {
                        let clear_collapsed_id = id.clone();
                        card.child(
                            row()
                                .h(px(24.))
                                .pr_3()
                                .border_t_1()
                                .border_color(colors.hairline())
                                .bg(colors.ink(if colors.dark { 0.02 } else { 0.014 }))
                                .child(
                                    output_button(
                                        (
                                            ElementId::from("toggle-output-collapse"),
                                            SharedString::from(id.clone()),
                                        ),
                                        if pull_active {
                                            "Waiting for Google Drive pull to finish"
                                        } else {
                                            "Expand output"
                                        },
                                        colors,
                                    )
                                    .role(gpui_kit::Role::DisclosureTriangle)
                                    .aria_expanded(false)
                                    .h_full()
                                    .flex()
                                    .flex_1()
                                    .items_center()
                                    .px_3()
                                    .gap(px(5.))
                                    .when(pull_active, |el| el.opacity(0.45).cursor_default())
                                    .when(!pull_active, |el| {
                                        el.hover(|s| s.bg(colors.ink(0.05))).on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.toggle_output_collapsed(&output_toggle_id, cx);
                                            },
                                        ))
                                    })
                                    .child(
                                        div()
                                            .text_color(colors.muted)
                                            .child(Icon::new(IconName::ChevronRight).xsmall()),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_size(px(11.))
                                            .text_color(colors.muted)
                                            .child("Output hidden"),
                                    )
                                    .test_support(),
                                )
                                .when(!id.is_empty(), |bar| {
                                    bar.child(
                                        output_button(
                                            (
                                                ElementId::from("clear-collapsed-output"),
                                                SharedString::from(id.clone()),
                                            ),
                                            "Clear output",
                                            colors,
                                        )
                                        .px(px(4.))
                                        .py(px(1.))
                                        .font_family(mono.clone())
                                        .text_size(px(10.))
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.09)).text_color(colors.foreground)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.clear_outputs(
                                                Some(clear_collapsed_id.clone()),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child("Clear"),
                                    )
                                }),
                        )
                    } else {
                        card.child(
                            column()
                                .relative()
                                .min_w_0()
                                .gap(px(6.))
                                .pl(px(SOURCE_INSET))
                                .pr(px(PANE_INSET))
                                .py_2()
                                .border_t_1()
                                .border_color(colors.hairline())
                                .bg(colors.ink(if colors.dark { 0.02 } else { 0.014 }))
                                .child(
                                    div()
                                        .absolute()
                                        .left(px(20.))
                                        .top(px(9.))
                                        .text_xs()
                                        .text_color(colors.muted)
                                        .child("↳"),
                                )
                                .child(
                                    row()
                                        .gap(px(2.))
                                        .self_end()
                                        .p(px(1.))
                                        .rounded(px(9.))
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .bg(colors.overlay)
                                        .when_some(output_copy_range, |bar, copy_range| {
                                            bar.child(
                                                output_button(
                                                    (
                                                        ElementId::from("copy-cell-output"),
                                                        SharedString::from(id.clone()),
                                                    ),
                                                    "Copy output text",
                                                    colors,
                                                )
                                                .size(px(18.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_color(colors.muted)
                                                .hover(|s| {
                                                    s.bg(colors.ink(0.09))
                                                        .text_color(colors.foreground)
                                                })
                                                .tooltip(|w, cx| {
                                                    Tooltip::new("Copy output text").build(w, cx)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(text) =
                                                        this.copy_cell_output_text(&copy_range)
                                                    {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(text),
                                                        );
                                                    }
                                                }))
                                                .child(Icon::new(IconName::Copy).size(px(11.)))
                                                .test_support(),
                                            )
                                        })
                                        .child(
                                            output_button(
                                                (
                                                    ElementId::from("toggle-output-collapse"),
                                                    SharedString::from(id.clone()),
                                                ),
                                                if pull_active {
                                                    "Waiting for Google Drive pull to finish"
                                                } else {
                                                    "Collapse output"
                                                },
                                                colors,
                                            )
                                            .role(gpui_kit::Role::DisclosureTriangle)
                                            .aria_expanded(true)
                                            .size(px(18.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(colors.muted)
                                            .when(pull_active, |el| {
                                                el.opacity(0.45).cursor_default()
                                            })
                                            .when(!pull_active, |el| {
                                                el.hover(|s| {
                                                    s.bg(colors.ink(0.09))
                                                        .text_color(colors.foreground)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_output_collapsed(
                                                        &output_toggle_id,
                                                        cx,
                                                    );
                                                }))
                                            })
                                            .tooltip(move |w, cx| {
                                                Tooltip::new(if pull_active {
                                                    "Waiting for Google Drive pull to finish"
                                                } else {
                                                    "Collapse output"
                                                })
                                                .build(w, cx)
                                            })
                                            .child(Icon::new(IconName::ChevronDown).xsmall())
                                            .test_support(),
                                        )
                                        .when(!id.is_empty(), |bar| {
                                            bar.child(
                                                output_button(
                                                    (
                                                        ElementId::from("clear-cell-output"),
                                                        SharedString::from(id.clone()),
                                                    ),
                                                    "Clear output",
                                                    colors,
                                                )
                                                .size(px(18.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_color(colors.muted)
                                                .hover(|s| {
                                                    s.bg(colors.danger.opacity(0.14))
                                                        .text_color(colors.danger)
                                                })
                                                .tooltip(|w, cx| {
                                                    Tooltip::new("Clear output").build(w, cx)
                                                })
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.clear_outputs(
                                                            Some(output_clear_id.clone()),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child(Icon::new(IconName::Close).size(px(11.))),
                                            )
                                        }),
                                )
                                .children(run_summary)
                                .children(output)
                                .children(stdin_bar)
                                .when(has_activity, |well| well.child(activity)),
                        )
                    }
                },
            )
            .when(edits.is_some(), |card| {
                card.child(column().px_3().pb_2().children(edits))
            })
            .when_some(
                diag_rail_color.or_else(|| (active || selected).then_some(colors.accent)),
                |cell, rail| {
                    cell.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(2.))
                            .bg(rail.opacity(0.85)),
                    )
                },
            );
        let is_last = index + 1 == self.rows.len();
        let show_add_bar = is_last && self.connected() && self.state.is_some();
        div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .when(is_last, |cell| cell.pb(px(SPACE)))
            .child(
                div()
                    .id((ElementId::from("cell"), SharedString::from(id.clone())))
                    .group(group)
                    .track_focus(&self.fields[&id].focus)
                    .w_full()
                    .child(card),
            )
            .when(show_add_bar, |container| {
                container.child(
                    div()
                        .w_full()
                        .px_3()
                        .pt_2()
                        .pb_4()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(
                            Button::new("add-code-cell")
                                .small()
                                .ghost()
                                .h(px(26.))
                                .px(px(10.))
                                .rounded(px(9.))
                                .border_1()
                                .border_color(colors.hairline())
                                .icon(IconName::Plus)
                                .label("Code")
                                .tooltip("Add Code Cell")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_cell_with_kind(None, CellKind::Code, window, cx);
                                })),
                        )
                        .child(
                            Button::new("add-markdown-cell")
                                .small()
                                .ghost()
                                .h(px(26.))
                                .px(px(10.))
                                .rounded(px(9.))
                                .border_1()
                                .border_color(colors.hairline())
                                .icon(IconName::Plus)
                                .label("Markdown")
                                .tooltip("Add Markdown Cell")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_cell_with_kind(None, CellKind::Markdown, window, cx);
                                })),
                        )
                        .child(
                            Button::new("add-sql-cell")
                                .small()
                                .ghost()
                                .h(px(26.))
                                .px(px(10.))
                                .rounded(px(9.))
                                .border_1()
                                .border_color(colors.hairline())
                                .icon(IconName::Plus)
                                .label("SQL")
                                .tooltip("Add SQL Cell")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_cell_with_kind(None, CellKind::Sql, window, cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_activity(
        &mut self,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(state) = self.state.as_ref() else {
            return div();
        };
        let mut section = div().flex().flex_col().flex_1().min_h_0();
        if let Some(pause) = &state.pause {
            let run = self.runs.get(&pause.run).map(|view| &view.run);
            let cell = run
                .and_then(|run| run.cell.as_deref())
                .filter(|id| self.rows.get(self.row(id)).is_some_and(|row| row == id));
            let text = match pause.reason {
                PauseReason::SourceChanged => "Cell changed while waiting to run",
                PauseReason::RunFailed => "Queue paused after a failed or interrupted run",
                PauseReason::WorkerLost => "Python disconnected",
            };
            let mut banner = column().p_3().bg(colors.warning.opacity(0.09));
            if pause.reason == PauseReason::SourceChanged && cell.is_none() {
                banner = banner.child(source_change(run, pause, None, colors, cx));
            } else {
                banner = banner.child(label(text, colors.warning));
                if pause.reason == PauseReason::WorkerLost || cell.is_none() {
                    banner = banner.child(row().child(command_button(
                        "resume-activity",
                        "Resume Queue",
                        Request::Resume {
                            pause: pause.id.clone(),
                        },
                        cx,
                    )));
                } else if let Some(id) = cell {
                    let id = id.to_owned();
                    banner = banner.child(row().child(make_button(
                        "show-paused-cell",
                        "Show Cell",
                        move |this, window, cx| this.reveal_notebook_cell(&id, window, cx),
                        cx,
                    )));
                }
            }
            section = section.child(banner);
        }
        section = section.children(self.render_edit_activity(window, cx));
        let selected = self.selected_activity_run().cloned();
        let entity = cx.weak_entity();
        let content = list(self.activity_scroll.clone(), move |index, _, cx| {
            entity
                .update(cx, |this, cx| {
                    this.render_activity_item(index, Colors::from(cx), cx)
                })
                .unwrap_or_else(|_| div().into_any_element())
        })
        .flex_1()
        .min_h_0()
        .w_full();
        section
            .when(self.activity_rows.is_empty(), |section| {
                section.when(selected.is_none(), |section| {
                    section.child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .px_4()
                            .child(
                                div()
                                    .size(px(28.))
                                    .bg(colors.ink(0.05))
                                    .rounded(px(9.))
                                    .border_1()
                                    .border_color(colors.stroke())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(colors.muted)
                                    .child(Icon::new(IconName::Play).xsmall()),
                            )
                            .child(div().text_xs().text_color(colors.muted).child("No runs"))
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(9.))
                                    .border_1()
                                    .border_color(colors.stroke())
                                    .bg(colors.ink(0.03))
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_size(px(10.))
                                    .text_color(colors.muted)
                                    .child("⇧↩"),
                            ),
                    )
                })
            })
            .when(!self.activity_rows.is_empty(), |section| {
                section.child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .py_1()
                        .child(content),
                )
            })
            .children(selected.map(|id| self.run_detail(&id, colors, window, cx)))
    }

    fn selected_activity_run(&self) -> Option<&String> {
        self.shell.selected_run.as_ref().filter(|id| {
            self.runs.contains_key(*id)
                || self
                    .state
                    .as_ref()
                    .is_some_and(|state| state.unknown_runs.contains(id))
        })
    }

    fn run_title(&self, run: &Run) -> String {
        match run.cell.as_ref() {
            None => "Explore experiment".into(),
            Some(id) => {
                if self.cell(id).is_some() {
                    format!("Cell {}", self.row(id) + 1)
                } else {
                    "Deleted cell".into()
                }
            }
        }
    }

    fn render_activity_item(
        &self,
        index: usize,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = self.activity_rows[index].clone();
        let view = &self.runs[&id];
        let run = &view.run;
        let selected = self.selected_activity_run() == Some(&id);
        let title = self.run_title(run);
        let actor = self.actor_label(&run.actor, view.kind);
        let status = run_status(run);
        let dot_color = match run.outcome {
            Some(Outcome::Succeeded) => colors.success,
            Some(Outcome::Failed) => colors.danger,
            Some(Outcome::Interrupted | Outcome::Unknown) => colors.warning,
            Some(Outcome::Canceled) => colors.muted,
            None if run.started => colors.accent,
            None => colors.ink(0.35),
        };
        let duration = run.duration_ms.map(format_duration);
        let snippet: Option<String> = run
            .source
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(60).collect());
        let text = actor.map_or_else(
            || format!("{title} · {status}"),
            |actor| format!("{title} · {actor} · {status}"),
        );
        div()
            .px_2()
            .py(px(1.))
            .child(
                Button::new((
                    ElementId::from("activity-run"),
                    SharedString::from(id.clone()),
                ))
                .ghost()
                .w_full()
                .h(px(48.))
                .justify_start()
                .accessibility_label(text)
                .toggled(selected)
                .when(selected, |button| button.bg(colors.plate_fill(true)))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            row()
                                .gap(px(6.))
                                .justify_between()
                                .child(
                                    row()
                                        .gap(px(6.))
                                        .min_w_0()
                                        .child(
                                            div()
                                                .size(px(6.))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(dot_color),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(colors.foreground)
                                                .truncate()
                                                .child(title),
                                        ),
                                )
                                .child(
                                    row()
                                        .gap(px(4.))
                                        .flex_shrink_0()
                                        .children(duration.map(|ms| {
                                            div()
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_size(px(10.))
                                                .text_color(colors.muted)
                                                .child(ms)
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(colors.muted)
                                                .child(status),
                                        ),
                                ),
                        )
                        .child(
                            row()
                                .gap(px(6.))
                                .min_w_0()
                                .children(snippet.map(|line| {
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .truncate()
                                        .child(line)
                                }))
                                .children(actor.map(|actor| {
                                    div()
                                        .flex_shrink_0()
                                        .px(px(5.))
                                        .bg(colors.ink(0.06))
                                        .text_size(px(10.))
                                        .text_color(colors.muted)
                                        .child(actor)
                                })),
                        ),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.shell.selected_run =
                        (this.shell.selected_run.as_ref() != Some(&id)).then(|| id.clone());
                    cx.notify();
                })),
            )
            .into_any_element()
    }

    pub(crate) fn experiment_result(
        &mut self,
        id: &str,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let range = self.runs.get(id)?.outputs.clone();
        if range.count == 0 {
            return None;
        }
        let view = self.output(&range, window, cx);
        Some(self.render_experiment_outputs(&range, view, colors, window, cx))
    }

    pub(crate) fn render_experiment_outputs(
        &mut self,
        range: &OutputRange,
        view: OutputView,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        output_list(self, range, view, Pane::Activity, None, colors, window, cx).into_any_element()
    }

    pub(crate) fn run_detail_contents(
        &self,
        view: &RunView,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Div {
        column()
            .child(self.run_summary(view, Pane::Activity, colors, cx))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.hairline())
                    .bg(colors.ink(if colors.dark { 0.03 } else { 0.025 }))
                    .child(output_text(view.run.source.clone(), colors, cx)),
            )
    }

    pub(crate) fn run_detail(
        &mut self,
        id: &str,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let closer = (self.shell.tab == PaneTab::Activity).then(|| {
            dismiss_button("close-run-details", "Close run details").on_click(cx.listener(
                |this, _, _, cx| {
                    this.shell.selected_run = None;
                    cx.notify();
                },
            ))
        });
        let Some(view) = self.runs.get(id) else {
            return column()
                .p_3()
                .border_t_1()
                .border_color(colors.stroke())
                .bg(colors.card_fill(false))
                .child(
                    row()
                        .justify_between()
                        .child(label("Previous run", colors.foreground))
                        .children(closer),
                )
                .child(label(
                    "Outcome unknown. Check the effects of this run before you run it again.",
                    colors.warning,
                ))
                .child(row().child(self.details_button(
                    "run-result-details",
                    "Run technical details",
                    format!("Run ID: {id}"),
                    cx,
                )))
                .into_any_element();
        };
        let keep = view.run.cell.is_none()
            && matches!(
                view.run.outcome,
                Some(Outcome::Succeeded | Outcome::Failed | Outcome::Interrupted)
            );
        let outputs = view.outputs.clone();
        let expired_activity_output = self.is_run_output_expired(id);
        let fallback_activity_outputs = if expired_activity_output {
            view.run
                .cell
                .as_deref()
                .and_then(|cell_id| self.cell_fallback_range_for_run(cell_id, id))
        } else {
            None
        };
        let header = self.run_title(&view.run);
        let body = column()
            .flex_shrink_0()
            .child(
                row()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.foreground)
                            .child(header),
                    )
                    .children(closer),
            )
            .child(self.run_detail_contents(view, colors, cx))
            .when(outputs.count != 0, |detail| {
                if let Some(fallback) = fallback_activity_outputs {
                    let view = self.output(&fallback, window, cx);
                    detail.child(output_list(
                        self,
                        &fallback,
                        view,
                        Pane::Activity,
                        None,
                        colors,
                        window,
                        cx,
                    ))
                } else if expired_activity_output {
                    detail.child(label(
                        crate::notebook::EXPIRED_RUN_OUTPUT_MESSAGE,
                        colors.muted,
                    ))
                } else {
                    let view = self.output(&outputs, window, cx);
                    detail.child(output_list(
                        self,
                        &outputs,
                        view,
                        Pane::Activity,
                        None,
                        colors,
                        window,
                        cx,
                    ))
                }
            })
            .when(keep, |detail| {
                detail.child(row_button_keep(
                    id.to_owned(),
                    self.pending_destructive_pull.is_some(),
                    cx,
                ))
            });
        self.run_detail_container(id, body, colors, window)
    }

    pub(crate) fn run_detail_container(
        &self,
        id: &str,
        body: Div,
        colors: Colors,
        window: &Window,
    ) -> AnyElement {
        div()
            .id((
                ElementId::from("activity-detail"),
                SharedString::from(id.to_owned()),
            ))
            .max_h(window.viewport_size().height * 0.48)
            .overflow_y_scroll()
            .flex_shrink_0()
            .p_3()
            .border_t_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(body)
            .into_any_element()
    }

    pub(crate) fn pick_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let result = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Project Folder".into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(result) = result.await else { return };
            let _ = weak.update_in(cx, |this, window, cx| match result {
                Ok(Some(paths)) => {
                    if let Some(path) = paths.into_iter().next() {
                        if let Some(workspace) =
                            this.workspace.as_ref().and_then(WeakEntity::upgrade)
                        {
                            window.defer(cx, move |window, cx| {
                                workspace.update(cx, |ws, cx| {
                                    ws.add_project_folder(path, window, cx);
                                });
                            });
                        } else {
                            this.select_project(path, window, cx);
                        }
                    }
                }
                Err(e) => {
                    this.message = Some(e.to_string());
                    cx.notify();
                }
                Ok(None) => {}
            });
        })
        .detach();
    }

    fn compact_kernel_label(&self) -> String {
        let Some(state) = &self.state else {
            return "Disconnected".to_owned();
        };
        if let Some(mut colab_label) = state.backend.display_label() {
            if state.active.is_some() {
                colab_label.push_str(" · Running");
            }
            return colab_label;
        }
        let version = state.python_version.as_deref().or_else(|| {
            self.discovered_pythons
                .iter()
                .find(|item| item.path == state.python)
                .map(|item| item.version.as_str())
        });
        let raw = interpreter_label(&state.python);
        let short = raw.strip_prefix("Python · ").unwrap_or(&raw);
        let mut label = if let Some(version) = version {
            if short.starts_with("python") || short == "Python" || short == version {
                format!("Python {version}")
            } else {
                format!("{short} · {version}")
            }
        } else if short == "python3" || short == "python" {
            "Python 3".to_owned()
        } else {
            short.to_owned()
        };
        if state.active.is_some() {
            label.push_str(" · Running");
        }
        label
    }

    fn kernel_pill(&self, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let connected = self.state.is_some() && self.connected();
        let active_cell = self.cell(&self.active).map(|cell| cell.id.clone());
        let active_colab_runtime = self
            .state
            .as_ref()
            .and_then(|s| s.backend.runtime_name())
            .map(str::to_owned);
        let is_colab = active_colab_runtime.is_some();
        let (dot_color, text) = if self.colab_loading {
            (colors.warning, "Colab…".to_owned())
        } else if self.connecting {
            (colors.warning, "Connecting…".to_owned())
        } else if !connected {
            (colors.danger, "Disconnected".to_owned())
        } else if let Some(state) = &self.state {
            let dot = if state.pause.is_some() {
                colors.warning
            } else if state.active.is_some() || is_colab {
                colors.accent
            } else {
                colors.success
            };
            (dot, self.compact_kernel_label())
        } else {
            (colors.danger, "Disconnected".to_owned())
        };
        let active_python = self
            .state
            .as_ref()
            .map(|state| state.python.clone())
            .unwrap_or_default();
        let discovered = self.discovered_pythons.clone();
        let colab_runtimes = self.colab_runtimes.clone();
        let colab_high_mem = crate::preferences::Preferences::current(cx).colab_high_mem;
        let weak = cx.weak_entity();
        Button::new("kernel-pill")
            .accessibility_id("kernel-pill")
            .small()
            .ghost()
            .h(px(24.))
            .px_2()
            .bg(colors.plate_fill(false))
            .rounded_full()
            .border_1()
            .border_color(if is_colab {
                colors.accent.opacity(0.55)
            } else {
                colors.stroke()
            })
            .dropdown_caret(true)
            .accessibility_label(format!("Kernel status: {text}"))
            .tooltip("Kernel, Python & Google Colab")
            .child(
                row()
                    .gap(px(6.))
                    .child(div().size(px(7.)).rounded_full().bg(dot_color))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.ink(0.9))
                            .max_w(px(176.))
                            .truncate()
                            .child(text),
                    ),
            )
            .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |menu, _, cx| {
                let pull_active = weak
                    .read_with(cx, |this, _| this.pending_destructive_pull.is_some())
                    .unwrap_or(false);
                let run_disabled = !connected || pull_active;
                let w1 = weak.clone();
                let w2 = weak.clone();
                let w3 = weak.clone();
                let w4 = weak.clone();
                let w5 = weak.clone();
                let w6 = weak.clone();
                let w7 = weak.clone();
                let above_cell = active_cell.clone();
                let below_cell = active_cell.clone();
                let has_cell = active_cell.is_some();
                let mut menu = menu
                    .item(
                        PopupMenuItem::new("Run All")
                            .disabled(run_disabled)
                            .on_click(move |_, window, cx| {
                                let _ = w1.update(cx, |this, cx| {
                                    this.run_range(RunScope::All, None, window, cx)
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new("Run Above")
                            .disabled(run_disabled || !has_cell)
                            .on_click(move |_, window, cx| {
                                let _ = w2.update(cx, |this, cx| {
                                    this.run_range(RunScope::Above, above_cell.clone(), window, cx)
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new("Run Below")
                            .disabled(run_disabled || !has_cell)
                            .on_click(move |_, window, cx| {
                                let _ = w3.update(cx, |this, cx| {
                                    this.run_range(RunScope::Below, below_cell.clone(), window, cx)
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("Restart Kernel")
                            .disabled(!connected)
                            .on_click(move |_, window, cx| {
                                let _ =
                                    w4.update(cx, |this, cx| this.restart_kernel(None, window, cx));
                            }),
                    )
                    .item({
                        let w_rra = weak.clone();
                        PopupMenuItem::new("Restart & Run All")
                            .disabled(run_disabled)
                            .on_click(move |_, window, cx| {
                                let _ = w_rra
                                    .update(cx, |this, cx| this.restart_and_run_all(window, cx));
                            })
                    })
                    .item(
                        PopupMenuItem::new("Clear Outputs")
                            .disabled(!connected)
                            .on_click(move |_, window, cx| {
                                let _ =
                                    w5.update(cx, |this, cx| this.clear_outputs(None, window, cx));
                            }),
                    )
                    .separator();

                let local = weak.clone();
                if active_colab_runtime.is_none() {
                    menu = menu.item(
                        PopupMenuItem::new("Local Python")
                            .disabled(!connected)
                            .on_click(move |_, window, cx| {
                                let _ = local.update(cx, |this, cx| {
                                    this.switch_backend(
                                        turbobook::colab::KernelTarget::Local { python: None },
                                        window,
                                        cx,
                                    )
                                });
                            }),
                    );
                }
                #[cfg(not(feature = "mac-app-store"))]
                {
                    let sandbox = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Local sandbox · No network")
                            .disabled(!connected)
                            .on_click(move |_, window, cx| {
                                let _ = sandbox.update(cx, |this, cx| {
                                    this.switch_backend(
                                        turbobook::colab::KernelTarget::Sandbox,
                                        window,
                                        cx,
                                    )
                                });
                            }),
                    );
                }
                // Google Colab section
                if let Some(current_rt) = active_colab_runtime.clone() {
                    let w_local = weak.clone();
                    let w_mount = weak.clone();
                    let w_up = weak.clone();
                    let w_down = weak.clone();
                    let w_term = weak.clone();
                    menu = menu
                        .item(PopupMenuItem::new("Switch to Local Python").on_click(
                            move |_, window, cx| {
                                let _ = w_local.update(cx, |this, cx| {
                                    this.switch_backend(
                                        turbobook::colab::KernelTarget::Local { python: None },
                                        window,
                                        cx,
                                    )
                                });
                            },
                        ))
                        .item(PopupMenuItem::new("Mount Google Drive Cell").on_click(
                            move |_, window, cx| {
                                let _ = w_mount.update(cx, |this, cx| {
                                    this.insert_mount_drive_cell(window, cx)
                                });
                            },
                        ))
                        .item(PopupMenuItem::new("Upload File to Colab…").on_click(
                            move |_, window, cx| {
                                let _ = w_up
                                    .update(cx, |this, cx| this.upload_file_to_colab(window, cx));
                            },
                        ))
                        .item(PopupMenuItem::new("Download from Colab…").on_click(
                            move |_, window, cx| {
                                let _ = w_down.update(cx, |this, cx| {
                                    this.open_colab_download_modal(window, cx)
                                });
                            },
                        ))
                        .item(PopupMenuItem::new("Terminate Colab Runtime").on_click(
                            move |_, window, cx| {
                                let rt = current_rt.clone();
                                let _ = w_term.update(cx, |this, cx| {
                                    this.terminate_colab_runtime(rt, window, cx)
                                });
                            },
                        ))
                        .separator();
                }

                for rt in colab_runtimes.iter().take(4) {
                    let is_active = active_colab_runtime.as_deref() == Some(rt.name.as_str());
                    let prefix = if is_active { "✓ " } else { "" };
                    let title = format!("{prefix}{} ({})", rt.label(), rt.short_id());
                    let rt_name = rt.name.clone();
                    let wk = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(title)
                            .disabled(!connected || is_active)
                            .on_click(move |_, window, cx| {
                                let target = turbobook::colab::KernelTarget::ColabExisting {
                                    runtime_name: rt_name.clone(),
                                };
                                let _ = wk
                                    .update(cx, |this, cx| this.switch_backend(target, window, cx));
                            }),
                    );
                }

                let shape = if colab_high_mem {
                    "SHAPE_HIGHMEM"
                } else {
                    "SHAPE_STANDARD"
                };
                for (label, variant, accel) in [
                    ("Colab · New CPU", "VARIANT_CPU", "NONE"),
                    ("Colab · New T4 GPU", "VARIANT_GPU", "T4"),
                    ("Colab · New L4 GPU", "VARIANT_GPU", "L4"),
                    ("Colab · New A100 GPU", "VARIANT_GPU", "A100"),
                    ("Colab · New H100 GPU", "VARIANT_GPU", "H100"),
                    ("Colab · New TPU v5e1", "VARIANT_TPU", "v5e1"),
                ] {
                    let wk = weak.clone();
                    menu = menu.item(PopupMenuItem::new(label).disabled(!connected).on_click(
                        move |_, window, cx| {
                            let target = turbobook::colab::KernelTarget::ColabNew {
                                variant: variant.to_owned(),
                                accelerator: accel.to_owned(),
                                shape: shape.to_owned(),
                            };
                            let _ =
                                wk.update(cx, |this, cx| this.switch_backend(target, window, cx));
                        },
                    ));
                }

                let w_refresh_rt = weak.clone();
                menu = menu
                    .item(PopupMenuItem::new("Refresh Colab Runtimes").on_click(
                        move |_, window, cx| {
                            let _ = w_refresh_rt
                                .update(cx, |this, cx| this.refresh_colab_runtimes(window, cx));
                        },
                    ))
                    .item(
                        PopupMenuItem::new("Colab Settings…").on_click(move |_, _, cx| {
                            cx.defer(crate::appearance::open_colab_settings)
                        }),
                    )
                    .separator();

                #[cfg(not(feature = "mac-app-store"))]
                {
                    if !discovered.is_empty() {
                        let active_canon = if active_python.as_os_str().is_empty() {
                            None
                        } else {
                            std::fs::canonicalize(&active_python).ok()
                        };
                        for item in discovered.iter().take(6) {
                            let is_active = !is_colab
                                && !active_python.as_os_str().is_empty()
                                && (active_python == item.path
                                    || active_canon.as_ref().is_some_and(|canon| {
                                        std::fs::canonicalize(&item.path)
                                            .is_ok_and(|other| &other == canon)
                                    }));
                            let prefix = if is_active { "✓ " } else { "" };
                            let title = format!("{prefix}Python {} · {}", item.version, item.label);
                            let target = item.path.clone();
                            let wk = weak.clone();
                            menu = menu.item(PopupMenuItem::new(title).on_click(
                                move |_, window, cx| {
                                    let path = target.clone();
                                    let _ = wk.update(cx, |this, cx| {
                                        this.restart_kernel(Some(path), window, cx)
                                    });
                                },
                            ));
                        }
                        menu = menu.separator();
                    }
                    menu = menu.item(PopupMenuItem::new("Switch Interpreter…").on_click(
                        move |_, window, cx| {
                            let _ = w6.update(cx, |this, cx| this.switch_interpreter(window, cx));
                        },
                    ));
                }
                #[cfg(feature = "mac-app-store")]
                {
                    let _ = (&discovered, &active_python, is_colab, &w6);
                }
                menu.item(
                    PopupMenuItem::new("Session Details…").on_click(move |_, window, cx| {
                        let _ = w7.update(cx, |this, cx| this.session_details(window, cx));
                    }),
                )
            })
            .into_any_element()
    }

    fn render_content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = Colors::from(cx);
        if self.state.is_some() {
            self.prepare_scroll(cx);
            let anchor = self.take_layout_anchor();
            let entity = cx.weak_entity();
            let rows = list(self.scroll.clone(), move |index, window, cx| {
                entity
                    .update(cx, |this, cx| {
                        let cell = this.render_cell(index, Colors::from(cx), window, cx);
                        if let Some((target, y, bounds)) = anchor
                            && target == index
                        {
                            // Request the correction while GPUI can still lay out
                            // the list again, before the displaced frame is shown.
                            return div()
                                .w_full()
                                .child(cell)
                                .on_children_prepainted(move |children, window, _| {
                                    let delta = children[0].top() - y;
                                    if delta.abs() >= px(0.5) {
                                        let mut target = bounds;
                                        target.origin.y += delta;
                                        window.request_autoscroll(target);
                                    }
                                })
                                .into_any_element();
                        }
                        cell
                    })
                    .unwrap_or_else(|_| div().into_any_element())
            })
            .size_full();
            div()
                .relative()
                .size_full()
                .child(rows)
                .child(
                    div().absolute().inset_0().child(
                        gpui_kit::base::Scrollbar::vertical(&self.scroll)
                            .id("notebook-scrollbar")
                            .viewport_from_layout(),
                    ),
                )
                .into_any_element()
        } else if self.connecting {
            label("Opening notebook…", colors.muted)
                .size_full()
                .p_6()
                .into_any_element()
        } else {
            let mut content = column()
                .size_full()
                .p_6()
                .gap(px(10.))
                .child(label("No Python interpreter selected", colors.foreground));
            if !self.discovered_pythons.is_empty() {
                let mut found = row().flex_wrap().gap(px(8.));
                for (index, item) in self.discovered_pythons.iter().take(4).enumerate() {
                    let path = item.path.clone();
                    let title = format!("Use Python {} ({})", item.version, item.label);
                    found = found.child(make_button(
                        ("discovered-python", index),
                        title,
                        move |this, window, cx| this.connect(Some(path.clone()), window, cx),
                        cx,
                    ));
                }
                content = content.child(found);
            }
            content
                .child(
                    row()
                        .child(make_button(
                            "interpreter",
                            "Choose Python…",
                            |this, window, cx| this.pick_interpreter(window, cx),
                            cx,
                        ))
                        .child(make_button(
                            "interpreter-help",
                            "Help",
                            |this, window, cx| this.interpreter_help(window, cx),
                            cx,
                        )),
                )
                .into_any_element()
        }
    }
}

fn row_button_keep(id: String, pull_blocking: bool, cx: &mut Context<Notebook>) -> Div {
    row().child(
        make_button(
            "keep",
            "Keep as Cell",
            move |this, window, cx| this.keep_run_as_cell(id.clone(), window, cx),
            cx,
        )
        .disabled(pull_blocking)
        .when(pull_blocking, |btn| {
            btn.tooltip("Waiting for Google Drive pull to finish")
        }),
    )
}

pub(crate) struct NotebookContent {
    notebook: WeakEntity<Notebook>,
    _subscription: gpui_kit::Subscription,
}

impl Render for NotebookContent {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.notebook
            .update(cx, |notebook, cx| notebook.render_content(cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

impl Render for Notebook {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if (self.pending_delete || self.pending_yank || self.pending_fold)
            && !self.focus.is_focused(window)
        {
            self.pending_delete = false;
            self.pending_yank = false;
            self.pending_fold = false;
        }
        self.refresh_editing_mode(cx);
        self.check_layout_metrics(window, cx);
        #[cfg(feature = "scroll-benchmark")]
        self.start_scroll_benchmark(window, cx);
        self.bind_project(window, cx);
        let colors = Colors::from(cx);
        let connected = self.state.is_some() && self.connected();
        let pane_open = self.shell.pane_open;
        let navigator_pinned = Shell::navigator_pinned(window);
        let navigator_open = self.project_picker_open();
        self.activity = pane_open && self.shell.tab == PaneTab::Activity;
        let title = self.tab_title();
        let dirty = self.is_dirty();
        let agent_left = crate::preferences::AgentSide::on_left(cx);
        let panel_icon = |left, open| match (left, open) {
            (true, true) => IconName::PanelLeftClose,
            (true, false) => IconName::PanelLeftOpen,
            (false, true) => IconName::PanelRightClose,
            (false, false) => IconName::PanelRightOpen,
        };
        let project_toggle = icon_button(
            "project-picker-toggle",
            panel_icon(!agent_left, navigator_open),
            "Projects",
        )
        .accessibility_id("project-picker-toggle")
        .toggled(navigator_open)
        .tooltip("Projects (⌘B)")
        .on_click(cx.listener(|this, _, window, cx| this.show_project_picker(window, cx)));
        let agent_toggle = icon_button(
            "toggle-sidebar",
            panel_icon(agent_left, pane_open),
            "Turbobook Agent & Activity",
        )
        .accessibility_id("toggle-sidebar")
        .toggled(pane_open)
        .tooltip("Turbobook Agent & Activity (⌘⌥B)")
        .on_click(cx.listener(|this, _, window, cx| this.toggle_pane(window, cx)));
        let (left_toggle, right_toggle) = if agent_left {
            (agent_toggle, project_toggle)
        } else {
            (project_toggle, agent_toggle)
        };

        let title_strip: AnyElement = if let Some(workspace) =
            self.workspace.as_ref().and_then(WeakEntity::upgrade)
        {
            let tabs = workspace
                .read(cx)
                .visible_tabs_for(cx.entity().entity_id(), self, cx);
            let mut strip = div()
                .id("notebook-tabs")
                .role(gpui_kit::Role::TabList)
                .aria_label("Open notebooks")
                .flex()
                .items_center()
                .flex_1()
                .min_w_0()
                .gap(px(3.))
                .overflow_hidden();
            for tab in tabs {
                let ws_select = workspace.clone();
                let ws_mid = workspace.clone();
                let ws_close = workspace.clone();
                let tab_id = tab.id;
                let active_tab = tab.active;
                let tab_dirty = tab.dirty;
                let tab_running = tab.running;
                let tooltip_text = tab
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| tab.title.clone());
                let tab_label = if tab_dirty {
                    format!("{}, modified", tab.title)
                } else {
                    tab.title.clone()
                };
                strip = strip.child(
                    div()
                        .id(("workspace-tab", tab_id))
                        .role(gpui_kit::Role::Tab)
                        .aria_label(tab_label.clone())
                        .aria_selected(active_tab)
                        .focusable()
                        .tab_stop(true)
                        .focus_visible(|s| s.border_color(colors.accent))
                        .h(px(26.))
                        .min_w(px(72.))
                        .max_w(px(180.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .rounded(px(9.))
                        .border_1()
                        .border_color(if active_tab {
                            colors.stroke()
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .when(active_tab, |el| el.bg(colors.plate_fill(true)))
                        .when(!active_tab, |el| el.hover(|s| s.bg(colors.ink(0.06))))
                        .tooltip(move |w, cx| Tooltip::new(tooltip_text.clone()).build(w, cx))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Middle, move |_, window, cx| {
                            cx.stop_propagation();
                            ws_mid.update(cx, |ws, cx| ws.close_tab(tab_id, window, cx));
                        })
                        .on_click(move |_, window, cx| {
                            ws_select.update(cx, |ws, cx| ws.select_tab(tab_id, window, cx));
                        })
                        .child(if tab_running {
                            div()
                                .size(px(6.))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(colors.accent)
                                .into_any_element()
                        } else {
                            div()
                                .flex_shrink_0()
                                .text_color(if active_tab {
                                    colors.ink(0.72)
                                } else {
                                    colors.muted
                                })
                                .child(Icon::new(IconName::FileText).xsmall())
                                .into_any_element()
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(if active_tab {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if active_tab {
                                    colors.foreground
                                } else {
                                    colors.muted
                                })
                                .child(tab.title),
                        )
                        .when(tab_dirty, |tab| {
                            tab.child(
                                div()
                                    .size(px(6.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(colors.accent),
                            )
                        })
                        .child(
                            div()
                                .id(("tab-close", tab_id))
                                .role(gpui_kit::Role::Button)
                                .aria_label(format!("Close {tab_label}"))
                                .focusable()
                                .tab_stop(true)
                                .focus_visible(|s| s.bg(colors.accent.opacity(0.25)))
                                .size(px(16.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(colors.ink(0.12)).text_color(colors.foreground))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    ws_close.update(cx, |ws, cx| ws.close_tab(tab_id, window, cx));
                                })
                                .text_color(colors.muted)
                                .child(Icon::new(IconName::Close).xsmall()),
                        ),
                );
            }
            let ws_new = workspace.clone();
            strip = strip
                .child(
                    div()
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            icon_button("new-tab", IconName::Plus, "New Tab")
                                .tooltip("New Tab (⌘T)")
                                .on_click(move |_, window, cx| {
                                    ws_new.update(cx, |ws, cx| {
                                        ws.new_tab(None, None, window, cx);
                                    });
                                }),
                        ),
                )
                .child(div().flex_1().min_w(px(20.)));
            strip.into_any_element()
        } else {
            row()
                .flex_1()
                .min_w_0()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .child(title),
                )
                .when(dirty, |title| {
                    title.child(
                        div()
                            .id("dirty-dot")
                            .size(px(6.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(colors.accent)
                            .tooltip(|w, cx| Tooltip::new("Unsaved changes").build(w, cx)),
                    )
                })
                .child(div().flex_1().min_w(px(16.)))
                .into_any_element()
        };

        let mut right_controls = row()
            .flex_shrink_0()
            .gap(px(6.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        if let Some(drive_badge) = self.render_drive_badge(colors, cx) {
            right_controls = right_controls.child(drive_badge);
        }
        right_controls = right_controls.child(self.kernel_pill(colors, cx));
        if let Some(attention) = self.attention_control(cx) {
            right_controls = right_controls.child(attention);
        }
        right_controls = right_controls
            .child(div().w(px(1.)).h(px(14.)).mx(px(2.)).bg(colors.stroke()))
            .child(right_toggle);
        let bar = TitleBar::new()
            .h(px(TITLE_BAR_HEIGHT))
            .bg(colors.frame)
            .border_color(colors.stroke())
            .pr_3()
            .child(
                row()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(left_toggle),
                    )
                    .child(
                        div()
                            .w(px(1.))
                            .h(px(14.))
                            .flex_shrink_0()
                            .bg(colors.stroke()),
                    )
                    .child(title_strip),
            )
            .child(right_controls);
        let main = self
            .content_view
            .get_or_insert_with(|| {
                let notebook = cx.entity();
                cx.new(|cx| NotebookContent {
                    notebook: notebook.downgrade(),
                    _subscription: cx.observe(&notebook, |_, _, cx| cx.notify()),
                })
            })
            .clone();
        let pane = pane_open.then(|| {
            let run_count = self.activity_rows.len();
            let tabs = [
                (PaneTab::Threads, "Agent"),
                (PaneTab::Activity, "Activity"),
                (PaneTab::Vars, "Vars"),
                (PaneTab::Data, "Data"),
            ];
            let tab_text = crate::appearance::agent_text_size(11., cx);
            let segmented = tabs.into_iter().fold(
                row()
                    .flex_1()
                    .flex_wrap()
                    .min_w_0()
                    .gap(px(1.))
                    .p(px(2.))
                    .rounded(px(9.))
                    .bg(colors.ink(0.05)),
                |bar, (tab, name)| {
                    let active_tab = self.shell.tab == tab;
                    let show_count = tab == PaneTab::Activity && run_count > 0;
                    bar.child(
                        Button::new(name)
                            .small()
                            .ghost()
                            .h(tab_text + px(11.))
                            .px(px(6.))
                            .flex_shrink_0()
                            .when(active_tab, |b| b.bg(colors.plate_fill(true)))
                            .selected(active_tab)
                            .toggled(active_tab)
                            .accessibility_label(name)
                            .child(
                                row()
                                    .gap(px(3.))
                                    .child(
                                        div()
                                            .text_size(tab_text)
                                            .font_weight(if active_tab {
                                                FontWeight::MEDIUM
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if active_tab {
                                                colors.foreground
                                            } else {
                                                colors.muted
                                            })
                                            .child(name),
                                    )
                                    .when(show_count, |r| {
                                        r.child(
                                            div()
                                                .px(px(3.))
                                                .bg(colors.ink(0.08))
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_size(crate::appearance::agent_text_size(
                                                    10., cx,
                                                ))
                                                .text_color(colors.muted)
                                                .child(run_count.to_string()),
                                        )
                                    }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.shell.tab = tab;
                                if tab == PaneTab::Vars {
                                    this.maybe_refresh_variables(window, cx);
                                }
                                cx.notify();
                            })),
                    )
                },
            );
            let header = row()
                .gap_1()
                .min_h(px(PANE_HEADER_HEIGHT))
                .px(px(PANE_INSET))
                .py(px(4.))
                .border_b_1()
                .border_color(colors.stroke())
                .flex_shrink_0()
                .child(segmented)
                .child(
                    icon_button(
                        "session-details",
                        IconName::Info,
                        "Python technical details",
                    )
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, window, cx| this.session_details(window, cx))),
                )
                .child(
                    dismiss_button("close-right-panel", "Close Turbobook Agent & Activity")
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| this.close_pane(window, cx))),
                );
            let content = match self.shell.tab {
                PaneTab::Activity => self.render_activity(colors, window, cx).into_any_element(),
                PaneTab::Vars => self.render_variables_panel(colors, window, cx),
                PaneTab::Data => self.render_schema_panel(colors, window, cx),
                PaneTab::Threads => self.render_agent_detail(window, cx),
            };
            let right_resizing = self.shell.resizing == Some(SidebarResize::Right);
            let right_width = self.shell.effective_right_width(window);
            let focus = self
                .shell
                .pane_focus
                .get_or_insert_with(|| cx.focus_handle());
            div()
                .id("right-panel")
                .accessibility_id("right-panel")
                .role(gpui_kit::Role::Region)
                .aria_label("Turbobook Agent & Activity")
                .test_support()
                .track_focus(focus)
                .capture_key_down(cx.listener(
                    |this, event: &gpui_kit::KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" && !Shell::pane_pinned(window) {
                            this.close_pane(window, cx);
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    },
                ))
                .flex()
                .flex_col()
                .flex_shrink_0()
                .h_full()
                .w(right_width)
                .when(agent_left, |p| p.border_r_1())
                .when(!agent_left, |p| p.border_l_1())
                .border_color(colors.stroke())
                .bg(colors.frame)
                .when(Shell::pane_pinned(window), |pane| pane.relative())
                .when(!Shell::pane_pinned(window), |pane| {
                    pane.absolute()
                        .top_0()
                        .when(agent_left, |p| p.left_0())
                        .when(!agent_left, |p| p.right_0())
                        .occlude()
                        .bg(colors.overlay)
                        .shadow_md()
                })
                .child(header)
                .child(content)
                .child(
                    div()
                        .id("right-sidebar-resize-handle")
                        .accessibility_id("right-sidebar-resize-handle")
                        .test_support()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .when(agent_left, |p| p.right_0())
                        .when(!agent_left, |p| p.left_0())
                        .w(px(4.))
                        .cursor(gpui_kit::CursorStyle::ResizeLeftRight)
                        .when(right_resizing, |el| el.bg(colors.accent.opacity(0.45)))
                        .hover(|s| s.bg(colors.accent.opacity(0.35)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.shell.resizing = Some(SidebarResize::Right);
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
        });
        let navigator = navigator_open.then(|| self.render_project_picker(colors, window, cx));
        let (pinned, picker) = if navigator_pinned {
            (navigator, None)
        } else {
            (None, navigator)
        };
        let (inspector, floating) = if Shell::pane_pinned(window) {
            (pane.map(IntoElement::into_any_element), None)
        } else {
            (None, pane)
        };
        let (left, right) = if agent_left {
            (inspector, pinned)
        } else {
            (pinned, inspector)
        };
        let find_bar = self.render_find_bar(colors, cx);
        let palette = self.render_palette(colors, cx);
        let mut root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .text_color(colors.foreground)
            .when(self.shell.resizing.is_some(), |el| {
                el.cursor(gpui_kit::CursorStyle::ResizeLeftRight)
            })
            .on_mouse_move(cx.listener(Self::handle_sidebar_resize_move))
            .capture_any_mouse_up(cx.listener(|this, event: &gpui_kit::MouseUpEvent, _, cx| {
                if event.button == MouseButton::Left {
                    this.end_sidebar_resize(cx);
                }
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.end_sidebar_resize(cx)),
            )
            .track_focus(&self.focus)
            .capture_action(cx.listener(Self::source_enter))
            .capture_action(cx.listener(Self::source_move_up))
            .capture_action(cx.listener(Self::source_move_down))
            .capture_action(cx.listener(Self::source_tab))
            .capture_action(cx.listener(Self::source_escape))
            .capture_key_down(cx.listener(Self::keyboard))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_palette(PaletteMode::Commands, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenQuickOpen, window, cx| {
                this.open_palette(PaletteMode::QuickOpen, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenFind, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.open_find_bar(false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenFindReplace, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.open_find_bar(true, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindNext, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.find_next(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindPrevious, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.find_prev(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleOutline, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.show_outline(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SplitCellAtCursor, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.split_active_cell(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &MergeCellBelow, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.merge_active_cell_below(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SaveNotebookClean, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.save_clean(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ExportAsIpynb, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.export_as(ExportFormat::Ipynb, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ExportAsPy, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.export_as(ExportFormat::Py, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ExportAsMd, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.export_as(ExportFormat::Md, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ExportAsHtml, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.export_as(ExportFormat::Html, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &AskActiveAgent, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.ask_active_agent(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ShowSessionDetails, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.session_details(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RunAllCells, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.run_range(RunScope::All, None, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RestartKernel, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.restart_kernel(None, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RestartAndRunAll, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.restart_and_run_all(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ClearAllOutputs, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.clear_outputs(None, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleRightPane, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.toggle_pane(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ShowProjectAgents, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.show_project_picker(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenProject, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.pick_project(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SaveNotebook, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.save(false, false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SaveNotebookAs, window, cx| {
                if this.plot_lightbox.is_none() {
                    this.save(true, false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CloseNotebook, window, cx| {
                if this.ask_close(window, cx) {
                    window.remove_window();
                }
            }))
            .child(bar)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .children(left)
                    .child(
                        div()
                            .id("notebook-page")
                            .relative()
                            .role(gpui_kit::Role::Region)
                            .aria_label("Notebook")
                            .test_support()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .bg(colors.surface)
                            .child(main.cached(div().flex_1().min_h_0().w_full().style().clone()))
                            .children(find_bar),
                    )
                    .children(right)
                    .children(self.render_agent_prompt(window, cx))
                    .when(pane_open && !Shell::pane_pinned(window), |layout| {
                        layout.child(div().absolute().inset_0().occlude().on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.close_pane(window, cx)),
                        ))
                    })
                    .children(floating)
                    .children(picker),
            );
        let disconnected = self.state.is_some() && !self.connected() && !self.connecting;
        let status_recovery_error = self.status_probe_recovery_error.as_deref();
        let notice = self
            .message
            .as_deref()
            .filter(|msg| status_recovery_error != Some(*msg))
            .or_else(|| self.saved_notice());
        if disconnected || status_recovery_error.is_some() || notice.is_some() {
            root = root.child(
                column()
                    .gap_0()
                    .border_t_1()
                    .border_color(colors.stroke())
                    .bg(colors.frame)
                    .when(disconnected, |footer| {
                        footer.child(
                            row()
                                .px(px(SPACE))
                                .py_1()
                                .bg(colors.warning.opacity(0.09))
                                .child(label(
                                    if self.has_draft() {
                                        "Python disconnected. Reconnect to save or edit another cell."
                                    } else {
                                        "Python disconnected"
                                    },
                                    colors.warning,
                                ).flex_1().min_w_0())
                                .child(make_button(
                                    "reconnect",
                                    "Reconnect",
                                    |this, w, cx| this.connect(None, w, cx),
                                    cx,
                                )),
                        )
                    })
                    .children(status_recovery_error.map(|detail| {
                        row()
                            .id("status-recovery-banner")
                            .px(px(SPACE))
                            .py_1()
                            .bg(colors.warning.opacity(0.09))
                            .child(label(detail.to_owned(), colors.warning).flex_1().min_w_0())
                            .child(make_button(
                                "retry-status-recovery",
                                "Retry",
                                |this, w, cx| this.retry_resumed_status_recovery(w, cx),
                                cx,
                            ))
                    }))
                    .children(notice.map(|text| {
                        let color = if self.message.is_some() {
                            colors.danger
                        } else {
                            colors.foreground
                        };
                        row()
                            .px(px(SPACE))
                            .py_1()
                            .bg(color.opacity(0.07))
                            .child(label(text.to_owned(), color).flex_1().min_w_0())
                            .child(
                                dismiss_button("dismiss-notice", "Dismiss notice")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.dismiss_notice(cx)),
                                    ),
                            )
                    })),
            );
        }
        let cell_count = self.state.as_ref().map_or(0, |state| state.cells.len());
        let cell_label = if cell_count == 1 {
            "1 cell".to_owned()
        } else {
            format!("{cell_count} cells")
        };
        let py_version = self
            .state
            .as_ref()
            .and_then(|state| state.python_version.clone())
            .map(|ver| format!("Py {ver}"));
        let rss_label = self
            .state
            .as_ref()
            .and_then(|state| state.kernel_rss_bytes)
            .map(|bytes| format!("{:.0} MB", bytes as f64 / (1024.0 * 1024.0)));
        let status_mono = cx.theme().mono_font_family.clone();
        let cell_mode = self.focus.is_focused(window);
        let mode = if cell_mode {
            "CELL"
        } else if !self.active_cell_focus_handle(cx).is_focused(window) {
            ""
        } else if self.editing_mode == EditingMode::Standard {
            "EDIT"
        } else {
            match self.active_mode() {
                Mode::Insert => "INSERT",
                Mode::Visual => "VISUAL",
                Mode::Normal => "NORMAL",
                Mode::Other => "COMMAND",
            }
        };
        let status_bar = row()
            .h(px(30.))
            .px_3()
            .justify_between()
            .border_t_1()
            .border_color(colors.stroke())
            .bg(colors.frame)
            .flex_shrink_0()
            .child(
                row()
                    .gap(px(10.))
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .when(!mode.is_empty(), |left| {
                        left.child(
                            Button::new("keyboard-reference")
                                .small()
                                .ghost()
                                .accessibility_label("Notebook keyboard shortcuts")
                                .tooltip(if cell_mode {
                                    "Notebook keyboard shortcuts  ?"
                                } else {
                                    "Notebook keyboard shortcuts"
                                })
                                .text_color(colors.accent)
                                .child(div().text_size(px(11.)).child(
                                    if cell_mode && self.controls.anchor.is_some() {
                                        format!("{} CELLS · ?", self.selection().count())
                                    } else if cell_mode {
                                        format!("{mode} · ?")
                                    } else {
                                        format!("{mode} · Help")
                                    },
                                ))
                                .on_click(cx.listener(|book, _, w, cx| {
                                    book.inspect(Inspector::Keys, w, cx)
                                })),
                        )
                    })
                    .when_some(
                        self.state
                            .as_ref()
                            .and_then(|s| s.pause.as_ref())
                            .filter(|pause| pause.reason == PauseReason::RunFailed),
                        |mut left, pause| {
                            if let Some(cell) =
                                self.runs.get(&pause.run).and_then(|v| v.run.cell.clone())
                            {
                                left = left.child(make_button(
                                    "review-run-error",
                                    "Review error",
                                    move |book, w, cx| {
                                        book.inspect(Inspector::Output(cell.clone()), w, cx)
                                    },
                                    cx,
                                ));
                            }
                            left.child(command_button(
                                "resume-notebook",
                                "Resume",
                                Request::Resume {
                                    pause: pause.id.clone(),
                                },
                                cx,
                            ))
                        },
                    )
                    .when_some(
                        self.state
                            .as_ref()
                            .map(|s| s.pending.len())
                            .filter(|count| *count > 0),
                        |left, count| left.child(label(format!("{count} queued"), colors.muted)),
                    )
                    .when_some(
                        self.controls
                            .latest
                            .as_ref()
                            .filter(|id| self.cell(id).is_some()),
                        |left, id| {
                            let target = id.clone();
                            let status = self.result_status(id);
                            let index = self.row(id);
                            let arrow = if self.scroll.item_is_above_viewport(index) == Some(true) {
                                "↑ "
                            } else if self.scroll.item_is_below_viewport(index) == Some(true) {
                                "↓ "
                            } else {
                                ""
                            };
                            left.child(
                                Button::new("inspect-last-run")
                                    .small()
                                    .ghost()
                                    .accessibility_label("Inspect last run")
                                    .tooltip("Inspect last run  ⌘⌥↩")
                                    .text_color(if status == "Error" {
                                        colors.danger
                                    } else {
                                        colors.foreground
                                    })
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .child(format!("{arrow}{} · {status}  ⌘⌥↩", index + 1)),
                                    )
                                    .on_click(cx.listener(move |book, _, w, cx| {
                                        book.inspect(Inspector::Output(target.clone()), w, cx)
                                    })),
                            )
                        },
                    )
                    .when(connected, |left| {
                        left.child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(cell_label),
                        )
                    })
                    .when_some(py_version, |left, ver| {
                        left.child(
                            div()
                                .font_family(status_mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.muted)
                                .child(ver),
                        )
                    })
                    .when_some(rss_label, |left, rss| {
                        left.child(
                            div()
                                .font_family(status_mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.muted)
                                .child(rss),
                        )
                    })
                    .when_some(
                        self.bound_project_root(cx).and_then(|root| {
                            root.file_name().map(|n| n.to_string_lossy().into_owned())
                        }),
                        |left, name| {
                            left.child(
                                row()
                                    .gap(px(4.))
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .child(Icon::new(IconName::Folder).xsmall())
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(div().truncate().child(name)),
                            )
                        },
                    ),
            )
            .child(self.status_actions(window, colors, cx));
        let inspector = self.render_inspector(colors, window, cx);
        let lightbox = self
            .plot_lightbox
            .clone()
            .map(|plot| render_plot_lightbox(plot, &self.plot_lightbox_focus, colors, cx));
        let remote_save = self.render_remote_save(colors, cx);
        let drive_modal = self.render_drive_modal(colors, cx);
        let colab_download_modal = self.render_colab_download_modal(colors, cx);
        root = root
            .child(status_bar)
            .when(self.shell.resizing.is_some(), |root| {
                root.child(
                    div()
                        .id("sidebar-resize-overlay")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .cursor(gpui_kit::CursorStyle::ResizeLeftRight)
                        .on_mouse_move(cx.listener(Self::handle_sidebar_resize_move))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.end_sidebar_resize(cx)),
                        )
                        .on_mouse_up_out(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.end_sidebar_resize(cx)),
                        ),
                )
            })
            .children(inspector)
            .children(remote_save)
            .children(drive_modal)
            .children(colab_download_modal)
            .children(self.render_branches(colors, window, cx))
            .children(lightbox)
            .children(palette);
        root
    }
}

fn render_plot_lightbox(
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

impl Notebook {
    fn render_inspector(
        &mut self,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let overlay = self.controls.overlay.as_ref()?;
        let focus = overlay.focus.clone();
        let scroll = overlay.scroll.clone();
        let (title, body) = match &overlay.content {
            Inspector::Keys => {
                let mut keys = column().gap(px(6.));
                for (shortcut, action) in [
                    (
                        "Esc",
                        "Close the current view, leave Insert or select the cell",
                    ),
                    ("↩  /  i", "Edit at the cursor / start typing"),
                    ("j  k  /  ↓  ↑", "Next / previous cell"),
                    ("g  G  /  Home  End", "First / last cell"),
                    ("⇧↓  ⇧↑", "Extend or reduce the selection"),
                    ("a  b", "Insert after / before"),
                    ("J  K  /  ⌥↓  ⌥↑", "Move selected cells down / up"),
                    ("yy  ·  p  P", "Copy cells · paste below / above"),
                    ("dd  /  u", "Delete / undo a structural change"),
                    ("⌘⇧D  ·  ⌘⇧−  ⌘⇧M", "Duplicate · split / merge below"),
                    ("m  c  s", "Markdown / Python / SQL"),
                    ("za  zc  zo", "Toggle / fold / expand source"),
                    ("o  /  Space", "Toggle output / inspect selected result"),
                    ("⌘↩  /  ⌃↩", "Run and stay here"),
                    ("⇧↩", "Run and select the next cell"),
                    ("⌥↩", "Run and insert a cell below"),
                    ("⌘⌥↩", "Inspect the last run"),
                    ("⌃C  /  ⌘K", "Interrupt / ask the agent"),
                ] {
                    keys = keys.child(
                        row()
                            .id(shortcut)
                            .role(gpui_kit::Role::Label)
                            .aria_label(format!("{shortcut} — {action}"))
                            .gap_3()
                            .child(label(shortcut, colors.accent).w(px(155.)).flex_shrink_0())
                            .child(label(action, colors.foreground)),
                    );
                }
                (
                    "Notebook keyboard shortcuts".to_string(),
                    keys.into_any_element(),
                )
            }
            Inspector::Output(id) => {
                let id = id.clone();
                let range = self.result_range(&id).filter(|r| r.count > 0);
                let status = match self.result_status(&id) {
                    "No output" if range.is_some() => "Output",
                    other => other,
                };
                let title = format!("Cell {} · {status}", self.row(&id) + 1);
                let body = if let Some(range) = range {
                    let view = self.output(&range, window, cx);
                    output_list(
                        self,
                        &range,
                        view,
                        Pane::Inspector,
                        Some(&id),
                        colors,
                        window,
                        cx,
                    )
                    .into_any_element()
                } else {
                    label(
                        if matches!(status, "Queued" | "Running") {
                            "Waiting for output…"
                        } else {
                            "This cell has no output."
                        },
                        colors.muted,
                    )
                    .into_any_element()
                };
                (title, body)
            }
        };
        Some(
            div()
                .id("inspector-shade")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::black().opacity(0.40))
                .p_6()
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|book, _, w, cx| book.dismiss_inspector(w, cx)),
                )
                .child(
                    column()
                        .id("notebook-inspector")
                        .role(gpui_kit::Role::Dialog)
                        .aria_label(title.clone())
                        .track_focus(&focus)
                        .w_full()
                        .h_full()
                        .max_w(px(820.))
                        .max_h(px(610.))
                        .rounded(px(14.))
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.overlay)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            row()
                                .h(px(44.))
                                .px_4()
                                .justify_between()
                                .border_b_1()
                                .border_color(colors.stroke())
                                .flex_shrink_0()
                                .child(label(title, colors.foreground))
                                .child(
                                    Button::new("dismiss-inspector")
                                        .small()
                                        .ghost()
                                        .label("Close   Esc")
                                        .accessibility_label("Close inspector")
                                        .on_click(cx.listener(|book, _, w, cx| {
                                            book.dismiss_inspector(w, cx)
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .id("inspect-body")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .track_scroll(&scroll)
                                .p_4()
                                .child(body),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, TestAppContext, size};

    use super::*;

    #[gpui_kit::test]
    fn table_csv_actions_use_filtered_rows_in_display_order(cx: &mut TestAppContext) {
        use gpui_kit::{base::Root, test::TestWindowExt as _};

        cx.update(gpui_kit::init);
        let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
        let window = cx.open_window(size(px(650.), px(480.)), |window, cx| {
            let preview = Arc::new(
                Preview::parse(
                    r#"{
                        "total_rows":3,"total_columns":2,"truncated_values":0,
                        "columns":[{"name":"step","dtype":"int"},{"name":"tag","dtype":"str"}],
                        "rows":[[1,"match"],[2,"skip"],[3,"match, with comma"]]
                    }"#,
                )
                .unwrap(),
            );
            let table = cx.new(|cx| TableOutputView::new(preview, book.downgrade(), window, cx));
            Root::new(table, window, cx)
        });
        let table = cx
            .update_window(window.into(), |root, window, cx| {
                let root = root.downcast::<Root>().unwrap();
                let view = root
                    .read(cx)
                    .view()
                    .clone()
                    .downcast::<TableOutputView>()
                    .unwrap();
                let view = view.read(cx);
                let focus = view.filter_input.focus_handle(cx);
                let table = view.table.clone();
                focus.focus(window, cx);
                window.render_frame(cx);
                window.input("match", cx);
                table
            })
            .unwrap();
        cx.run_until_parked();

        cx.update_window(window.into(), |_, window, cx| {
            for _ in 0..3 {
                window.press("tab", cx);
            }
            window.press("enter", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("table-sort").label(),
                Some("Sort by step, currently step descending. Press S in the table.")
            );
            window.press("tab", cx);
            assert!(table.focus_handle(cx).is_focused(window));
            window.press("s", cx);
            assert_eq!(table.read(cx).delegate().visible_rows, [0, 2]);
            assert_eq!(
                table.read(cx).delegate().sort,
                Some((0, SortOrder::Ascending))
            );
            window.press("s", cx);
            assert_eq!(table.read(cx).delegate().sort, None);
            window.press("right", cx);
            window.press("s", cx);
            assert_eq!(
                table.read(cx).delegate().sort,
                Some((1, SortOrder::Descending))
            );
            window.press("left", cx);
            window.press("s", cx);
            window.render_frame(cx);
            assert_eq!(table.read(cx).delegate().visible_rows, [2, 0]);
            let copy = window.find("table-copy-csv");
            assert_eq!(copy.role(), Some(gpui_kit::Role::Button));
            assert_eq!(copy.label(), Some("Copy CSV, 2 rows"));
            assert_eq!(
                window.find("table-export-csv").label(),
                Some("Export CSV, 2 rows")
            );
            for _ in 0..3 {
                window.press("shift-tab", cx);
            }
            window.press("enter", cx);
        })
        .unwrap();
        let expected = "step,tag\n3,\"match, with comma\"\n1,match\n";
        assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), expected);

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("selected.csv");
        cx.update_window(window.into(), |_, window, cx| {
            window.press("tab", cx);
            window.press("space", cx);
        })
        .unwrap();
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        cx.run_until_parked();
        assert_eq!(std::fs::read_to_string(destination).unwrap(), expected);

        table.update(cx, |table, _| {
            let rows = table.delegate_mut();
            rows.set_filter("no matches".to_owned());
            assert_eq!(rows.visible_csv(), "step,tag\n");
        });
    }

    #[gpui_kit::test]
    fn json_output_supports_keyboard_copy_and_disclosure(cx: &mut TestAppContext) {
        use gpui_kit::{base::Root, test::TestWindowExt as _};

        cx.update(gpui_kit::init);
        let value = Arc::new(serde_json::json!({"nested": [1, 2]}));
        let window = cx.open_window(size(px(650.), px(480.)), |window, cx| {
            let tree = cx.new(|_| JsonTreeView::new(value.clone()));
            Root::new(tree, window, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let copy = window.find("copy-json-output");
            assert_eq!(copy.label(), Some("Copy JSON"));
            window.focus_next(cx);
            window.press("enter", cx);
            let node = (ElementId::from("json-node"), SharedString::from("$"));
            assert_eq!(
                window.find(node.clone()).role(),
                Some(gpui_kit::Role::DisclosureTriangle)
            );
            assert_eq!(window.find(node.clone()).expanded(), Some(true));
            window.press("tab", cx);
            window.press("space", cx);
            assert_eq!(window.find(node.clone()).expanded(), Some(false));
            window.press("enter", cx);
            assert_eq!(window.find(node).expanded(), Some(true));
        })
        .unwrap();
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().unwrap(),
            serde_json::to_string_pretty(value.as_ref()).unwrap(),
        );
    }

    struct TableHarness {
        table: Entity<TableState<PreviewRows>>,
        clip_height: f32,
    }

    impl Render for TableHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.table
                .update(cx, |state, _| state.delegate_mut().rendered_cells.clear());
            let delegate = self.table.read(cx).delegate();
            div().h(px(self.clip_height)).overflow_hidden().child(
                preview_table(
                    &self.table,
                    delegate.preview.caption(),
                    delegate.visible_rows.len(),
                )
                .flex_shrink_0(),
            )
        }
    }

    #[gpui_kit::test]
    fn focused_table_renders_visible_previews_and_navigates_both_axes(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(375.), px(430.)), |window, cx| {
            let table = cx.new(|cx| {
                let columns: Vec<_> = (0..32)
                    .map(
                        |index| serde_json::json!({"name":format!("Column {index}"),"dtype":"int"}),
                    )
                    .collect();
                let rows: Vec<_> = (0..100).map(|index| vec![index; 32]).collect();
                let preview = Arc::new(
                    Preview::parse(
                        &serde_json::json!({
                            "total_rows":100,"total_columns":32,"truncated_values":0,
                            "columns":columns, "rows":rows,
                        })
                        .to_string(),
                    )
                    .unwrap(),
                );
                preview_state(preview, window, cx)
            });
            TableHarness {
                table,
                clip_height: TABLE_HEADER_HEIGHT - 1.,
            }
        });
        cx.run_until_parked();
        window
            .update(cx, |harness, window, cx| {
                harness.table.focus_handle(cx).focus(window, cx);
                assert!(harness.table.read(cx).delegate().rendered_cells.is_empty());
                harness.clip_height = TABLE_HEADER_HEIGHT + 8.;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |harness, _, cx| {
                // A 375 px viewport shows two full columns and part of the third.
                let cells = &harness.table.read(cx).delegate().rendered_cells;
                assert_eq!(cells, &[(0, 0), (0, 1), (0, 2)]);
                harness.clip_height = MAX_OUTPUT_HEIGHT;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |harness, window, cx| {
                assert!(harness.table.focus_handle(cx).contains_focused(window, cx));
                let state = harness.table.read(cx);
                let cells = &state.delegate().rendered_cells;
                assert!(cells.contains(&(8, 2)));
                assert_eq!(cells.len(), 9 * 3);
                assert!(state.visible_range().rows().end < 100);
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "right right right pagedown");
        window
            .update(cx, |harness, _, cx| {
                let state = harness.table.read(cx);
                let (row, column) = state.selected_cell().unwrap();
                assert!(row > 0);
                assert_eq!(column, 3);
                assert!(state.delegate().rendered_cells.contains(&(row, column)));
                assert!(state.visible_range().rows().end < 100);
            })
            .unwrap();
    }

    #[test]
    fn formats_execution_durations_and_interpreter_labels_concisely() {
        assert_eq!(format_duration(0), "0 ms");
        assert_eq!(format_duration(42), "42 ms");
        assert_eq!(format_duration(1450), "1.5 s");
        assert_eq!(format_duration(125_000), "2m 5s");

        assert_eq!(
            interpreter_label(std::path::Path::new("/Users/dev/app/.venv/bin/python")),
            "Python · .venv"
        );
        assert_eq!(
            interpreter_label(std::path::Path::new("/usr/local/bin/python3")),
            "Python · python3"
        );
        assert_eq!(interpreter_label(std::path::Path::new("")), "Python");
    }

    #[gpui_kit::test]
    fn version_named_python_environment_has_one_version_in_the_toolbar(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.open_window(size(px(1100.), px(640.)), |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snap = crate::notebook::tests::state(1, "x = 1");
            snap.python = "/env/3.13.7/bin/python".into();
            snap.python_version = Some("3.13.7".into());
            book.receive(snap, window, cx);
            assert_eq!(book.compact_kernel_label(), "Python 3.13.7");
            book
        });
    }

    #[gpui_kit::test]
    fn sql_cell_header_renders_badge_connection_and_into_chip_edit(cx: &mut TestAppContext) {
        use gpui_kit::base::Root;

        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1100.), px(640.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                let mut snap = crate::notebook::tests::state(1, "SELECT * FROM users LIMIT 10");
                snap.cells[0].kind = CellKind::Sql;
                snap.cells[0].sql_connection = Some("warehouse".into());
                snap.cells[0].sql_into = Some("users_df".into());
                snap.python_version = Some("3.12.8".into());
                snap.kernel_rss_bytes = Some(64 * 1024 * 1024);
                book.receive(snap, window, cx);
                book.enter_now("cell", false, false, window, cx);
                book
            });
            Root::new(book, window, cx)
        });
        cx.update_window(window.into(), |root, window, cx| {
            window.draw(cx).clear(cx);
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            book.update(cx, |book, cx| {
                book.start_edit_sql_into("cell", Some("users_df"), window, cx);
                assert!(book.sql_into_edit.is_some());
            });
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.simulate_keystrokes(*window, "escape");
        cx.update_window(window.into(), |root, _, cx| {
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            assert!(book.read(cx).sql_into_edit.is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn rich_outputs_stdin_prompt_lightbox_and_json_tree_work(cx: &mut TestAppContext) {
        use gpui_kit::base::Root;
        use serde_json::json;
        use turbobook::protocol::{Output, Run, StdinPrompt};

        cx.update(gpui_kit::init);
        // Valid 1x1 white PNG
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4//8/AAX+Av4N70a4AAAAAElFTkSuQmCC";
        let plot = match PresentedOutput::prepare(Output {
            data: [("image/png".into(), png_b64.into())].into(),
            ..Output::default()
        }) {
            PresentedOutput::Plot(p) => p,
            _ => panic!("expected plot"),
        };

        let mut tree = JsonTreeView::new(Arc::new(json!({
            "a": 1,
            "nested": { "deep": { "x": true } }
        })));
        assert!(tree.collapsed.contains("$.nested.deep"));
        tree.toggle("$.nested.deep");
        assert!(!tree.collapsed.contains("$.nested.deep"));

        let window = cx.open_window(size(px(1100.), px(700.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                let mut snap = crate::notebook::tests::state(1, "input('name: ')");
                snap.active = Some("run-stdin".into());
                snap.stdin_prompt = Some(StdinPrompt {
                    run: "run-stdin".into(),
                    prompt: "Password: ".into(),
                    password: true,
                    sequence: 1,
                });
                let owner = OutputOwner::Run {
                    id: "run-stdin".into(),
                };
                book.receive(snap, window, cx);
                book.runs.insert(
                    "run-stdin".into(),
                    RunView {
                        run: Run {
                            id: "run-stdin".into(),
                            cell: Some("cell".into()),
                            revision: Some(1),
                            source: "input('name: ')".into(),
                            actor: "mac".into(),
                            started: true,
                            outcome: None,
                            outputs: Vec::new(),
                            duration_ms: None,
                        },
                        kind: ActorKind::Mac,
                        outputs: OutputRange {
                            owner: owner.clone(),
                            count: 0,
                        },
                    },
                );
                book.plot_lightbox = Some(plot.clone());
                book.lsp.diagnostics.insert(
                    "cell".into(),
                    vec![turbobook::lsp::LspDiagnostic {
                        line: 0,
                        col: 0,
                        end_line: 0,
                        end_col: 5,
                        severity: LspSeverity::Warning,
                        code: None,
                        source: Some("ty".into()),
                        message: "Unused expression".into(),
                    }],
                );
                book.enter_now("cell", false, false, window, cx);
                book
            });
            Root::new(book, window, cx)
        });
        cx.update_window(window.into(), |root, window, cx| {
            window.draw(cx).clear(cx);
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            assert!(book.read(cx).stdin_input.is_some());
            assert!(book.read(cx).plot_lightbox.is_some());
        })
        .unwrap();
        // Pressing Escape dismisses the plot lightbox.
        cx.simulate_keystrokes(*window, "escape");
        cx.update_window(window.into(), |root, _, cx| {
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            assert!(book.read(cx).plot_lightbox.is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn consecutive_stdin_prompts_reset_input_by_sequence_and_ignore_stale_submit(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use turbobook::protocol::{Run, StdinPrompt};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::appearance::init(cx);
        });

        let window = cx.open_window(size(px(1100.), px(700.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                let mut snap = crate::notebook::tests::state(1, "getpass(); input('Name: ')");
                snap.active = Some("run-stdin".into());
                snap.stdin_prompt = Some(StdinPrompt {
                    run: "run-stdin".into(),
                    prompt: "Password: ".into(),
                    password: true,
                    sequence: 1,
                });
                book.receive(snap, window, cx);
                book.runs.insert(
                    "run-stdin".into(),
                    RunView {
                        run: Run {
                            id: "run-stdin".into(),
                            cell: Some("cell".into()),
                            revision: Some(1),
                            source: "getpass(); input('Name: ')".into(),
                            actor: "mac".into(),
                            started: true,
                            outcome: None,
                            outputs: Vec::new(),
                            duration_ms: None,
                        },
                        kind: ActorKind::Mac,
                        outputs: OutputRange {
                            owner: OutputOwner::Run {
                                id: "run-stdin".into(),
                            },
                            count: 0,
                        },
                    },
                );
                book
            });
            Root::new(book, window, cx)
        });

        // Draw prompt #1 and type a secret into it.
        cx.update_window(window.into(), |root, window, cx| {
            window.draw(cx).clear(cx);
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            let (run, seq, input1) = book
                .read(cx)
                .stdin_input
                .clone()
                .expect("prompt 1 stdin input");
            assert_eq!(run, "run-stdin");
            assert_eq!(seq, 1);
            input1.update(cx, |input, cx| input.set_value("s3cr3t", window, cx));
            assert_eq!(input1.read(cx).value().as_ref(), "s3cr3t");

            // Deliver consecutive prompt #2 on the same run; input must reset cleanly.
            book.update(cx, |book, cx| {
                let mut snap = book.state.clone().unwrap();
                snap.event += 1;
                snap.stdin_prompt = Some(StdinPrompt {
                    run: "run-stdin".into(),
                    prompt: "Name: ".into(),
                    password: false,
                    sequence: 2,
                });
                book.receive(snap, window, cx);
                assert!(
                    book.stdin_input.is_none(),
                    "advancing prompt sequence must clear previous stdin input"
                );
            });

            // Redraw to mount fresh input for prompt #2.
            window.draw(cx).clear(cx);
            let (run2, seq2, input2) = book
                .read(cx)
                .stdin_input
                .clone()
                .expect("prompt 2 stdin input");
            assert_eq!(run2, "run-stdin");
            assert_eq!(seq2, 2);
            assert_eq!(
                input2.read(cx).value().as_ref(),
                "",
                "prompt 2 must start empty instead of reusing prior password"
            );
            input2.update(cx, |input, cx| input.set_value("ada", window, cx));

            // A stale submit carrying sequence 1 must NOT consume or clear prompt #2's input.
            book.update(cx, |book, cx| {
                book.submit_stdin_reply("run-stdin".into(), 1, window, cx);
                let (_, kept_seq, kept_input) = book
                    .stdin_input
                    .as_ref()
                    .expect("prompt 2 input must remain intact after stale submit");
                assert_eq!(*kept_seq, 2);
                assert_eq!(kept_input.read(cx).value().as_ref(), "ada");

                // Submitting with matching sequence 2 consumes prompt #2 cleanly.
                book.submit_stdin_reply("run-stdin".into(), 2, window, cx);
                assert!(book.stdin_input.is_none());
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn colab_kernel_pill_drive_badge_modal_and_form_cell_render_and_rewrite(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::base::Root;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::appearance::init(cx);
        });
        let form_source = "#@title Training Config { display-mode: \"form\" }\n\
            model = \"ResNet\"  #@param [\"ResNet\", \"ViT\"]\n\
            epochs = 10  #@param {type:\"integer\"}\n\
            lr = 0.01  #@param {type:\"slider\", min:0.001, max:0.1, step:0.005}\n\
            use_amp = True  #@param {type:\"boolean\"}\n";
        let window = cx.open_window(size(px(1100.), px(760.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                let mut snap = crate::notebook::tests::state(1, form_source);
                snap.cells[0].cell_view = Some("form".into());
                snap.backend = turbobook::colab::KernelBackend::Colab {
                    runtime_name: "runtimes/mock-1".into(),
                    variant: "VARIANT_GPU".into(),
                    accelerator: "T4".into(),
                    shape: "SHAPE_STANDARD".into(),
                    label: "Colab · T4".into(),
                    kernel_id: Some("k-1".into()),
                };
                snap.drive = Some(turbobook::drive::DriveSyncMeta {
                    file_id: "1AbCdEfGhIjK".into(),
                    name: "train.ipynb".into(),
                    web_view_link: Some(
                        "https://colab.research.google.com/drive/1AbCdEfGhIjK".into(),
                    ),
                    last_synced_at: Some("2026-12-05T10:00:00Z".into()),
                    remote_modified_time: Some("2026-12-05T10:00:00Z".into()),
                    head_revision_id: Some("rev-1".into()),
                    state: turbobook::drive::DriveSyncState::Conflict,
                    message: Some("Conflict".into()),
                });
                book.receive(snap, window, cx);
                book.enter_now("cell", false, false, window, cx);
                book
            });
            Root::new(book, window, cx)
        });
        cx.update_window(window.into(), |root, window, cx| {
            window.draw(cx).clear(cx);
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            book.update(cx, |book, cx| {
                assert_eq!(book.compact_kernel_label(), "Colab · T4");
                assert!(book.is_colab_attached());
                let form = book.colab_form_for_cell("cell", cx).expect("parsed form");
                assert_eq!(form.title.as_deref(), Some("Training Config"));
                assert_eq!(form.params.len(), 4);
                assert_eq!(
                    book.colab_forms.effective_mode("cell", &form),
                    turbobook::colab_forms::FormDisplayMode::Form
                );
                // Rewrite boolean param & verify editor text updates losslessly
                book.apply_colab_param_change(
                    "cell",
                    "use_amp",
                    "False",
                    &turbobook::colab_forms::ColabParamKind::Boolean,
                    false,
                    window,
                    cx,
                );
                let updated = book.fields["cell"].input.read(cx).value().to_string();
                assert!(updated.contains("use_amp = False  #@param {type:\"boolean\"}"));

                // Toggle mode to Both and verify redraw
                book.colab_forms
                    .set_mode("cell".into(), turbobook::colab_forms::FormDisplayMode::Both);
                assert_eq!(
                    book.colab_forms.effective_mode("cell", &form),
                    turbobook::colab_forms::FormDisplayMode::Both
                );

                // Open & close Colab download modal without panic
                book.open_colab_download_modal(window, cx);
                assert!(book.colab_download_modal.is_some());
            });
            window.draw(cx).clear(cx);
            book.update(cx, |book, cx| {
                book.colab_download_modal = None;
                cx.notify();
            });
        })
        .unwrap();
    }
}
