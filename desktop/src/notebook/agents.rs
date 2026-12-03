use super::*;
use crate::{
    agent_runtime::{Attachment, NotebookLink, ThreadStore, TurnContext, TurnStatus},
    agent_ui::{Project, ProjectEvent, ThreadId},
    appearance::{Colors, PaneTab},
    preferences::{Preferences, project_for_notebook},
};
use gpui_kit::{
    AnyElement, ClipboardItem, Div, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    WeakEntity,
    base::Root,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Enter, Escape, InputState, Textarea, TextareaState},
    },
    div,
};
use turbobook::protocol::{EditKind, EditRef};

mod conversation;
mod edits;
mod navigator;
mod threads;

const REPLY_RUNNING: &str = "Wait for the agent reply to finish, then try again.";

struct Inline {
    cell: String,
    focus: FocusHandle,
    prompt: Entity<TextareaState>,
    source: String,
    revision: Option<u64>,
    selection: Option<String>,
    pending: Option<String>,
}

#[derive(Default)]
pub(super) struct AgentPanel {
    project: Option<Entity<Project>>,
    observer: Option<Subscription>,
    explicit_root: Option<PathBuf>,
    bound_path: Option<PathBuf>,
    binding_attempted: bool,
    inline: Option<Inline>,
    selected: Option<ThreadId>,
    navigator: navigator::Navigator,
    detail: Option<Entity<AgentDetail>>,
    thread_prompt: Option<Entity<TextareaState>>,
    composer_thread: Option<String>,
    composers: HashMap<String, Entity<TextareaState>>,
    rename_thread: Option<(ThreadId, Entity<InputState>)>,
    conversations: HashMap<ThreadId, conversation::Conversation>,
    navigation: Option<(NotebookLink, Option<ReviewReturn>)>,
    edits: edits::Edits,
    review: Option<Review>,
    receipt_focus: Option<ReceiptFocus>,
}

impl AgentPanel {
    pub(super) fn inline_cell(&self) -> Option<&str> {
        self.inline.as_ref().map(|form| form.cell.as_str())
    }

    pub(super) fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.inline
            .as_ref()
            .is_some_and(|form| form.focus.contains_focused(window, cx))
            || self.navigator.has_focus(window, cx)
    }
}

#[derive(Clone)]
struct ReviewReturn {
    window: gpui_kit::AnyWindowHandle,
    target: ThreadId,
    receipt: Option<ReceiptFocus>,
    position: Option<conversation::ReadingPosition>,
}

#[derive(Clone)]
struct ReceiptFocus {
    turn: String,
    index: usize,
    focus: FocusHandle,
}

struct Review {
    link: NotebookLink,
    origin: ReviewReturn,
    back: FocusHandle,
    diff: Option<edits::Diff>,
    error: Option<String>,
    shown: usize,
}

struct AgentDetail(WeakEntity<Notebook>);

