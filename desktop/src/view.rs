use std::sync::Arc;

use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, ElementId, Focusable as _, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, MouseButton, ObjectFit, ParentElement as _, Render,
    RenderOnce, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    WeakEntity, Window,
    assets::IconName,
    base::TestSupportExt as _,
    component::{
        ActiveTheme as _, Selectable as _, Sizable as _, TitleBar,
        button::{Button, ButtonVariants as _},
        input::Editor as NativeEditor,
        menu::{DropdownMenu as _, PopupMenuItem},
        table::{Column, DataTable, TableDelegate, TableState},
    },
    div, img, list,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::{
    editor::Mode,
    protocol::{
        ActorKind, Outcome, OutputOwner, OutputRange, Pause, PauseReason, Request, Resolution, Run,
    },
};

use crate::{
    AskActiveAgent, CloseNotebook, OpenProject, SaveNotebook, SaveNotebookAs, ShowProjectAgents,
    ShowSessionDetails, ToggleRightPane,
    agent_ui::ThreadId,
    appearance::{Colors, PaneTab, Shell},
    notebook::{EMPTY_CELL, Notebook, OutputItem, OutputView, RunView},
    output::{PresentedOutput, Preview},
    transcript::{Pane, Transcript},
};

const CONTENT_WIDTH: f32 = 900.;
const MAX_OUTPUT_HEIGHT: f32 = 300.;
const COLUMN_WIDTH: f32 = 156.;
const TABLE_HEADER_HEIGHT: f32 = 42.;
const GUTTER_WIDTH: f32 = 36.;
const LONG_SPACE: f32 = 24.;
const SPACE: f32 = 12.;
const TIGHT_SPACE: f32 = 8.;
const RADIUS: f32 = 8.;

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

struct PreviewRows(Arc<Preview>);

impl TableDelegate for PreviewRows {
    fn columns_count(&self, _: &App) -> usize {
        self.0.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.0.rows.len()
    }

    fn column(&self, index: usize, _: &App) -> Column {
        Column::new(index.to_string(), self.0.columns[index].name.clone()).width(px(COLUMN_WIDTH))
    }

    fn render_th(
        &mut self,
        index: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let column = &self.0.columns[index];
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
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
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .text_sm()
            .truncate()
            .children(self.0.rows[row].get(column).cloned())
    }

    fn cell_label(&self, row: usize, column: usize, _: &App) -> Option<SharedString> {
        self.0.rows[row].get(column).cloned()
    }
}

fn preview_state(
    preview: Arc<Preview>,
    window: &mut Window,
    cx: &mut Context<TableState<PreviewRows>>,
) -> TableState<PreviewRows> {
    let has_cells = !preview.rows.is_empty() && !preview.columns.is_empty();
    let mut state = TableState::new(PreviewRows(preview), window, cx)
        .col_resizable(false)
        .col_movable(false)
        .sortable(false)
        .cell_selectable(true)
        .row_header(false)
        .loop_selection(false);
    if has_cells {
        state.set_selected_cell(0, 0, cx);
    }
    state
}

#[derive(IntoElement)]
struct TableOutput {
    preview: Arc<Preview>,
    colors: Colors,
}

impl RenderOnce for TableOutput {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let caption = self.preview.caption();
        let rows = self.preview.rows.len().max(1);
        let state = window.use_state(cx, |window, cx| preview_state(self.preview, window, cx));
        column()
            .min_w_0()
            .child(label(caption.clone(), self.colors.muted))
            .child(preview_table(&state, caption, rows))
    }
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
                .stripe(true)
                .header_row_height(px(TABLE_HEADER_HEIGHT))
                .accessibility_label(caption),
        )
}

fn output_text(text: impl Into<SharedString>, colors: Colors, cx: &App) -> AnyElement {
    let text: SharedString = text.into();
    div()
        .id("text-output")
        .role(gpui_kit::Role::Label)
        .aria_label(text.clone())
        .max_h(px(MAX_OUTPUT_HEIGHT))
        .overflow_y_scroll()
        .font_family(cx.theme().mono_font_family.clone())
        .text_sm()
        .text_color(colors.foreground)
        .child(text)
        .into_any_element()
}

