use std::{cell::Cell, ops::Range, time::Duration};

use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{EditorState, Input, InputEvent, InputState},
        tooltip::Tooltip,
    },
    div, px,
};
use turbobook::protocol::CellKind;

use crate::{appearance::Colors, notebook::Notebook, preferences::EditingMode};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FindMatch {
    pub cell_id: String,
    pub cell_index: usize,
    pub byte_range: Range<usize>,
}

pub(crate) fn find_in_text(source: &str, query: &str, case_sensitive: bool) -> Vec<Range<usize>> {
    if query.is_empty() || source.is_empty() {
        return Vec::new();
    }
    if case_sensitive {
        let mut ranges = Vec::new();
        let mut offset = 0_usize;
        while offset <= source.len() {
            let Some(pos) = source[offset..].find(query) else {
                break;
            };
            let start = offset + pos;
            let end = start + query.len();
            ranges.push(start..end);
            offset = end;
        }
        return ranges;
    }
    if source.is_ascii() && query.is_ascii() {
        let haystack = source.to_ascii_lowercase();
        let needle = query.to_ascii_lowercase();
        let mut ranges = Vec::new();
        let mut offset = 0_usize;
        while offset <= haystack.len() {
            let Some(pos) = haystack[offset..].find(&needle) else {
                break;
            };
            let start = offset + pos;
            let end = start + needle.len();
            ranges.push(start..end);
            offset = end;
        }
        return ranges;
    }
    // General Unicode case-insensitive search preserving exact UTF-8 byte ranges in `source`.
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut lowered: Vec<(char, usize, usize)> = Vec::with_capacity(source.len());
    for (byte_idx, ch) in source.char_indices() {
        let byte_end = byte_idx + ch.len_utf8();
        for lower_ch in ch.to_lowercase() {
            lowered.push((lower_ch, byte_idx, byte_end));
        }
    }
    let mut ranges = Vec::new();
    let mut i = 0_usize;
    while i + needle.len() <= lowered.len() {
        if (0..needle.len()).all(|j| lowered[i + j].0 == needle[j]) {
            let start = lowered[i].1;
            let end = lowered[i + needle.len() - 1].2;
            ranges.push(start..end);
            i += needle.len();
        } else {
            i += 1;
        }
    }
    ranges
}

pub(crate) fn find_matches(
    cells: &[(String, String)],
    query: &str,
    case_sensitive: bool,
) -> Vec<FindMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (cell_index, (cell_id, source)) in cells.iter().enumerate() {
        for byte_range in find_in_text(source, query, case_sensitive) {
            matches.push(FindMatch {
                cell_id: cell_id.clone(),
                cell_index,
                byte_range,
            });
        }
    }
    matches
}

pub(crate) fn replace_single(source: &str, range: Range<usize>, replacement: &str) -> String {
    let start = source.floor_char_boundary(range.start.min(source.len()));
    let end = source.floor_char_boundary(range.end.min(source.len()).max(start));
    let mut out = String::with_capacity(source.len() - (end - start) + replacement.len());
    out.push_str(&source[..start]);
    out.push_str(replacement);
    out.push_str(&source[end..]);
    out
}

pub(crate) fn replace_all_in_text(
    source: &str,
    query: &str,
    replacement: &str,
    case_sensitive: bool,
) -> (String, usize) {
    let ranges = find_in_text(source, query, case_sensitive);
    if ranges.is_empty() {
        return (source.to_owned(), 0);
    }
    let count = ranges.len();
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0_usize;
    for range in ranges {
        out.push_str(&source[cursor..range.start]);
        out.push_str(replacement);
        cursor = range.end;
    }
    out.push_str(&source[cursor..]);
    (out, count)
}

const LARGE_NOTEBOOK_FIND_THRESHOLD: usize = 64;
const LARGE_NOTEBOOK_FIND_DEBOUNCE: Duration = Duration::from_millis(120);

pub(crate) struct FindBar {
    pub find_input: Entity<InputState>,
    pub replace_input: Entity<InputState>,
    _find_sub: Subscription,
    pub replace_expanded: bool,
    pub case_sensitive: bool,
    pub matches: Vec<FindMatch>,
    pub current: Option<usize>,
    focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    return_cell: String,
    selection: Option<FindSelection>,
    pub(crate) reveal_pending: Cell<bool>,
    search_seq: u64,
    search_task: Option<Task<()>>,
}

