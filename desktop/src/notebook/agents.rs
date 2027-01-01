use super::*;
use crate::{
    agent_runtime::{Attachment, NotebookLink, ThreadStore, TurnContext, TurnStatus},
    agent_ui::{DraftSource, Project, ProjectEvent, ThreadId},
    appearance::{Colors, PaneTab, agent_text_size},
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
use turbobook::protocol::{EditKind, EditRef, ExperimentRef, VarInfo};

mod composer;
mod controls;
mod conversation;
mod edits;
mod experiments;
mod navigator;
mod progress;
mod sharing;
mod threads;

use composer::Composer;

const REPLY_RUNNING: &str = "Wait for the agent reply to finish, then try again.";
const RUNTIME_SCHEMA_CONTEXT_URI: &str = "turbobook://context/runtime-schema";
const SCHEMA_CONTEXT_MAX_CHARS: usize = 2000;
const RUNTIME_VARS_MAX_ITEMS: usize = 40;
const RUNTIME_VARS_MAX_CHARS: usize = 2000;
const RUNTIME_VAR_MAX_COLUMNS: usize = 12;
const FIX_TRACEBACK_MAX_LINES: usize = 12;
const FIX_TRACEBACK_MAX_CHARS: usize = 1000;

struct RuntimeVarsCache {
    session: String,
    generation: u64,
    vars: Vec<VarInfo>,
}

#[derive(Default)]
struct RuntimeContextState {
    enabled: bool,
    vars: Option<RuntimeVarsCache>,
    fetched: Option<(String, u64)>,
    loading: Option<(String, u64)>,
    schema_connections: usize,
    pending_thread_send: Option<u64>,
}

struct Inline {
    cell: String,
    focus: FocusHandle,
    prompt: Entity<TextareaState>,
    source: String,
    revision: Option<u64>,
    selection: Option<String>,
    pending: Option<String>,
    pending_submission: Option<PendingSubmission>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PendingSubmission {
    pub(super) input: gpui_kit::EntityId,
    pub(super) prompt_version: u64,
    pub(super) preview_version: Option<u64>,
}

#[derive(Default)]
pub(super) struct AgentPanel {
    branch_policy: Option<turbobook::guided::Policy>,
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
    experiments: experiments::Cache,
    navigation: Option<(NotebookLink, Option<ReviewReturn>)>,
    edits: edits::Edits,
    review: Option<Review>,
    receipt_focus: Option<ReceiptFocus>,
    runtime_context: RuntimeContextState,
    pending_reviews: Vec<turbobook::guided::Review>,
    review_preview: Option<controls::ReviewPreview>,
    review_generation: u64,
    pending_draft: Option<String>,
    pending_draft_submission: Option<PendingSubmission>,
    pending_draft_sources: Vec<(String, Option<String>)>,
    pending_replies: HashMap<String, PendingSubmission>,
    prompt_versions: HashMap<gpui_kit::EntityId, u64>,
    next_preview_version: u64,
    draft_sources: Vec<DraftSource>,
    output_preview: Option<sharing::OutputPreview>,
    choice: Option<crate::preferences::AdapterConfig>,
    draft: Option<Entity<TextareaState>>,
}

impl AgentPanel {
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
    experiment: Option<ExperimentRef>,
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

struct AgentDetail {
    notebook: WeakEntity<Notebook>,
    _subscription: Subscription,
}

impl Render for AgentDetail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = self
            .notebook
            .update(cx, |notebook, cx| notebook.render_threads(window, cx))
            .unwrap_or_else(|_| div().into_any_element());
        div().flex().flex_col().size_full().child(content)
    }
}

fn stack() -> Div {
    div().flex().flex_col().gap(px(6.)).min_w_0()
}
fn row() -> Div {
    div().flex().items_center().flex_wrap().gap(px(5.))
}
fn short_agent_pane(window: &Window) -> bool {
    window.viewport_size().height <= px(460.)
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

fn decision_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    f: impl Fn(&mut Notebook, &mut Window, &mut Context<Notebook>) + 'static,
    cx: &Context<Notebook>,
) -> Button {
    let label = label.into();
    let text_size = agent_text_size(12., cx);
    Button::new(id)
        .small()
        .h(text_size + px(12.))
        .px(px(8.))
        .accessibility_label(label.clone())
        .child(div().text_size(text_size).child(label))
        .on_click(cx.listener(move |n, _, w, cx| f(n, w, cx)))
}

fn link_name(link: &NotebookLink) -> std::borrow::Cow<'_, str> {
    link.notebook
        .as_deref()
        .and_then(Path::file_name)
        .map_or_else(|| "Untitled".into(), |name| name.to_string_lossy())
}