fn output(data: Arc<PresentedOutput>, colors: Colors, cx: &App) -> AnyElement {
    match data.as_ref() {
        PresentedOutput::Stream(_, text) | PresentedOutput::Text(text) => {
            output_text(text.clone(), colors, cx)
        }
        PresentedOutput::Table(preview) => TableOutput {
            preview: preview.clone(),
            colors,
        }
        .into_any_element(),
        PresentedOutput::Plot(plot) => {
            let ratio = plot.width as f32 / plot.height as f32;
            let width = (MAX_OUTPUT_HEIGHT * ratio).min(plot.width as f32);
            div()
                .id("plot-output")
                .role(gpui_kit::Role::Image)
                .aria_label("Python plot")
                .w(px(width))
                .max_w_full()
                .aspect_ratio(ratio)
                .max_h(px(MAX_OUTPUT_HEIGHT))
                .overflow_hidden()
                .child(
                    img(plot.image.clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element()
        }
    }
}

fn output_list(
    range: &OutputRange,
    view: OutputView,
    pane: Pane,
    colors: Colors,
    cx: &mut App,
) -> gpui_kit::Stateful<Div> {
    let identity = match &range.owner {
        OutputOwner::Cell { id, generation } => format!("cell-{id}-{generation}"),
        OutputOwner::Run { id } => format!("run-{id}"),
    };
    column()
        .id(SharedString::from(identity))
        .min_w_0()
        .children(view.values.into_iter().enumerate().map(|(index, data)| {
            let element = match data {
                OutputItem::Result(value) => output(value, colors, cx),
                OutputItem::Stream(_, transcript) => {
                    Transcript::pane(&transcript, pane, cx).into_any_element()
                }
            };
            div().id(index).min_w_0().child(element)
        }))
        .when(view.loading, |column| {
            column.child(label("Loading output…", colors.muted))
        })
        .children(view.error.map(|error| label(error, colors.warning)))
}

fn source_change(
    run: Option<&Run>,
    pause: &Pause,
    current: Option<&str>,
    colors: Colors,
    cx: &mut Context<Notebook>,
) -> Div {
    let token = pause.id.clone();
    let submitted = run.map_or("", |run| &run.source);
    let submitted_title = pause.submitted_revision.map_or_else(
        || "Submitted source".to_owned(),
        |revision| format!("Submitted source · Revision {revision}"),
    );
    let submitted = column()
        .flex_1()
        .min_w_0()
        .child(label(submitted_title, colors.foreground))
        .child(output_text(submitted.to_owned(), colors, cx))
        .child(row().child(command_button(
            "run-submitted",
            "Run Submitted Source",
            Request::Resolve {
                pause: token.clone(),
                choice: Resolution::Submitted,
                revision: None,
            },
            cx,
        )));
    let current = match (current, pause.current_revision) {
        (Some(current), Some(revision)) => column()
            .child(label(
                format!("Current source · Revision {revision}"),
                colors.foreground,
            ))
            .child(output_text(current.to_owned(), colors, cx))
            .child(row().child(command_button(
                "run-current",
                "Run Current Source",
                Request::Resolve {
                    pause: token.clone(),
                    choice: Resolution::Current,
                    revision: Some(revision),
                },
                cx,
            ))),
        _ => column()
            .child(label("Current source", colors.foreground))
            .child(label("The cell was deleted.", colors.muted)),
    };
    column()
        .p_3()
        .bg(colors.panel)
        .rounded(px(RADIUS))
        .child(label("Queued source changed", colors.warning))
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

#[derive(Clone)]
enum AttentionTarget {
    Cell(String),
    Run(String),
    Permission(ThreadId),
    RecoveredDraft,
}

impl Notebook {
    fn toggle_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        self.shell.pane_return_focus = self
            .fields
            .get(&self.active)
            .map(|field| field.input.read(cx).focus_handle(cx))
            .or_else(|| Some(self.focus.clone()));
        self.shell.pane_open = true;
        self.shell
            .pane_focus
            .get_or_insert_with(|| cx.focus_handle())
            .focus(window, cx);
        cx.notify();
    }

    fn close_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            } else if let Some(field) = self.fields.get(&self.active) {
                field.input.read(cx).focus_handle(cx).focus(window, cx);
            } else {
                self.focus.focus(window, cx);
            }
        }
        cx.notify();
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

    fn session_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.state.as_ref() else {
            self.interpreter_help(window, cx);
            return;
        };
        let mut details = format!(
            "Python: {}\nSession ID: {}\nNotebook revision: {}\nConnected editors: {}",
            state.python.display(),
            state.id,
            state.revision,
            state.editor_count
        );
        for run in &state.unknown_runs {
            details.push_str(&format!("\nOutcome unknown: {run}"));
        }
        let recover = !state.recovered_drafts.is_empty();
        let choices: &[&str] = if recover {
            &["OK", "Recovered Drafts…"]
        } else {
            &["OK"]
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Info,
            "Session Details",
            Some(&details),
            choices,
            cx,
        );
        if recover {
            cx.spawn_in(window, async move |weak, cx| {
                if answer.await == Ok(1) {
                    let _ = weak.update_in(cx, |this, w, cx| this.choose_recovered_draft(0, w, cx));
                }
            })
            .detach();
        }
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
                    PauseReason::SourceChanged => "Source changed",
                    PauseReason::RunFailed => "Queue paused",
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
                    .map_or_else(|| run.clone(), |view| self.run_title(&view.run));
                items.push((
                    format!("{title} · Outcome unknown"),
                    AttentionTarget::Run(run.clone()),
                ));
            }
            if !state.recovered_drafts.is_empty() {
                items.push((
                    format!("Recovered Drafts ({})", state.recovered_drafts.len()),
                    AttentionTarget::RecoveredDraft,
                ));
            }
        }
        let mut conflicts: Vec<_> = self
            .fields
            .iter()
            .filter(|(_, field)| field.conflict.is_some())
            .map(|(id, _)| (self.row(id), id))
            .collect();
        conflicts.sort_unstable();
        for (row, id) in conflicts {
            items.push((
                format!("Cell {} · Edit conflict", row + 1),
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
                if !self.runs.contains_key(id) {
                    self.session_details(window, cx);
                }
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
        let button = Button::new("attention")
            .accessibility_id("attention")
            .small()
            .ghost()
            .label("Needs attention");
        if items.len() == 1 {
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

    fn actor_label<'a>(&self, id: &'a str, kind: ActorKind) -> &'a str {
        if self.connected() && id == self.actor() {
            return "This window";
        }
        match kind {
            ActorKind::Mac => "Mac window",
            ActorKind::Terminal => "Terminal editor",
            ActorKind::Editor => "Notebook editor",
            ActorKind::Cli => match id {
                "vscode" => "VS Code",
                "zed" => "Zed",
                "cli" | "" => "CLI",
                named => crate::agent_ui::actor_name(named),
            },
        }
    }

    fn result_details(
        &self,
        cell: Option<&str>,
        actor: Option<&str>,
        run: Option<&str>,
        revision: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Button {
        let mut details = format!("Actor ID: {}", actor.unwrap_or("Unknown author"));
        if let Some(id) = run {
            details.push_str(&format!("\nRun ID: {id}"));
        }
        if let Some(id) = cell {
            details.push_str(&format!("\nCell ID: {id}"));
        }
        details.push_str(&format!(
            "\nSource revision: {}",
            revision.map_or_else(|| "Unknown".into(), |rev| rev.to_string())
        ));
        let id = run.map_or_else(
            || ElementId::from("result-details"),
            |id| {
                (
                    ElementId::from("run-result-details"),
                    SharedString::from(id.to_owned()),
                )
                    .into()
            },
        );
        icon_button(id, IconName::Info, "Result Details").on_click(cx.listener(
            move |_, _, window, cx| {
                let _answer = window.prompt(
                    gpui_kit::PromptLevel::Info,
                    "Result Details",
                    Some(&details),
                    &["OK"],
                    cx,
                );
            },
        ))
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
        let revision = run
            .revision
            .map(|rev| format!(" · Revision {rev}"))
            .unwrap_or_default();
        let mut summary = row()
            .justify_between()
            .child(label(format!("{status}{revision} · {by}"), colors.muted))
            .child(self.result_details(
                run.cell.as_deref(),
                Some(&run.actor),
                Some(&run.id),
                run.revision,
                cx,
            ));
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
        self.ensure_field(&id, window, cx);
        let field = &self.fields[&id];
        let active = self.active == id;
        let lines = field.lines;
        let position = index + 1;
        let cell = self.cell(&id);
        let deleted = !id.is_empty() && cell.is_none();
        let mode = match self.editor.mode() {
            Mode::Normal => "Normal",
            Mode::Insert => "Insert",
            Mode::Visual => "Visual",
            Mode::Other => "Command",
        };
        let focused = self.row_focus(&id).contains_focused(window, cx);
        let group = SharedString::from(format!("cell-tools-{id}"));
        let secondary = |control: Button| {
            control.when(!active && !focused, |item| {
                item.opacity(0.)
                    .group_hover(group.clone(), |item| item.opacity(1.))
                    .focus(|item| item.opacity(1.))
            })
        };
        let mut tools = column().items_center().gap_0();
        let hint = if deleted {
            "Draft in deleted cell"
        } else if id == EMPTY_CELL {
            "New cell"
        } else if active {
            mode
        } else {
            ""
        };
        if let Some(cell) = cell {
            let target = cell.id.clone();
            let revision = cell.revision;
            let weak = cx.weak_entity();
            tools = tools.child(
                secondary(icon_button(
                    "cell-actions",
                    IconName::Ellipsis,
                    "Cell actions",
                ))
                .dropdown_menu_with_anchor(
                    gpui_kit::Anchor::TopRight,
                    move |menu, _, _| {
                        let ask = target.clone();
                        let delete = target.clone();
                        let ask_weak = weak.clone();
                        let delete_weak = weak.clone();
                        menu.item(PopupMenuItem::new("Ask Agent…").on_click(
                            move |_, window, cx| {
                                let _ = ask_weak
                                    .update(cx, |this, cx| this.open_inline(&ask, window, cx));
                            },
                        ))
                        .separator()
                        .item(
                            PopupMenuItem::new("Delete Cell…").on_click(move |_, window, cx| {
                                let _ = delete_weak.update(cx, |this, cx| {
                                    this.delete_cell(delete.clone(), revision, window, cx)
                                });
                            }),
                        )
                    },
                ),
            );
        }
        let click_target = id.clone();
        let code = div()
            .min_w_0()
            .overflow_hidden()
            .flex_1()
            .capture_any_mouse_down(cx.listener(
                move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    if event.button == MouseButton::Left {
                        this.click_source(&click_target, window, cx);
                    }
                },
            ))
            .child(
                NativeEditor::new(&field.input)
                    .appearance(false)
                    .bordered(false)
                    .h(px((lines as f32) * 21. + 18.))
                    .aria_label(format!("Python source for cell {position}")),
            );
        let mut body = column().min_w_0();
        if active && let Some((prompt, search)) = self.editor.prompt() {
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
                "Another client deleted this cell."
            } else {
                "Edit conflict"
            };
            let actions = row()
                .child(make_button(
                    "keep-draft",
                    if deleted {
                        "Keep Draft as Cell"
                    } else {
                        "Use My Draft"
                    },
                    move |this, window, cx| this.resolve_draft(&keep, true, window, cx),
                    cx,
                ))
                .child(make_button(
                    "discard-draft",
                    if deleted {
                        "Discard Draft"
                    } else {
                        "Use Published Source"
                    },
                    move |this, window, cx| this.resolve_draft(&discard, false, window, cx),
                    cx,
                ));
            body = body.child(
                column()
                    .p_3()
                    .bg(colors.panel)
                    .rounded(px(RADIUS))
                    .child(label(note, colors.warning))
                    .children(published.map(|source| {
                        column()
                            .child(label("Published source", colors.muted))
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
        let current_result =
            cell.and_then(|cell| cell.result_revision.map(|revision| (cell, revision)));
        let earlier_source = (active && self.has_draft())
            || field.conflict.is_some()
            || current_result.is_some_and(|(cell, revision)| cell.revision != revision);
        let matching_run = latest.filter(|view| {
            current_result.is_some_and(|(cell, revision)| {
                !cell.previous_session
                    && view.run.revision == Some(revision)
                    && cell
                        .result_actor
                        .as_ref()
                        .is_some_and(|actor| actor.id == view.run.actor)
            })
        });
        let mut metadata = None;
        if let Some(run) = running.or(matching_run.filter(|_| !earlier_source)) {
            if run.run.outcome == Some(Outcome::Succeeded) {
                tools = tools.child(secondary(self.result_details(
                    Some(&id),
                    Some(&run.run.actor),
                    Some(&run.run.id),
                    run.run.revision,
                    cx,
                )));
            } else {
                metadata = Some(self.run_summary(run, Pane::Cell, colors, cx));
            }
        } else if let Some((cell, revision)) = current_result {
            let actor = cell.result_actor.as_ref();
            let details = self.result_details(
                Some(&id),
                actor.map(|a| a.id.as_str()),
                matching_run.map(|view| view.run.id.as_str()),
                Some(revision),
                cx,
            );
            if cell.previous_session || earlier_source {
                let by = actor.map_or("Unknown author", |a| self.actor_label(&a.id, a.kind));
                let status = match (cell.previous_session, earlier_source) {
                    (true, true) => "Earlier Python session · Earlier source",
                    (true, false) => "Earlier Python session",
                    _ => "Earlier source",
                };
                metadata = Some(
                    row()
                        .child(label(
                            format!("{status} · Revision {revision} · {by}"),
                            colors.muted,
                        ))
                        .child(details),
                );
            } else {
                tools = tools.child(secondary(details));
            }
            if let Some(run) = latest
                && matches!(
                    run.run.outcome,
                    Some(Outcome::Failed | Outcome::Interrupted | Outcome::Unknown)
                )
            {
                body = body.child(self.run_summary(run, Pane::Cell, colors, cx));
            }
        } else if let Some(run) = latest {
            metadata = Some(self.run_summary(run, Pane::Cell, colors, cx));
        } else if let Some(cell) = cell
            && (cell.previous_session
                || self
                    .cell_outputs
                    .get(&id)
                    .is_some_and(|range| range.count != 0))
        {
            let status = if cell.previous_session {
                "Earlier Python session · Unknown revision"
            } else {
                "Unknown revision"
            };
            metadata = Some(
                row()
                    .child(label(status, colors.muted))
                    .child(self.result_details(
                        Some(&id),
                        cell.result_actor.as_ref().map(|actor| actor.id.as_str()),
                        None,
                        None,
                        cx,
                    )),
            );
        }
        let range = running
            .or(matching_run)
            .map(|run| &run.outputs)
            .or_else(|| self.cell_outputs.get(&id))
            .cloned();
        let mut activity = column();
        for run in indexed
            .into_iter()
            .flat_map(|index| &index.waiting)
            .filter_map(|id| self.runs.get(id))
        {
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
                activity = activity.child(source_change(
                    Some(&run.run),
                    pause,
                    cell.map(|cell| cell.source.as_str()),
                    colors,
                    cx,
                ));
            } else if pause.reason == PauseReason::RunFailed {
                activity = activity.child(row().child(command_button(
                    "resume",
                    "Resume Queue",
                    Request::Resume {
                        pause: pause.id.clone(),
                    },
                    cx,
                )));
            }
        }
        let interrupt = running.map(|view| view.run.id.clone());
        let output = range.filter(|range| range.count != 0).map(|range| {
            output_list(
                &range,
                self.output(&range, window, cx),
                Pane::Cell,
                colors,
                cx,
            )
        });
        let mut gutter = column()
            .items_center()
            .w(px(GUTTER_WIDTH))
            .flex_shrink_0()
            .pt_1()
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .text_color(colors.muted)
                    .child(format!("{position:02}")),
            );
        if !deleted {
            let run = id.clone();
            let (icon, title) = if interrupt.is_some() {
                (IconName::Square, "Interrupt cell")
            } else {
                (IconName::Play, "Run cell")
            };
            gutter = gutter.child(icon_button("run", icon, title).on_click(cx.listener(
                move |this, _, window, cx| {
                    if let Some(id) = &interrupt {
                        this.command(Request::Interrupt { id: id.clone() }, window, cx);
                    } else {
                        this.run_cell(&run, window, cx);
                    }
                },
            )));
        }
        let row_content = row()
            .items_start()
            .gap(px(TIGHT_SPACE))
            .py_2()
            .pr_3()
            .border_l_2()
            .border_color(if active {
                colors.accent
            } else {
                gpui_kit::transparent_black()
            })
            .child(gutter)
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(row().items_start().child(code).child(tools))
                    .when(!hint.is_empty(), |b| {
                        b.child(div().text_xs().text_color(colors.muted).child(hint))
                    })
                    .child(body)
                    .children(metadata)
                    .children(output)
                    .child(activity)
                    .children(self.render_inline(&id, window, cx))
                    .children(self.render_edits(&id, window, cx)),
            );
        div()
            .id((ElementId::from("cell"), SharedString::from(id.clone())))
            .group(group)
            .track_focus(self.row_focus(&id))
            .w_full()
            .max_w(px(CONTENT_WIDTH))
            .mx_auto()
            .px(px(SPACE))
            .py_1()
            .when(index != 0, |cell| {
                cell.border_t_1().border_color(colors.border.opacity(0.45))
            })
            .child(row_content)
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
            let row = run
                .and_then(|run| run.cell.as_deref())
                .filter(|id| self.rows.get(self.row(id)).is_some_and(|row| row == id));
            let text = match pause.reason {
                PauseReason::SourceChanged => "Queue paused for a changed cell",
                PauseReason::RunFailed => "Queue paused after a failed or interrupted run",
                PauseReason::WorkerLost => "Python process disconnected",
            };
            section = section.child(label(text, colors.foreground));
            if pause.reason == PauseReason::SourceChanged && row.is_none() {
                section = section.child(source_change(run, pause, None, colors, cx));
            } else if pause.reason == PauseReason::WorkerLost
                || pause.reason == PauseReason::RunFailed && row.is_none()
            {
                section = section.child(command_button(
                    "resume-activity",
                    "Resume Queue",
                    Request::Resume {
                        pause: pause.id.clone(),
                    },
                    cx,
                ));
            } else if let Some(id) = row {
                let id = id.to_owned();
                section = section.child(make_button(
                    "show-paused-cell",
                    "Show Cell",
                    move |this, window, cx| this.reveal_notebook_cell(&id, window, cx),
                    cx,
                ));
            }
        }
        section = section.children(self.render_edit_activity(window, cx));
        if self.activity_rows.is_empty() {
            return section.child(label("No runs yet.", colors.muted).p_3());
        }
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
            .child(content)
            .children(selected.map(|id| self.run_detail(&id, colors, window, cx)))
    }

    fn selected_activity_run(&self) -> Option<&String> {
        self.shell
            .selected_run
            .as_ref()
            .filter(|id| self.runs.contains_key(*id))
    }

    fn run_title(&self, run: &Run) -> String {
        match run.cell.as_ref() {
            None => "Scratch run".into(),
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
        let text = format!("{title} · {actor} · {status}");
        Button::new((
            ElementId::from("activity-run"),
            SharedString::from(id.clone()),
        ))
        .ghost()
        .w_full()
        .h(px(47.))
        .rounded_none()
        .justify_start()
        .accessibility_label(text)
        .toggled(selected)
        .when(selected, |button| button.bg(colors.panel))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    row()
                        .justify_between()
                        .child(label(title, colors.foreground))
                        .child(div().text_xs().text_color(colors.muted).child(status)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .truncate()
                        .child(actor.to_owned()),
                ),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.shell.selected_run = Some(id.clone());
            cx.notify();
        }))
        .into_any_element()
    }

    pub(crate) fn run_detail(
        &mut self,
        id: &str,
        colors: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = &self.runs[id];
        let keep = view.run.cell.is_none()
            && matches!(
                view.run.outcome,
                Some(Outcome::Succeeded | Outcome::Failed | Outcome::Interrupted)
            );
        let outputs = view.outputs.clone();
        let header = self.run_title(&view.run);
        let source = view.run.source.clone();
        let body = column()
            .flex_shrink_0()
            .child(label(header, colors.foreground))
            .child(self.run_summary(view, Pane::Activity, colors, cx))
            .child(output_text(source, colors, cx))
            .when(outputs.count != 0, |detail| {
                detail.child(output_list(
                    &outputs,
                    self.output(&outputs, window, cx),
                    Pane::Activity,
                    colors,
                    cx,
                ))
            })
            .when(keep, |detail| {
                detail.child(row_button_keep(id.to_owned(), cx))
            });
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
            .border_color(colors.border)
            .bg(colors.surface)
            .child(body)
            .into_any_element()
    }

    fn pick_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                        this.select_project(path, window, cx);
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

    fn render_content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = Colors::from(cx);
        if self.state.is_some() {
            let entity = cx.weak_entity();
            list(self.scroll.clone(), move |index, window, cx| {
                entity
                    .update(cx, |this, cx| {
                        this.render_cell(index, Colors::from(cx), window, cx)
                    })
                    .unwrap_or_else(|_| div().into_any_element())
            })
            .size_full()
            .py(px(SPACE))
            .into_any_element()
        } else if self.connecting {
            label("Opening notebook…", colors.muted)
                .size_full()
                .p_6()
                .into_any_element()
        } else {
            column()
                .size_full()
                .p_6()
                .child(label("Python session is unavailable.", colors.foreground))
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

fn row_button_keep(id: String, cx: &mut Context<Notebook>) -> Div {
    row().child(command_button(
        "keep",
        "Keep as Cell",
        Request::Keep { id },
        cx,
    ))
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
        self.bind_project(window, cx);
        let colors = Colors::from(cx);
        let connected = self.state.is_some() && self.connected();
        let pane_open = self.shell.pane_open;
        let navigator_pinned = Shell::navigator_pinned(window);
        let navigator_open = self.project_picker_open();
        self.activity = pane_open && self.shell.tab == PaneTab::Activity;
        let title: String = self
            .path
            .as_ref()
            .and_then(|path| path.file_name())
            .map_or_else(
                || "Untitled".into(),
                |name| name.to_string_lossy().into_owned(),
            );
        let dirty = self.state.as_ref().is_some_and(|state| state.dirty()) || self.has_draft();
        let mut controls = row().gap_1();
        if connected {
            controls = controls.child(
                icon_button("add", IconName::Plus, "Add Cell")
                    .on_click(cx.listener(|this, _, window, cx| this.add_cell(None, window, cx))),
            );
        }
        if let Some(attention) = self.attention_control(cx) {
            controls = controls.child(attention);
        }
        controls = controls
            .child(
                icon_button(
                    "project-picker-toggle",
                    if navigator_open {
                        IconName::PanelLeftClose
                    } else {
                        IconName::PanelLeftOpen
                    },
                    "Project Navigator",
                )
                .accessibility_id("project-picker-toggle")
                .toggled(navigator_open)
                .tooltip("Project Navigator (⌘⇧J)")
                .on_click(cx.listener(|this, _, window, cx| this.show_project_picker(window, cx))),
            )
            .child(
                icon_button(
                    "toggle-sidebar",
                    if pane_open {
                        IconName::PanelRightClose
                    } else {
                        IconName::PanelRightOpen
                    },
                    "Activity and threads",
                )
                .accessibility_id("toggle-sidebar")
                .toggled(pane_open)
                .tooltip("Activity and threads (⌘⌥B)")
                .on_click(cx.listener(|this, _, window, cx| this.toggle_pane(window, cx))),
            );
        let bar = TitleBar::new()
            .h(px(38.))
            .bg(colors.frame)
            .border_color(colors.border)
            .pr_2()
            .child(
                row()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(title),
                    )
                    .when(dirty, |title| {
                        title.child(div().text_xs().text_color(colors.muted).child("Edited"))
                    }),
            )
            .child(controls);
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
            let tabs = [
                (PaneTab::Activity, "Activity"),
                (PaneTab::Threads, "Threads"),
            ];
            let header = tabs.into_iter().fold(
                row().gap_1().h(px(40.)).px_2().flex_shrink_0(),
                |bar, (tab, name)| {
                    bar.child(
                        Button::new(name)
                            .small()
                            .ghost()
                            .label(name)
                            .selected(self.shell.tab == tab)
                            .toggled(self.shell.tab == tab)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.shell.tab = tab;
                                cx.notify();
                            })),
                    )
                },
            );
            let content = match self.shell.tab {
                PaneTab::Activity => self.render_activity(colors, window, cx).into_any_element(),
                PaneTab::Threads => self.render_agent_detail(window, cx),
            };
            let focus = self
                .shell
                .pane_focus
                .get_or_insert_with(|| cx.focus_handle());
            div()
                .id("right-panel")
                .accessibility_id("right-panel")
                .role(gpui_kit::Role::Region)
                .aria_label("Activity and threads")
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
                .w(Shell::pane_width(window))
                .border_l_1()
                .border_color(colors.border)
                .bg(colors.frame)
                .when(!Shell::pane_pinned(window), |pane| {
                    pane.absolute()
                        .top_0()
                        .right_0()
                        .occlude()
                        .bg(colors.background)
                        .shadow_md()
                })
                .child(header.child(
                    icon_button("session-details", IconName::Info, "Session Details").on_click(
                        cx.listener(|this, _, window, cx| this.session_details(window, cx)),
                    ),
                ))
                .child(content)
        });
        let navigator = navigator_open.then(|| self.render_project_picker(colors, window, cx));
        let (pinned, picker) = if navigator_pinned {
            (navigator, None)
        } else {
            (None, navigator)
        };
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .text_color(colors.foreground)
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::keyboard))
            .on_action(
                cx.listener(|this, _: &AskActiveAgent, window, cx| {
                    this.ask_active_agent(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ShowSessionDetails, window, cx| {
                this.session_details(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ToggleRightPane, window, cx| this.toggle_pane(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ShowProjectAgents, window, cx| {
                this.show_project_picker(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &OpenProject, window, cx| this.pick_project(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SaveNotebook, window, cx| {
                    this.save(false, false, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &SaveNotebookAs, window, cx| {
                this.save(true, false, window, cx)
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
                    .children(pinned)
                    .child(
                        div()
                            .id("notebook-page")
                            .role(gpui_kit::Role::Region)
                            .aria_label("Notebook")
                            .test_support()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .bg(colors.surface)
                            .child(main.cached(div().flex_1().min_h_0().w_full().style().clone())),
                    )
                    .when(pane_open && !Shell::pane_pinned(window), |layout| {
                        layout.child(div().absolute().inset_0().occlude().on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.close_pane(window, cx)),
                        ))
                    })
                    .children(pane)
                    .children(picker),
            );
        if self.message.is_some() || self.state.is_some() && !self.connected() && !self.connecting {
            root = root.child(
                row()
                    .justify_between()
                    .px(px(LONG_SPACE))
                    .py_2()
                    .border_t_1()
                    .border_color(colors.border)
                    .bg(colors.frame)
                    .when(
                        self.state.is_some() && !self.connected() && !self.connecting,
                        |bar| {
                            bar.child(label("Python disconnected", colors.warning))
                                .child(make_button(
                                    "reconnect",
                                    "Reconnect",
                                    |this, w, cx| this.connect(None, w, cx),
                                    cx,
                                ))
                        },
                    )
                    .children(
                        self.message
                            .as_ref()
                            .map(|message| label(message.clone(), colors.foreground)),
                    ),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, TestAppContext, size};

    use super::*;
    use crate::output::PreviewColumn;

    struct TableHarness(Entity<TableState<PreviewRows>>);

    impl Render for TableHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let preview = &self.0.read(cx).delegate().0;
            preview_table(&self.0, preview.caption(), preview.rows.len())
        }
    }

    #[gpui_kit::test]
    fn focused_table_renders_visible_previews_and_navigates_both_axes(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(375.), px(430.)), |window, cx| {
            TableHarness(cx.new(|cx| {
                let preview = Arc::new(Preview {
                    total_rows: 100,
                    total_columns: 32,
                    columns: (0..32)
                        .map(|index| PreviewColumn {
                            name: format!("Column {index}"),
                            dtype: "int".into(),
                        })
                        .collect(),
                    rows: (0..100)
                        .map(|index| vec![SharedString::from(index.to_string()); 32])
                        .collect(),
                    truncated_values: 0,
                });
                preview_state(preview, window, cx)
            }))
        });
        cx.run_until_parked();
        window
            .update(cx, |table, window, cx| {
                table.0.focus_handle(cx).focus(window, cx);
                assert!(table.0.read(cx).visible_range().rows().end < 100);
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "right right right pagedown");
        window
            .update(cx, |table, _, cx| {
                let state = table.0.read(cx);
                let (row, column) = state.selected_cell().unwrap();
                assert!(row > 0);
                assert_eq!(column, 3);
                assert!(state.visible_range().rows().end < 100);
            })
            .unwrap();
    }
}