impl Render for AgentDetail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0
            .update(cx, |notebook, cx| notebook.render_threads(window, cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

fn stack() -> Div {
    div().flex().flex_col().gap(px(6.)).min_w_0()
}
fn row() -> Div {
    div().flex().items_center().flex_wrap().gap(px(5.))
}
fn action(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    f: impl Fn(&mut Notebook, &mut Window, &mut Context<Notebook>) + 'static,
    cx: &Context<Notebook>,
) -> Button {
    Button::new(id)
        .small()
        .ghost()
        .label(label)
        .on_click(cx.listener(move |n, _, w, cx| f(n, w, cx)))
}

fn prompt(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<Notebook>,
) -> Entity<TextareaState> {
    cx.new(|cx| TextareaState::new(window, cx).placeholder(placeholder))
}

fn status_text(status: &TurnStatus) -> String {
    match status {
        TurnStatus::Running => "Working…".into(),
        TurnStatus::Complete => "Completed".into(),
        TurnStatus::Cancelled => "Cancelled".into(),
        TurnStatus::Failed(msg) | TurnStatus::NeedsNewSession(msg) => {
            // Older histories stored error chains directly in the reply status.
            if ["ACP ", "os error ", "closed channel", ": "]
                .iter()
                .any(|technical| msg.contains(technical))
            {
                if matches!(status, TurnStatus::NeedsNewSession(_)) {
                    "The agent could not load its earlier messages.".into()
                } else {
                    "The agent could not finish its reply.".into()
                }
            } else {
                msg.clone()
            }
        }
    }
}

impl Notebook {
    pub(crate) fn render_agent_detail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.agents.review.is_some() {
            return self.render_agent_review(window, cx);
        }
        self.agents
            .detail
            .get_or_insert_with(|| {
                let notebook = cx.weak_entity();
                cx.new(|_| AgentDetail(notebook))
            })
            .clone()
            .into_any_element()
    }

    pub(super) fn uses_agent_project(&self) -> bool {
        self.agents.project.is_some() || self.agents.inline.is_some()
    }

    pub(crate) fn set_initial_project_root(&mut self, root: PathBuf) {
        self.agents.explicit_root = Some(root);
        self.agents.binding_attempted = false;
    }

    pub(crate) fn bound_project_root(&self, cx: &App) -> Option<PathBuf> {
        self.agents
            .project
            .as_ref()
            .map(|project| project.read(cx).root.clone())
            .or_else(|| self.agents.explicit_root.clone())
    }

    pub(super) fn agent_sources_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(project) = &self.agents.project {
            project.update(cx, |_, cx| cx.emit(ProjectEvent::SourceChanged));
        }
    }

    pub(crate) fn bind_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.binding_attempted && self.agents.bound_path == self.path {
            return;
        }
        self.agents.binding_attempted = true;
        self.agents.bound_path = self.path.clone();
        let root = match &self.path {
            Some(path) => Preferences::current(cx).project_root(
                path,
                self.agents
                    .explicit_root
                    .as_deref()
                    .filter(|r| path.starts_with(r)),
            ),
            None => match self.agents.explicit_root.clone() {
                Some(p) => Ok(p),
                None => {
                    self.set_agent_project(None, window, cx);
                    return;
                }
            },
        };
        match root {
            Ok(root) => {
                let project = Project::open(root, cx);
                self.set_agent_project(Some(project), window, cx);
            }
            Err(e) => {
                self.set_agent_project(None, window, cx);
                self.message = Some(crate::agent_runtime::user_error(
                    &e,
                    "Could not open the project folder.",
                ));
            }
        }
    }

    fn set_agent_project(
        &mut self,
        project: Option<Entity<Project>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.agents.project == project || self.closing {
            return;
        }
        self.check_agent_before_leaving(
            window,
            cx,
            Box::new(move |notebook, window, cx| {
                notebook.replace_agent_project(project, window, cx);
                cx.notify();
            }),
        );
    }

    fn replace_agent_project(
        &mut self,
        project: Option<Entity<Project>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = window.window_handle().window_id();
        if let Some(old) = &self.agents.project {
            old.update(cx, |old, _| old.detach_window(id));
        }
        if let Some(project) = &project {
            project.update(cx, |project, _| project.attach_window(id));
        }
        self.agents.observer = project
            .as_ref()
            .map(|project| cx.subscribe_in(project, window, Self::on_project_event));
        self.agents.project = project;
        self.agents.selected = None;
        self.agents.navigator.reset();
        self.agents.composers.clear();
        self.agents.conversations.clear();
        self.agents.composer_thread = None;
        self.agents.thread_prompt = None;
        self.agents.rename_thread = None;
        self.agents.review = None;
    }

    pub(super) fn detach_agent_window(&self, window: &Window, cx: &mut App) {
        if let Some(project) = &self.agents.project {
            let id = window.window_handle().window_id();
            project.update(cx, |project, _| project.detach_window(id));
        }
    }

    pub(super) fn check_agent_before_leaving(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        leave: LeaveAction,
    ) {
        let Some(project) = self.last_agent_project(window, cx) else {
            leave(self, window, cx);
            return;
        };
        if project.has_running_turn() {
            self.message = Some(REPLY_RUNNING.into());
            cx.notify();
            return;
        }
        let Some(store) = project.unprotected_store() else {
            leave(self, window, cx);
            return;
        };
        self.closing = true;
        let retry = store.clone();
        let job = cx.background_spawn(async move { retry.protect_replies() });
        cx.spawn_in(window, async move |weak, cx| {
            if let Err(error) = job.await {
                eprintln!("Turbobook could not save the agent reply: {error:#}");
            }
            let _ = weak.update_in(cx, |notebook, window, cx| {
                notebook.closing = false;
                if notebook.last_agent_project(window, cx).is_some()
                    && store.has_unprotected_replies()
                {
                    notebook.unsaved_reply_prompt(store, false, window, cx, leave);
                } else {
                    notebook.check_agent_before_leaving(window, cx, leave);
                }
            });
        })
        .detach();
    }

    fn last_agent_project<'a>(&self, window: &Window, cx: &'a App) -> Option<&'a Project> {
        self.agents
            .project
            .as_ref()
            .map(|project| project.read(cx))
            .filter(|project| !project.has_other_window(window.window_handle().window_id(), cx))
    }

    fn unsaved_reply_prompt(
        &mut self,
        store: ThreadStore,
        copied: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        leave: LeaveAction,
    ) {
        self.closing = true;
        let detail = if copied {
            "Copied the reply text to the clipboard. Try to save again or keep this project open."
        } else {
            "Turbobook could not save the reply to thread history or to a recovery file. Try to save again, copy the reply text, or keep this project open."
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            "Could not save the agent reply",
            Some(detail),
            &["Retry Save", "Copy Reply", "Keep Open"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let answer = answer.await;
            let _ = weak.update_in(cx, |notebook, window, cx| {
                notebook.closing = false;
                match answer {
                    Ok(0) => notebook.check_agent_before_leaving(window, cx, leave),
                    Ok(1) => {
                        let replies = store.unprotected_replies();
                        if replies.is_empty() {
                            notebook.message = Some("The agent reply is saved.".into());
                            cx.notify();
                        } else {
                            cx.write_to_clipboard(ClipboardItem::new_string(replies.join("\n\n")));
                            notebook.unsaved_reply_prompt(store, true, window, cx, leave);
                        }
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    fn on_project_event(
        &mut self,
        project: &Entity<Project>,
        event: &ProjectEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane_open = self.shell.tab == PaneTab::Threads && self.shell.pane_open;
        let navigator_open =
            self.project_picker_open() || crate::appearance::Shell::navigator_pinned(window);
        let summary_changed = !matches!(
            event,
            ProjectEvent::SourceChanged
                | ProjectEvent::Turn {
                    summary_changed: false,
                    ..
                }
        );
        if summary_changed && self.refresh_permissions(project.read(cx)) {
            cx.notify();
        }
        match event {
            ProjectEvent::SourceChanged => {
                if pane_open
                    && let Some(detail) = &self.agents.detail
                    && self.agents.selected.as_ref().is_some_and(|target| {
                        project
                            .read(cx)
                            .attachments
                            .get(&target.0)
                            .is_some_and(|attachments| !attachments.is_empty())
                    })
                {
                    detail.update(cx, |_, cx| cx.notify());
                }
                if navigator_open {
                    cx.notify();
                }
            }
            ProjectEvent::Created { id, window: owner }
                if *owner == window.window_handle().window_id() =>
            {
                self.select_agent(ThreadId(id.clone()), window, cx);
                self.focus_thread_composer(id, window, cx);
            }
            ProjectEvent::InlineSubmitted { id, error } => {
                if let Some(inline) = self
                    .agents
                    .inline
                    .as_mut()
                    .filter(|i| i.pending.as_ref() == Some(id))
                {
                    if let Some(error) = error {
                        inline.pending = None;
                        self.message = Some(error.clone());
                    } else if project
                        .read(cx)
                        .thread(id)
                        .and_then(|thread| thread.turns.first())
                        .is_some_and(|turn| {
                            turn.prompt.as_str() == inline.prompt.read(cx).value().as_ref()
                        })
                    {
                        if self.active == inline.cell && inline.focus.contains_focused(window, cx) {
                            self.close_inline(window, cx);
                        } else if let Some(inline) = self.agents.inline.take() {
                            self.remeasure(&inline.cell);
                        }
                    } else {
                        inline.pending = None;
                    }
                    cx.notify();
                }
            }
            ProjectEvent::Deleted { target, origin } => {
                self.agents.navigator.remove_target(target);
                if self.agents.selected.as_ref() == Some(target) {
                    self.agents.selected = None;
                    self.agents.receipt_focus = None;
                }
                if self.agents.composer_thread.as_deref() == Some(&target.0) {
                    self.agents.composer_thread = None;
                    self.agents.thread_prompt = None;
                }
                if self
                    .agents
                    .rename_thread
                    .as_ref()
                    .is_some_and(|(id, _)| id == target)
                {
                    self.agents.rename_thread = None;
                }
                if self
                    .agents
                    .review
                    .as_ref()
                    .is_some_and(|review| &review.origin.target == target)
                {
                    self.agents.review = None;
                }
                self.agents.composers.remove(&target.0);
                self.agents.conversations.remove(target);
                if let Some(origin) = origin
                    && origin.notebook == self.path
                    && let Some(cell) = &origin.cell
                {
                    self.remeasure(cell);
                }
                if let Some(detail) = &self.agents.detail {
                    detail.update(cx, |_, cx| cx.notify());
                }
                cx.notify();
            }
            ProjectEvent::Ready | ProjectEvent::Catalog | ProjectEvent::Created { .. } => {
                if pane_open && let Some(detail) = &self.agents.detail {
                    detail.update(cx, |_, cx| cx.notify());
                }
                if matches!(event, ProjectEvent::Ready) {
                    self.scroll.remeasure_items(0..self.rows.len());
                    cx.notify();
                } else if pane_open || navigator_open {
                    cx.notify();
                }
            }
            ProjectEvent::Turn {
                target,
                summary_changed,
            } => {
                if self.message.as_deref() == Some(REPLY_RUNNING)
                    && !project.read(cx).has_running_turn()
                {
                    self.message = None;
                    cx.notify();
                }
                if *summary_changed {
                    if let Some(origin) =
                        project.read(cx).thread(&target.0).and_then(|t| t.origin())
                        && origin.notebook == self.path
                        && let Some(cell) = &origin.cell
                    {
                        self.remeasure(cell);
                        cx.notify();
                    }
                    if navigator_open {
                        cx.notify();
                    }
                }
                if pane_open
                    && self.agents.selected.as_ref() == Some(target)
                    && let Some(detail) = &self.agents.detail
                {
                    detail.update(cx, |_, cx| cx.notify());
                }
            }
        }
    }

    pub(crate) fn select_project(
        &mut self,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = if let Some(path) = &self.path {
            project_for_notebook(path, Some(&folder))
        } else {
            folder.canonicalize().map_err(Into::into)
        };
        match root {
            Ok(root) => {
                if let Err(error) = Preferences::current(cx).remember_project(&root, cx) {
                    self.message = Some(crate::agent_runtime::user_error(
                        &error,
                        "Could not remember the project folder.",
                    ));
                }
                self.agents.explicit_root = Some(root);
                self.agents.binding_attempted = false;
                self.bind_project(window, cx);
            }
            Err(e) => {
                self.message = Some(crate::agent_runtime::user_error(
                    &e,
                    "Choose a project folder that contains this notebook.",
                ))
            }
        }
        cx.notify();
    }

    pub(crate) fn ask_active_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_inline(&self.active.clone(), window, cx);
    }

    pub(crate) fn open_inline(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let id = id.to_owned();
        if self.active != id {
            if self
                .fields
                .get(&self.active)
                .is_some_and(|f| f.dirty(&self.active, cx))
            {
                self.message =
                    Some("Apply the current edits before asking about another cell.".into());
                cx.notify();
                return;
            }
            self.enter_now(&id, false, false, window, cx);
        }
        self.bind_project(window, cx);
        if let Some(previous) = &self.agents.inline {
            self.remeasure(&previous.cell);
        }
        if !self.agents.inline.as_ref().is_some_and(|i| i.cell == id) {
            let Some(field) = self.fields.get(&id) else {
                return;
            };
            let input = field.input.read(cx);
            let selection = input.selected_text().to_string();
            self.agents.inline = Some(Inline {
                cell: id.clone(),
                source: input.value().to_string(),
                focus: cx.focus_handle(),
                prompt: prompt("Ask about this cell…", window, cx),
                revision: field.revision,
                selection: (!selection.is_empty()).then_some(selection),
                pending: None,
            });
        }
        self.agents
            .inline
            .as_ref()
            .unwrap()
            .prompt
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
        self.remeasure(&id);
        cx.notify();
    }

    fn close_inline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = self.agents.inline.take() {
            self.remeasure(&i.cell);
        }
        self.focus_active_cell(window, cx);
        cx.notify();
    }

    fn composer(&self, input: &Entity<TextareaState>, inline: bool, cx: &Context<Self>) -> Div {
        let label = if inline {
            "Cell agent prompt"
        } else {
            "Project thread message"
        };
        let mut field = div().capture_action(cx.listener(move |n, enter: &Enter, w, cx| {
            if enter.secondary {
                cx.stop_propagation();
                if inline {
                    n.send_inline(w, cx);
                } else {
                    n.send_thread(false, w, cx);
                }
            }
        }));
        if inline {
            field = field.capture_action(cx.listener(|n, _: &Escape, w, cx| {
                cx.stop_propagation();
                n.close_inline(w, cx);
            }));
        }
        field.child(
            Textarea::new(input)
                .bg(Colors::from(cx).panel)
                .aria_label(label)
                .h(px(if inline { 52. } else { 62. }))
                .bordered(!inline),
        )
    }

    fn inline_context(&self, id: &str, selection: Option<String>) -> Option<TurnContext> {
        let path = self.path.as_ref()?;
        let cell = self.cell(id)?;
        let session = self.state.as_ref()?.id.clone();
        let mut uri = url::Url::from_file_path(path).ok()?;
        let fragment = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("cell", id)
            .append_pair("revision", &cell.revision.to_string())
            .finish();
        uri.set_fragment(Some(&fragment));
        let mut attachments = vec![Attachment {
            uri: uri.to_string(),
            title: format!(
                "{} · Cell {}",
                path.file_name()?.to_string_lossy(),
                self.row(id) + 1,
            ),
            text: cell.source.clone(),
            session: Some(session.clone()),
        }];
        if let Some(text) = selection {
            attachments.push(Attachment {
                uri: format!("{uri}&selection"),
                title: "Selection".into(),
                text,
                session: Some(session.clone()),
            });
        }
        Some(TurnContext {
            notebook: Some(path.clone()),
            cell: Some(id.into()),
            revision: Some(cell.revision),
            attachments,
            session: Some(session),
        })
    }

    fn send_inline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = &self.agents.inline else { return };
        let text = i.prompt.read(cx).value().to_string();
        if text.trim().is_empty() || self.publishing || i.pending.is_some() {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to the notebook before you ask the agent.".into());
            cx.notify();
            return;
        }
        let save_first = self.path.is_none();
        if !save_first && Preferences::current(cx).adapter.is_none() {
            crate::appearance::open_agent_settings(cx);
            return;
        }
        if !save_first
            && !self
                .agents
                .project
                .as_ref()
                .is_some_and(|p| p.read(cx).ready())
        {
            self.message = Some(
                "The project agent is unavailable. Check the project folder and agent settings."
                    .into(),
            );
            cx.notify();
            return;
        }
        let id = i.cell.clone();
        if self.active != id {
            self.message = Some("Select this cell again before you send the prompt.".into());
            cx.notify();
            return;
        }
        let Some(field) = self.fields.get(&id) else {
            return;
        };
        let current_revision = self.cell(&id).map(|cell| cell.revision);
        if field.input.read(cx).text() != i.source.as_str() || i.revision != current_revision {
            self.refresh_inline_context(cx);
            return;
        }
        let input = i.prompt.clone();
        if id.is_empty() {
            let source = i.source.clone();
            let insert = self.active_mode() == Mode::Insert;
            if save_first && source.trim().is_empty() {
                self.choose_save(true, false, window, cx);
                return;
            }
            let submission = CellSubmission::Add {
                kind: CellKind::Code,
                source: source.clone(),
                index: None,
                run: None,
            };
            self.submit_cell(
                submission,
                Box::new(move |n, accepted, w, cx| {
                    let stable = accepted.id.clone();
                    let revision = accepted.revision;
                    if n.reconcile_publish_reply("", source, accepted, w, cx)
                        && let Some(inline) = n.agents.inline.as_mut().filter(|i| i.prompt == input)
                    {
                        inline.cell = stable.clone();
                        inline.revision = Some(revision);
                        n.enter_now(&stable, insert, true, w, cx);
                        if save_first {
                            n.choose_save(true, false, w, cx);
                        } else {
                            n.start_inline(&input, text, cx);
                        }
                    }
                }),
                window,
                cx,
            );
        } else if save_first {
            self.save(false, false, window, cx);
        } else {
            self.publish(
                false,
                Box::new(move |n, _, cx| {
                    n.start_inline(&input, text, cx);
                }),
                window,
                cx,
            );
        }
    }

    fn refresh_inline_context(&mut self, cx: &mut Context<Self>) {
        let Some(i) = &mut self.agents.inline else {
            return;
        };
        let Some(field) = self.fields.get(&i.cell) else {
            return;
        };
        i.source = field.input.read(cx).value().to_string();
        i.revision = self
            .state
            .as_ref()
            .and_then(|state| state.cells.iter().find(|cell| cell.id == i.cell))
            .map(|cell| cell.revision);
        i.selection = None;
        self.message = Some("The source changed. Review the current cell before sending.".into());
        cx.notify();
    }

    fn start_inline(
        &mut self,
        input: &Entity<TextareaState>,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let Some(i) = self
            .agents
            .inline
            .as_ref()
            .filter(|i| &i.prompt == input && i.pending.is_none())
        else {
            return;
        };
        let Some(context) = self.inline_context(&i.cell, i.selection.clone()) else {
            self.message = Some("Select an applied cell in a saved notebook.".into());
            cx.notify();
            return;
        };
        if context.attachments[0].text != i.source {
            self.refresh_inline_context(cx);
            return;
        }
        let (Some(config), Some(project)) = (
            Preferences::current(cx).adapter,
            self.agents.project.clone(),
        ) else {
            return;
        };
        match project.update(cx, |p, cx| p.start(None, config, text, context, false, cx)) {
            Ok(id) => {
                self.message = None;
                self.agents
                    .inline
                    .as_mut()
                    .expect("current inline prompt")
                    .pending = Some(id)
            }
            Err(error) => self.message = Some(error.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn render_inline(
        &mut self,
        id: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(inline) = self.agents.inline.as_ref().filter(|i| i.cell == id) else {
            let project = self.agents.project.as_ref()?.read(cx);
            let threads = project.cell_threads(self.path.as_ref()?, id);
            let selected = threads
                .iter()
                .find(|id| {
                    project
                        .live
                        .get(&ThreadId((*id).clone()))
                        .is_some_and(|turn| !turn.permissions.is_empty())
                })
                .or_else(|| threads.first())?;
            let target = ThreadId(selected.clone());
            let label = match project.live.get(&target) {
                Some(turn) if !turn.permissions.is_empty() => "Permission needed",
                Some(turn) if turn.status == TurnStatus::Running => "View request",
                _ => "View reply",
            };
            return Some(
                row()
                    .child(action(
                        (
                            ElementId::from("cell-agent-reply"),
                            SharedString::from(id.to_owned()),
                        ),
                        label,
                        move |n, w, cx| n.activate_agent(target.clone(), w, cx),
                        cx,
                    ))
                    .into_any_element(),
            );
        };
        let colors = Colors::from(cx);
        let dirty = self.fields.get(id).is_some_and(|f| f.dirty(id, cx));
        let label = if self.path.is_none() {
            "Save notebook…"
        } else if Preferences::current(cx).adapter.is_none() {
            "Configure agent…"
        } else if id.is_empty() {
            "Create cell and ask"
        } else if dirty {
            "Apply edits and ask"
        } else {
            "Ask"
        };
        let scope = if id.is_empty() {
            "New cell".into()
        } else {
            self.agent_cell_label(id)
        };
        let mut controls = row();
        if inline.pending.is_none() {
            controls = controls
                .child(action("inline-send", label, |n, w, cx| n.send_inline(w, cx), cx).primary());
        } else {
            controls = controls.child("Sending…");
        }
        Some(
            stack()
                .track_focus(&inline.focus)
                .bg(colors.panel)
                .border_1()
                .border_color(colors.border)
                .rounded(px(6.))
                .p(px(8.))
                .child(div().text_xs().text_color(colors.muted).child(format!(
                    "{scope}{}",
                    if dirty { " · Unapplied edits" } else { "" }
                )))
                .children(
                    inline
                        .selection
                        .as_ref()
                        .map(|s| div().truncate().text_xs().child(format!("Selection · {s}"))),
                )
                .child(self.composer(&inline.prompt, true, cx))
                .child(controls.child(action(
                    "inline-close",
                    "Close",
                    |n, w, cx| n.close_inline(w, cx),
                    cx,
                )))
                .into_any_element(),
        )
    }

    fn follow_link(&mut self, link: NotebookLink, window: &mut Window, cx: &mut Context<Self>) {
        let origin = self.agents.selected.clone().map(|target| ReviewReturn {
            window: window.window_handle(),
            position: self.agents.conversations.get(&target).map(|c| c.position()),
            target,
            receipt: self.agents.receipt_focus.clone(),
        });
        if self.path.as_ref() == Some(&link.notebook) {
            self.agents.navigation = Some((link, origin));
            self.finish_agent_navigation(window, cx);
            return;
        }
        let project = self
            .agents
            .project
            .as_ref()
            .map(|p| p.read(cx).root.clone());
        cx.defer(move |cx| {
            crate::open_notebook(link.notebook.clone(), cx);
            for handle in cx.windows() {
                let opened = handle
                    .update(cx, |root, w, cx| {
                        let Ok(root) = root.downcast::<Root>() else {
                            return false;
                        };
                        let view = root.read(cx).view().clone();
                        let book = if let Ok(workspace) =
                            view.clone().downcast::<crate::workspace::Workspace>()
                        {
                            workspace.read(cx).find_notebook_by_path(&link.notebook, cx)
                        } else {
                            view.downcast::<Notebook>()
                                .ok()
                                .filter(|b| b.read(cx).path.as_ref() == Some(&link.notebook))
                        };
                        let Some(book) = book else {
                            return false;
                        };
                        book.update(cx, |n, cx| {
                            if let Some(root) = project.clone() {
                                n.select_project(root, w, cx);
                            }
                            n.agents.navigation = Some((link.clone(), origin.clone()));
                            n.finish_agent_navigation(w, cx);
                        });
                        true
                    })
                    .unwrap_or(false);
                if opened {
                    break;
                }
            }
        });
    }

    pub(super) fn finish_agent_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.is_none() {
            return;
        }
        let Some((link, origin)) = self.agents.navigation.take() else {
            return;
        };
        if link.edit.is_some() || link.run.is_some() {
            let Some(origin) = origin else { return };
            let back = cx.focus_handle();
            back.focus(window, cx);
            let edit = link.edit.clone();
            self.agents.review = Some(Review {
                link,
                origin,
                back,
                diff: None,
                error: None,
                shown: 40,
            });
            if let Some(id) = edit {
                self.load_diff(id, true, window, cx);
            }
            self.shell.tab = PaneTab::Threads;
            self.shell.pane_open = true;
            cx.notify();
        } else if let Some(cell) = link.cell {
            if self.cell(&cell).is_some() {
                self.reveal_notebook_cell(&cell, window, cx);
                self.enter(&cell, false, window, cx);
            } else {
                self.message = Some("This cell is no longer in the notebook.".into());
                cx.notify();
            }
        }
    }

    pub(super) fn reviewing_run(&self, id: &str, _window: &Window) -> bool {
        self.shell.tab == PaneTab::Threads
            && self.shell.pane_open
            && self
                .agents
                .review
                .as_ref()
                .is_some_and(|r| r.link.run.as_deref() == Some(id))
    }

    fn back_to_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(review) = self.agents.review.take() else {
            return;
        };
        let origin = review.origin;
        if origin.window == window.window_handle() || !cx.windows().contains(&origin.window) {
            self.restore_thread(origin, window, cx);
        } else {
            cx.notify();
            cx.defer(move |cx| {
                let _ = origin.window.update(cx, |view, w, cx| {
                    let Ok(root) = view.downcast::<Root>() else {
                        return;
                    };
                    let view = root.read(cx).view().clone();
                    let book = if let Ok(workspace) =
                        view.clone().downcast::<crate::workspace::Workspace>()
                    {
                        Some(workspace.read(cx).active_notebook())
                    } else {
                        view.downcast::<Notebook>().ok()
                    };
                    let Some(book) = book else {
                        return;
                    };
                    book.update(cx, |n, cx| n.restore_thread(origin, w, cx));
                    w.activate_window();
                });
            });
        }
    }

    fn restore_thread(
        &mut self,
        origin: ReviewReturn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = origin.target;
        self.activate_agent(target.clone(), window, cx);
        let Some(conversation) = self.agents.conversations.get_mut(&target) else {
            return;
        };
        if let Some(project) = &self.agents.project {
            conversation.sync(&Self::conversation_turns(project.read(cx), &target));
        }
        if let Some(position) = origin.position {
            conversation.restore_position(position);
        }
        if let Some(receipt) = origin
            .receipt
            .filter(|_| origin.window == window.window_handle())
        {
            receipt.focus.focus(window, cx);
            self.agents.receipt_focus = Some(receipt);
        } else {
            conversation.focus.focus(window, cx);
        }
        if let Some(detail) = &self.agents.detail {
            detail.update(cx, |_, cx| cx.notify());
        }
    }

    fn render_agent_review(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let review = self.agents.review.as_ref().expect("review selected");
        let mut pane = stack().p_2().min_h_0().child(
            action(
                "back-to-thread",
                "Back to thread",
                |n, w, cx| n.back_to_thread(w, cx),
                cx,
            )
            .track_focus(&review.back),
        );
        let name = review
            .link
            .notebook
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        if review.link.edit.is_some() {
            pane = pane.child(format!("Applied edit · {name}"));
            if let Some(diff) = &review.diff {
                pane =
                    pane.child(self.diff_view(diff, edits::DiffSurface::Review, review.shown, cx));
            } else if let Some(error) = &review.error {
                pane = pane.child(error.clone());
            } else {
                pane = pane.child("Loading change…");
            }
        }
        if let Some(id) = review.link.run.clone() {
            pane = pane.child(format!("Run · {name}"));
            if !self
                .state
                .as_ref()
                .is_some_and(|s| s.id == review.link.session)
            {
                pane = pane.child("Run from an earlier Python session.");
            } else if self.runs.contains_key(&id) {
                pane = pane.child(self.run_detail(&id, Colors::from(cx), window, cx));
            } else {
                pane = pane.child("Waiting for the run.");
            }
        }
        pane.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runtime::tests::ReplySaveFailure;
    use gpui_kit::{TestAppContext, WindowHandle, size};

    fn reply_window(project: Entity<Project>, cx: &mut TestAppContext) -> WindowHandle<Notebook> {
        cx.open_window(size(px(900.), px(600.)), move |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.set_agent_project(Some(project), window, cx);
            book.agents.binding_attempted = true;
            book.focus.focus(window, cx);
            book
        })
    }

    #[gpui_kit::test]
    fn quit_keeps_the_last_project_window_after_both_writes_fail(cx: &mut TestAppContext) {
        let fixture = ReplySaveFailure::new(true).unwrap();
        let store = fixture.store();
        assert!(store.has_unprotected_replies());
        cx.update(gpui_kit::init);
        let project = cx.new(|_| Project::with_store(fixture.project(), store.clone()));
        let first = reply_window(project.clone(), cx);
        let second = reply_window(project.clone(), cx);
        cx.run_until_parked();

        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        let windows = cx.update(|cx| cx.windows());
        assert_eq!(windows.len(), 1);
        let kept = if windows.contains(&*first) {
            first
        } else {
            second
        };
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            "Could not save the agent reply"
        );
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
            Some("unwritable history".into())
        );
        cx.simulate_prompt_answer("Keep Open");
        cx.run_until_parked();
        assert!(kept.update(cx, |_, _, _| ()).is_ok());

        let other = cx.new(|_| Project::with_threads("/other".into(), vec![]));
        kept.update(cx, |book, window, cx| {
            book.set_agent_project(Some(other), window, cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Keep Open");
        cx.run_until_parked();
        kept.update(cx, |book, _, _| {
            assert_eq!(book.agents.project.as_ref(), Some(&project));
        })
        .unwrap();

        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        fixture.restore_recovery().unwrap();
        cx.simulate_prompt_answer("Retry Save");
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows()).is_empty());
        assert!(!store.has_unprotected_replies());
        let rows = fixture.reopen().unwrap().list().unwrap();
        assert_eq!(rows[0].turns.len(), 1);
        assert_eq!(rows[0].turns[0].id, fixture.thread);
        assert_eq!(rows[0].turns[0].response, "unwritable history");
    }

    #[gpui_kit::test]
    fn durable_recovery_allows_close_and_project_switch(cx: &mut TestAppContext) {
        let fixture = ReplySaveFailure::new(false).unwrap();
        let store = fixture.store();
        assert!(!store.has_unprotected_replies());
        assert_eq!(
            store.read_saved(&fixture.thread).unwrap().turns[0].status,
            TurnStatus::Running
        );
        cx.update(gpui_kit::init);
        let project = cx.new(|_| Project::with_store(fixture.project(), store));
        let window = reply_window(project.clone(), cx);
        let other = cx.new(|_| Project::with_threads("/other".into(), vec![]));
        window
            .update(cx, |book, window, cx| {
                book.set_agent_project(Some(other.clone()), window, cx);
                assert_eq!(book.agents.project.as_ref(), Some(&other));
                book.set_agent_project(Some(project), window, cx);
                book.ask_close(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(window.update(cx, |_, _, _| ()).is_err());
        let rows = fixture.reopen().unwrap().list().unwrap();
        assert_eq!(rows[0].turns[0].status, TurnStatus::Complete);
        assert_eq!(rows[0].turns[0].response, "unwritable history");
    }

    #[gpui_kit::test]
    fn a_running_turn_keeps_only_its_last_project_owner(cx: &mut TestAppContext) {
        use crate::agent_ui::LiveTurn;

        cx.update(gpui_kit::init);
        let project = cx.new(|_| {
            let mut project = Project::with_threads("/first".into(), vec![]);
            project.live.insert(
                ThreadId("active".into()),
                LiveTurn::fixture("active", "Inspect"),
            );
            project
        });
        let other = cx.new(|_| Project::with_threads("/other".into(), vec![]));
        let first = reply_window(project.clone(), cx);
        let second = reply_window(project, cx);
        let unrelated = reply_window(other, cx);
        cx.run_until_parked();
        first
            .update(cx, |book, window, cx| book.ask_close(window, cx))
            .unwrap();
        unrelated
            .update(cx, |book, window, cx| book.ask_close(window, cx))
            .unwrap();
        cx.run_until_parked();
        second
            .update(cx, |book, window, cx| book.ask_close(window, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert_eq!(cx.update(|cx| cx.windows()), vec![*second]);
        second
            .update(cx, |book, _, _| {
                assert_eq!(book.message.as_deref(), Some(REPLY_RUNNING));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn accepted_ask_restores_insert_mode_and_links_an_inactive_cell(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::base::test_support::snapshots;
        cx.update(gpui_kit::init);
        let path = PathBuf::from("/test-project/book.tb");
        let thread = serde_json::from_value(serde_json::json!({
            "id": "ask", "title": "Explain", "agent": { "executable": "fixture", "arguments": [] },
            "updated": 0, "turns": [{
                "id": "ask", "actor": "agent", "prompt": "Explain", "response": "A reply",
                "inline": true, "activity": [], "links": [], "status": "Complete",
                "context": {"notebook": path, "cell":"cell", "session":"test","revision":2,"attachments":[]}
            }]
        })).unwrap();
        let project = cx.new(|_| Project::with_threads("/test-project".into(), vec![thread]));
        let window = cx.open_window(gpui_kit::size(px(1000.), px(700.)), |w, cx| {
            let mut n = Notebook::unconnected(Some(path.clone()), cx);
            let mut state = crate::notebook::tests::state(2, "answer = 42");
            state.path = Some(path.clone());
            n.receive(state, w, cx);
            n.agents.bound_path = Some(path);
            n.agents.binding_attempted = true;
            n.set_agent_project(Some(project.clone()), w, cx);
            n.enter_now("cell", true, false, w, cx);
            n.fields["cell"]
                .input
                .update(cx, |input, cx| input.set_selected_range(9..11, cx));
            n.open_inline("cell", w, cx);
            n
        });
        cx.simulate_input(*window, "Explain");
        window
            .update(cx, |n, w, cx| {
                let inline = n.agents.inline.as_mut().unwrap();
                assert_eq!(inline.selection.as_deref(), Some("42"));
                assert_eq!(inline.revision, Some(2));
                inline.pending = Some("ask".into());
                n.on_project_event(
                    &project,
                    &ProjectEvent::InlineSubmitted {
                        id: "ask".into(),
                        error: Some("History unavailable".into()),
                    },
                    w,
                    cx,
                );
                let inline = n.agents.inline.as_mut().unwrap();
                assert_eq!(inline.prompt.read(cx).value().as_ref(), "Explain");
                assert!(inline.pending.is_none());
                inline.pending = Some("ask".into());
                n.on_project_event(
                    &project,
                    &ProjectEvent::InlineSubmitted {
                        id: "ask".into(),
                        error: None,
                    },
                    w,
                    cx,
                );
                assert!(n.agents.inline.is_none());
                assert!(!n.shell.pane_open);
                assert!(
                    n.fields["cell"]
                        .input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(w)
                );
                assert_eq!(n.fields["cell"].input.read(cx).selected_range(), 9..11);
                assert_eq!(n.active_mode(), Mode::Insert);
                n.open_inline("cell", w, cx);
            })
            .unwrap();
        cx.simulate_input(*window, "Explain");
        window
            .update(cx, |n, w, cx| {
                n.agents.inline.as_mut().unwrap().pending = Some("ask".into());
                n.show_project_picker(w, cx);
                let navigator = w.focused(cx).unwrap();
                n.on_project_event(
                    &project,
                    &ProjectEvent::InlineSubmitted {
                        id: "ask".into(),
                        error: None,
                    },
                    w,
                    cx,
                );
                assert!(n.agents.inline.is_none());
                assert!(navigator.is_focused(w));
                n.show_project_picker(w, cx);
                n.enter_now(EMPTY_CELL, true, false, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |n, w, _| {
                assert_eq!(n.active, EMPTY_CELL);
                assert!(snapshots(w).iter().any(|e| e.label() == Some("View reply")));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn inline_editor_sends_with_command_return_and_restores_source_focus(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(850.), px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(None, cx);
            notebook.receive(crate::notebook::tests::state(1, "x = 1"), window, cx);
            notebook.enter_now("cell", false, false, window, cx);
            notebook.open_inline("cell", window, cx);
            notebook
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(*window, "a enter b");
        window
            .update(cx, |notebook, _, cx| {
                let prompt = &notebook.agents.inline.as_ref().unwrap().prompt;
                assert_eq!(prompt.read(cx).value().as_ref(), "a\nb");
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "cmd-enter");
        window
            .update(cx, |notebook, _, cx| {
                let prompt = &notebook.agents.inline.as_ref().unwrap().prompt;
                assert_eq!(prompt.read(cx).value().as_ref(), "a\nb");
                assert!(
                    notebook
                        .message
                        .as_ref()
                        .is_some_and(|reason| reason.contains("Reconnect"))
                );
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "escape");
        window
            .update(cx, |notebook, w, cx| {
                assert!(notebook.agents.inline.is_none());
                assert!(
                    notebook.fields["cell"]
                        .input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(w)
                );
                assert_eq!(notebook.active_mode(), Mode::Normal);
            })
            .unwrap();
    }
}
