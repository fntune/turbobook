mod cell;
mod chrome;
mod outputs;

pub(crate) use chrome::format_duration;
pub(crate) use outputs::{render_output_item, technical_details};

use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, ElementId, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window,
    assets::IconName,
    base::TestSupportExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, TitleBar,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div, list,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::{
    editor::Mode,
    protocol::{PauseReason, Request, RunScope},
};

use crate::{
    AskActiveAgent, ClearAllOutputs, CloseNotebook, ExportAsHtml, ExportAsIpynb, ExportAsMd,
    ExportAsPy, FindNext, FindPrevious, MergeCellBelow, OpenCommandPalette, OpenFind,
    OpenFindReplace, OpenProject, OpenQuickOpen, RestartAndRunAll, RestartKernel, RunAllCells,
    SaveNotebook, SaveNotebookAs, SaveNotebookClean, ShowProjectAgents, ShowSessionDetails,
    SplitCellAtCursor, ToggleOutline, ToggleRightPane,
    appearance::{Colors, PANE_HEADER_HEIGHT, PANE_INSET, PaneTab, Shell, SidebarResize},
    command_palette::PaletteMode,
    notebook::{ExportFormat, Inspector, Notebook},
    preferences::EditingMode,
    ui_primitives::row,
};

use outputs::render_plot_lightbox;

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

impl Notebook {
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

    fn render_tab_strip(
        &self,
        title: String,
        dirty: bool,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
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
        }
    }

    fn render_title_bar(
        &mut self,
        agent_left: bool,
        navigator_open: bool,
        pane_open: bool,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> TitleBar {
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
        let title_strip = self.render_tab_strip(self.tab_title(), self.is_dirty(), colors, cx);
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
        TitleBar::new()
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
            .child(right_controls)
    }

    fn render_right_panel(
        &mut self,
        agent_left: bool,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
                                            .text_size(crate::appearance::agent_text_size(10., cx))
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
            .capture_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && !Shell::pane_pinned(window) {
                        this.close_pane(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }),
            )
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
            .into_any_element()
    }

    fn render_footer_banners(&self, colors: Colors, cx: &mut Context<Self>) -> Option<Div> {
        let disconnected = self.state.is_some() && !self.connected() && !self.connecting;
        let status_recovery_error = self.reconnect.recovery_error();
        let notice = self
            .message
            .as_deref()
            .filter(|msg| status_recovery_error != Some(*msg))
            .or_else(|| self.saved_notice());
        if !disconnected && status_recovery_error.is_none() && notice.is_none() {
            return None;
        }
        Some(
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
                            .child(
                                label(
                                    if self.has_draft() {
                                        "Python disconnected. Reconnect to save or edit another cell."
                                    } else {
                                        "Python disconnected"
                                    },
                                    colors.warning,
                                )
                                .flex_1()
                                .min_w_0(),
                            )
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
                                .on_click(cx.listener(|this, _, _, cx| this.dismiss_notice(cx))),
                        )
                })),
        )
    }

    fn render_status_bar(
        &self,
        connected: bool,
        colors: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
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
        row()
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
            .child(self.status_actions(window, colors, cx))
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
        if self.pending_chord().is_some() && !self.focus.is_focused(window) {
            self.clear_pending_chord();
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
        let agent_left = crate::preferences::AgentSide::on_left(cx);

        let bar = self.render_title_bar(agent_left, navigator_open, pane_open, colors, cx);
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
        let pane = pane_open.then(|| self.render_right_panel(agent_left, colors, window, cx));
        let navigator = navigator_open.then(|| self.render_project_picker(colors, window, cx));
        let (pinned, picker) = if navigator_pinned {
            (navigator, None)
        } else {
            (None, navigator)
        };
        let (inspector, floating) = if Shell::pane_pinned(window) {
            (pane, None)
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
        let footer_banners = self.render_footer_banners(colors, cx);
        let status_bar = self.render_status_bar(connected, colors, window, cx);
        let inspector_modal = self.render_inspector(colors, window, cx);
        let lightbox = self
            .plot_lightbox
            .clone()
            .map(|plot| render_plot_lightbox(plot, &self.plot_lightbox_focus, colors, cx));
        let remote_save = self.render_remote_save(colors, cx);
        let drive_modal = self.render_drive_modal(colors, cx);
        let colab_download_modal = self.render_colab_download_modal(colors, cx);

        div()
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
            )
            .children(footer_banners)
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
            .children(inspector_modal)
            .children(remote_save)
            .children(drive_modal)
            .children(colab_download_modal)
            .children(self.render_branches(colors, window, cx))
            .children(lightbox)
            .children(palette)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, Focusable as _, TestAppContext, size};

    use std::sync::Arc;

    use gpui_kit::component::table::TableState;
    use turbobook::{
        lsp::LspSeverity,
        protocol::{ActorKind, CellKind, OutputOwner, OutputRange},
    };

    use crate::{
        notebook::RunView,
        output::{PresentedOutput, Preview, SortOrder},
    };

    use super::{
        chrome::interpreter_label,
        outputs::{JsonTreeView, PreviewRows, TableOutputView, preview_state, preview_table},
        *,
    };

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