struct FindSelection {
    input: Entity<EditorState>,
    prior_range: Range<usize>,
    prior_reversed: bool,
}

impl FindSelection {
    fn restore(self, cx: &mut App) {
        self.input.update(cx, |input, cx| {
            input.set_selection_focus(None, cx);
            input.set_selected_range_with_direction(self.prior_range, self.prior_reversed, cx);
        });
    }
}

impl FindBar {
    pub(crate) fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    pub(crate) fn current_match(&self) -> Option<&FindMatch> {
        self.current.and_then(|index| self.matches.get(index))
    }

    pub(crate) fn count_label(&self) -> String {
        if self.matches.is_empty() {
            "0/0".into()
        } else {
            format!("{}/{}", self.current.unwrap_or(0) + 1, self.matches.len())
        }
    }
}

impl Notebook {
    pub(crate) fn open_find_bar(
        &mut self,
        replace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial_selection = self
            .fields
            .get(&self.active)
            .filter(|field| field.input.read(cx).focus_handle(cx).is_focused(window))
            .map(|field| field.input.read(cx).selected_text().to_string())
            .filter(|s| !s.is_empty() && !s.contains('\n'));
        if let Some(bar) = &mut self.find_bar {
            if replace {
                bar.replace_expanded = true;
            }
            if let Some(sel) = initial_selection {
                bar.find_input
                    .update(cx, |input, cx| input.set_value(sel, window, cx));
            }
            bar.find_input.read(cx).focus_handle(cx).focus(window, cx);
            self.refresh_find_matches(window, cx);
            cx.notify();
            return;
        }
        let return_focus = window.focused(cx);
        let find_input = cx.new(|cx| {
            let input = InputState::new(window, cx).placeholder("Find");
            if let Some(sel) = initial_selection {
                input.default_value(sel)
            } else {
                input
            }
        });
        let replace_input = cx.new(|cx| InputState::new(window, cx).placeholder("Replace"));
        let subscription = cx.subscribe_in(
            &find_input,
            window,
            |notebook, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    notebook.schedule_find_refresh(window, cx);
                }
            },
        );
        find_input.read(cx).focus_handle(cx).focus(window, cx);
        self.find_bar = Some(FindBar {
            find_input,
            replace_input,
            _find_sub: subscription,
            replace_expanded: replace,
            case_sensitive: false,
            matches: Vec::new(),
            current: None,
            focus: cx.focus_handle(),
            return_focus,
            return_cell: self.active.clone(),
            selection: None,
            reveal_pending: Cell::new(false),
            search_seq: 0,
            search_task: None,
        });
        self.refresh_find_matches(window, cx);
        cx.notify();
    }

    pub(crate) fn close_find_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut bar) = self.find_bar.take() else {
            return;
        };
        if let Some(matched) = bar.current_match().cloned()
            && (matched.cell_id == crate::notebook::EMPTY_CELL
                || self.cell(&matched.cell_id).is_some())
            && !self.source_readonly(&matched.cell_id)
            && let Some(selection) = bar.selection.take()
        {
            self.refresh_editing_mode(cx);
            selection.input.update(cx, |input, cx| {
                input.set_selection_focus(None, cx);
                if self.editing_mode == EditingMode::Vim {
                    let start = matched.byte_range.start;
                    input.set_selected_range(start..start, cx);
                }
            });
            self.enter(&matched.cell_id, false, window, cx);
        } else {
            if let Some(selection) = bar.selection.take() {
                selection.restore(cx);
            }
            let can_return = self.active == bar.return_cell
                || (!self.has_draft()
                    && (bar.return_cell == crate::notebook::EMPTY_CELL
                        || self.cell(&bar.return_cell).is_some()));
            if can_return && self.active != bar.return_cell {
                self.active = bar.return_cell;
                if !self.row_visible(self.row(&self.active)) {
                    self.reveal_row(&self.active, cx);
                }
            }
            if let Some(focus) = bar.return_focus.filter(|_| can_return) {
                focus.focus(window, cx);
            } else {
                self.focus_active_cell(window, cx);
            }
        }
        cx.notify();
    }

    fn searchable_cells(&self, cx: &App) -> Vec<(String, String)> {
        let mut cells = Vec::new();
        if let Some(state) = &self.state {
            for cell in &state.cells {
                let source = self
                    .fields
                    .get(&cell.id)
                    .map(|field| field.input.read(cx).value().to_string())
                    .unwrap_or_else(|| cell.source.clone());
                cells.push((cell.id.clone(), source));
            }
        }
        if let Some(field) = self.fields.get(crate::notebook::EMPTY_CELL) {
            let text = field.input.read(cx).value().to_string();
            if !text.is_empty() {
                cells.push((crate::notebook::EMPTY_CELL.into(), text));
            }
        }
        cells
    }

    fn schedule_find_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cell_count = self.state.as_ref().map_or(0, |s| s.cells.len());
        if cell_count <= LARGE_NOTEBOOK_FIND_THRESHOLD {
            self.refresh_find_matches(window, cx);
            return;
        }
        let empty_query = {
            let Some(bar) = &mut self.find_bar else {
                return;
            };
            bar.search_seq = bar.search_seq.wrapping_add(1);
            let query = bar.find_input.read(cx).value().to_string();
            if query.is_empty() {
                bar.search_task = None;
                bar.matches.clear();
                bar.current = None;
                true
            } else {
                false
            }
        };
        if empty_query {
            self.show_find_match(window, cx);
            return;
        }
        let (seq, query, case_sensitive, previous) = {
            let Some(bar) = &self.find_bar else {
                return;
            };
            (
                bar.search_seq,
                bar.find_input.read(cx).value().to_string(),
                bar.case_sensitive,
                bar.current_match().cloned(),
            )
        };
        let timer = cx.background_executor().timer(LARGE_NOTEBOOK_FIND_DEBOUNCE);
        let task = cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let Ok(Some(cells)) = weak.update_in(cx, |this, _, cx| {
                let stale = this
                    .find_bar
                    .as_ref()
                    .is_none_or(|bar| bar.search_seq != seq);
                if stale {
                    None
                } else {
                    Some(this.searchable_cells(cx))
                }
            }) else {
                return;
            };
            let matches = cx
                .background_spawn(async move { find_matches(&cells, &query, case_sensitive) })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this
                    .find_bar
                    .as_ref()
                    .is_none_or(|bar| bar.search_seq != seq)
                {
                    return;
                }
                this.apply_find_matches(matches, previous, window, cx);
            });
        });
        if let Some(bar) = &mut self.find_bar {
            bar.search_task = Some(task);
        }
    }

    fn apply_find_matches(
        &mut self,
        matches: Vec<FindMatch>,
        previous: Option<FindMatch>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_current = if matches.is_empty() {
            None
        } else if let Some(prev) = previous {
            matches
                .iter()
                .position(|m| {
                    m.cell_id == prev.cell_id && m.byte_range.start >= prev.byte_range.start
                })
                .or_else(|| matches.iter().position(|m| m.cell_id == self.active))
                .or(Some(0))
        } else {
            let active_row = self.row(&self.active);
            matches
                .iter()
                .position(|m| m.cell_index >= active_row)
                .or(Some(0))
        };
        if let Some(bar) = &mut self.find_bar {
            bar.matches = matches;
            bar.current = next_current;
        }
        self.show_find_match(window, cx);
    }

    fn refresh_find_matches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (query, case_sensitive, previous) = {
            let Some(bar) = &mut self.find_bar else {
                return;
            };
            bar.search_seq = bar.search_seq.wrapping_add(1);
            bar.search_task = None;
            (
                bar.find_input.read(cx).value().to_string(),
                bar.case_sensitive,
                bar.current_match().cloned(),
            )
        };
        let matches = if query.is_empty() {
            Vec::new()
        } else {
            find_matches(&self.searchable_cells(cx), &query, case_sensitive)
        };
        self.apply_find_matches(matches, previous, window, cx);
    }

    fn show_find_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let bar = self.find_bar.as_mut().expect("Find is open");
        let Some(matched) = bar.current_match().cloned() else {
            if let Some(selection) = bar.selection.take() {
                selection.restore(cx);
            }
            bar.reveal_pending.set(false);
            cx.notify();
            return;
        };
        let focus = bar.focus.clone();
        if self.collapsed_cells.remove(&matched.cell_id) {
            self.remeasure(&matched.cell_id);
        }
        self.ensure_field(&matched.cell_id, window, cx);
        let Some(field) = self.fields.get(&matched.cell_id) else {
            return;
        };
        let input = field.input.clone();
        if !self.has_draft() {
            self.active.clone_from(&matched.cell_id);
            self.cancel_cell_keys();
            self.controls.reading = None;
            self.lsp.clear_popups();
        }
        if self
            .cell(&matched.cell_id)
            .is_some_and(|c| c.kind == CellKind::Markdown)
            && self.editing_markdown.as_deref() != Some(&matched.cell_id)
        {
            self.editing_markdown = Some(matched.cell_id.clone());
            self.remeasure(&matched.cell_id);
        }
        let bar = self.find_bar.as_mut().expect("Find is open");
        if bar
            .selection
            .as_ref()
            .is_none_or(|selection| selection.input != input)
        {
            if let Some(selection) = bar.selection.take() {
                selection.restore(cx);
            }
            let state = input.read(cx);
            let prior_range = state.selected_range();
            let prior_reversed = state.cursor() == prior_range.start;
            bar.selection = Some(FindSelection {
                input: input.clone(),
                prior_range,
                prior_reversed,
            });
        }
        bar.reveal_pending.set(true);
        input.update(cx, |input, cx| {
            input.set_selection_focus(Some(focus), cx);
            input.set_selected_range(matched.byte_range, cx);
        });
        if !self.row_visible(self.row(&matched.cell_id)) {
            self.reveal_row(&matched.cell_id, cx);
        }
        cx.notify();
    }

    pub(crate) fn find_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bar) = &mut self.find_bar else {
            self.open_find_bar(false, window, cx);
            return;
        };
        if bar.matches.is_empty() {
            return;
        }
        let next = match bar.current {
            Some(i) => (i + 1) % bar.matches.len(),
            None => 0,
        };
        bar.current = Some(next);
        self.show_find_match(window, cx);
    }

    pub(crate) fn find_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bar) = &mut self.find_bar else {
            self.open_find_bar(false, window, cx);
            return;
        };
        if bar.matches.is_empty() {
            return;
        }
        let prev = match bar.current {
            Some(0) | None => bar.matches.len() - 1,
            Some(i) => i - 1,
        };
        bar.current = Some(prev);
        self.show_find_match(window, cx);
    }

    pub(crate) fn toggle_find_case(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = &mut self.find_bar {
            bar.case_sensitive = !bar.case_sensitive;
        }
        self.refresh_find_matches(window, cx);
    }

    pub(crate) fn toggle_find_replace(&mut self, cx: &mut Context<Self>) {
        if let Some(bar) = &mut self.find_bar {
            bar.replace_expanded = !bar.replace_expanded;
            cx.notify();
        }
    }

    pub(crate) fn replace_current_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .find_bar
            .as_ref()
            .is_some_and(|bar| bar.search_task.is_some())
        {
            self.refresh_find_matches(window, cx);
        }
        let (matched, query, replacement, case_sensitive) = {
            let Some(bar) = &self.find_bar else {
                return;
            };
            let Some(idx) = bar.current else {
                return;
            };
            let Some(matched) = bar.matches.get(idx).cloned() else {
                return;
            };
            let query = bar.find_input.read(cx).value().to_string();
            let replacement = bar.replace_input.read(cx).value().to_string();
            (matched, query, replacement, bar.case_sensitive)
        };
        self.ensure_field(&matched.cell_id, window, cx);
        let current_text = self
            .fields
            .get(&matched.cell_id)
            .map(|f| f.input.read(cx).value().to_string())
            .unwrap_or_default();
        let valid_match = matched.byte_range.end <= current_text.len()
            && current_text.is_char_boundary(matched.byte_range.start)
            && current_text.is_char_boundary(matched.byte_range.end)
            && {
                let slice = &current_text[matched.byte_range.clone()];
                if case_sensitive {
                    slice == query
                } else {
                    slice.to_lowercase() == query.to_lowercase()
                }
            };
        if !valid_match {
            self.refresh_find_matches(window, cx);
            return;
        }
        let updated = replace_single(&current_text, matched.byte_range.clone(), &replacement);
        self.apply_cell_text_replacement(&matched.cell_id, updated, window, cx);
        self.refresh_find_matches(window, cx);
    }

    pub(crate) fn replace_all_matches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (query, replacement, case_sensitive) = {
            let Some(bar) = &self.find_bar else {
                return;
            };
            (
                bar.find_input.read(cx).value().to_string(),
                bar.replace_input.read(cx).value().to_string(),
                bar.case_sensitive,
            )
        };
        if query.is_empty() {
            return;
        }
        let cells = self.searchable_cells(cx);
        let mut updates = Vec::new();
        for (cell_id, source) in cells {
            let (updated, count) =
                replace_all_in_text(&source, &query, &replacement, case_sensitive);
            if count > 0 {
                updates.push((cell_id, updated));
            }
        }
        for (cell_id, updated) in updates {
            self.apply_cell_text_replacement(&cell_id, updated, window, cx);
        }
        self.refresh_find_matches(window, cx);
    }

    pub(crate) fn render_find_bar(
        &self,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let bar = self.find_bar.as_ref()?;
        let count_text = bar.count_label();
        let has_matches = !bar.matches.is_empty();
        let case_sensitive = bar.case_sensitive;
        let replace_expanded = bar.replace_expanded;
        let mono = cx.theme().mono_font_family.clone();

        let find_row = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(
                Button::new("find-toggle-replace")
                    .xsmall()
                    .ghost()
                    .icon(if replace_expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .accessibility_label("Toggle Replace")
                    .tooltip("Replace (⌘⌥F)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_find_replace(cx))),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&bar.find_input)
                        .small()
                        .bg(colors.ink(0.05))
                        .aria_label("Find in notebook"),
                ),
            )
            .child(
                div()
                    .id("find-match-count")
                    .flex_shrink_0()
                    .px(px(4.))
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(if has_matches {
                        colors.foreground
                    } else {
                        colors.muted
                    })
                    .child(count_text),
            )
            .child(
                div()
                    .id("find-case-toggle")
                    .h(px(22.))
                    .px(px(5.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if case_sensitive {
                        colors.accent.opacity(0.65)
                    } else {
                        colors.stroke()
                    })
                    .bg(if case_sensitive {
                        colors.accent.opacity(0.14)
                    } else {
                        colors.ink(0.03)
                    })
                    .hover(|s| s.bg(colors.ink(0.09)))
                    .font_family(mono)
                    .text_size(px(11.))
                    .text_color(if case_sensitive {
                        colors.accent
                    } else {
                        colors.muted
                    })
                    .tooltip(|w, cx| Tooltip::new("Match Case").build(w, cx))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_find_case(window, cx)))
                    .child("Aa"),
            )
            .child(
                Button::new("find-prev")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ChevronUp)
                    .accessibility_label("Previous match")
                    .tooltip("Previous (⇧↩)")
                    .disabled(!has_matches)
                    .on_click(cx.listener(|this, _, window, cx| this.find_prev(window, cx))),
            )
            .child(
                Button::new("find-next")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ChevronDown)
                    .accessibility_label("Next match")
                    .tooltip("Next (↩)")
                    .disabled(!has_matches)
                    .on_click(cx.listener(|this, _, window, cx| this.find_next(window, cx))),
            )
            .child(
                Button::new("find-close")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label("Close Find")
                    .tooltip("Close (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| this.close_find_bar(window, cx))),
            );

        let replace_row = replace_expanded.then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .pl(px(24.))
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&bar.replace_input)
                            .small()
                            .bg(colors.ink(0.05))
                            .aria_label("Replace text"),
                    ),
                )
                .child(
                    Button::new("find-replace-one")
                        .xsmall()
                        .ghost()
                        .border_1()
                        .border_color(colors.stroke())
                        .label("Replace")
                        .disabled(!has_matches)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.replace_current_match(window, cx)
                        })),
                )
                .child(
                    Button::new("find-replace-all")
                        .xsmall()
                        .ghost()
                        .border_1()
                        .border_color(colors.stroke())
                        .label("All")
                        .disabled(!has_matches)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.replace_all_matches(window, cx)),
                        ),
                )
        });

        Some(
            div()
                .id("find-replace-bar")
                .track_focus(&bar.focus)
                .role(Role::Region)
                .aria_label("Find and Replace")
                .absolute()
                .top(px(8.))
                .right(px(16.))
                .w(px(368.))
                .max_w_full()
                .occlude()
                .p(px(6.))
                .bg(colors.overlay)
                .border_1()
                .border_color(colors.border)
                .shadow_md()
                .flex()
                .flex_col()
                .gap(px(4.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    let key = &event.keystroke;
                    if !key.modifiers.modified() && key.key == "escape" {
                        this.close_find_bar(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    } else if key.key == "enter"
                        && !key.modifiers.platform
                        && !key.modifiers.control
                        && !key.modifiers.alt
                    {
                        let in_replace = this.find_bar.as_ref().is_some_and(|bar| {
                            bar.replace_input
                                .read(cx)
                                .focus_handle(cx)
                                .is_focused(window)
                        });
                        if in_replace {
                            this.replace_current_match(window, cx);
                        } else if key.modifiers.shift {
                            this.find_prev(window, cx);
                        } else {
                            this.find_next(window, cx);
                        }
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }))
                .child(find_row)
                .children(replace_row)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{
        Bounds, TestAppContext, WindowBounds, WindowOptions, point, size, test::TestWindowExt as _,
    };
    use turbobook::protocol::Snapshot;

    fn search_window(
        cx: &mut TestAppContext,
        mode: EditingMode,
        snapshot: Snapshot,
    ) -> gpui_kit::AnyWindowHandle {
        let dir = tempfile::tempdir().unwrap();
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(dir.path().join("settings.json"), cx).unwrap();
            cx.global_mut::<crate::preferences::Preferences>()
                .editing_mode = mode;
            crate::appearance::init(cx);
            crate::menu(cx);
            crate::appearance::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1000.), px(640.)),
                    ))),
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        let mut book = Notebook::unconnected(None, cx);
                        book.receive(snapshot, window, cx);
                        book.enter_now("cell", false, false, window, cx);
                        book
                    })
                },
            )
            .unwrap()
        });
        cx.run_until_parked();
        handle
    }

    fn observe_search<T>(
        cx: &mut TestAppContext,
        handle: gpui_kit::AnyWindowHandle,
        observe: impl FnOnce(&Notebook, &Window, &App) -> T,
    ) -> T {
        cx.run_until_parked();
        cx.update_window(handle, |root, window, cx| {
            window.render_frame(cx);
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            observe(book.read(cx), window, cx)
        })
        .unwrap()
    }

    #[gpui_kit::test]
    fn find_bar_keeps_highlight_and_returns_typing_to_match(cx: &mut TestAppContext) {
        for mode in [EditingMode::Vim, EditingMode::Standard] {
            let mut snapshot = crate::notebook::tests::state(1, "first = val_loss");
            let first = snapshot.cells[0].clone();
            for row in 1..30 {
                snapshot.cells.push(turbobook::protocol::Cell {
                    id: format!("row-{row}"),
                    source: if row == 15 {
                        "middle = val_loss".into()
                    } else {
                        format!("other = {row}")
                    },
                    ..first.clone()
                });
            }
            let handle = search_window(cx, mode, snapshot);
            cx.simulate_keystrokes(handle, "cmd-f");
            cx.simulate_input(handle, "val_loss");
            cx.simulate_keystrokes(handle, "enter");
            observe_search(cx, handle, |book, window, cx| {
                let find = book.find_bar.as_ref().unwrap();
                assert_eq!(find.count_label(), "2/2");
                assert!(find.has_focus(window, cx));
                let input = book.fields["row-15"].input.read(cx);
                assert_eq!(input.selected_text().to_string(), "val_loss");
                assert!(input.has_selection_focus(window, cx));
                assert!(!input.focus_handle(cx).is_focused(window));
                assert!(book.row_visible(book.row("row-15")));
            });

            cx.simulate_keystrokes(handle, "escape");
            observe_search(cx, handle, |book, window, cx| {
                assert!(book.find_bar.is_none());
                assert_eq!(book.active, "row-15");
                let input = book.fields["row-15"].input.read(cx);
                assert!(input.focus_handle(cx).is_focused(window));
            });
            cx.simulate_keystrokes(handle, if mode == EditingMode::Vim { "i x" } else { "x" });
            observe_search(cx, handle, |book, _, cx| {
                assert_eq!(
                    book.fields["cell"].input.read(cx).text(),
                    "first = val_loss"
                );
                assert_eq!(
                    book.fields["row-15"].input.read(cx).text(),
                    if mode == EditingMode::Vim {
                        "middle = xval_loss"
                    } else {
                        "middle = x"
                    }
                );
            });
        }
    }

    #[gpui_kit::test]
    fn find_bar_returns_to_original_editor_after_no_match(cx: &mut TestAppContext) {
        let mut snapshot = crate::notebook::tests::state(1, "start");
        snapshot.cells.push(turbobook::protocol::Cell {
            id: "other".into(),
            source: "target".into(),
            ..snapshot.cells[0].clone()
        });
        let handle = search_window(cx, EditingMode::Vim, snapshot);
        cx.simulate_keystrokes(handle, "cmd-f");
        cx.simulate_input(handle, "target");
        observe_search(cx, handle, |book, _, _| {
            assert_eq!(book.find_bar.as_ref().unwrap().count_label(), "1/1");
            assert_eq!(book.active, "other");
        });

        cx.simulate_input(handle, "z");
        observe_search(cx, handle, |book, window, cx| {
            assert_eq!(book.find_bar.as_ref().unwrap().count_label(), "0/0");
            let other = book.fields["other"].input.read(cx);
            assert!(other.selected_range().is_empty());
            assert!(!other.has_selection_focus(window, cx));
        });

        cx.simulate_keystrokes(handle, "escape i x");
        observe_search(cx, handle, |book, window, cx| {
            assert!(book.find_bar.is_none());
            assert_eq!(book.active, "cell");
            let original = book.fields["cell"].input.read(cx);
            assert!(original.focus_handle(cx).is_focused(window));
            assert_eq!(original.text(), "xstart");
            assert_eq!(book.fields["other"].input.read(cx).text(), "target");
        });
    }

    #[gpui_kit::test]
    fn find_bar_scrolls_to_both_ends_of_a_long_cell(cx: &mut TestAppContext) {
        let source = format!(
            "first = val_loss\n{}# {}val_loss",
            "# train model\n".repeat(120),
            "validation ".repeat(40),
        );
        let handle = search_window(
            cx,
            EditingMode::Vim,
            crate::notebook::tests::state(1, &source),
        );
        cx.simulate_keystrokes(handle, "cmd-f");
        cx.simulate_input(handle, "val_loss");
        let assert_visible = |cx: &mut TestAppContext, count: &str| {
            observe_search(cx, handle, |book, window, cx| {
                let find = book.find_bar.as_ref().unwrap();
                assert_eq!(find.count_label(), count);
                assert!(find.has_focus(window, cx));
                let input = book.fields["cell"].input.read(cx);
                assert!(input.display_map().display_row_count() > source.lines().count());
                assert!(input.laid_out_visual_rows().unwrap() < 60);
                let bounds = input.range_to_bounds(&input.selected_range()).unwrap();
                let viewport = book.scroll.viewport_bounds();
                assert!(
                    bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom(),
                    "match {count} is at {bounds:?}, outside the notebook viewport {viewport:?}"
                );
            });
        };
        assert_visible(cx, "1/2");
        cx.simulate_keystrokes(handle, "enter");
        assert_visible(cx, "2/2");
        cx.simulate_keystrokes(handle, "shift-enter");
        assert_visible(cx, "1/2");
    }

    #[test]
    fn find_and_replace_handles_multi_cell_case_sensitivity_and_unicode() {
        let cells = vec![
            ("c1".into(), "alpha = Alpha + 1\n# alpha".into()),
            ("c2".into(), "print('ALPHA', 'café')".into()),
        ];

        let ci = find_matches(&cells, "alpha", false);
        assert_eq!(ci.len(), 4);
        assert_eq!(ci[0].cell_id, "c1");
        assert_eq!(ci[0].byte_range, 0..5);
        assert_eq!(ci[1].byte_range, 8..13);
        assert_eq!(ci[2].byte_range, 20..25);
        assert_eq!(ci[3].cell_id, "c2");
        assert_eq!(ci[3].byte_range, 7..12);

        let cs = find_matches(&cells, "alpha", true);
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].byte_range, 0..5);
        assert_eq!(cs[1].byte_range, 20..25);

        let unicode = find_matches(&cells, "CAFÉ", false);
        assert_eq!(unicode.len(), 1);
        assert_eq!(&cells[1].1[unicode[0].byte_range.clone()], "café");

        let single = replace_single(&cells[0].1, ci[1].byte_range.clone(), "beta");
        assert_eq!(single, "alpha = beta + 1\n# alpha");

        let (all, count) = replace_all_in_text(&cells[0].1, "alpha", "x", false);
        assert_eq!(count, 3);
        assert_eq!(all, "x = x + 1\n# x");
    }

    #[gpui_kit::test]
    fn find_bar_gpui_navigates_and_replaces_across_cells(cx: &mut gpui_kit::TestAppContext) {
        let mut snapshot = crate::notebook::tests::state(1, "alpha = 1");
        let first = snapshot.cells[0].clone();
        for (id, source) in [("second", "Alpha = beta + alpha"), ("third", "print(beta)")] {
            snapshot.cells.push(turbobook::protocol::Cell {
                id: id.into(),
                source: source.into(),
                ..first.clone()
            });
        }
        let handle = search_window(cx, EditingMode::Vim, snapshot);

        // Cmd+F opens Find Bar; typing "alpha" finds 3 matches across cells 1 & 2.
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.press("cmd-f", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        cx.simulate_input(handle, "alpha");
        cx.run_until_parked();
        cx.update_window(handle, |root, window, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            assert_eq!(
                book.read(cx).find_bar.as_ref().unwrap().count_label(),
                "1/3"
            );
            assert_eq!(book.read(cx).active, "cell");
            // Next match jumps to cell 2 ("Alpha").
            book.update(cx, |b, cx| b.find_next(window, cx));
            assert_eq!(
                book.read(cx).find_bar.as_ref().unwrap().count_label(),
                "2/3"
            );
            assert_eq!(book.read(cx).active, "second");
            // Toggle case sensitivity -> only 2 exact "alpha" matches remain.
            book.update(cx, |b, cx| b.toggle_find_case(window, cx));
            assert_eq!(
                book.read(cx).find_bar.as_ref().unwrap().count_label(),
                "2/2"
            );
            // Replace current match in second cell ("alpha" -> "omega").
            let rep = book
                .read(cx)
                .find_bar
                .as_ref()
                .unwrap()
                .replace_input
                .clone();
            rep.update(cx, |s, cx| s.set_value("omega".to_owned(), window, cx));
            book.update(cx, |b, cx| b.replace_current_match(window, cx));
            assert_eq!(
                book.read(cx).fields["second"].input.read(cx).text(),
                "Alpha = beta + omega"
            );
            assert_eq!(
                book.read(cx).find_bar.as_ref().unwrap().count_label(),
                "1/1"
            );
            // Replace All "beta" -> "delta" across cells 2 & 3.
            let find = book.read(cx).find_bar.as_ref().unwrap().find_input.clone();
            find.update(cx, |s, cx| s.set_value("beta".to_owned(), window, cx));
            book.update(cx, |b, cx| b.refresh_find_matches(window, cx));
            rep.update(cx, |s, cx| s.set_value("delta".to_owned(), window, cx));
            book.update(cx, |b, cx| b.replace_all_matches(window, cx));
            assert_eq!(
                book.read(cx).fields["second"].input.read(cx).text(),
                "Alpha = delta + omega"
            );
            assert_eq!(
                book.read(cx).fields["third"].input.read(cx).text(),
                "print(delta)"
            );
            assert_eq!(
                book.read(cx).find_bar.as_ref().unwrap().count_label(),
                "0/0"
            );
            book.update(cx, |b, cx| b.close_find_bar(window, cx));
            assert!(book.read(cx).find_bar.is_none());
        })
        .unwrap();
    }
}
