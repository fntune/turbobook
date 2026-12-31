use gpui_kit::{
    AnyElement, AppContext as _, Context, ElementId, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
        tooltip::Tooltip,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::protocol::{Reply, Request, VarInfo};

use crate::{
    appearance::{Colors, PaneTab},
    connection::{explain, request},
    notebook::Notebook,
};

#[derive(Default)]
pub(crate) struct VariablesPanelState {
    pub vars: Vec<VarInfo>,
    pub loaded_generation: Option<u64>,
    pub loading: bool,
    pub error: Option<String>,
    pub filter: Option<gpui_kit::Entity<InputState>>,
    pub selected: Option<String>,
    filter_sub: Option<Subscription>,
}

impl VariablesPanelState {
    pub(crate) fn reset(&mut self) {
        self.vars.clear();
        self.loaded_generation = None;
        self.loading = false;
        self.error = None;
        self.selected = None;
    }

    pub(crate) fn invalidate(&mut self) {
        self.loaded_generation = None;
    }
}

pub(crate) fn filter_variables<'a>(vars: &'a [VarInfo], query: &str) -> Vec<&'a VarInfo> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return vars.iter().collect();
    }
    vars.iter()
        .filter(|var| {
            var.name.to_ascii_lowercase().contains(&needle)
                || var.type_name.to_ascii_lowercase().contains(&needle)
                || var
                    .module
                    .as_deref()
                    .is_some_and(|m| m.to_ascii_lowercase().contains(&needle))
                || var.preview.to_ascii_lowercase().contains(&needle)
                || var.columns.iter().any(|(c, d)| {
                    c.to_ascii_lowercase().contains(&needle)
                        || d.to_ascii_lowercase().contains(&needle)
                })
        })
        .collect()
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

pub(crate) fn delete_variable_code(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return None;
    }
    if !chars.all(|c| c == '_' || c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(format!("del {name}"))
}