fn prompt(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<Notebook>,
) -> Entity<TextareaState> {
    let input = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(1, 6)
            .placeholder(placeholder)
    });
    // Textarea handles typing and wrapping. Only refresh the surrounding
    // controls when focus or the availability of Send changes.
    let mut ready = false;
    cx.subscribe(&input, move |book, field, event: &InputEvent, cx| {
        match event {
            InputEvent::Change => {
                book.bump_prompt_version(field.entity_id());
                let next = composer::has_message(field.read(cx));
                if next == ready {
                    return;
                }
                ready = next;
            }
            InputEvent::Focus | InputEvent::Blur => {}
            _ => return,
        }
        if book
            .agents
            .inline
            .as_ref()
            .is_some_and(|i| i.prompt == field)
        {
            cx.notify();
        } else if let Some(detail) = &book.agents.detail {
            detail.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
    input
}

fn status_text(status: &TurnStatus) -> String {
    match status {
        TurnStatus::Running => "Waiting for the agent…".into(),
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

fn trim_traceback_tail(traceback: &str) -> String {
    let lines: Vec<&str> = traceback.lines().collect();
    let first = lines.iter().position(|line| !line.trim().is_empty());
    let last = lines.iter().rposition(|line| !line.trim().is_empty());
    let (Some(first), Some(last)) = (first, last) else {
        return String::new();
    };
    let slice = &lines[first..=last];
    let mut truncated = false;
    let tail_slice = if slice.len() > FIX_TRACEBACK_MAX_LINES {
        truncated = true;
        &slice[slice.len() - FIX_TRACEBACK_MAX_LINES..]
    } else {
        slice
    };
    let joined = tail_slice.join("\n");
    let char_count = joined.chars().count();
    let bounded = if char_count > FIX_TRACEBACK_MAX_CHARS {
        truncated = true;
        let skip = char_count - FIX_TRACEBACK_MAX_CHARS;
        let start = joined
            .char_indices()
            .nth(skip)
            .map_or(0, |(byte_idx, _)| byte_idx);
        let tail = &joined[start..];
        tail.find('\n')
            .filter(|&nl| nl + 1 < tail.len())
            .map_or(tail, |nl| &tail[nl + 1..])
            .to_owned()
    } else {
        joined
    };
    if truncated {
        format!("…\n{bounded}")
    } else {
        bounded
    }
}

pub(crate) fn build_fix_error_prompt(summary: &str, traceback: &str) -> String {
    let clean_summary = crate::output::strip_ansi(summary).trim().to_owned();
    let clean_traceback = crate::output::strip_ansi(traceback);
    let tail = trim_traceback_tail(&clean_traceback);
    let include_tail = !tail.is_empty() && tail != clean_summary;

    match (clean_summary.is_empty(), include_tail) {
        (false, true) => {
            format!("Fix the error in this cell: {clean_summary}\n\nTraceback:\n{tail}")
        }
        (false, false) => format!("Fix the error in this cell: {clean_summary}"),
        (true, true) => format!("Fix the error in this cell.\n\nTraceback:\n{tail}"),
        (true, false) => "Fix the error in this cell.".into(),
    }
}

fn format_runtime_var_line(var: &VarInfo) -> String {
    let mut line = format!("- {}: {}", var.name, var.type_name);
    if let Some(shape) = var.shape.as_deref().filter(|s| !s.is_empty()) {
        line.push(' ');
        line.push_str(shape);
    }
    if !var.columns.is_empty() {
        let shown: Vec<String> = var
            .columns
            .iter()
            .take(RUNTIME_VAR_MAX_COLUMNS)
            .map(|(col, dtype)| format!("{col}: {dtype}"))
            .collect();
        line.push_str(" [");
        line.push_str(&shown.join(", "));
        if var.columns.len() > RUNTIME_VAR_MAX_COLUMNS {
            line.push_str(", ...");
        }
        line.push(']');
    }
    line
}

fn format_runtime_and_schema_attachment(
    vars: &[VarInfo],
    schemas: &[(String, String)],
    session: Option<String>,
) -> Option<Attachment> {
    let mut sections = Vec::new();
    let has_vars = !vars.is_empty();
    let has_schemas = !schemas.is_empty();
    if !has_vars && !has_schemas {
        return None;
    }

    if has_vars {
        let mut lines = vec!["Runtime variables:".to_owned()];
        let mut used_chars = lines[0].chars().count();
        let mut shown = 0usize;
        for var in vars.iter().take(RUNTIME_VARS_MAX_ITEMS) {
            let line = format_runtime_var_line(var);
            let line_chars = line.chars().count() + 1;
            if shown > 0 && used_chars + line_chars > RUNTIME_VARS_MAX_CHARS {
                break;
            }
            used_chars += line_chars;
            lines.push(line);
            shown += 1;
        }
        if vars.len() > shown {
            lines.push(format!("- ... (+{} more)", vars.len() - shown));
        }
        sections.push(lines.join("\n"));
    }

    if has_schemas {
        let mut lines = vec!["SQL schemas:".to_owned()];
        for (conn, summary) in schemas {
            lines.push(format!("- @{conn}: {summary}"));
        }
        sections.push(lines.join("\n"));
    }

    let title = match (has_vars, has_schemas) {
        (true, true) => "Runtime + Schema",
        (true, false) => "Runtime variables",
        (false, true) => "SQL schema",
        (false, false) => unreachable!(),
    };

    Some(Attachment {
        uri: RUNTIME_SCHEMA_CONTEXT_URI.into(),
        title: title.into(),
        text: sections.join("\n\n"),
        session,
    })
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
                let notebook = cx.entity();
                cx.new(|cx| AgentDetail {
                    notebook: notebook.downgrade(),
                    _subscription: cx.observe(&notebook, |_, _, cx| cx.notify()),
                })
            })
            .clone()
            .cached(div().flex_1().min_h_0().w_full().style().clone())
            .into_any_element()
    }

    pub(super) fn uses_agent_project(&self) -> bool {
        self.agents.project.is_some() || self.agents.inline.is_some()
    }

    pub(super) fn needs_agent_close_confirmation(&self, cx: &App) -> bool {
        self.agents.project.as_ref().is_some_and(|project| {
            let project = project.read(cx);
            project.has_unsaved_hosted_replies()
                || (!project.is_hosted()
                    && (project.has_running_turn() || project.unprotected_store().is_some()))
        })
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

    pub(super) fn agent_ssh_reconnected(&self, cx: &mut Context<Self>) {
        if self.remote_connection().is_some()
            && let Some(project) = &self.agents.project
        {
            project.update(cx, |project, cx| project.refresh_remote(cx));
        }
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
        if self.branch_id().is_some()
            && let Some(root) = self.agents.explicit_root.clone()
        {
            let project = match self.remote_connection().cloned() {
                Some(remote) => Project::open_remote(root, remote, cx),
                None => Project::open(root, cx),
            };
            self.set_agent_project(Some(project), window, cx);
            return;
        }
        if let Some(remote) = self.remote_connection().cloned() {
            let Some(client) = self.connection_client() else {
                self.agents.binding_attempted = false;
                return;
            };
            let root = self
                .agents
                .explicit_root
                .clone()
                .filter(|r| self.path.as_ref().is_none_or(|p| p.starts_with(r)))
                .or_else(|| {
                    self.path
                        .as_ref()
                        .and_then(|p| p.parent().map(Path::to_owned))
                })
                .or_else(|| client.directory().ok());
            if let Some(root) = root {
                let project = Project::open_remote(root, remote, cx);
                self.set_agent_project(Some(project), window, cx);
            } else {
                self.agents.binding_attempted = false;
            }
            return;
        }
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
                None => match self.connection_client() {
                    Some(client) => client.directory(),
                    None => {
                        self.agents.binding_attempted = false;
                        return;
                    }
                },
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

    pub(crate) fn set_agent_project(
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
                notebook.finish_agent_navigation(window, cx);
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
        let previous_root = self
            .agents
            .project
            .as_ref()
            .map(|p| p.read(cx).root.clone());
        let next_root = project.as_ref().map(|p| p.read(cx).root.clone());
        let preserves_review = match (&previous_root, &next_root) {
            (None, Some(root)) => self
                .agents
                .explicit_root
                .as_ref()
                .is_none_or(|expected| expected == root),
            (Some(prev), Some(next)) => prev == next,
            _ => false,
        };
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
        self.agents.choice = None;
        self.agents.selected = None;
        self.agents.navigator.reset();
        self.agents.composers.clear();
        self.agents.draft = None;
        self.agents.draft_sources.clear();
        self.agents.output_preview = None;
        self.agents.pending_draft = None;
        self.agents.pending_draft_submission = None;
        self.agents.pending_draft_sources.clear();
        self.agents.pending_replies.clear();
        self.agents.prompt_versions.clear();
        self.agents.conversations.clear();
        self.reset_experiment_history();
        self.agents.composer_thread = None;
        self.agents.thread_prompt = None;
        self.agents.rename_thread = None;
        if !preserves_review {
            self.agents.review = None;
        }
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
        if project.is_hosted() {
            if !project.has_unsaved_hosted_replies() {
                leave(self, window, cx);
                return;
            }
            let Some(project_entity) = self.agents.project.clone() else {
                leave(self, window, cx);
                return;
            };
            let Some(store) = project.store_clone() else {
                self.unsaved_hosted_reply_prompt(false, None, window, cx, leave);
                return;
            };
            let records = project.unsaved_hosted_reply_records();
            let attempted_keys: std::collections::HashSet<(String, String)> = records
                .iter()
                .map(|record| (record.thread_id.clone(), record.turn_id.clone()))
                .collect();
            let has_non_terminal = project.has_non_terminal_unsaved_replies();
            let unsaved_thread_ids = project.unsaved_hosted_thread_ids();
            let (token, op_id) = project_entity.update(cx, |project, _| {
                (
                    project.begin_list_refresh(),
                    project.begin_tracked_operation().0,
                )
            });
            self.closing = true;
            let job = cx.background_spawn(async move {
                // Submit retained unsaved replies through the dedicated recovery write
                // operation BEFORE listing threads, and ALWAYS use read-only listing
                // (never cancelling crash recovery) so a reply B arriving concurrently
                // while reply A is being persisted can NEVER be cancelled!
                let mut persisted = Vec::new();
                let mut all_persisted = true;
                for record in records {
                    match store.persist_recovered_reply(record) {
                        Ok(row) => persisted.push(row),
                        Err(error) => {
                            eprintln!(
                                "Turbobook could not persist the hosted agent reply: {error:#}"
                            );
                            all_persisted = false;
                        }
                    }
                }
                if all_persisted && !has_non_terminal {
                    match store.list_readonly() {
                        Ok(threads) => return Ok((Some(threads), persisted)),
                        Err(error) => return Err((error, persisted)),
                    }
                }
                // Do NOT invoke `store.list()` while any unsaved reply remains unpersisted
                // or non-terminal — read latest without crash recovery instead.
                for thread_id in unsaved_thread_ids {
                    if persisted.iter().any(|row| row.id == thread_id) {
                        continue;
                    }
                    if let Ok(row) = store.read_latest(&thread_id) {
                        persisted.push(row);
                    }
                }
                Ok((None, persisted))
            });
            cx.spawn_in(window, async move |weak, cx| {
                let refreshed = job.await;
                let updated = weak.update_in(cx, |notebook, window, cx| {
                    notebook.closing = false;
                    match refreshed {
                        Ok((Some(threads), persisted)) => {
                            if notebook.agents.project.as_ref() == Some(&project_entity) {
                                project_entity.update(cx, |project, cx| {
                                    project.reconcile_refresh_with_token(
                                        persisted, threads, &token, cx,
                                    );
                                });
                            }
                        }
                        Ok((None, recovered)) => {
                            if !recovered.is_empty()
                                && notebook.agents.project.as_ref() == Some(&project_entity)
                            {
                                project_entity.update(cx, |project, cx| {
                                    project.reconcile_recovered_threads_with_token(
                                        recovered, &token, cx,
                                    );
                                });
                            }
                        }
                        Err((error, recovered)) => {
                            if !recovered.is_empty()
                                && notebook.agents.project.as_ref() == Some(&project_entity)
                            {
                                project_entity.update(cx, |project, cx| {
                                    project.reconcile_recovered_threads_with_token(
                                        recovered, &token, cx,
                                    );
                                });
                            }
                            eprintln!(
                                "Turbobook could not verify the hosted agent reply: {error:#}"
                            );
                        }
                    }
                    project_entity.update(cx, |project, _| {
                        project.finish_tracked_operation(op_id);
                    });
                    let remaining_project = notebook.last_agent_project(window, cx);
                    if remaining_project.is_some_and(Project::has_unsaved_hosted_replies) {
                        let has_unattempted_terminal = remaining_project.is_some_and(|project| {
                            project.unsaved_hosted_reply_records().iter().any(|record| {
                                !attempted_keys
                                    .contains(&(record.thread_id.clone(), record.turn_id.clone()))
                            })
                        });
                        if has_unattempted_terminal {
                            notebook.check_agent_before_leaving(window, cx, leave);
                        } else {
                            notebook.unsaved_hosted_reply_prompt(false, None, window, cx, leave);
                        }
                    } else {
                        notebook.check_agent_before_leaving(window, cx, leave);
                    }
                });
                if updated.is_err() {
                    project_entity.update(cx, |project, _| {
                        project.finish_tracked_operation(op_id);
                    });
                }
            })
            .detach();
            return;
        }
        if project.has_running_turn() {
            self.cancel_pending_close(window, cx);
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
                            notebook.cancel_pending_close(window, cx);
                            notebook.message = Some("The agent reply is saved.".into());
                            cx.notify();
                        } else {
                            cx.write_to_clipboard(ClipboardItem::new_string(replies.join("\n\n")));
                            notebook.unsaved_reply_prompt(store, true, window, cx, leave);
                        }
                    }
                    _ => {
                        notebook.cancel_pending_close(window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn unsaved_hosted_reply_prompt(
        &mut self,
        copied: bool,
        confirmed_versions: Option<Vec<crate::agent_ui::UnsavedHostedReplyVersion>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        leave: LeaveAction,
    ) {
        let confirmed = confirmed_versions.unwrap_or_else(|| {
            self.last_agent_project(window, cx)
                .map(Project::unsaved_hosted_reply_versions)
                .unwrap_or_default()
        });
        let count = crate::agent_ui::UnsavedHostedReplyVersion::distinct_count(&confirmed);
        let plural = count > 1;
        self.closing = true;
        let title = if plural {
            format!("Could not save {count} agent replies")
        } else {
            "Could not save the agent reply".to_owned()
        };
        let detail = match (copied, plural) {
            (true, true) => format!(
                "Copied all {count} replies to the clipboard. Try to save again, choose Discard All & Close to drop all {count} copied unsaved replies in this project so this window can close, or keep this project open."
            ),
            (true, false) => "Copied the reply text to the clipboard. Try to save again, choose Discard & Close to drop the copied unsaved reply so this window can close, or keep this project open.".to_owned(),
            (false, true) => format!(
                "Turbobook could not confirm {count} hosted agent replies in thread history. Try again, copy all {count} replies, choose Discard All & Close to drop all {count} unsaved replies in this project so this window can close, or keep this project open."
            ),
            (false, false) => "Turbobook could not confirm the hosted agent reply in thread history. Try again, copy the reply text, choose Discard & Close to drop the current unsaved reply so this window can close, or keep this project open.".to_owned(),
        };
        let buttons: &[&str] = match (copied, plural) {
            (true, true) => &["Retry Save", "Discard All & Close", "Keep Open"],
            (true, false) => &["Retry Save", "Discard & Close", "Keep Open"],
            (false, true) => &[
                "Retry Save",
                "Copy All Replies",
                "Discard All & Close",
                "Keep Open",
            ],
            (false, false) => &["Retry Save", "Copy Reply", "Discard & Close", "Keep Open"],
        };
        let answer = window.prompt(PromptLevel::Warning, &title, Some(&detail), buttons, cx);
        cx.spawn_in(window, async move |weak, cx| {
            let answer = answer.await;
            let _ = weak.update_in(cx, |notebook, window, cx| {
                notebook.closing = false;
                match answer {
                    Ok(0) => notebook.check_agent_before_leaving(window, cx, leave),
                    Ok(1) if !copied => {
                        let (replies, copied_versions) = notebook
                            .last_agent_project(window, cx)
                            .map(|project| {
                                (
                                    project.unsaved_hosted_replies(),
                                    project.unsaved_hosted_reply_versions(),
                                )
                            })
                            .unwrap_or_default();
                        if replies.is_empty() {
                            notebook.cancel_pending_close(window, cx);
                            notebook.message = Some(
                                if plural {
                                    "The agent replies are saved."
                                } else {
                                    "The agent reply is saved."
                                }
                                .into(),
                            );
                            cx.notify();
                        } else {
                            cx.write_to_clipboard(ClipboardItem::new_string(replies.join("\n\n")));
                            notebook.unsaved_hosted_reply_prompt(
                                true,
                                Some(copied_versions),
                                window,
                                cx,
                                leave,
                            );
                        }
                    }
                    Ok(choice) if (copied && choice == 1) || (!copied && choice == 2) => {
                        if let Some(project) = notebook.agents.project.clone()
                            && notebook.last_agent_project(window, cx).is_some()
                        {
                            project.update(cx, |project, cx| {
                                project.discard_confirmed_unsaved_replies(&confirmed, cx);
                            });
                        }
                        notebook.check_agent_before_leaving(window, cx, leave);
                    }
                    _ => {
                        notebook.cancel_pending_close(window, cx);
                    }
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
                | ProjectEvent::ReplyAppended(_)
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
                if project.read(cx).thread(id).is_some() {
                    self.select_agent(ThreadId(id.clone()), window, cx);
                    self.focus_thread_composer(id, window, cx);
                }
            }
            ProjectEvent::InlineSubmitted { id, error }
                if self.agents.pending_draft.as_ref() == Some(id) =>
            {
                self.agents.pending_draft = None;
                let pending = self.agents.pending_draft_submission.take();
                let submitted_sources = std::mem::take(&mut self.agents.pending_draft_sources);
                if let Some(error) = error {
                    self.message = Some(error.clone());
                } else {
                    self.agents.draft_sources.retain(|source| {
                        !submitted_sources.iter().any(|(uri, session)| {
                            source.capture.is_capture(uri, session.as_deref())
                        })
                    });
                    if let Some(input) = self.agents.draft.clone() {
                        let input_id = input.entity_id();
                        let version_matches = pending.is_none_or(|p| {
                            p.input == input_id
                                && self.prompt_version(p.input) == p.prompt_version
                                && self.current_preview_version(p.input) == p.preview_version
                        });
                        if let Some(pending) = pending {
                            self.clear_output_preview_if_version(
                                pending.input,
                                pending.preview_version,
                            );
                        } else {
                            self.clear_output_preview(input_id);
                        }
                        if version_matches
                            && project
                                .read(cx)
                                .thread(id)
                                .and_then(|t| t.turns.first())
                                .is_some_and(|turn| {
                                    turn.prompt.as_str() == input.read(cx).value().as_ref()
                                })
                        {
                            let focused = input.read(cx).focus_handle(cx).is_focused(window);
                            self.agents.draft = None;
                            if self.agents.selected.is_none() && pane_open {
                                self.select_agent(ThreadId(id.clone()), window, cx);
                                if focused {
                                    self.focus_thread_composer(id, window, cx);
                                }
                            }
                        }
                    }
                }
                cx.notify();
            }
            ProjectEvent::InlineSubmitted { id, error } => {
                let matched = self
                    .agents
                    .inline
                    .as_ref()
                    .filter(|i| i.pending.as_ref() == Some(id))
                    .map(|i| (i.prompt.entity_id(), i.pending_submission));
                if let Some((prompt_id, pending)) = matched {
                    if let Some(error) = error {
                        if let Some(inline) = self.agents.inline.as_mut() {
                            inline.pending = None;
                            inline.pending_submission = None;
                        }
                        self.message = Some(error.clone());
                    } else {
                        let version_matches = pending.is_none_or(|p| {
                            p.input == prompt_id
                                && self.prompt_version(p.input) == p.prompt_version
                                && self.current_preview_version(p.input) == p.preview_version
                        });
                        if let Some(pending) = pending {
                            self.clear_output_preview_if_version(
                                pending.input,
                                pending.preview_version,
                            );
                        } else {
                            self.clear_output_preview(prompt_id);
                        }
                        if let Some(inline) = self.agents.inline.as_mut() {
                            if version_matches
                                && project
                                    .read(cx)
                                    .thread(id)
                                    .and_then(|thread| thread.turns.first())
                                    .is_some_and(|turn| {
                                        turn.prompt.as_str()
                                            == inline.prompt.read(cx).value().as_ref()
                                    })
                            {
                                if self.active == inline.cell
                                    && inline.focus.contains_focused(window, cx)
                                {
                                    self.close_inline(window, cx);
                                } else {
                                    self.agents.inline = None;
                                }
                                self.select_agent(ThreadId(id.clone()), window, cx);
                            } else {
                                inline.pending = None;
                                inline.pending_submission = None;
                            }
                        }
                    }
                    cx.notify();
                }
            }
            ProjectEvent::ReplySubmitted {
                target,
                submission,
                prompt,
                error,
            } => {
                let Some(pending) = self.agents.pending_replies.remove(submission) else {
                    return;
                };
                if let Some(error) = error {
                    self.message = Some(error.clone());
                } else {
                    self.clear_output_preview_if_version(pending.input, pending.preview_version);
                    let input = if self.agents.composer_thread.as_deref() == Some(target.0.as_str())
                    {
                        self.agents.thread_prompt.clone()
                    } else {
                        self.agents.composers.get(&target.0).cloned()
                    };
                    if let Some(input) = input.filter(|i| i.entity_id() == pending.input)
                        && self.prompt_version(pending.input) == pending.prompt_version
                        && input.read(cx).value().as_ref() == prompt.as_str()
                    {
                        self.bump_prompt_version(pending.input);
                        input.update(cx, |state, cx| state.set_value("", window, cx));
                    }
                }
                cx.notify();
            }
            ProjectEvent::Deleted { target, origin } => {
                self.agents.navigator.remove_target(target);
                if self.agents.selected.as_ref() == Some(target) {
                    self.agents.selected = None;
                    self.agents.receipt_focus = None;
                    self.reset_experiment_history();
                }
                if self.agents.pending_draft.as_deref() == Some(target.0.as_str()) {
                    self.agents.pending_draft = None;
                    self.agents.pending_draft_submission = None;
                    self.agents.pending_draft_sources.clear();
                }
                if let Some(inline) = self.agents.inline.as_mut()
                    && inline.pending.as_deref() == Some(target.0.as_str())
                {
                    inline.pending = None;
                    inline.pending_submission = None;
                }
                if self.agents.composer_thread.as_deref() == Some(&target.0) {
                    self.agents.composer_thread = None;
                    if let Some(old) = self.agents.thread_prompt.take() {
                        self.agents.prompt_versions.remove(&old.entity_id());
                    }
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
                if let Some(old) = self.agents.composers.remove(&target.0) {
                    self.agents.prompt_versions.remove(&old.entity_id());
                }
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
                if matches!(event, ProjectEvent::Catalog) {
                    let p = project.read(cx);
                    if self
                        .agents
                        .pending_draft
                        .as_deref()
                        .is_some_and(|id| p.is_thread_deleted(id))
                    {
                        self.agents.pending_draft = None;
                        self.agents.pending_draft_submission = None;
                        self.agents.pending_draft_sources.clear();
                    }
                    if let Some(inline) = self.agents.inline.as_mut()
                        && inline
                            .pending
                            .as_deref()
                            .is_some_and(|id| p.is_thread_deleted(id))
                    {
                        inline.pending = None;
                        inline.pending_submission = None;
                    }
                }
                self.refresh_experiment_history(window, cx);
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
            ProjectEvent::ReplyAppended(target) => {
                if !pane_open
                    || self.agents.selected.as_ref() != Some(target)
                    || self.agents.review.is_some()
                    || self
                        .workspace
                        .as_ref()
                        .and_then(WeakEntity::upgrade)
                        .is_some_and(|workspace| {
                            workspace.read(cx).active_notebook() != cx.entity()
                        })
                {
                    return;
                }
                // The first batch needs a row. Later batches only need the text view.
                let updated =
                    self.agents
                        .conversations
                        .get_mut(target)
                        .is_some_and(|conversation| {
                            conversation.update_stream_text(project, target, window, cx)
                        });
                if !updated && let Some(detail) = &self.agents.detail {
                    detail.update(cx, |_, cx| cx.notify());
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
                    if self.agents.selected.as_ref() == Some(target) {
                        self.refresh_experiment_history(window, cx);
                    }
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

    pub(super) fn bump_prompt_version(&mut self, input: gpui_kit::EntityId) {
        let entry = self.agents.prompt_versions.entry(input).or_insert(0);
        *entry += 1;
    }

    pub(super) fn prompt_version(&self, input: gpui_kit::EntityId) -> u64 {
        self.agents
            .prompt_versions
            .get(&input)
            .copied()
            .unwrap_or(0)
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
        if self.agents.inline.is_some() {
            self.close_inline(window, cx);
        } else {
            self.open_inline(&self.active.clone(), window, cx);
        }
    }

    pub(crate) fn fix_cell_error(
        &mut self,
        id: &str,
        summary: &str,
        traceback: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_inline(id, window, cx);
        let fix_prompt = build_fix_error_prompt(summary, traceback);
        if let Some(inline) = self.agents.inline.as_ref().filter(|i| i.cell == id) {
            let prompt_id = inline.prompt.entity_id();
            inline.prompt.update(cx, |input, cx| {
                input.set_value(fix_prompt, window, cx);
            });
            inline.prompt.read(cx).focus_handle(cx).focus(window, cx);
            self.bump_prompt_version(prompt_id);
            cx.notify();
        }
    }

    fn sql_schema_connection_order(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut push_unique = |name: &str| {
            let trimmed = name.trim();
            let resolved = if trimmed.is_empty() { "local" } else { trimmed };
            if !names.iter().any(|existing: &String| existing == resolved) {
                names.push(resolved.to_owned());
            }
        };

        let target_cell = self
            .agents
            .inline
            .as_ref()
            .map(|inline| inline.cell.as_str())
            .unwrap_or(self.active.as_str());
        if let Some(cell) = self.cell(target_cell)
            && cell.kind == CellKind::Sql
        {
            push_unique(cell.sql_connection.as_deref().unwrap_or("local"));
        }

        if let Some(state) = &self.state {
            for cell in &state.cells {
                if cell.kind == CellKind::Sql {
                    push_unique(cell.sql_connection.as_deref().unwrap_or("local"));
                }
            }
        }

        if let Ok(connections) = turbobook::connections::load_connections(None) {
            for conn in connections {
                push_unique(&conn.name);
            }
        }
        push_unique("local");
        names
    }

    fn collect_sql_schema_summaries(&self) -> Vec<(String, String)> {
        let mut remaining = SCHEMA_CONTEXT_MAX_CHARS;
        let mut summaries = Vec::new();
        for name in self.sql_schema_connection_order() {
            if remaining == 0 {
                break;
            }
            let Ok(Some(cache)) = turbobook::connections::SchemaCache::load(&name) else {
                continue;
            };
            if cache.tables.is_empty() {
                continue;
            }
            let summary = cache.format_for_ai_context(remaining);
            if summary.is_empty() {
                continue;
            }
            remaining = remaining.saturating_sub(summary.chars().count());
            summaries.push((name, summary));
        }
        summaries
    }

    pub(crate) fn runtime_and_schema_context(&self, _cx: &App) -> Option<Attachment> {
        let session = self.state.as_ref().map(|state| state.id.clone());
        let vars = self
            .agents
            .runtime_context
            .vars
            .as_ref()
            .filter(|cache| session.as_deref() == Some(cache.session.as_str()))
            .map(|cache| cache.vars.as_slice())
            .unwrap_or(&[]);
        let schemas = self.collect_sql_schema_summaries();
        format_runtime_and_schema_attachment(vars, &schemas, session)
    }

    pub(super) fn needs_runtime_vars_refresh(&self) -> bool {
        if !self.connected() {
            return false;
        }
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        if self
            .agents
            .runtime_context
            .vars
            .as_ref()
            .is_some_and(|cache| {
                cache.session == state.id && cache.generation == state.vars_generation
            })
        {
            return false;
        }
        let key = (state.id.clone(), state.vars_generation);
        self.agents.runtime_context.fetched.as_ref() != Some(&key)
            && self.agents.runtime_context.loading.as_ref() != Some(&key)
    }

    pub(super) fn refresh_runtime_context(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.agents.runtime_context.schema_connections = self.collect_sql_schema_summaries().len();
        if !self.needs_runtime_vars_refresh() {
            return;
        }
        self.fetch_runtime_vars_then(Box::new(|_, _, _| {}), window, cx);
    }

    pub(super) fn fetch_runtime_vars_then(
        &mut self,
        finish: Action,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.state.as_ref() else {
            return;
        };
        if !self.connected() {
            return;
        }
        let session = state.id.clone();
        let vars_generation = state.vars_generation;
        let key = (session.clone(), vars_generation);
        self.agents.runtime_context.loading = Some(key.clone());
        self.request_remote(
            |client| request(&client, Request::Variables),
            move |this, result, window, cx| {
                if this.agents.runtime_context.loading.as_ref() == Some(&key) {
                    this.agents.runtime_context.loading = None;
                }
                if this.state.as_ref().map(|s| s.id.as_str()) == Some(session.as_str()) {
                    this.agents.runtime_context.fetched = Some(key);
                    if let Ok(Reply::Variables(vars)) = result {
                        this.agents.runtime_context.vars = Some(RuntimeVarsCache {
                            session,
                            generation: vars_generation,
                            vars,
                        });
                    }
                }
                finish(this, window, cx);
                if let Some(detail) = &this.agents.detail {
                    detail.update(cx, |_, cx| cx.notify());
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(super) fn toggle_runtime_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agents.runtime_context.enabled = !self.agents.runtime_context.enabled;
        if self.agents.runtime_context.enabled {
            self.refresh_runtime_context(window, cx);
        }
        if let Some(detail) = &self.agents.detail {
            detail.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    fn runtime_context_counts(&self) -> (usize, usize) {
        let session = self.state.as_ref().map(|state| state.id.as_str());
        let var_count = self
            .agents
            .runtime_context
            .vars
            .as_ref()
            .filter(|cache| session == Some(cache.session.as_str()))
            .map_or(0, |cache| cache.vars.len());
        (var_count, self.agents.runtime_context.schema_connections)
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
            if self.inherited_cell(&id) {
                self.navigate_to_cell(self.row(&id), window, cx);
            } else {
                self.enter_now(&id, false, false, window, cx);
            }
        }
        self.bind_project(window, cx);
        self.ensure_field(&id, window, cx);
        if !crate::appearance::Shell::pane_pinned(window) && self.shell.pane_open {
            self.close_pane(window, cx);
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
                pending_submission: None,
            });
        }
        self.refresh_runtime_context(window, cx);
        self.agents
            .inline
            .as_ref()
            .unwrap()
            .prompt
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    fn close_inline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(inline) = &self.agents.inline {
            self.clear_output_preview(inline.prompt.entity_id());
        }
        self.agents.inline = None;
        self.focus_active_cell(window, cx);
        cx.notify();
    }

    fn inline_context(&self, id: &str) -> Option<TurnContext> {
        let path = self.path.as_ref()?;
        let cell = self.cell(id)?;
        let session = self.state.as_ref()?.id.clone();
        let mut uri = url::Url::from_file_path(path).ok()?;
        let fragment = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("cell", id)
            .append_pair("revision", &cell.revision.to_string())
            .finish();
        uri.set_fragment(Some(&fragment));
        let attachments = vec![Attachment {
            uri: uri.to_string(),
            title: format!(
                "{} · Cell {}",
                path.file_name()?.to_string_lossy(),
                self.row(id) + 1,
            ),
            text: cell.source.clone(),
            session: Some(session.clone()),
        }];
        Some(TurnContext {
            policy: None,
            notebook: Some(path.clone()),
            cell: Some(id.into()),
            revision: Some(cell.revision),
            attachments,
            session: Some(session),
        })
    }

    fn send_inline(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = &self.agents.inline else { return };
        let text = i.prompt.read(cx).value().to_string();
        if self.publishing || i.pending.is_some() {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to the notebook before you ask the agent.".into());
            cx.notify();
            return;
        }
        if self.agent_config(cx).is_none() {
            if self.has_remote_agent_choices(cx) {
                self.message = Some("Choose a detected agent from the agent menu first.".into());
                cx.notify();
            } else {
                crate::appearance::open_agent_settings(cx);
            }
            return;
        }
        if text.trim().is_empty() {
            return;
        }
        if !self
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
        self.start_inline(&input, text, cx);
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
        let Some(session) = self.state.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let mut context = self.inline_context(&i.cell).unwrap_or_else(|| TurnContext {
            session: Some(session.clone()),
            notebook: self.path.clone(),
            cell: i.revision.map(|_| i.cell.clone()),
            revision: i.revision,
            ..Default::default()
        });
        context.policy = Some(self.agent_policy(cx));
        let text_to_share = i.selection.as_ref().unwrap_or(&i.source).clone();
        let title = if i.selection.is_some() {
            "Selection"
        } else {
            "Current cell"
        };
        if let Some(first) = context.attachments.first_mut() {
            first.text = text_to_share;
            first.title = title.into();
        } else {
            context.attachments.push(Attachment {
                uri: "turbobook://context/current".into(),
                title: title.into(),
                text: text_to_share,
                session: Some(session),
            });
        }
        if let Err(reason) = self.append_output_preview(input, &mut context.attachments, cx) {
            self.message = Some(reason.into());
            cx.notify();
            return;
        }
        if self.agents.runtime_context.enabled
            && let Some(runtime_ctx) = self.runtime_and_schema_context(cx)
        {
            context.attachments.push(runtime_ctx);
        }
        let input_id = input.entity_id();
        let pending_submission = PendingSubmission {
            input: input_id,
            prompt_version: self.prompt_version(input_id),
            preview_version: self.current_preview_version(input_id),
        };
        let (Some(config), Some(project)) = (self.agent_config(cx), self.agents.project.clone())
        else {
            return;
        };
        match project.update(cx, |p, cx| p.start(None, config, text, context, false, cx)) {
            Ok(id) => {
                self.message = None;
                let inline = self.agents.inline.as_mut().expect("current inline prompt");
                inline.pending = Some(id);
                inline.pending_submission = Some(pending_submission);
            }
            Err(error) => self.message = Some(error.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn render_agent_prompt(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        use crate::appearance::Shell;
        use gpui_kit::{MouseButton, TestSupportExt as _};
        let inline = self.agents.inline.as_ref()?;
        let navigator = if self.project_picker_open() && Shell::navigator_pinned(window) {
            self.shell.effective_left_width()
        } else {
            px(0.)
        };
        let agent = if self.shell.pane_open && Shell::pane_pinned(window) {
            self.shell.effective_right_width(window)
        } else {
            px(0.)
        };
        // When the pinned sidebars leave too little room for all three modes,
        // center the prompt across the workspace without resizing the notebook.
        let (left, right) = if window.viewport_size().width - navigator - agent < px(394.) {
            (px(0.), px(0.))
        } else if crate::preferences::AgentSide::on_left(cx) {
            (agent, navigator)
        } else {
            (navigator, agent)
        };
        let id = inline.cell.as_str();
        let colors = Colors::from(cx);
        let dirty = self.fields.get(id).is_some_and(|f| f.dirty(id, cx));
        let scope = if id.is_empty() {
            "New cell".into()
        } else {
            self.agent_cell_label(id)
        };
        let header = row()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Turbobook Agent"),
            )
            .child(div().text_xs().text_color(colors.muted).child(format!(
                "{scope}{}",
                if dirty { " · Unapplied edits" } else { "" }
            )))
            .child(div().flex_1())
            .child(
                action("inline-close", "Esc", Self::close_inline, cx)
                    .accessibility_label("Dismiss agent prompt"),
            );
        let prompt = stack()
            .id("agent-prompt")
            .test_support()
            .track_focus(&inline.focus)
            .capture_action(cx.listener(|n, _: &Escape, w, cx| {
                cx.stop_propagation();
                n.close_inline(w, cx);
            }))
            .occlude()
            .w_full()
            .max_w(px(560.))
            .max_h_full()
            .overflow_y_scroll()
            .rounded(px(16.))
            .shadow_lg()
            .bg(colors.overlay)
            .border_1()
            .border_color(colors.ink(0.16))
            .p_3()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .children(inline.selection.as_ref().map(|s| {
                div()
                    .truncate()
                    .text_xs()
                    .text_color(colors.muted)
                    .child(format!("Selection · {s}"))
            }))
            .child(self.composer(&inline.prompt, Composer::Inline, None, window, cx));
        Some(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(left)
                .right(right)
                .occlude()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(48.))
                .px_4()
                .pb_3()
                .bg(gpui_kit::black().opacity(0.08))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|n, _, w, cx| n.close_inline(w, cx)),
                )
                .child(prompt)
                .into_any_element(),
        )
    }

    fn follow_link(&mut self, link: NotebookLink, window: &mut Window, cx: &mut Context<Self>) {
        self.follow_agent_receipt(link, None, window, cx);
    }

    fn follow_agent_receipt(
        &mut self,
        link: NotebookLink,
        experiment: Option<ExperimentRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = self.agents.selected.clone().map(|target| ReviewReturn {
            window: window.window_handle(),
            position: self.agents.conversations.get(&target).map(|c| c.position()),
            target,
            receipt: self.agents.receipt_focus.clone(),
            experiment,
        });
        if self.state.as_ref().is_some_and(|s| s.id == link.session)
            || (link.notebook.is_some() && self.path == link.notebook)
        {
            self.agents.navigation = Some((link, origin));
            self.finish_agent_navigation(window, cx);
            return;
        }
        let Some(path) = link.notebook.clone() else {
            self.message =
                Some("Reconnect to the original untitled session to inspect this result.".into());
            cx.notify();
            return;
        };
        let project = self
            .agents
            .project
            .as_ref()
            .map(|p| p.read(cx).root.clone());
        if let Some(connection) = self.remote_connection().cloned() {
            cx.defer(move |cx| {
                crate::open_remote_notebook_then(
                    connection,
                    Some(path),
                    Some(Box::new(move |book, w, cx| {
                        book.update(cx, |n, cx| {
                            if let Some(root) = project {
                                n.set_initial_project_root(root);
                                n.bind_project(w, cx);
                            }
                            n.agents.navigation = Some((link, origin));
                            n.finish_agent_navigation(w, cx);
                        });
                    })),
                    cx,
                );
            });
            return;
        }
        cx.defer(move |cx| {
            crate::open_notebook_then(
                path,
                Some(Box::new(move |book, w, cx| {
                    book.update(cx, |n, cx| {
                        if let Some(root) = project {
                            n.select_project(root, w, cx);
                        }
                        n.agents.navigation = Some((link, origin));
                        n.finish_agent_navigation(w, cx);
                    });
                })),
                cx,
            );
        });
    }

    pub(super) fn finish_agent_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.is_none() || self.agents.navigation.is_none() {
            return;
        }
        if let Some(expected_root) = self.agents.explicit_root.clone()
            && self.agents.project.as_ref().map(|p| &p.read(cx).root) != Some(&expected_root)
        {
            self.bind_project(window, cx);
            if self.remote_connection().is_some()
                && self.agents.project.as_ref().map(|p| &p.read(cx).root) != Some(&expected_root)
            {
                // Wait until the requested remote project is bound before
                // consuming pending navigation so a delayed SSH bind cannot clear it.
                return;
            }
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
            self.retry_failed_experiment_history(window, cx);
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
        let pending_count = self.agents.pending_reviews.len();
        let pending_owner = self
            .agents
            .pending_reviews
            .iter()
            .rev()
            .find_map(|r| self.review_owner(&r.item.turn, cx));
        let review = self.agents.review.as_ref().expect("review selected");
        let colors = Colors::from(cx);
        let mut pane = stack().p_2().min_h_0().child(
            action(
                "back-to-thread",
                "Back to thread",
                |n, w, cx| n.back_to_thread(w, cx),
                cx,
            )
            .track_focus(&review.back),
        );
        if pending_count > 0 {
            let label = if pending_count == 1 {
                "Pending proposal waiting for review".to_owned()
            } else {
                format!("{pending_count} pending proposals waiting for review")
            };
            pane = pane.child(
                row()
                    .id("receipt-pending-proposal-indicator")
                    .flex_shrink_0()
                    .justify_between()
                    .px_2()
                    .py_1()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.stroke())
                    .bg(colors.panel)
                    .child(div().text_xs().text_color(colors.muted).child(label))
                    .child(
                        action(
                            "receipt-open-pending-proposal",
                            "Review proposal…",
                            move |n, w, cx| {
                                n.agents.review = None;
                                if let Some(owner) = pending_owner.clone() {
                                    n.select_agent(owner, w, cx);
                                }
                                n.shell.tab = PaneTab::Threads;
                                n.shell.pane_open = true;
                                cx.notify();
                            },
                            cx,
                        )
                        .primary(),
                    ),
            );
        }
        let name = link_name(&review.link);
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
            let experiment = review.origin.experiment.clone();
            pane = pane.child(if experiment.is_some() {
                format!("Explore experiment · {name}")
            } else {
                format!("Run · {name}")
            });
            let current_session = self
                .state
                .as_ref()
                .is_some_and(|s| s.id == review.link.session);
            if current_session
                && self.runs.get(&id).is_some_and(|view| {
                    experiment.as_ref().is_none_or(|reference| {
                        review.link.notebook == self.path
                            && view.run.cell.is_none()
                            && view.run.actor == reference.actor
                    })
                })
            {
                pane = pane.child(self.run_detail(&id, Colors::from(cx), window, cx));
            } else if let Some(reference) = experiment {
                pane = pane.child(self.saved_experiment_detail(
                    &reference,
                    Colors::from(cx),
                    window,
                    cx,
                ));
            } else if current_session {
                pane = pane.child("Waiting for the run.");
            } else {
                pane = pane.child("Run from an earlier Python session.");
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
                assert!(n.shell.pane_open);
                assert_eq!(n.shell.tab, PaneTab::Threads);
                assert_eq!(n.agents.selected, Some(ThreadId("ask".into())));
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
                assert!(!snapshots(w).iter().any(|e| e.label() == Some("View reply")));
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

    #[test]
    fn build_fix_error_prompt_trims_long_tracebacks_and_strips_ansi() {
        let short = build_fix_error_prompt(
            "\x1b[31mZeroDivisionError: division by zero\x1b[0m",
            "Traceback (most recent call last):\n  File \"cell\", line 1\nZeroDivisionError: division by zero",
        );
        assert!(
            short.starts_with("Fix the error in this cell: ZeroDivisionError: division by zero")
        );
        assert!(short.contains("Traceback:\n"));
        assert!(!short.contains('\x1b'));

        let duplicate = build_fix_error_prompt("NameError: x", "NameError: x");
        assert_eq!(duplicate, "Fix the error in this cell: NameError: x");

        let long_tb = (1..=30)
            .map(|n| format!("  frame {n}: do_work({n})"))
            .collect::<Vec<_>>()
            .join("\n");
        let trimmed = build_fix_error_prompt("ValueError: bad", &long_tb);
        assert!(trimmed.contains("…\n"));
        assert!(!trimmed.contains("frame 1:"));
        assert!(trimmed.contains("frame 30: do_work(30)"));
        assert!(trimmed.contains("frame 19: do_work(19)"));
        assert!(!trimmed.contains("frame 18: do_work(18)"));

        assert_eq!(
            build_fix_error_prompt(" ", ""),
            "Fix the error in this cell."
        );
    }

    #[test]
    fn runtime_and_schema_attachment_formats_vars_columns_and_sql_schemas() {
        assert!(format_runtime_and_schema_attachment(&[], &[], None).is_none());

        let vars = vec![
            VarInfo {
                name: "df".into(),
                type_name: "DataFrame".into(),
                module: Some("pandas".into()),
                shape: Some("(120, 3)".into()),
                size_bytes: Some(4096),
                preview: "ignored when columns present".into(),
                columns: vec![
                    ("id".into(), "int64".into()),
                    ("email".into(), "object".into()),
                    ("score".into(), "float64".into()),
                ],
            },
            VarInfo {
                name: "threshold".into(),
                type_name: "float".into(),
                module: None,
                shape: None,
                size_bytes: None,
                preview: "0.75".into(),
                columns: vec![],
            },
        ];
        let schemas = vec![(
            "analytics".into(),
            "users(id: int, email: text), orders(id: int, user_id: int)".into(),
        )];

        let both = format_runtime_and_schema_attachment(&vars, &schemas, Some("sess-1".into()))
            .expect("combined context attachment");
        assert_eq!(both.uri, RUNTIME_SCHEMA_CONTEXT_URI);
        assert_eq!(both.title, "Runtime + Schema");
        assert_eq!(both.session.as_deref(), Some("sess-1"));
        assert!(both.text.contains("Runtime variables:"));
        assert!(
            both.text
                .contains("- df: DataFrame (120, 3) [id: int64, email: object, score: float64]")
        );
        assert!(both.text.contains("- threshold: float"));
        assert!(!both.text.contains("0.75"));
        assert!(both.text.contains("SQL schemas:"));
        assert!(
            both.text.contains(
                "- @analytics: users(id: int, email: text), orders(id: int, user_id: int)"
            )
        );
        assert!(url::Url::parse(&both.uri).is_ok());

        let vars_only = format_runtime_and_schema_attachment(&vars, &[], None).unwrap();
        assert_eq!(vars_only.title, "Runtime variables");
        assert!(!vars_only.text.contains("SQL schemas:"));

        let schema_only = format_runtime_and_schema_attachment(&[], &schemas, None).unwrap();
        assert_eq!(schema_only.title, "SQL schema");
        assert!(!schema_only.text.contains("Runtime variables:"));
    }

    #[gpui_kit::test]
    fn fix_cell_error_opens_inline_prompt_with_trimmed_error_and_preserves_context_choice(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(850.), px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(None, cx);
            notebook.receive(crate::notebook::tests::state(1, "1 / 0"), window, cx);
            notebook.agents.runtime_context.enabled = false;
            notebook.fix_cell_error(
                "cell",
                "ZeroDivisionError: division by zero",
                "Traceback (most recent call last):\n  File \"cell\", line 1\nZeroDivisionError: division by zero",
                window,
                cx,
            );
            notebook
        });
        cx.run_until_parked();
        window
            .update(cx, |notebook, window, cx| {
                assert!(!notebook.agents.runtime_context.enabled);
                let inline = notebook.agents.inline.as_ref().expect("inline opened");
                assert_eq!(inline.cell, "cell");
                let text = inline.prompt.read(cx).value();
                assert!(text.contains("ZeroDivisionError: division by zero"));
                assert!(text.contains("File \"cell\", line 1"));
                assert!(inline.prompt.read(cx).focus_handle(cx).is_focused(window));
                notebook.toggle_runtime_context(window, cx);
                assert!(notebook.agents.runtime_context.enabled);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn runtime_and_schema_context_collects_active_sql_schema_and_cached_vars(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Mutex;
        use turbobook::connections::{
            ColumnSchema, ConnectionConfig, ConnectionKind, SchemaCache, TableSchema,
            save_connections,
        };

        static ENV_LOCK: Mutex<()> = Mutex::new(());
        struct EnvGuard {
            prev_conn: Option<std::ffi::OsString>,
            prev_state: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.prev_conn {
                    Some(val) => unsafe { std::env::set_var("TURBOBOOK_CONNECTIONS_FILE", val) },
                    None => unsafe { std::env::remove_var("TURBOBOOK_CONNECTIONS_FILE") },
                }
                match &self.prev_state {
                    Some(val) => unsafe { std::env::set_var("TURBOBOOK_STATE_DIR", val) },
                    None => unsafe { std::env::remove_var("TURBOBOOK_STATE_DIR") },
                }
            }
        }

        let _lock = ENV_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let conn_file = temp.path().join("connections.toml");
        save_connections(
            Some(&conn_file),
            &[ConnectionConfig {
                name: "warehouse".into(),
                kind: ConnectionKind::Duckdb,
                path: Some(":memory:".into()),
                host: None,
                port: None,
                database: None,
                user: None,
                password_env: None,
                password_cmd: None,
                ssl_mode: None,
                account: None,
                warehouse: None,
                authenticator: None,
                extra: Default::default(),
            }],
        )
        .unwrap();

        let _guard = EnvGuard {
            prev_conn: std::env::var_os("TURBOBOOK_CONNECTIONS_FILE"),
            prev_state: std::env::var_os("TURBOBOOK_STATE_DIR"),
        };
        unsafe {
            std::env::set_var("TURBOBOOK_CONNECTIONS_FILE", &conn_file);
            std::env::set_var("TURBOBOOK_STATE_DIR", temp.path());
        }

        let cache = SchemaCache::new(
            "warehouse",
            vec![TableSchema::new(
                "events",
                vec![
                    ColumnSchema::new("id", "bigint"),
                    ColumnSchema::new("kind", "varchar"),
                ],
            )],
        );
        cache.save().unwrap();

        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(850.), px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(None, cx);
            let mut state = crate::notebook::tests::state(1, "SELECT * FROM events");
            state.cells[0].kind = CellKind::Sql;
            state.cells[0].sql_connection = Some("warehouse".into());
            state.vars_generation = 4;
            notebook.receive(state, window, cx);
            notebook.agents.runtime_context.vars = Some(RuntimeVarsCache {
                session: "test".into(),
                generation: 4,
                vars: vec![VarInfo {
                    name: "limit_n".into(),
                    type_name: "int".into(),
                    preview: "50".into(),
                    ..Default::default()
                }],
            });
            notebook
        });

        window
            .update(cx, |notebook, _, cx| {
                let attachment = notebook
                    .runtime_and_schema_context(cx)
                    .expect("runtime + schema attachment");
                assert_eq!(attachment.title, "Runtime + Schema");
                assert!(attachment.text.contains("- limit_n: int"));
                assert!(!attachment.text.contains(" = 50"));
                assert!(
                    attachment
                        .text
                        .contains("- @warehouse: events(id: bigint, kind: varchar)")
                );

                // Mismatched session hides stale runtime vars while keeping SQL schema.
                notebook
                    .agents
                    .runtime_context
                    .vars
                    .as_mut()
                    .unwrap()
                    .session = "other".into();
                let schema_only = notebook
                    .runtime_and_schema_context(cx)
                    .expect("schema-only attachment");
                assert_eq!(schema_only.title, "SQL schema");
                assert!(!schema_only.text.contains("limit_n"));
                assert!(schema_only.text.contains("@warehouse: events"));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn hosted_close_protection_guards_unsaved_replies_and_keep_open_cancels_quit(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::agent_ui::LiveTurn;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::open_hosted(&root, Path::new("/usr/bin/false")).unwrap();
        assert!(store.is_hosted());
        let target = ThreadId("hosted-thread".into());
        let saved_complete: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": "hosted-thread",
                "title": "Hosted",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": "turn-1",
                    "actor": "agent",
                    "prompt": "Summarize",
                    "response": "hosted reply text",
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": "Complete"
                }]
            }))
            .unwrap();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            let mut live = LiveTurn::fixture("turn-1", "Summarize");
            live.status = TurnStatus::Complete;
            live.text = "hosted reply text".into();
            live.unsaved = true;
            p.live.insert(target.clone(), live);
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            "Could not save the agent reply"
        );
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
            Some("hosted reply text".into())
        );
        cx.simulate_prompt_answer("Keep Open");
        cx.run_until_parked();
        assert!(window.update(cx, |_, _, _| ()).is_ok());

        // Once the host confirms save, closing proceeds without prompting.
        project.update(cx, |p, cx| {
            p.reconcile_saved_threads(vec![saved_complete], cx);
        });
        window
            .update(cx, |book, window, cx| book.ask_close(window, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(cx.update(|cx| cx.windows()).is_empty());
    }

    #[gpui_kit::test]
    fn inherited_branch_cell_inline_context_preserves_anchor_and_attachment(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let path = PathBuf::from("/fixtures/branch.tb");
        let window = cx.open_window(size(px(900.), px(600.)), |window, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            let mut snapshot = crate::notebook::tests::state(1, "base = 1");
            snapshot.path = Some(path.clone());
            let mut second = snapshot.cells[0].clone();
            second.id = "cell-2".into();
            second.source = "inh = 2".into();
            let mut third = snapshot.cells[0].clone();
            third.id = "cell-3".into();
            third.source = "editable = 3".into();
            snapshot.cells.push(second);
            snapshot.cells.push(third);
            book.branches.attached = Some(turbobook::branches::BranchInfo {
                id: "child".into(),
                name: "Trial".into(),
                parent: Some("root".into()),
                checkpoint: Some("cp".into()),
                inherited: 2,
                path: None,
                session: Some(snapshot.id.clone()),
                available: true,
                last_run: None,
                compute: "Local".into(),
            });
            book.receive(snapshot, window, cx);
            book
        });
        window
            .update(cx, |book, _, _| {
                let inherited = book.inline_context("cell").expect("inherited context");
                assert_eq!(inherited.cell.as_deref(), Some("cell"));
                assert_eq!(inherited.revision, Some(1));
                assert_eq!(inherited.attachments.len(), 1);
                assert_eq!(inherited.attachments[0].text, "base = 1");

                let editable = book.inline_context("cell-3").expect("editable context");
                assert_eq!(editable.cell.as_deref(), Some("cell-3"));
                assert_eq!(editable.revision, Some(1));
                assert_eq!(editable.attachments.len(), 1);
                assert_eq!(editable.attachments[0].text, "editable = 3");
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn reply_submitted_clears_composer_only_on_ack_and_preserves_subsequent_edits(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let thread: crate::agent_runtime::AgentThread = serde_json::from_value(serde_json::json!({
            "id": "t1",
            "title": "Thread",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": []
        }))
        .unwrap();
        let project = cx.new(|_| Project::with_threads("/proj".into(), vec![thread]));
        let target = ThreadId("t1".into());
        let window = reply_window(project.clone(), cx);
        window
            .update(cx, |book, window, cx| {
                book.select_agent(target.clone(), window, cx);
                let input = book.ensure_thread_composer(&target.0, window, cx);
                input.update(cx, |state, cx| {
                    state.set_value("Original prompt", window, cx)
                });

                // Start error preserves composer text and surfaces the message.
                let id = input.entity_id();
                book.agents.pending_replies.insert(
                    "sub-1".into(),
                    PendingSubmission {
                        input: id,
                        prompt_version: book.prompt_version(id),
                        preview_version: book.current_preview_version(id),
                    },
                );
                book.on_project_event(
                    &project,
                    &ProjectEvent::ReplySubmitted {
                        target: target.clone(),
                        submission: "sub-1".into(),
                        prompt: "Original prompt".into(),
                        error: Some("Start failed".into()),
                    },
                    window,
                    cx,
                );
                assert_eq!(book.message.as_deref(), Some("Start failed"));
                assert_eq!(input.read(cx).value().as_ref(), "Original prompt");

                // Ack after user already typed new text preserves subsequent edits.
                let ver_before_edit = book.prompt_version(id);
                input.update(cx, |state, cx| {
                    state.set_value("Edited while starting", window, cx)
                });
                book.agents.pending_replies.insert(
                    "sub-2".into(),
                    PendingSubmission {
                        input: id,
                        prompt_version: ver_before_edit,
                        preview_version: book.current_preview_version(id),
                    },
                );
                book.on_project_event(
                    &project,
                    &ProjectEvent::ReplySubmitted {
                        target: target.clone(),
                        submission: "sub-2".into(),
                        prompt: "Original prompt".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(input.read(cx).value().as_ref(), "Edited while starting");

                // Ack matching current text and version clears the composer cleanly.
                book.agents.pending_replies.insert(
                    "sub-3".into(),
                    PendingSubmission {
                        input: id,
                        prompt_version: book.prompt_version(id),
                        preview_version: book.current_preview_version(id),
                    },
                );
                book.on_project_event(
                    &project,
                    &ProjectEvent::ReplySubmitted {
                        target: target.clone(),
                        submission: "sub-3".into(),
                        prompt: "Edited while starting".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(input.read(cx).value().as_ref(), "");
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn reply_submitted_ack_does_not_clear_matching_draft_or_output_preview_in_other_tab(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let thread: crate::agent_runtime::AgentThread = serde_json::from_value(serde_json::json!({
            "id": "t1",
            "title": "Thread",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": []
        }))
        .unwrap();
        let project = cx.new(|_| Project::with_threads("/proj".into(), vec![thread]));
        let target = ThreadId("t1".into());
        let tab_a = reply_window(project.clone(), cx);
        let tab_b = reply_window(project.clone(), cx);

        tab_a
            .update(cx, |book, window, cx| {
                book.select_agent(target.clone(), window, cx);
                let input = book.ensure_thread_composer(&target.0, window, cx);
                input.update(cx, |state, cx| state.set_value("Same prompt", window, cx));
                let id = input.entity_id();
                book.agents.pending_replies.insert(
                    "sub-from-a".into(),
                    PendingSubmission {
                        input: id,
                        prompt_version: book.prompt_version(id),
                        preview_version: book.current_preview_version(id),
                    },
                );
            })
            .unwrap();

        tab_b
            .update(cx, |book, window, cx| {
                let mut snapshot = crate::notebook::tests::state(1, "print(1)");
                snapshot.cells[0].result_revision = Some(1);
                book.receive(snapshot, window, cx);
                book.select_cell_command_mode("cell", window, cx);
                book.agents.branch_policy = Some(Default::default());
                let owner = OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    "cell".into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                book.outputs.entry(owner.clone()).or_default().append(
                    vec![PresentedOutput::Text("1".into())],
                    &owner,
                    cx,
                );
                book.select_agent(target.clone(), window, cx);
                let input_b = book.ensure_thread_composer(&target.0, window, cx);
                input_b.update(cx, |state, cx| state.set_value("Same prompt", window, cx));
                book.toggle_output_preview(input_b.entity_id(), window, cx);
                assert!(book.agents.output_preview.is_some());
            })
            .unwrap();

        // Broadcast Tab A's submission ack through the shared Project entity.
        project.update(cx, |_, cx| {
            cx.emit(ProjectEvent::ReplySubmitted {
                target: target.clone(),
                submission: "sub-from-a".into(),
                prompt: "Same prompt".into(),
                error: None,
            });
        });
        cx.run_until_parked();

        // Tab A cleared its submitted draft; Tab B kept BOTH its matching draft AND output preview.
        tab_a
            .update(cx, |book, _, cx| {
                let input_a = book.agents.thread_prompt.as_ref().unwrap();
                assert_eq!(input_a.read(cx).value().as_ref(), "");
            })
            .unwrap();
        tab_b
            .update(cx, |book, _, cx| {
                let input_b = book.agents.thread_prompt.as_ref().unwrap();
                assert_eq!(input_b.read(cx).value().as_ref(), "Same prompt");
                assert!(book.agents.output_preview.is_some());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn remote_receipt_navigation_reuses_target_tab_preserves_project_and_opens_review(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::workspace::Workspace;
        use crate::workspace_state::{RemoteTab, SavedTab, WorkspaceState};

        cx.update(gpui_kit::init);
        let connection = turbobook::hosting::SshConnection {
            destination: "alice@remote-box".into(),
            executable: PathBuf::from("/usr/local/bin/turbobook"),
        };
        let remote_root = PathBuf::from("/srv/project");
        let origin_path = remote_root.join("origin.tb");
        let target_path = remote_root.join("sub/target.tb");
        let saved = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(origin_path.clone()),
                    project: None,
                    remote: Some(RemoteTab {
                        connection: connection.clone(),
                        session: None,
                    }),
                },
                SavedTab {
                    path: Some(target_path.clone()),
                    project: None,
                    remote: Some(RemoteTab {
                        connection,
                        session: None,
                    }),
                },
            ],
            active_tab_path: Some(origin_path.clone()),
            ..WorkspaceState::default()
        };
        let thread: crate::agent_runtime::AgentThread = serde_json::from_value(serde_json::json!({
            "id": "t-remote",
            "title": "Remote thread",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": []
        }))
        .unwrap();
        let project = cx.new(|_| Project::with_threads(remote_root.clone(), vec![thread]));

        let mut workspace_entity = None;
        let win = cx.open_window(size(px(960.), px(640.)), |w, cx| {
            let ws = cx.new(|cx| Workspace::new_restored_offline(saved, w, cx));
            workspace_entity = Some(ws.clone());
            Root::new(ws, w, cx)
        });
        let ws = workspace_entity.unwrap();
        win.update(cx, |_, w, cx| {
            let origin_book = ws.read(cx).active_notebook();
            origin_book.update(cx, |book, cx| {
                let mut snap = crate::notebook::tests::state(1, "origin = 1");
                snap.id = "origin-session".into();
                snap.path = Some(origin_path.clone());
                book.receive(snap, w, cx);
                book.set_agent_project(Some(project.clone()), w, cx);
                book.agents.selected = Some(ThreadId("t-remote".into()));
                book.follow_agent_receipt(
                    NotebookLink {
                        session: "target-session".into(),
                        notebook: Some(target_path.clone()),
                        cell: Some("target-cell".into()),
                        revision: None,
                        edit: None,
                        run: Some("run-42".into()),
                        interactive_chart: None,
                    },
                    None,
                    w,
                    cx,
                );
            });
        })
        .unwrap();
        cx.run_until_parked();

        // Workspace switched to the target remote tab, preserved the project root, and queued navigation
        // because the target tab has not yet received its snapshot.
        win.update(cx, |_, w, cx| {
            let target_book = ws.read(cx).active_notebook();
            assert_eq!(target_book.read(cx).path.as_ref(), Some(&target_path));
            assert_eq!(
                target_book.read(cx).bound_project_root(cx),
                Some(remote_root.clone())
            );
            assert!(target_book.read(cx).agents.project.is_none());
            assert!(target_book.read(cx).agents.navigation.is_some());

            // Delivering the remote snapshot BEFORE the requested remote project is bound
            // keeps navigation pending so delayed SSH project bind cannot clear the review.
            target_book.update(cx, |book, cx| {
                let mut snap = crate::notebook::tests::state(1, "target = 2");
                snap.id = "target-session".into();
                snap.path = Some(target_path.clone());
                snap.cells[0].id = "target-cell".into();
                book.receive(snap, w, cx);
                book.finish_agent_navigation(w, cx);
                assert!(book.agents.navigation.is_some());
                assert!(book.agents.review.is_none());

                // Delayed SSH project bind completes navigation and opens the run review pane.
                book.set_agent_project(Some(project.clone()), w, cx);
                assert!(book.agents.navigation.is_none());
                let review = book.agents.review.as_ref().expect("review opened");
                assert_eq!(review.link.run.as_deref(), Some("run-42"));
                assert_eq!(review.origin.target, ThreadId("t-remote".into()));
                assert!(book.shell.pane_open);
                assert_eq!(book.shell.tab, PaneTab::Threads);

                // Subsequent render + bind_project pass keeps the review open cleanly.
                let _ = book.render_agent_detail(w, cx);
                book.bind_project(w, cx);
                assert!(book.agents.review.is_some());
                assert_eq!(
                    book.agents.review.as_ref().unwrap().link.run.as_deref(),
                    Some("run-42")
                );
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn delayed_submit_ack_preserves_newer_output_preview_and_recreated_prompt(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let thread: crate::agent_runtime::AgentThread = serde_json::from_value(serde_json::json!({
            "id": "t-ver",
            "title": "Thread",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": []
        }))
        .unwrap();
        let project = cx.new(|_| Project::with_threads("/proj".into(), vec![thread]));
        let target = ThreadId("t-ver".into());
        let window = reply_window(project.clone(), cx);

        let (input, id, submitted_prompt_ver) = window
            .update(cx, |book, window, cx| {
                let mut snapshot = crate::notebook::tests::state(1, "print(1)");
                snapshot.cells[0].result_revision = Some(1);
                book.receive(snapshot, window, cx);
                book.select_cell_command_mode("cell", window, cx);
                book.agents.branch_policy = Some(Default::default());
                let owner = OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    "cell".into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                book.outputs.entry(owner.clone()).or_default().append(
                    vec![PresentedOutput::Text("1".into())],
                    &owner,
                    cx,
                );

                book.select_agent(target.clone(), window, cx);
                let input = book.ensure_thread_composer(&target.0, window, cx);
                let id = input.entity_id();

                // 1. User submits prompt WITHOUT output preview, then edits prompt and recreates
                // the EXACT same prompt text AND attaches a new output preview before ack arrives.
                input.update(cx, |state, cx| {
                    state.set_value("Explain this", window, cx);
                    cx.emit(InputEvent::Change);
                });
                (input, id, 0u64)
            })
            .unwrap();
        cx.run_until_parked();
        let submitted_prompt_ver = window
            .update(cx, |book, window, cx| {
                let ver = book.prompt_version(id);
                assert!(ver > submitted_prompt_ver);
                let submitted_preview_ver = book.current_preview_version(id);
                assert_eq!(submitted_preview_ver, None);
                book.agents.pending_replies.insert(
                    "sub-recreated".into(),
                    PendingSubmission {
                        input: id,
                        prompt_version: ver,
                        preview_version: submitted_preview_ver,
                    },
                );

                // Recreate identical text (emits InputEvent::Change -> bumps prompt_version!)
                // and attach a newer output preview before delayed ack arrives.
                input.update(cx, |state, cx| {
                    state.set_value("Something else", window, cx);
                    cx.emit(InputEvent::Change);
                });
                input.update(cx, |state, cx| {
                    state.set_value("Explain this", window, cx);
                    cx.emit(InputEvent::Change);
                });
                book.toggle_output_preview(id, window, cx);
                ver
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, window, cx| {
                assert!(book.prompt_version(id) > submitted_prompt_ver);
                let newer_preview_ver = book.current_preview_version(id);
                assert!(newer_preview_ver.is_some());

                // Delayed ack arrives: MUST preserve BOTH recreated prompt AND newer output preview.
                book.on_project_event(
                    &project,
                    &ProjectEvent::ReplySubmitted {
                        target: target.clone(),
                        submission: "sub-recreated".into(),
                        prompt: "Explain this".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(input.read(cx).value().as_ref(), "Explain this");
                assert_eq!(book.current_preview_version(id), newer_preview_ver);

                // 2. Submit WITH preview v1, then toggle preview off & on again (v3) before ack.
                let v1 = book.current_preview_version(id);
                let p_ver = book.prompt_version(id);
                book.agents.pending_replies.insert(
                    "sub-preview-replaced".into(),
                    PendingSubmission {
                        input: id,
                        prompt_version: p_ver,
                        preview_version: v1,
                    },
                );
                book.toggle_output_preview(id, window, cx);
                book.toggle_output_preview(id, window, cx);
                let v3 = book.current_preview_version(id);
                assert_ne!(v1, v3);

                book.on_project_event(
                    &project,
                    &ProjectEvent::ReplySubmitted {
                        target: target.clone(),
                        submission: "sub-preview-replaced".into(),
                        prompt: "Explain this".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                // Prompt matched version so prompt cleared, while replaced preview v3 was preserved!
                assert_eq!(input.read(cx).value().as_ref(), "");
                assert_eq!(book.current_preview_version(id), v3);

                // 3. Matching prompt_version + preview_version clears BOTH cleanly.
                input.update(cx, |state, cx| {
                    state.set_value("Final", window, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, window, cx| {
                let p_final = book.prompt_version(id);
                let v_final = book.current_preview_version(id);
                book.agents.pending_replies.insert(
                    "sub-match".into(),
                    PendingSubmission {
                        input: id,
                        prompt_version: p_final,
                        preview_version: v_final,
                    },
                );
                book.on_project_event(
                    &project,
                    &ProjectEvent::ReplySubmitted {
                        target: target.clone(),
                        submission: "sub-match".into(),
                        prompt: "Final".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(input.read(cx).value().as_ref(), "");
                assert_eq!(book.current_preview_version(id), None);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn pending_explore_proposal_arrival_preserves_opened_receipt(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let thread: crate::agent_runtime::AgentThread = serde_json::from_value(serde_json::json!({
            "id": "t-receipt",
            "title": "Receipt thread",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": "turn-explore",
                "actor": "agent:codex",
                "prompt": "Explore",
                "response": "Proposed",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Complete"
            }]
        }))
        .unwrap();
        let project = cx.new(|_| Project::with_threads("/proj".into(), vec![thread]));
        let window = reply_window(project.clone(), cx);

        window
            .update(cx, |book, w, cx| {
                let mut snap = crate::notebook::tests::state(1, "x = 1");
                snap.id = "sess-1".into();
                snap.path = Some(PathBuf::from("/proj/book.tb"));
                book.receive(snap, w, cx);
                book.agents.selected = Some(ThreadId("t-receipt".into()));
                book.follow_agent_receipt(
                    NotebookLink {
                        session: "sess-1".into(),
                        notebook: Some(PathBuf::from("/proj/book.tb")),
                        cell: Some("cell".into()),
                        revision: Some(1),
                        edit: None,
                        run: Some("run-receipt".into()),
                        interactive_chart: None,
                    },
                    None,
                    w,
                    cx,
                );
                assert_eq!(
                    book.agents
                        .review
                        .as_ref()
                        .and_then(|r| r.link.run.as_deref()),
                    Some("run-receipt")
                );

                // Initial pending Explore proposal list arrives on connect/refresh.
                let proposal = turbobook::guided::Review {
                    id: "rev-pending-1".into(),
                    actor: "agent:codex".into(),
                    item: turbobook::guided::Submission {
                        turn: "turn-explore".into(),
                        request_id: "req-explore".into(),
                        policy: turbobook::guided::Policy {
                            mode: turbobook::guided::Mode::Explore,
                            explore_turbo: false,
                            live_turbo: false,
                        },
                        anchor: None,
                        action: turbobook::guided::Action::Cells {
                            cells: vec![turbobook::guided::Candidate {
                                cell: None,
                                revision: None,
                                kind: CellKind::Code,
                                source: "y = 2".into(),
                            }],
                            run: false,
                        },
                    },
                    decision: None,
                    runs: vec![],
                    cells: vec![],
                };
                book.apply_pending_reviews(vec![proposal], w, cx);

                // The explicitly opened receipt MUST stay open, while pending proposals are tracked.
                assert_eq!(book.agents.pending_reviews.len(), 1);
                assert_eq!(
                    book.agents
                        .review
                        .as_ref()
                        .and_then(|r| r.link.run.as_deref()),
                    Some("run-receipt"),
                    "pending proposal arrival must NOT clobber an explicitly opened receipt"
                );
                // Rendering the receipt view with the pending-proposal indicator succeeds cleanly.
                let _ = book.render_agent_detail(w, cx);
                assert!(book.agents.review.is_some());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn unsaved_hosted_reply_stays_protected_even_when_observer_disconnected(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::agent_ui::{ConnectionState, LiveTurn};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::open_hosted(&root, Path::new("/usr/bin/false")).unwrap();
        let target = ThreadId("hosted-oob-unsaved".into());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            let mut live = LiveTurn::fixture("turn-oob", "Summarize");
            live.status = TurnStatus::Complete;
            live.text = "out-of-band completed reply".into();
            live.unsaved = true;
            live.connection_state = ConnectionState::Disconnected("host exited".into());
            p.live.insert(target.clone(), live);
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        assert!(project.read_with(cx, |p, _| p.has_unsaved_hosted_replies()));
        assert_eq!(
            project.read_with(cx, |p, _| p.unsaved_hosted_replies()),
            vec!["out-of-band completed reply"]
        );

        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            "Could not save the agent reply"
        );
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
            Some("out-of-band completed reply".into())
        );
        cx.simulate_prompt_answer("Keep Open");
        cx.run_until_parked();
        assert!(window.update(cx, |_, _, _| ()).is_ok());
    }

    #[gpui_kit::test]
    fn save_reply_disconnect_before_finished_guards_close_and_copies_reply(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::agent_ui::{ConnectionState, LiveTurn};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::open_hosted(&root, Path::new("/usr/bin/false")).unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let target = ThreadId(thread_id.clone());

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            // Turn received Text + HistoryWarning::SaveReply while STILL Running,
            // then observer disconnected BEFORE Finished arrived!
            let mut live = LiveTurn::fixture(&turn_id, "Explore");
            live.status = TurnStatus::Running;
            live.text = "unsaved reply lost on disconnect".into();
            live.unsaved = true;
            live.connection_state = ConnectionState::Disconnected("SSH dropped".into());
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.live.insert(target.clone(), live);
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // Reload with Running on disk must NOT clear the unsaved reply.
        let running_thread: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": thread_id,
                "title": "Hosted",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": turn_id,
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": "",
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": "Running"
                }]
            }))
            .unwrap();
        project.update(cx, |p, cx| {
            p.reconcile_saved_threads(vec![running_thread], cx);
        });

        // Close guard triggers even though TurnStatus is still Running, and Copy Reply copies it!
        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            "Could not save the agent reply"
        );
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
            Some("unsaved reply lost on disconnect".into())
        );
        cx.simulate_prompt_answer("Keep Open");
        cx.run_until_parked();
        assert!(window.update(cx, |_, _, _| ()).is_ok());

        // Persisted history with matching reply text AND terminal status clears guard & warning.
        let saved_thread: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": thread_id,
                "title": "Hosted",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": turn_id,
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": "unsaved reply lost on disconnect",
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": "Complete"
                }]
            }))
            .unwrap();
        project.update(cx, |p, cx| {
            p.reconcile_saved_threads(vec![saved_thread], cx);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
        });
        window
            .update(cx, |book, window, cx| book.ask_close(window, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows()).is_empty());
    }

    #[gpui_kit::test]
    fn retry_save_persists_completed_explore_reply_before_list_and_clears_warning(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::agent_ui::LiveTurn;
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log_file = root.join("calls.jsonl");
        let mode_file = root.join("mode.txt");
        std::fs::write(&mode_file, "fail").unwrap();

        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let saved_json = serde_json::json!({
            "id": thread_id,
            "title": "Explore Proposal",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 2,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Explore",
                "response": "Proposed Explore cells ready.",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Complete"
            }]
        });
        let running_json = serde_json::json!({
            "id": thread_id,
            "title": "Explore Proposal",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Explore",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Running"
            }]
        });

        let helper = root.join("fake-retry-save-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
with Path({log:?}).open("a") as f:
    f.write(json.dumps({{"op": op, "req": agent_req}}) + "\n")

mode = Path({mode:?}).read_text().strip()
if op == "RecoverReply":
    if mode == "fail":
        sys.stdout.write(json.dumps({{"error": {{"message": "disk still read-only"}}}}) + "\n")
    else:
        reply = agent_req["RecoverReply"]["reply"]
        assert reply["thread_id"] == {thread_id:?}
        assert reply["turn_id"] == {turn_id:?}
        assert reply["response"] == "Proposed Explore cells ready."
        assert reply["status"] == "Complete"
        sys.stdout.write(json.dumps({{"ok": {{"value": {saved}}}}}) + "\n")
elif op == "ListReadOnly":
    sys.stdout.write(json.dumps({{"ok": {{"value": [{saved}]}}}}) + "\n")
elif op == "List":
    sys.stdout.write(json.dumps({{"ok": {{"value": [{saved}]}}}}) + "\n")
elif op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": {running}}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                log = log_file.display().to_string(),
                mode = mode_file.display().to_string(),
                thread_id = thread_id,
                turn_id = turn_id,
                saved = saved_json,
                running = running_json,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target = ThreadId(thread_id.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            let mut live = LiveTurn::fixture(&turn_id, "Explore");
            live.status = TurnStatus::Complete;
            live.text = "Proposed Explore cells ready.".into();
            live.unsaved = true;
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.live.insert(target.clone(), live);
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // Attempt 1 (host disk still read-only): RecoverReply fails -> List MUST NOT be called!
        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        assert!(cx.has_pending_prompt());
        let calls_fail: Vec<serde_json::Value> = std::fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            calls_fail.iter().any(|c| c["op"] == "RecoverReply"),
            "close guard must attempt RecoverReply first, got {calls_fail:?}"
        );
        assert!(
            !calls_fail.iter().any(|c| c["op"] == "List"),
            "List/crash-recovery must NEVER run when RecoverReply failed, got {calls_fail:?}"
        );

        // Attempt 2: Host disk writable -> click Retry Save -> RecoverReply runs strictly BEFORE List,
        // warning clears, and window closes cleanly!
        std::fs::write(&mode_file, "ok").unwrap();
        std::fs::write(&log_file, "").unwrap();
        cx.simulate_prompt_answer("Retry Save");
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows()).is_empty());
        assert!(!project.read_with(cx, |p, _| p.has_unsaved_hosted_replies()));
        assert!(project.read_with(cx, |p, _| p.error.is_none()));

        let calls_ok: Vec<String> = std::fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(|l| {
                serde_json::from_str::<serde_json::Value>(l).unwrap()["op"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            calls_ok,
            vec!["RecoverReply", "ListReadOnly"],
            "Retry Save must submit RecoverReply strictly BEFORE non-cancelling ListReadOnly (and NEVER List)"
        );
    }

    #[gpui_kit::test]
    fn delayed_inline_and_draft_ack_preserves_newer_preview_and_prompt(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let path = PathBuf::from("/proj/book.tb");
        let make_thread = |id: &str, prompt_text: &str| -> crate::agent_runtime::AgentThread {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "title": "Ask",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": id,
                    "actor": "agent",
                    "prompt": prompt_text,
                    "response": "Reply",
                    "inline": true,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": "Complete"
                }]
            }))
            .unwrap()
        };
        let project = cx.new(|_| {
            Project::with_threads(
                "/proj".into(),
                vec![
                    make_thread("inline-1", "Explain"),
                    make_thread("draft-1", "Draft prompt"),
                ],
            )
        });

        let window = cx.open_window(size(px(900.), px(600.)), |window, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            let mut snapshot = crate::notebook::tests::state(1, "print(1)");
            snapshot.path = Some(path.clone());
            snapshot.cells[0].result_revision = Some(1);
            book.receive(snapshot, window, cx);
            book.select_cell_command_mode("cell", window, cx);
            book.agents.branch_policy = Some(Default::default());
            book.agents.binding_attempted = true;
            book.agents.bound_path = Some(path);
            book.set_agent_project(Some(project.clone()), window, cx);
            let owner = OutputOwner::Cell {
                id: "cell".into(),
                generation: 1,
            };
            book.cell_outputs.insert(
                "cell".into(),
                OutputRange {
                    owner: owner.clone(),
                    count: 1,
                },
            );
            book.outputs.entry(owner.clone()).or_default().append(
                vec![PresentedOutput::Text("1".into())],
                &owner,
                cx,
            );
            book
        });

        // Case 1: Inline Ask submitted WITHOUT preview -> user attaches newer preview (same prompt text)
        // before delayed InlineSubmitted ack -> inline composer MUST stay open with newer preview intact!
        window
            .update(cx, |book, window, cx| {
                book.open_inline("cell", window, cx);
                let inline_prompt = book.agents.inline.as_ref().unwrap().prompt.clone();
                inline_prompt.update(cx, |state, cx| {
                    state.set_value("Explain", window, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, window, cx| {
                let prompt_id = book.agents.inline.as_ref().unwrap().prompt.entity_id();
                let pending = PendingSubmission {
                    input: prompt_id,
                    prompt_version: book.prompt_version(prompt_id),
                    preview_version: book.current_preview_version(prompt_id),
                };
                assert_eq!(pending.preview_version, None);
                {
                    let inline = book.agents.inline.as_mut().unwrap();
                    inline.pending = Some("inline-1".into());
                    inline.pending_submission = Some(pending);
                }

                // User toggles a NEW output preview before the delayed ack arrives (same prompt text!).
                book.toggle_output_preview(prompt_id, window, cx);
                let newer_preview = book.current_preview_version(prompt_id);
                assert!(newer_preview.is_some());

                book.on_project_event(
                    &project,
                    &ProjectEvent::InlineSubmitted {
                        id: "inline-1".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                let inline =
                    book.agents.inline.as_ref().expect(
                        "inline composer MUST NOT close when holding a newer output preview",
                    );
                assert!(inline.pending.is_none());
                assert!(inline.pending_submission.is_none());
                assert_eq!(inline.prompt.read(cx).value().as_ref(), "Explain");
                assert_eq!(book.current_preview_version(prompt_id), newer_preview);
                book.close_inline(window, cx);
            })
            .unwrap();

        // Case 2: New-thread draft submitted WITH preview v1 -> user replaces preview with newer v3
        // (same prompt text!) before delayed InlineSubmitted ack -> draft entity & preview v3 MUST stay!
        window
            .update(cx, |book, window, cx| {
                book.agents.selected = None;
                let draft = prompt("Ask…", window, cx);
                draft.update(cx, |state, cx| {
                    state.set_value("Draft prompt", window, cx);
                    cx.emit(InputEvent::Change);
                });
                let draft_id = draft.entity_id();
                book.agents.draft = Some(draft);
                book.toggle_output_preview(draft_id, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, window, cx| {
                let draft_id = book.agents.draft.as_ref().unwrap().entity_id();
                let v1 = book.current_preview_version(draft_id);
                assert!(v1.is_some());
                book.agents.pending_draft = Some("draft-1".into());
                book.agents.pending_draft_submission = Some(PendingSubmission {
                    input: draft_id,
                    prompt_version: book.prompt_version(draft_id),
                    preview_version: v1,
                });

                // User toggles preview off & on again -> newer preview version while prompt text is unchanged!
                book.toggle_output_preview(draft_id, window, cx);
                book.toggle_output_preview(draft_id, window, cx);
                let v_newer = book.current_preview_version(draft_id);
                assert!(v_newer.is_some() && v_newer != v1);

                book.on_project_event(
                    &project,
                    &ProjectEvent::InlineSubmitted {
                        id: "draft-1".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                let kept_draft = book.agents.draft.as_ref().expect(
                    "new-thread draft entity MUST NOT be removed when holding a newer preview",
                );
                assert_eq!(kept_draft.entity_id(), draft_id);
                assert_eq!(kept_draft.read(cx).value().as_ref(), "Draft prompt");
                assert_eq!(book.current_preview_version(draft_id), v_newer);

                // Matching BOTH prompt_version and preview_version clears the draft cleanly.
                book.agents.pending_draft = Some("draft-1".into());
                book.agents.pending_draft_submission = Some(PendingSubmission {
                    input: draft_id,
                    prompt_version: book.prompt_version(draft_id),
                    preview_version: v_newer,
                });
                book.on_project_event(
                    &project,
                    &ProjectEvent::InlineSubmitted {
                        id: "draft-1".into(),
                        error: None,
                    },
                    window,
                    cx,
                );
                assert!(book.agents.draft.is_none());
                assert_eq!(book.current_preview_version(draft_id), None);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn reply_b_completing_during_retry_save_a_never_cancels_b_and_persists_both(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::agent_ui::LiveTurn;
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log_file = root.join("calls.jsonl");
        let state_file = root.join("saved_ids.json");
        std::fs::write(&state_file, "[]").unwrap();

        let thread_a = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        let make_row = |tid: &str, uid: &str, title: &str, status: &str, response: &str| {
            serde_json::json!({
                "id": tid,
                "title": title,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": uid,
                    "actor": "agent",
                    "prompt": title,
                    "response": response,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            })
        };
        let a_running = make_row(&thread_a, &turn_a, "Explore A", "Running", "");
        let a_saved = make_row(
            &thread_a,
            &turn_a,
            "Explore A",
            "Complete",
            "Reply A saved.",
        );
        let b_running = make_row(&thread_b, &turn_b, "Explore B", "Running", "");
        let b_saved = make_row(
            &thread_b,
            &turn_b,
            "Explore B",
            "Complete",
            "Reply B saved.",
        );

        let helper = root.join("fake-concurrent-retry-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
with Path({log:?}).open("a") as f:
    f.write(json.dumps({{"op": op, "req": agent_req}}) + "\n")

state_path = Path({state:?})
saved_ids = set(json.loads(state_path.read_text()))

if op == "RecoverReply":
    reply = agent_req["RecoverReply"]["reply"]
    tid = reply["thread_id"]
    saved_ids.add(tid)
    state_path.write_text(json.dumps(sorted(saved_ids)))
    row = {a_saved} if tid == {thread_a:?} else {b_saved}
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "ListReadOnly":
    row_a = {a_saved} if {thread_a:?} in saved_ids else {a_running}
    row_b = {b_saved} if {thread_b:?} in saved_ids else {b_running}
    sys.stdout.write(json.dumps({{"ok": {{"value": [row_a, row_b]}}}}) + "\n")
elif op == "List":
    sys.stdout.write(json.dumps({{"error": {{"message": "cancelling List must NEVER run during Retry Save"}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                log = log_file.display().to_string(),
                state = state_file.display().to_string(),
                thread_a = thread_a,
                thread_b = thread_b,
                a_running = a_running,
                a_saved = a_saved,
                b_running = b_running,
                b_saved = b_saved,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target_a = ThreadId(thread_a.clone());
        let target_b = ThreadId(thread_b.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![
                    serde_json::from_value(a_running.clone()).unwrap(),
                    serde_json::from_value(b_running.clone()).unwrap(),
                ],
            );
            let mut live_a = LiveTurn::fixture(&turn_a, "Explore A");
            live_a.status = TurnStatus::Complete;
            live_a.text = "Reply A saved.".into();
            live_a.unsaved = true;
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.live.insert(target_a.clone(), live_a);
            p.set_test_store(store);
            p
        });
        let _window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // Start close (snapshots ONLY reply A and queues RecoverReply(A) + ListReadOnly).
        cx.update(crate::close_all_windows);
        // Before Retry Save A finishes on the background executor, reply B completes with
        // storage failure and lands in Project::live!
        project.update(cx, |p, _| {
            let mut live_b = LiveTurn::fixture(&turn_b, "Explore B");
            live_b.status = TurnStatus::Complete;
            live_b.text = "Reply B saved.".into();
            live_b.unsaved = true;
            p.live.insert(target_b.clone(), live_b);
        });

        cx.run_until_parked();

        let calls: Vec<serde_json::Value> = std::fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            !calls.iter().any(|c| c["op"] == "List"),
            "cancelling List must NEVER run while Retry Save is in progress, got {calls:?}"
        );
        let recovered_threads: Vec<String> = calls
            .iter()
            .filter(|c| c["op"] == "RecoverReply")
            .map(|c| {
                c["req"]["RecoverReply"]["reply"]["thread_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            recovered_threads,
            vec![thread_a.clone(), thread_b.clone()],
            "Retry Save must persist reply A and then re-check & persist newly arrived reply B"
        );
        assert!(
            cx.update(|cx| cx.windows()).is_empty(),
            "window should close cleanly once both A and B are durably persisted"
        );
        assert!(!project.read_with(cx, |p, _| p.has_unsaved_hosted_replies()));
        assert!(project.read_with(cx, |p, _| p.error.is_none()));
    }

    #[gpui_kit::test]
    fn atomic_finished_unsaved_allows_retry_save_and_normal_close(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let mode_file = root.join("mode.txt");
        std::fs::write(&mode_file, "fail").unwrap();

        let running_json = serde_json::json!({
            "id": thread_id,
            "title": "Atomic Close",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Explore",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Running"
            }]
        });
        let saved_json = serde_json::json!({
            "id": thread_id,
            "title": "Atomic Close",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 2,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Explore",
                "response": "Completed via atomic unsaved event.",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Complete"
            }]
        });

        let helper = root.join("fake-atomic-close-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
mode = Path({mode:?}).read_text().strip()
if op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 0, "data": {{"Text": "Completed via atomic unsaved event."}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 1, "data": {{"FinishedUnsaved": {{"status": "Complete", "warning": "SaveReply"}}}}}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
elif op == "Read":
    row = {running} if mode == "fail" else {saved}
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "RecoverReply":
    if mode == "fail":
        sys.stdout.write(json.dumps({{"error": {{"message": "disk full"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": {saved}}}}}) + "\n")
elif op == "ListReadOnly":
    sys.stdout.write(json.dumps({{"ok": {{"value": [{saved}]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                mode = mode_file.display().to_string(),
                running = running_json,
                saved = saved_json,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = std::sync::Arc::new(crate::agent_runtime::AgentRuntime::new(
            store.clone(),
            helper,
        ));
        let running_thread: crate::agent_runtime::AgentThread =
            serde_json::from_value(running_json).unwrap();
        let turn_uuid = uuid::Uuid::parse_str(&turn_id).unwrap();
        let target = ThreadId(thread_id.clone());

        let running = runtime.rejoin(turn_uuid).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while running.events.len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for hosted observer to deliver atomic FinishedUnsaved"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![running_thread]);
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            p.watch_rejoined_test_turn(
                &target,
                turn_uuid,
                "Explore".into(),
                TurnContext::default(),
                running,
                cx,
            );
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();
        assert!(project.read_with(cx, |p, _| {
            p.live
                .get(&target)
                .is_some_and(|l| l.status == TurnStatus::Complete && l.unsaved)
                && !p.busy(&target)
        }));

        // First close while disk full shows the Retry Save prompt (NOT stuck in Running!).
        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        assert!(cx.has_pending_prompt());

        // Restore disk and click Retry Save -> persists Complete reply and closes cleanly!
        std::fs::write(&mode_file, "ok").unwrap();
        cx.simulate_prompt_answer("Retry Save");
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows()).is_empty());
        assert!(!project.read_with(cx, |p, _| p.has_unsaved_hosted_replies()));
    }

    #[gpui_kit::test]
    fn close_recovery_stale_response_does_not_restore_deleted_or_renamed_thread(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let count_file = root.join("list_count.txt");
        let thread_a = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        let make_row =
            |tid: &str, uid: &str, title: &str, custom: bool, status: &str, resp: &str| {
                serde_json::json!({
                    "id": tid,
                    "title": title,
                    "title_custom": custom,
                    "agent": { "executable": "codex", "arguments": [] },
                    "updated": 2,
                    "turns": [{
                        "id": uid,
                        "actor": "agent",
                        "prompt": "Explore",
                        "response": resp,
                        "activity": [],
                        "links": [],
                        "context": { "attachments": [] },
                        "status": status
                    }]
                })
            };
        let running_a = make_row(&thread_a, &turn_a, "Old Title A", false, "Running", "");
        let recovered_a = make_row(
            &thread_a,
            &turn_a,
            "Old Title A",
            false,
            "Complete",
            "Recovered A",
        );
        let renamed_a = make_row(
            &thread_a,
            &turn_a,
            "Renamed During Close",
            true,
            "Complete",
            "Recovered A",
        );
        let running_b = make_row(
            &thread_b,
            &turn_b,
            "Deleted During Close",
            false,
            "Running",
            "",
        );
        let recovered_b = make_row(
            &thread_b,
            &turn_b,
            "Deleted During Close",
            false,
            "Complete",
            "Recovered B",
        );

        let helper = root.join("fake-close-stale-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))

if op == "RecoverReply":
    tid = agent_req["RecoverReply"]["reply"]["thread_id"]
    row = json.loads({recovered_a:?}) if tid == {thread_a:?} else json.loads({recovered_b:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "ListReadOnly":
    counter = Path({count:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    if n == 0:
        sys.stdout.write(json.dumps({{"error": {{"message": "delayed list failed"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({renamed_a:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                count = count_file.display().to_string(),
                thread_a = thread_a,
                recovered_a = recovered_a.to_string(),
                recovered_b = recovered_b.to_string(),
                renamed_a = renamed_a.to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target_a = ThreadId(thread_a.clone());
        let target_b = ThreadId(thread_b.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![
                    serde_json::from_value(running_a).unwrap(),
                    serde_json::from_value(running_b).unwrap(),
                ],
            );
            for (target, uid, text) in [
                (&target_a, &turn_a, "Recovered A"),
                (&target_b, &turn_b, "Recovered B"),
            ] {
                let mut live = crate::agent_ui::LiveTurn::fixture(uid, "Explore");
                live.status = TurnStatus::Complete;
                live.text = text.into();
                live.unsaved = true;
                p.live.insert(target.clone(), live);
            }
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // Start close recovery (captures token at pre-mutation generation and queues
        // RecoverReply(A, B) + failing ListReadOnly).
        let _ = window.update(cx, |book, window, cx| {
            book.check_agent_before_leaving(window, cx, Box::new(|_, _, _| {}));
        });
        // Before the close-recovery callback finishes, Thread A is renamed and Thread B is deleted!
        project.update(cx, |p, cx| {
            p.apply_test_rename(&thread_a, "Renamed During Close", cx);
            p.apply_test_delete(&thread_b, cx);
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&thread_b).is_none(),
                "stale close recovery must NOT resurrect deleted Thread B"
            );
            assert_eq!(
                p.thread(&thread_a).unwrap().title,
                "Renamed During Close",
                "stale close recovery must NOT revert Thread A's renamed title"
            );
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
        });
        // Verify that rejecting the stale close recovery triggered a fresh ListReadOnly refresh!
        assert_eq!(std::fs::read_to_string(&count_file).unwrap().trim(), "2");
    }

    #[gpui_kit::test]
    fn deleted_thread_suppresses_delayed_created_selection_and_clears_pending_draft(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("deleted_selection.tb");
        let existing_id = uuid::Uuid::new_v4().to_string();
        let deleted_id = uuid::Uuid::new_v4().to_string();
        let existing: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": existing_id,
                "title": "Existing",
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "updated": 1,
                "turns": []
            }))
            .unwrap();
        let project = cx.new(|_| Project::with_threads(root.clone(), vec![existing]));
        let window = cx.open_window(size(px(900.), px(600.)), |window, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            let mut snapshot = crate::notebook::tests::state(1, "print(1)");
            snapshot.path = Some(path.clone());
            book.receive(snapshot, window, cx);
            book.agents.binding_attempted = true;
            book.agents.bound_path = Some(path);
            book.set_agent_project(Some(project.clone()), window, cx);
            book.select_agent(ThreadId(existing_id.clone()), window, cx);
            book
        });

        let window_id = window.window_id();
        window
            .update(cx, |book, window, cx| {
                // Delayed Created event for a thread that is no longer in Project::threads MUST NOT
                // replace the window's selection with the deleted thread!
                book.on_project_event(
                    &project,
                    &ProjectEvent::Created {
                        id: deleted_id.clone(),
                        window: window_id,
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    book.agents.selected,
                    Some(ThreadId(existing_id.clone())),
                    "Created event for a missing/deleted thread must not select it"
                );

                // Deleted event for a pending draft clears pending_draft cleanly.
                book.agents.pending_draft = Some(deleted_id.clone());
                book.on_project_event(
                    &project,
                    &ProjectEvent::Deleted {
                        target: ThreadId(deleted_id.clone()),
                        origin: None,
                    },
                    window,
                    cx,
                );
                assert!(book.agents.pending_draft.is_none());

                // Remote deletion observed via an accepted SSH list (recorded in
                // Project::deleted_thread_ids and emitting Catalog) also clears pending_draft!
                let remote_deleted_id = uuid::Uuid::new_v4().to_string();
                let remote_row: crate::agent_runtime::AgentThread =
                    serde_json::from_value(serde_json::json!({
                        "id": remote_deleted_id,
                        "title": "Remote inline",
                        "agent": { "executable": "/usr/bin/false", "arguments": [] },
                        "updated": 2,
                        "turns": []
                    }))
                    .unwrap();
                book.agents.pending_draft = Some(remote_deleted_id.clone());
                project.update(cx, |p, cx| {
                    let existing_row = p.thread(&existing_id).unwrap().clone();
                    let tok1 = p.begin_list_refresh();
                    assert!(p.reconcile_saved_threads_with_token(
                        vec![existing_row.clone(), remote_row],
                        &tok1,
                        cx,
                    ));
                    let tok2 = p.begin_list_refresh();
                    assert!(p.reconcile_saved_threads_with_token(vec![existing_row], &tok2, cx));
                });
                book.on_project_event(&project, &ProjectEvent::Catalog, window, cx);
                assert!(book.agents.pending_draft.is_none());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn close_guard_preserves_unsaved_reply_after_remote_delete_on_combined_refresh(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);

        let make_row = |tid: &str, uid: &str, status: &str, resp: &str| {
            serde_json::json!({
                "id": tid,
                "title": tid,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": uid,
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": resp,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            })
        };

        // Combined close-time save where host saves Thread A (and unaffected Thread B),
        // then another client deletes Thread A BEFORE `list_readonly()` returns `[B]`.
        // Close guard MUST stay open and offer Copy Reply for Thread A's reply while confirming B!
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_a = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        let running_a = make_row(&thread_a, &turn_a, "Running", "");
        let saved_a = make_row(&thread_a, &turn_a, "Complete", "Copy me A");
        let running_b = make_row(&thread_b, &turn_b, "Running", "");
        let saved_b = make_row(&thread_b, &turn_b, "Complete", "Saved B");

        let helper = root.join("fake-close-combined-remote-delete-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "RecoverReply":
    tid = agent_req["RecoverReply"]["reply"]["thread_id"]
    row = json.loads({saved_a:?}) if tid == {thread_a:?} else json.loads({saved_b:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "ListReadOnly":
    # Remote client deleted Thread A after RecoverReply saved it, leaving only Thread B.
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({saved_b:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                thread_a = thread_a,
                saved_a = saved_a.to_string(),
                saved_b = saved_b.to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target_a = ThreadId(thread_a.clone());
        let target_b = ThreadId(thread_b.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![
                    serde_json::from_value(running_a).unwrap(),
                    serde_json::from_value(running_b).unwrap(),
                ],
            );
            for (target, uid, text) in [
                (&target_a, &turn_a, "Copy me A"),
                (&target_b, &turn_b, "Saved B"),
            ] {
                let mut live = crate::agent_ui::LiveTurn::fixture(uid, "Explore");
                live.status = TurnStatus::Complete;
                live.text = text.into();
                live.unsaved = true;
                p.live.insert(target.clone(), live);
            }
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows()),
            vec![*window],
            "close guard must keep window open when Thread A was remotely deleted before list returned"
        );
        assert!(
            cx.has_pending_prompt(),
            "close guard must prompt with Copy Reply instead of discarding Thread A's reply"
        );
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&thread_a).is_none());
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["Copy me A"]);
            assert_eq!(p.thread(&thread_b).unwrap().turns[0].response, "Saved B");
        });

        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Copy me A".into())
        );
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Keep Open");
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn close_guard_preserves_unsaved_reply_after_remote_delete_on_delayed_recovery(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        cx.executor().allow_parking();

        let make_row = |tid: &str, uid: &str, status: &str, resp: &str| {
            serde_json::json!({
                "id": tid,
                "title": tid,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": uid,
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": resp,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            })
        };

        // Delayed recovery-only close-time response where `list_readonly()` fails and
        // an accepted remote-deletion list deletes Thread A BEFORE the close-guard response lands.
        // Close guard MUST stay open and preserve Copy Reply for Thread A while confirming B!
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let gate = root.join("release_close_delayed_recovery");
        let thread_a = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        let running_a = make_row(&thread_a, &turn_a, "Running", "");
        let saved_a = make_row(&thread_a, &turn_a, "Complete", "Copy delayed A");
        let running_b_val = make_row(&thread_b, &turn_b, "Running", "");
        let saved_b = make_row(&thread_b, &turn_b, "Complete", "Saved delayed B");
        let running_b: crate::agent_runtime::AgentThread =
            serde_json::from_value(running_b_val).unwrap();

        let helper = root.join("fake-close-delayed-recovery-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "RecoverReply":
    tid = agent_req["RecoverReply"]["reply"]["thread_id"]
    row = json.loads({saved_a:?}) if tid == {thread_a:?} else json.loads({saved_b:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "ListReadOnly":
    deadline = time.time() + 10
    while not Path({gate:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
    marker = Path({marker:?})
    if not marker.exists():
        marker.write_text("failed-once")
        sys.stdout.write(json.dumps({{"error": {{"message": "delayed close list failed"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({saved_b:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                gate = gate.display().to_string(),
                marker = root.join("close_list_failed_once").display().to_string(),
                thread_a = thread_a,
                saved_a = saved_a.to_string(),
                saved_b = saved_b.to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target_a = ThreadId(thread_a.clone());
        let target_b = ThreadId(thread_b.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![
                    serde_json::from_value(running_a).unwrap(),
                    running_b.clone(),
                ],
            );
            for (target, uid, text) in [
                (&target_a, &turn_a, "Copy delayed A"),
                (&target_b, &turn_b, "Saved delayed B"),
            ] {
                let mut live = crate::agent_ui::LiveTurn::fixture(uid, "Explore");
                live.status = TurnStatus::Complete;
                live.text = text.into();
                live.unsaved = true;
                p.live.insert(target.clone(), live);
            }
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // Start close attempt -> persists A and B, then blocks on failing ListReadOnly.
        cx.update(crate::close_all_windows);
        // Remote deletion of Thread A arrives via an accepted complete list before close returns!
        project.update(cx, |p, cx| {
            let del_tok = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![running_b.clone()], &del_tok, cx,));
            assert!(p.thread(&thread_a).is_none());
            assert!(p.is_thread_deleted(&thread_a));
        });

        // Release the delayed close-guard recovery-only response!
        std::fs::write(&gate, "go").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cx.has_pending_prompt() {
            cx.run_until_parked();
            assert!(
                std::time::Instant::now() < deadline,
                "close guard must show Copy Reply prompt instead of closing"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&thread_a).is_none());
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["Copy delayed A"]);
        });

        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Copy delayed A".into())
        );
        cx.simulate_prompt_answer("Keep Open");
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn close_guard_discard_and_close_unblocks_quit_after_remote_delete_without_resurrecting(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let make_row = |tid: &str, uid: &str, status: &str, resp: &str| {
            serde_json::json!({
                "id": tid,
                "title": tid,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": uid,
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": resp,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            })
        };

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_a = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        let running_a = make_row(&thread_a, &turn_a, "Running", "");
        let saved_a = make_row(&thread_a, &turn_a, "Complete", "Copy me before discard A");
        let running_b = make_row(&thread_b, &turn_b, "Running", "");
        let saved_b = make_row(&thread_b, &turn_b, "Complete", "Saved B");

        let helper = root.join("fake-close-discard-remote-delete-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "RecoverReply":
    tid = agent_req["RecoverReply"]["reply"]["thread_id"]
    row = json.loads({saved_a:?}) if tid == {thread_a:?} else json.loads({saved_b:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "ListReadOnly":
    # Remote client deleted Thread A, leaving only Thread B.
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({saved_b:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                thread_a = thread_a,
                saved_a = saved_a.to_string(),
                saved_b = saved_b.to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target_a = ThreadId(thread_a.clone());
        let target_b = ThreadId(thread_b.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![
                    serde_json::from_value(running_a).unwrap(),
                    serde_json::from_value(running_b).unwrap(),
                ],
            );
            for (target, uid, text) in [
                (&target_a, &turn_a, "Copy me before discard A"),
                (&target_b, &turn_b, "Saved B"),
            ] {
                let mut live = crate::agent_ui::LiveTurn::fixture(uid, "Explore");
                live.status = TurnStatus::Complete;
                live.text = text.into();
                live.unsaved = true;
                p.live.insert(target.clone(), live);
            }
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // Attempt close -> Thread A is remotely deleted, so close guard opens prompt with Copy Reply.
        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        assert!(cx.has_pending_prompt());
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&thread_a).is_none());
            assert!(p.is_thread_deleted(&thread_a));
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["Copy me before discard A"]);
            assert_eq!(p.thread(&thread_b).unwrap().turns[0].response, "Saved B");
        });

        // Copy Reply writes retained text to clipboard and re-opens prompt with Discard & Close.
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Copy me before discard A".into())
        );
        assert!(cx.has_pending_prompt());

        // Choosing Discard & Close clears the confirmed unsaved reply, preserves remote deletion
        // (never resurrects Thread A), and closes the window cleanly!
        cx.simulate_prompt_answer("Discard & Close");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(
            cx.update(|cx| cx.windows()).is_empty(),
            "Discard & Close must allow the last project window to close cleanly"
        );
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&thread_a).is_none() && p.is_thread_deleted(&thread_a),
                "Discard & Close must preserve remote deletion and never recreate Thread A"
            );
            assert!(
                !p.has_unsaved_hosted_replies(),
                "confirmed unsaved reply must be cleared after Discard & Close"
            );
            assert!(p.error.is_none());
            assert_eq!(p.thread(&thread_b).unwrap().turns[0].response, "Saved B");
        });
    }

    #[gpui_kit::test]
    fn close_guard_discard_and_close_reprompts_if_new_unsaved_reply_arrives_while_open(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let make_row = |tid: &str, uid: &str, status: &str, resp: &str| {
            serde_json::json!({
                "id": tid,
                "title": tid,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": uid,
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": resp,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            })
        };

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_a = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        let running_a = make_row(&thread_a, &turn_a, "Running", "");
        let running_b = make_row(&thread_b, &turn_b, "Running", "");

        // Host rejects RecoverReply (both threads remotely deleted / host unavailable), so
        // unsaved replies must be resolved explicitly via the prompt.
        let helper = root.join("fake-close-discard-new-reply-helper");
        std::fs::write(
            &helper,
            r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "RecoverReply":
    sys.stdout.write(json.dumps({"error": {"message": "thread was deleted remotely"}}) + "\n")
elif op == "ListReadOnly":
    sys.stdout.write(json.dumps({"ok": {"value": []}}) + "\n")
else:
    sys.stdout.write(json.dumps({"error": {"message": "thread was deleted remotely"}}) + "\n")
sys.stdout.flush()
"#,
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target_a = ThreadId(thread_a.clone());
        let target_b = ThreadId(thread_b.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![
                    serde_json::from_value(running_a).unwrap(),
                    serde_json::from_value(running_b).unwrap(),
                ],
            );
            let mut live_a = crate::agent_ui::LiveTurn::fixture(&turn_a, "Explore");
            live_a.status = TurnStatus::Complete;
            live_a.text = "First unsaved reply A".into();
            live_a.unsaved = true;
            p.live.insert(target_a.clone(), live_a);
            p.set_test_store(store);
            p
        });
        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // First close attempt prompts for Reply A.
        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        assert!(cx.has_pending_prompt());

        // User copies Reply A -> clipboard has Reply A, prompt re-opens with confirmed = [A].
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("First unsaved reply A".into())
        );
        assert!(cx.has_pending_prompt());

        // WHILE the prompt for Reply A is open, a SECOND unsaved hosted reply B arrives!
        project.update(cx, |p, _| {
            let mut live_b = crate::agent_ui::LiveTurn::fixture(&turn_b, "Follow up");
            live_b.status = TurnStatus::Complete;
            live_b.text = "Second newly arrived reply B".into();
            live_b.unsaved = true;
            p.live.insert(target_b.clone(), live_b);
        });

        // Clicking Discard & Close MUST clear ONLY Reply A and re-prompt for Reply B without
        // closing the window!
        cx.simulate_prompt_answer("Discard & Close");
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows()),
            vec![*window],
            "window MUST stay open when a newly arrived unsaved reply was not in the confirmed snapshot"
        );
        assert!(
            cx.has_pending_prompt(),
            "close guard MUST re-prompt for the newly arrived unsaved reply B"
        );
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["Second newly arrived reply B"],
                "only the confirmed Reply A should have been discarded"
            );
        });

        // If Reply B's text ALSO changes while the second prompt is open, Discard & Close
        // must NOT silently drop the updated text either!
        project.update(cx, |p, _| {
            let live_b = p.live.get_mut(&target_b).unwrap();
            live_b.text = "Second newly arrived reply B (updated)".into();
        });
        cx.simulate_prompt_answer("Discard & Close");
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        assert!(cx.has_pending_prompt());
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["Second newly arrived reply B (updated)"]
            );
        });

        // Copying and then confirming Discard & Close on the updated Reply B finally closes cleanly!
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Second newly arrived reply B (updated)".into())
        );
        cx.simulate_prompt_answer("Discard & Close");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(cx.update(|cx| cx.windows()).is_empty());
        assert!(!project.read_with(cx, |p, _| p.has_unsaved_hosted_replies()));
    }

    #[gpui_kit::test]
    fn close_guard_multiple_unsaved_hosted_replies_shows_plural_copy_and_discard_all(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let make_row = |tid: &str, uid: &str, status: &str, resp: &str| {
            serde_json::json!({
                "id": tid,
                "title": tid,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": uid,
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": resp,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            })
        };

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_a = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        let thread_c = uuid::Uuid::new_v4().to_string();
        let turn_c = uuid::Uuid::new_v4().to_string();

        let running_a: crate::agent_runtime::AgentThread =
            serde_json::from_value(make_row(&thread_a, &turn_a, "Running", "")).unwrap();
        let running_b_json = make_row(&thread_b, &turn_b, "Running", "");
        let running_b: crate::agent_runtime::AgentThread =
            serde_json::from_value(running_b_json.clone()).unwrap();
        let running_c: crate::agent_runtime::AgentThread =
            serde_json::from_value(make_row(&thread_c, &turn_c, "Running", "")).unwrap();

        // Thread A was remotely deleted; Thread B and C cannot be persisted by the host yet.
        let helper = root.join("fake-close-plural-unsaved-helper");
        std::fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "RecoverReply":
    sys.stdout.write(json.dumps({{"error": {{"message": "could not save reply"}}}}) + "\n")
elif op == "ReadLatest":
    tid = agent_req["ReadLatest"]["id"]
    if tid == {thread_b:?}:
        sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({running_b:?})}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"error": {{"message": "thread deleted remotely"}}}}) + "\n")
elif op == "ListReadOnly":
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({running_b:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"error": {{"message": "unexpected op"}}}}) + "\n")
sys.stdout.flush()
"#,
                thread_b = thread_b,
                running_b = running_b_json.to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target_a = ThreadId(thread_a.clone());
        let target_b = ThreadId(thread_b.clone());
        let target_c = ThreadId(thread_c.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![running_a, running_b.clone()]);
            for (target, uid, text) in [
                (&target_a, &turn_a, "Unsaved reply A (remotely deleted)"),
                (&target_b, &turn_b, "Unsaved reply B (host failed)"),
            ] {
                let mut live = crate::agent_ui::LiveTurn::fixture(uid, "Explore");
                live.status = TurnStatus::Complete;
                live.text = text.into();
                live.unsaved = true;
                p.live.insert(target.clone(), live);
            }
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.set_test_store(store);
            p
        });
        // Mark Thread A as remotely deleted while preserving its unsaved reply alongside Thread B.
        project.update(cx, |p, cx| {
            let tok = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![running_b.clone()], &tok, cx));
            assert!(p.thread(&thread_a).is_none());
            assert!(p.is_thread_deleted(&thread_a));
            assert_eq!(p.unsaved_hosted_replies().len(), 2);
        });

        let window = reply_window(project.clone(), cx);
        cx.run_until_parked();

        // Attempting to close with 2 unsaved replies MUST show plural count, Copy All Replies,
        // and Discard All & Close.
        cx.update(crate::close_all_windows);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        let (title, detail) = cx.pending_prompt().expect("plural close prompt");
        assert_eq!(title, "Could not save 2 agent replies");
        assert!(
            detail.contains("2 hosted agent replies"),
            "detail: {detail}"
        );
        assert!(
            detail.contains("all 2 unsaved replies in this project"),
            "detail: {detail}"
        );
        assert!(detail.contains("Discard All & Close"), "detail: {detail}");

        // Copy All Replies copies BOTH replies and transitions to the plural post-copy prompt.
        cx.simulate_prompt_answer("Copy All Replies");
        cx.run_until_parked();
        let copied_text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied replies on clipboard");
        let mut copied_parts: Vec<&str> = copied_text.split("\n\n").collect();
        copied_parts.sort();
        assert_eq!(
            copied_parts,
            vec![
                "Unsaved reply A (remotely deleted)",
                "Unsaved reply B (host failed)",
            ]
        );
        let (copied_title, copied_detail) = cx.pending_prompt().expect("post-copy plural prompt");
        assert_eq!(copied_title, "Could not save 2 agent replies");
        assert!(
            copied_detail.starts_with("Copied all 2 replies to the clipboard."),
            "detail: {copied_detail}"
        );
        assert!(
            copied_detail.contains("Discard All & Close"),
            "detail: {copied_detail}"
        );

        // If a 3rd unsaved reply C arrives while the plural prompt is open, Discard All & Close
        // clears ONLY the 2 confirmed replies (A and B), preserves Thread A's remote deletion,
        // keeps the window open, and re-prompts with singular copy for Reply C.
        project.update(cx, |p, _| {
            p.threads.push(running_c);
            let mut live_c = crate::agent_ui::LiveTurn::fixture(&turn_c, "Follow up");
            live_c.status = TurnStatus::Complete;
            live_c.text = "Unsaved reply C (arrived late)".into();
            live_c.unsaved = true;
            p.live.insert(target_c.clone(), live_c);
        });

        cx.simulate_prompt_answer("Discard All & Close");
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows()), vec![*window]);
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&thread_a).is_none() && p.is_thread_deleted(&thread_a));
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["Unsaved reply C (arrived late)"]
            );
        });

        let (singular_title, singular_detail) = cx
            .pending_prompt()
            .expect("singular prompt for late reply C");
        assert_eq!(singular_title, "Could not save the agent reply");
        assert!(
            singular_detail.contains("Discard & Close"),
            "detail: {singular_detail}"
        );
        cx.simulate_prompt_answer("Copy Reply");
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Unsaved reply C (arrived late)".into())
        );
        cx.simulate_prompt_answer("Discard & Close");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(cx.update(|cx| cx.windows()).is_empty());
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.thread(&thread_a).is_none() && p.is_thread_deleted(&thread_a));
            assert!(p.error.is_none());
        });
    }
}
