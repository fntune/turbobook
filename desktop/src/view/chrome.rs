use gpui_kit::{
    AnyElement, App, Context, Div, ElementId, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    WeakEntity, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
    },
    div, list,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::protocol::{ActorKind, Outcome, OutputRange, PauseReason, Request, Run, RunScope};

use crate::{
    agent_ui::ThreadId,
    appearance::{Colors, PaneTab, Shell, SidebarResize},
    command_palette::PaletteMode,
    notebook::{Destination, Inspector, Notebook, OutputView, RunView},
    preferences::{EditingMode, Preferences},
    transcript::Pane,
    ui_primitives::row,
};

use super::{
    cell::source_change,
    column, command_button, dismiss_button, icon_button, label, make_button,
    outputs::{output_list, output_text, technical_details},
    row_button_keep,
};

pub(super) fn result_provenance(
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

pub(super) fn interpreter_label(path: &std::path::Path) -> String {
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

#[derive(Clone)]
enum AttentionTarget {
    Cell(String),
    Run(String),
    Permission(ThreadId),
    RecoveredDraft,
}

impl Notebook {
    pub(super) fn status_actions(
        &self,
        window: &Window,
        colors: Colors,
        cx: &Context<Self>,
    ) -> Div {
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

    pub(super) fn handle_sidebar_resize_move(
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

    pub(super) fn end_sidebar_resize(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn attention_control(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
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

    pub(super) fn run_details(&self, run: &Run) -> String {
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

    pub(super) fn details_button(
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

    pub(super) fn run_summary(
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

    pub(super) fn render_activity(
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
                    self.has_pending_destructive_pull(),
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

    pub(super) fn compact_kernel_label(&self) -> String {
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

    pub(super) fn kernel_pill(&self, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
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
                    .read_with(cx, |this, _| this.has_pending_destructive_pull())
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
}

impl Notebook {
    pub(super) fn render_inspector(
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