impl Notebook {
    pub(crate) fn maybe_refresh_variables(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !(self.shell.pane_open && self.shell.tab == PaneTab::Vars && self.connected()) {
            return;
        }
        let Some(generation) = self.state.as_ref().map(|s| s.vars_generation) else {
            return;
        };
        if self.variables_panel.loading
            || self.variables_panel.loaded_generation == Some(generation)
        {
            return;
        }
        self.variables_panel.loading = true;
        self.variables_panel.error = None;
        self.request_remote(
            |client| request(&client, Request::Variables),
            move |this, result, _, cx| {
                this.variables_panel.loading = false;
                match result {
                    Ok(Reply::Variables(vars)) => {
                        this.variables_panel.loaded_generation = Some(generation);
                        this.variables_panel.error = None;
                        if let Some(selected) = &this.variables_panel.selected
                            && !vars.iter().any(|v| &v.name == selected)
                        {
                            this.variables_panel.selected = None;
                        }
                        this.variables_panel.vars = vars;
                    }
                    Ok(_) => {
                        this.variables_panel.error =
                            Some("Unexpected reply loading variables.".into());
                    }
                    Err(error) => {
                        this.variables_panel.error =
                            Some(explain(turbobook::feedback::Action::Connect, &error));
                    }
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(crate) fn force_refresh_variables(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.variables_panel.invalidate();
        self.maybe_refresh_variables(window, cx);
        cx.notify();
    }

    pub(crate) fn can_delete_variable(&self) -> bool {
        self.connected()
            && self.pending_destructive_pull.is_none()
            && self
                .positions_index_after_active()
                .is_none_or(|index| index >= self.inherited_count())
    }

    pub(crate) fn delete_variable(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(code) = delete_variable_code(name) else {
            return;
        };
        if !self.connected() {
            self.message = Some("Reconnect to Python before deleting a variable.".into());
            cx.notify();
            return;
        }
        if self.block_if_destructive_drive_pull_active("inserting a deletion cell", cx) {
            return;
        }
        if self.has_pending_cell_submission() {
            self.message = Some(
                "Wait for the current cell edit to finish before inserting a deletion cell.".into(),
            );
            cx.notify();
            return;
        }
        let insert_index = self.positions_index_after_active();
        if insert_index.is_some_and(|index| index < self.inherited_count()) {
            self.message = Some(
                "Select the last inherited cell or a branch cell before inserting a deletion cell."
                    .into(),
            );
            cx.notify();
            return;
        }
        self.publish_and_run(
            false,
            Box::new(move |this, window, cx| {
                if !this.connected() {
                    this.message = Some("Reconnect to Python before deleting a variable.".into());
                    cx.notify();
                    return;
                }
                if this.block_if_destructive_drive_pull_active("inserting a deletion cell", cx) {
                    return;
                }
                let index = this.positions_index_after_active();
                if index.is_some_and(|row| row < this.inherited_count()) {
                    this.message = Some(
                        "Select the last inherited cell or a branch cell before inserting a deletion cell."
                            .into(),
                    );
                    cx.notify();
                    return;
                }
                this.submit_cell(
                    turbobook::protocol::CellSubmission::Add {
                        kind: turbobook::protocol::CellKind::Code,
                        source: code,
                        index,
                        run: None,
                    },
                    Box::new(|_, _, _, _| {}),
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn render_variables_panel(
        &mut self,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.variables_panel.filter.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter variables…"));
            let sub = cx.subscribe_in(&input, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            self.variables_panel.filter = Some(input);
            self.variables_panel.filter_sub = Some(sub);
        }
        self.maybe_refresh_variables(window, cx);

        let filter_input = self.variables_panel.filter.as_ref().unwrap().clone();
        let query = filter_input.read(cx).value().to_string();
        let filtered: Vec<VarInfo> = filter_variables(&self.variables_panel.vars, &query)
            .into_iter()
            .cloned()
            .collect();
        let total_count = self.variables_panel.vars.len();
        let selected_var = self
            .variables_panel
            .selected
            .as_deref()
            .and_then(|name| self.variables_panel.vars.iter().find(|v| v.name == name))
            .cloned();
        let mono = cx.theme().mono_font_family.clone();
        let can_delete = self.can_delete_variable();
        let delete_disabled_tip = if !self.connected() {
            "Reconnect to Python to insert a deletion cell"
        } else if self.pending_destructive_pull.is_some() {
            "Wait for the Google Drive pull to finish before inserting a deletion cell"
        } else {
            "Select the last inherited cell or a branch cell to insert a deletion cell"
        };

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px_2()
            .py(px(6.))
            .border_b_1()
            .border_color(colors.hairline())
            .flex_shrink_0()
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&filter_input)
                        .small()
                        .bg(colors.surface)
                        .aria_label("Filter variables"),
                ),
            )
            .child(
                div()
                    .px(px(5.))
                    .py(px(2.))
                    .bg(colors.ink(0.06))
                    .font_family(mono.clone())
                    .text_size(px(10.))
                    .text_color(colors.muted)
                    .child(format!("{}/{total_count}", filtered.len())),
            )
            .child(
                Button::new("refresh-variables")
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh variables")
                    .accessibility_label("Refresh variables")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.force_refresh_variables(window, cx);
                    })),
            );

        let col_header = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(24.))
            .px_2()
            .border_b_1()
            .border_color(colors.stroke())
            .bg(colors.ink(0.03))
            .flex_shrink_0()
            .font_family(mono.clone())
            .text_size(px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.muted)
            .child(div().w(px(88.)).flex_shrink_0().truncate().child("NAME"))
            .child(div().w(px(74.)).flex_shrink_0().truncate().child("TYPE"))
            .child(div().flex_1().min_w_0().truncate().child("VALUE"));

        let list_body: AnyElement = if let Some(err) = &self.variables_panel.error {
            div()
                .p_3()
                .text_xs()
                .text_color(colors.danger)
                .child(err.clone())
                .into_any_element()
        } else if self.variables_panel.loading && self.variables_panel.vars.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(colors.muted)
                .child("Loading…")
                .into_any_element()
        } else if filtered.is_empty() {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_xs()
                .text_color(colors.muted)
                .child(if total_count == 0 {
                    "No variables"
                } else {
                    "No matches"
                })
                .into_any_element()
        } else {
            let mut rows = div()
                .id("variables-table-rows")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col();
            for var in filtered {
                let is_selected = self.variables_panel.selected.as_deref() == Some(&var.name);
                let row_group = SharedString::from(format!("var-row-{}", var.name));
                let click_name = var.name.clone();
                let del_name = var.name.clone();
                let type_badge = format_type_badge(&var);
                rows = rows.child(
                    div()
                        .id((
                            ElementId::from("var-row"),
                            SharedString::from(var.name.clone()),
                        ))
                        .group(row_group.clone())
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .h(px(26.))
                        .px_2()
                        .border_b_1()
                        .border_color(colors.hairline())
                        .cursor_pointer()
                        .when(is_selected, |el| el.bg(colors.plate_fill(true)))
                        .when(!is_selected, |el| el.hover(|s| s.bg(colors.ink(0.05))))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.variables_panel.selected =
                                (this.variables_panel.selected.as_deref() != Some(&click_name))
                                    .then(|| click_name.clone());
                            cx.notify();
                        }))
                        .child(
                            div()
                                .w(px(88.))
                                .flex_shrink_0()
                                .truncate()
                                .font_family(mono.clone())
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.foreground)
                                .child(var.name.clone()),
                        )
                        .child(
                            div()
                                .w(px(74.))
                                .flex_shrink_0()
                                .truncate()
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.accent)
                                .child(type_badge),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(mono.clone())
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(var.preview.clone()),
                        )
                        .child(
                            div()
                                .id((
                                    ElementId::from("delete-var"),
                                    SharedString::from(var.name.clone()),
                                ))
                                .size(px(18.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(can_delete, |el| {
                                    el.cursor_pointer().text_color(colors.muted).hover(|s| {
                                        s.bg(colors.danger.opacity(0.16)).text_color(colors.danger)
                                    })
                                })
                                .when(!can_delete, |el| el.text_color(colors.muted.opacity(0.45)))
                                .text_xs()
                                .opacity(0.)
                                .group_hover(row_group, |el| {
                                    el.opacity(if can_delete { 1. } else { 0.55 })
                                })
                                .tooltip(move |w, cx| {
                                    Tooltip::new(if can_delete {
                                        "Insert deletion cell"
                                    } else {
                                        delete_disabled_tip
                                    })
                                    .build(w, cx)
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .when(can_delete, |el| {
                                    el.on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.delete_variable(&del_name, window, cx);
                                    }))
                                })
                                .child("×"),
                        ),
                );
            }
            rows.into_any_element()
        };

        let detail = selected_var.map(|var| {
            let mut meta_parts = Vec::new();
            if let Some(module) = &var.module
                && !module.is_empty()
            {
                meta_parts.push(format!("{module}.{}", var.type_name));
            } else {
                meta_parts.push(var.type_name.clone());
            }
            if let Some(shape) = &var.shape {
                meta_parts.push(shape.clone());
            }
            if let Some(size) = var.size_bytes {
                meta_parts.push(format_size_bytes(size));
            }
            let meta_line = meta_parts.join(" · ");
            let del_name = var.name.clone();
            let mut panel = div()
                .id("variable-detail")
                .flex_shrink_0()
                .max_h(px(220.))
                .overflow_y_scroll()
                .p_2()
                .border_t_1()
                .border_color(colors.stroke())
                .bg(colors.card_fill(false))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.foreground)
                                .truncate()
                                .child(var.name.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .id("detail-delete-var")
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(9.))
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .text_size(px(10.))
                                        .when(can_delete, |el| {
                                            el.cursor_pointer()
                                                .text_color(colors.muted)
                                                .hover(|s| {
                                                    s.border_color(colors.danger.opacity(0.5))
                                                        .text_color(colors.danger)
                                                })
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.delete_variable(&del_name, window, cx);
                                                    },
                                                ))
                                        })
                                        .when(!can_delete, |el| {
                                            el.text_color(colors.muted.opacity(0.45)).tooltip(
                                                move |w, cx| {
                                                    Tooltip::new(delete_disabled_tip).build(w, cx)
                                                },
                                            )
                                        })
                                        .child("del"),
                                )
                                .child(
                                    div()
                                        .id("close-var-detail")
                                        .size(px(18.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.08)).text_color(colors.foreground)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.variables_panel.selected = None;
                                            cx.notify();
                                        }))
                                        .child(Icon::new(IconName::Close).xsmall()),
                                ),
                        ),
                )
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(10.))
                        .text_color(colors.accent)
                        .child(meta_line),
                )
                .child(
                    div()
                        .p(px(6.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.hairline())
                        .bg(colors.surface)
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .text_color(colors.foreground)
                        .child(var.preview.clone()),
                );
            if !var.columns.is_empty() {
                let mut cols = div().flex().flex_col().gap(px(2.)).pt(px(2.)).child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.muted)
                        .child(format!("COLUMNS ({})", var.columns.len())),
                );
                for (col_name, col_dtype) in &var.columns {
                    cols = cols.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .px(px(4.))
                            .py(px(1.))
                            .bg(colors.ink(0.03))
                            .font_family(mono.clone())
                            .text_size(px(10.))
                            .child(
                                div()
                                    .text_color(colors.foreground)
                                    .truncate()
                                    .child(col_name.clone()),
                            )
                            .child(
                                div()
                                    .text_color(colors.muted)
                                    .flex_shrink_0()
                                    .child(col_dtype.clone()),
                            ),
                    );
                }
                panel = panel.child(cols);
            }
            panel
        });

        div()
            .id("variables-panel")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(toolbar)
            .child(col_header)
            .child(list_body)
            .children(detail)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vars() -> Vec<VarInfo> {
        vec![
            VarInfo {
                name: "df".into(),
                type_name: "DataFrame".into(),
                module: Some("pandas".into()),
                shape: Some("(120, 4)".into()),
                size_bytes: Some(4096),
                preview: "120x4 DataFrame".into(),
                columns: vec![
                    ("user_id".into(), "int64".into()),
                    ("revenue".into(), "float64".into()),
                ],
            },
            VarInfo {
                name: "count".into(),
                type_name: "int".into(),
                module: None,
                shape: None,
                size_bytes: Some(28),
                preview: "42".into(),
                columns: vec![],
            },
        ]
    }

    #[test]
    fn filters_formats_and_validates_variable_deletion() {
        let vars = sample_vars();
        assert_eq!(filter_variables(&vars, "").len(), 2);
        assert_eq!(filter_variables(&vars, "df").len(), 1);
        assert_eq!(filter_variables(&vars, "revenue")[0].name, "df");
        assert_eq!(filter_variables(&vars, "INT").len(), 2);
        assert_eq!(filter_variables(&vars, "42")[0].name, "count");
        assert!(filter_variables(&vars, "missing").is_empty());

        assert_eq!(format_type_badge(&vars[0]), "DataFrame (120, 4)");
        assert_eq!(format_type_badge(&vars[1]), "int");
        assert_eq!(format_size_bytes(512), "512 B");
        assert_eq!(format_size_bytes(2048), "2.0 KB");
        assert_eq!(format_size_bytes(3 * 1024 * 1024), "3.0 MB");

        assert_eq!(delete_variable_code("df"), Some("del df".into()));
        assert_eq!(delete_variable_code("_tmp_1"), Some("del _tmp_1".into()));
        assert_eq!(delete_variable_code("1bad"), None);
        assert_eq!(delete_variable_code("x; import os"), None);
        assert_eq!(delete_variable_code(""), None);
    }

    #[gpui_kit::test]
    fn variables_panel_renders_rows_and_selects_detail(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{base::Root, size};

        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(960.), px(620.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                book.shell.pane_open = true;
                book.shell.tab = PaneTab::Vars;
                book.variables_panel.vars = sample_vars();
                book.variables_panel.selected = Some("df".into());
                book
            });
            Root::new(book, window, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn delete_variable_tracks_in_flight_submission_and_respects_destructive_drive_pull(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{AcceptedCell, CellKind, CellSubmission, Cursor};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vars-pull.tb");
        std::fs::write(&path, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(900.), px(600.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            book.test_hold_submitted_cells = true;
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-vars".into();
            snap.path = Some(path.clone());
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                assert!(book.can_delete_variable());
                assert!(!book.has_in_flight_cell_or_draft_work());

                // 1. Clicking "Insert deletion cell" registers a tracked cell submission BEFORE
                //    dispatch so `has_in_flight_cell_or_draft_work()` blocks destructive Drive pulls.
                book.delete_variable("x", w, cx);
                assert_eq!(book.test_submitted_cells.len(), 1);
                assert!(matches!(
                    &book.test_submitted_cells[0],
                    CellSubmission::Add {
                        kind: CellKind::Code,
                        source,
                        index: Some(1),
                        run: None,
                    } if source == "del x"
                ));
                assert!(
                    book.has_in_flight_cell_or_draft_work(),
                    "in-flight deletion cell insertion MUST register as pending cell work"
                );

                // Attempting destructive Drive pull while insertion is in flight MUST be blocked
                // both before confirmation prompt AND on direct dispatch!
                let confirm = book.capture_drive_pull_confirm().unwrap();
                book.sync_notebook_with_drive(false, true, w, cx);
                assert!(book.pending_drive_pull_confirm.is_none());
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("pending cell edits or draft sync")),
                    "unexpected status: {:?}",
                    book.message
                );
                book.execute_drive_sync(false, true, true, Some(confirm.clone()), w, cx);
                assert!(
                    book.test_drive_sync_requests.is_empty(),
                    "destructive Drive pull must not dispatch while deletion cell insertion is in flight"
                );

                // 2. Complete the tracked insertion ack + deliver its snapshot revision ->
                //    in-flight work clears and destructive Drive pull is now allowed.
                let mut next_snap = book.state.clone().unwrap();
                next_snap.event = 2;
                let mut added = next_snap.cells[0].clone();
                added.id = "del-cell-1".into();
                added.source = "del x".into();
                added.revision = 1;
                next_snap.cells.insert(1, added);
                book.complete_held_submit_cell_for_test(
                    Ok(Reply::AcceptedCell(AcceptedCell {
                        id: "del-cell-1".into(),
                        revision: 1,
                        source: "del x".into(),
                        cursor: Cursor {
                            session: "sess-vars".into(),
                            sequence: 2,
                        },
                    })),
                    w,
                    cx,
                );
                // Still tracked in `after_publish` until the session stream catches up to seq 2!
                assert!(book.has_in_flight_cell_or_draft_work());
                book.receive(next_snap, w, cx);
                book.finish_published_for_test(w, cx);
                assert!(
                    !book.has_in_flight_cell_or_draft_work(),
                    "tracked submission must clear once ack and stream event arrive"
                );

                // 3. Start a destructive Drive pull -> Variables panel deletion MUST now be
                //    disabled AND rejected even if invoked directly!
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                assert_eq!(book.test_drive_sync_requests.len(), 1);
                assert!(book.pending_destructive_pull.is_some());
                assert!(
                    !book.can_delete_variable(),
                    "Insert deletion cell action must be disabled while destructive Drive pull is active"
                );

                book.delete_variable("y", w, cx);
                assert_eq!(
                    book.test_submitted_cells.len(),
                    1,
                    "delete_variable must reject insertion while destructive Drive pull is active"
                );
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("Google Drive pull")),
                    "unexpected status: {:?}",
                    book.message
                );
            })
            .unwrap();
    }
}
