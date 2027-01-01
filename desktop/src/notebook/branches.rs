//! Branch tabs and the checkpoint, comparison and storage controls.
use super::*;
mod compare;
mod variables;
use crate::{appearance::Colors, variables_panel::format_size_bytes};
use compare::Review;
use gpui_kit::{
    AnyElement, Div, InteractiveElement as _, IntoElement as _, MouseButton, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::FluentBuilder as _,
};
use turbobook::branches::{
    BranchInfo, BranchRequest as Action, BranchState, CheckpointInfo, Comparison,
};
use turbobook::guided::{BranchProposal, Decision};

enum BranchOperation {
    Direct(Action),
    Approval {
        id: String,
        proposal: BranchProposal,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BranchCommand {
    Library,
    Save,
    Mark,
    Fork,
    Compare,
}

impl BranchCommand {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Library => "Branches and Checkpoints…",
            Self::Save => "Save Checkpoint Now…",
            Self::Mark => "Save Checkpoint After Run…",
            Self::Fork => "Fork from Here…",
            Self::Compare => "Compare Branches…",
        }
    }
}

#[derive(Default)]
pub(super) struct Branches {
    pub(super) attached: Option<BranchInfo>,
    catalog: BranchState,
    forkable: HashSet<String>,
    downloaded_inputs: HashSet<String>,
    pruneable_checkpoints: HashSet<String>,
    dialog: Option<Dialog>,
    pub(super) busy: bool,
    refresh: u64,
    compare_generation: u64,
    fetching: bool,
    refresh_pending: bool,
}

impl Branches {
    pub(super) fn next_compare_generation(&mut self) -> u64 {
        self.compare_generation = self.compare_generation.wrapping_add(1);
        self.compare_generation
    }
    pub(super) fn disconnected(&mut self) {
        self.busy = false;
        self.fetching = false;
        self.refresh_pending = false;
        self.pruneable_checkpoints.clear();
    }

    fn replace_catalog(&mut self, state: BranchState) {
        self.forkable.clear();
        self.downloaded_inputs.clear();
        self.pruneable_checkpoints
            .retain(|id| state.checkpoints.iter().any(|point| &point.id == id));
        let mut latest = HashMap::new();
        let mut downloaded = HashSet::new();
        for point in &state.checkpoints {
            if point.branch == state.current && point.available {
                self.forkable.insert(point.cell.clone());
            }
            latest.insert(&point.branch, point.downloaded);
            if point.downloaded {
                downloaded.insert(&point.id);
            }
        }
        // A child starts from its inherited checkpoint until it saves one of its own.
        for branch in &state.branches {
            if branch.parent.as_ref() == Some(&state.current)
                && latest.get(&branch.id).copied().unwrap_or_else(|| {
                    branch
                        .checkpoint
                        .as_ref()
                        .is_some_and(|id| downloaded.contains(id))
                })
            {
                self.downloaded_inputs.insert(branch.id.clone());
            }
        }
        self.catalog = state;
    }
}

struct Dialog {
    focus: FocusHandle,
    page: Page,
    error: Option<String>,
    success: Option<String>,
    variables: Option<Result<variables::Catalog, String>>,
}

enum Page {
    Library,
    Checkpoints(String),
    Form(Form, Entity<InputState>),
    Compare(Box<Review>),
}

enum Form {
    Save,
    Mark(String),
    Fork(String),
    Budget,
}

impl Form {
    fn fields(&self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Mark(_) => (
                "Save these names after each successful run of this cell.",
                "sales, score",
                "Mark cell",
            ),
            Self::Save => (
                "Save these names from the idle runtime after its latest successful run.",
                "sales, score",
                "Save now",
            ),
            Self::Fork(_) => (
                "Name the new branch. Inherited cells are read only.",
                "Branch name",
                "Fork",
            ),
            Self::Budget => (
                "Set the storage limit for this project in MiB.",
                "MiB",
                "Set limit",
            ),
        }
    }

    fn action(&self, input: &str) -> Result<Action> {
        let input = input.trim();
        match self {
            Self::Budget => {
                let Some(bytes) = input
                    .parse::<u64>()
                    .ok()
                    .and_then(|n| n.checked_mul(1 << 20))
                    .filter(|n| *n > 0)
                else {
                    bail!("Enter a positive whole number of MiB.");
                };
                Ok(Action::SetBudget { bytes })
            }
            Self::Fork(checkpoint) => {
                if input.is_empty() {
                    bail!("Enter a branch name.");
                }
                Ok(Action::CreateBranch {
                    checkpoint: checkpoint.clone(),
                    name: input.into(),
                })
            }
            Self::Mark(_) | Self::Save => {
                let names: Vec<_> = variables::names(input).map(str::to_owned).collect();
                if names.is_empty() {
                    bail!("Enter at least one variable name.");
                }
                if let Self::Mark(cell) = self {
                    Ok(Action::MarkCheckpoint {
                        cell: cell.clone(),
                        names,
                    })
                } else {
                    Ok(Action::CreateCheckpoint { names })
                }
            }
        }
    }
}

impl Notebook {
    pub(crate) fn branch_id(&self) -> Option<&str> {
        self.branches.attached.as_ref().map(|b| b.id.as_str())
    }

    pub(super) fn branch_title(&self) -> Option<&str> {
        self.branches.attached.as_ref().map(|b| b.name.as_str())
    }

    pub(super) fn branch_session(&self) -> Option<&str> {
        self.branches.attached.as_ref()?.session.as_deref()
    }

    pub(crate) fn inherited_count(&self) -> usize {
        self.branches.attached.as_ref().map_or(0, |b| b.inherited)
    }

    pub(crate) fn inherited_cell(&self, id: &str) -> bool {
        self.positions
            .get(id)
            .is_some_and(|&index| index < self.inherited_count())
    }

    pub(super) fn enter_first_editable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let start = self.inherited_count();
        let Some(id) = self.rows.get(start).cloned() else {
            return self.branch_error(
                "The host sent an incomplete branch. Reopen the notebook.".into(),
                cx,
            );
        };
        self.enter_now(&id, id.is_empty(), start > 0, window, cx);
    }

    pub(crate) fn attach_branch(
        &mut self,
        branch: BranchInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(current) = &self.branches.attached {
            if current.id != branch.id || current.path != branch.path {
                return self.branch_error("The open tab belongs to another notebook.".into(), cx);
            }
            if self.connected() || self.connecting {
                if self.branch_session() == branch.session.as_deref() {
                    return;
                }
                // A parent can open a replacement before the old subscription receives EOF.
                self.stream_task.take();
                self.disconnect_session();
            }
        }
        if let Some(remote) = &mut self.remote {
            remote.session.clone_from(&branch.session);
        }
        self.branches.attached = Some(branch);
        self.reset_branch_agent(cx);
        self.connect(None, window, cx);
    }

    pub(super) fn branch_dialog_open(&self) -> bool {
        self.branches.dialog.is_some()
    }

    pub(super) fn should_refresh_branches(&self) -> bool {
        self.branch_dialog_open()
            || !self.branches.catalog.marks.is_empty()
            || self.branch_id().is_some()
    }

    pub(crate) fn checkpoint_badge(&self, id: &str) -> Option<&'static str> {
        if self.branches.forkable.contains(id) {
            Some("Fork…")
        } else if self.branches.catalog.marks.contains_key(id) {
            Some("Marked")
        } else {
            None
        }
    }

    pub(crate) fn refresh_branches(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.connected() {
            return;
        }
        // Merge bursts of notifications, but never lose a change while the server
        // is returning an older catalog or processing a foreground command.
        if self.branches.busy || self.branches.fetching {
            self.branches.refresh_pending = true;
            return;
        }
        self.send_branch(Action::ListBranches, window, cx);
    }

    fn send_branch(&mut self, action: Action, window: &Window, cx: &mut Context<Self>) {
        self.dispatch_branch(BranchOperation::Direct(action), window, cx);
    }

    pub(super) fn approve_branch_request(
        &mut self,
        id: String,
        proposal: BranchProposal,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_branch(BranchOperation::Approval { id, proposal }, window, cx);
    }

    pub(super) fn branch_label(&self, id: &str) -> String {
        self.branches
            .catalog
            .branches
            .iter()
            .find(|info| info.id == id)
            .map_or_else(|| id.to_owned(), |info| format!("{}\n{id}", info.name))
    }

    fn dispatch_branch(
        &mut self,
        operation: BranchOperation,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        use BranchOperation::{Approval, Direct};
        if self.branches.busy {
            return;
        }
        if !self.connected() {
            self.branch_error("Reconnect to the notebook first.".into(), cx);
            return;
        }
        let background = matches!(operation, Direct(Action::ListBranches));
        let approved = matches!(operation, Approval { .. });
        self.branches.busy = !background;
        self.branches.fetching = background;
        self.branches.refresh += 1;
        let serial = self.branches.refresh;
        let compare = match &operation {
            Direct(Action::CompareBranches { branch } | Action::PreviewKeep { branch, .. })
            | Approval {
                proposal:
                    BranchProposal::CompareBranches { branch }
                    | BranchProposal::KeepCells { branch, .. },
                ..
            } => Some(branch.clone()),
            _ => None,
        };
        let closed = match &operation {
            Direct(Action::CloseBranch { branch } | Action::DeleteBranch { branch, .. })
            | Approval {
                proposal:
                    BranchProposal::CloseBranch { branch } | BranchProposal::DeleteBranch { branch },
                ..
            } => Some(branch.clone()),
            _ => None,
        };
        let delete_checkpoint = match &operation {
            Direct(Action::DeleteCheckpoint { checkpoint }) => Some(checkpoint.clone()),
            _ => None,
        };
        let command = match operation {
            Direct(action) => Request::Branch { action },
            Approval { id, .. } => Request::ResolveReview {
                id,
                decision: Decision::Allow,
            },
        };
        if !background {
            if let Some(dialog) = self.branches.dialog.as_mut() {
                dialog.error = None;
            }
            cx.notify();
        }
        self.request_remote(
            move |client| request(&client, command),
            move |this, reply, window, cx| {
                if serial != this.branches.refresh {
                    return;
                }
                this.branches.busy = false;
                this.branches.fetching = false;
                if std::mem::take(&mut this.branches.refresh_pending) {
                    this.refresh_branches(window, cx);
                }
                if approved {
                    this.refresh_reviews(window, cx);
                }
                let mut state = match reply {
                    Ok(Reply::Branch(state)) => *state,
                    Ok(Reply::Review(_)) if approved => return,
                    Ok(_) => {
                        return this
                            .branch_error("The host did not return branch details.".into(), cx);
                    }
                    Err(error) => {
                        if let Some(checkpoint) = delete_checkpoint {
                            this.branches.pruneable_checkpoints.insert(checkpoint);
                        }
                        if !background || this.branch_dialog_open() {
                            this.branch_error(format!("{error:#}"), cx);
                        }
                        return;
                    }
                };
                if let Some(branch) = closed
                    && let Some(workspace) = this
                        .workspace
                        .as_ref()
                        .and_then(gpui_kit::WeakEntity::upgrade)
                {
                    let host = this.remote_connection().cloned();
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |workspace, cx| {
                            workspace.remove_closed_branch(&branch, host.as_ref(), window, cx)
                        });
                    });
                }
                if let Some(opened) = state.opened.take() {
                    this.dismiss_branches(window, cx);
                    this.open_branch(opened, window, cx);
                } else if (approved || this.branch_dialog_open())
                    && let (Some(branch), Some(data)) = (compare, state.comparison.take())
                {
                    if let Some(info) = state.branches.iter().find(|b| b.id == branch) {
                        let generation = this.branches.next_compare_generation();
                        let review = Review::new(generation, info, &state.current, data);
                        this.branch_page(Page::Compare(Box::new(review)), window, cx);
                    } else {
                        this.branch_error("This branch is unavailable.".into(), cx);
                    }
                } else if !background && this.branch_dialog_open() {
                    this.branch_page(Page::Library, window, cx);
                }
                if !state.kept.is_empty() {
                    let count = state.kept.len();
                    let noun = if count == 1 { "cell" } else { "cells" };
                    let success = format!("Inserted {count} {noun} without running the code.");
                    if let Some(dialog) = &mut this.branches.dialog {
                        dialog.success = Some(success);
                    } else {
                        this.show_timed_notice(success, window, cx);
                    }
                }
                if !background || this.branches.catalog != state {
                    if let Some(notice) = &state.notice
                        && !this.branch_dialog_open()
                    {
                        this.show_timed_notice(notice.clone(), window, cx);
                    }
                    if this.branch_id().is_none()
                        && let Some(branch) = state
                            .branches
                            .iter()
                            .find(|b| b.id == state.current && b.parent.is_some())
                    {
                        this.branches.attached = Some(branch.clone());
                        this.reset_branch_agent(cx);
                        this.enter_first_editable(window, cx);
                    }
                    this.branches.replace_catalog(state);
                    cx.notify();
                }
            },
            window,
            cx,
        );
    }

    fn open_branch(&mut self, branch: BranchInfo, window: &mut Window, cx: &mut Context<Self>) {
        if branch.session.is_none() || branch.parent.is_none() {
            return self.branch_error("The host did not open a child session.".into(), cx);
        }
        let Some(workspace) = self
            .workspace
            .as_ref()
            .and_then(gpui_kit::WeakEntity::upgrade)
        else {
            return self.branch_error(
                "Open the notebook in a workspace to use branch tabs.".into(),
                cx,
            );
        };
        self.bind_project(window, cx);
        let project = self.bound_project_root(cx);
        let remote = self.remote.clone();
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_branch_tab(branch, remote, project, window, cx)
            });
        });
    }

    fn branch_error(&mut self, error: String, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.branches.dialog {
            dialog.error = Some(error);
        } else {
            self.message = Some(error);
        }
        cx.notify();
    }

    pub(super) fn dismiss_branches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.branches.dialog = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn branch_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        let focus = cx.focus_handle();
        if let Page::Form(_, input) = &page {
            input.read(cx).focus_handle(cx).focus(window, cx);
        } else {
            focus.focus(window, cx);
        }
        self.branches.dialog = Some(Dialog {
            focus,
            page,
            error: None,
            success: None,
            variables: None,
        });
        cx.notify();
    }

    fn branch_form(&mut self, form: Form, window: &mut Window, cx: &mut Context<Self>) {
        let initial = match &form {
            Form::Mark(id) => self
                .branches
                .catalog
                .marks
                .get(id)
                .map(|names| names.join(", "))
                .unwrap_or_default(),
            Form::Budget => (self.branches.catalog.budget_bytes >> 20).to_string(),
            _ => String::new(),
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial)
                .placeholder(form.fields().1)
        });
        let choose = matches!(form, Form::Mark(_) | Form::Save);
        cx.subscribe_in(
            &input,
            window,
            move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_branch_form(window, cx);
                } else if choose && matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        )
        .detach();
        self.branch_page(Page::Form(form, input), window, cx);
        self.inspect_checkpoint_variables(window, cx);
    }

    fn submit_branch_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog {
            page: Page::Form(form, input),
            ..
        }) = &self.branches.dialog
        else {
            return;
        };
        match form.action(&input.read(cx).value()) {
            Ok(action) => self.send_branch(action, window, cx),
            Err(error) => self.branch_error(error.to_string(), cx),
        }
    }

    pub(crate) fn branch_command(
        &mut self,
        command: BranchCommand,
        cell: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            BranchCommand::Library | BranchCommand::Compare => {
                self.branch_page(Page::Library, window, cx);
                self.refresh_branches(window, cx);
            }
            BranchCommand::Mark => {
                if self.inherited_cell(&cell)
                    || !self.cell(&cell).is_some_and(|c| c.kind.is_executable())
                {
                    return self
                        .branch_error("Select an editable Python or SQL cell first.".into(), cx);
                }
                self.branch_form(Form::Mark(cell), window, cx);
            }
            BranchCommand::Save => self.branch_form(Form::Save, window, cx),
            BranchCommand::Fork => {
                self.branch_page(Page::Checkpoints(cell), window, cx);
                self.refresh_branches(window, cx);
            }
        }
    }

    fn confirm_branch_delete(
        &mut self,
        name: &str,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Delete {name}?"),
            Some("This cannot be undone."),
            &["Cancel", "Delete"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(1) = answer.await {
                let _ = weak.update_in(cx, |this, window, cx| this.send_branch(action, window, cx));
            }
        })
        .detach();
    }

    fn checkpoint_can_prune(&self, point: &CheckpointInfo) -> bool {
        !point.available
            || (point.colab && !self.is_colab_attached())
            || self.branches.pruneable_checkpoints.contains(&point.id)
    }

    fn confirm_checkpoint_prune(
        &mut self,
        name: &str,
        checkpoint: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Delete local data for {name}?"),
            Some(
                "This permanently deletes the local checkpoint data, any saved notebook copy on disk, and its catalog entry. Remote Colab data is not deleted. This cannot be undone.",
            ),
            &["Cancel", "Delete local data"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(1) = answer.await {
                let _ = weak.update_in(cx, |this, window, cx| {
                    this.send_branch(Action::PruneCheckpoint { checkpoint }, window, cx)
                });
            }
        })
        .detach();
    }
}

fn row() -> Div {
    div().flex().items_center().gap_2().min_w_0()
}

fn button(id: &'static str, text: impl Into<gpui_kit::SharedString>) -> Button {
    Button::new(id).small().ghost().label(text)
}

fn operation(
    id: &'static str,
    label: &'static str,
    action: Action,
    cx: &Context<Notebook>,
) -> Button {
    button(id, label).on_click(cx.listener(move |this, _, window, cx| {
        this.send_branch(action.clone(), window, cx);
    }))
}

impl Notebook {
    pub(crate) fn branch_navigator(&self, colors: Colors, cx: &Context<Self>) -> Div {
        let state = &self.branches.catalog;
        let mut panel = div().px_2().pb_1().flex().flex_col().gap_1().text_xs();
        panel = panel.child(
            button(
                "branches",
                format!("Branches · {}", state.branches.len().saturating_sub(1)),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.branch_command(BranchCommand::Library, String::new(), window, cx)
            })),
        );
        for branch in state.branches.iter().filter(|b| b.parent.is_some()).take(3) {
            let id = branch.id.clone();
            let active = state.current == branch.id;
            panel = panel.child(
                div()
                    .id(gpui_kit::SharedString::from(format!("branch-nav-{id}")))
                    .pl_3()
                    .py_1()
                    .truncate()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(if active {
                        colors.accent
                    } else {
                        colors.foreground
                    })
                    .hover(|s| s.bg(colors.ink(0.06)))
                    .child(branch.name.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !active {
                            this.send_branch(Action::OpenBranch { branch: id.clone() }, window, cx);
                        }
                    })),
            );
        }
        panel
    }

    pub(crate) fn render_branches(
        &self,
        colors: Colors,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.branches.dialog.as_ref()?;
        let state = &self.branches.catalog;
        let mut body = div().flex().flex_col().gap_2();
        let title = match &dialog.page {
            Page::Library => {
                body = self.branch_list(body, colors, cx);
                body = self.checkpoint_list(body, None, colors, cx);
                "Branches and checkpoints"
            }
            Page::Checkpoints(cell) => {
                body = self.checkpoint_list(body, Some(cell), colors, cx);
                "Fork from here"
            }
            Page::Form(form, input) => {
                let (description, placeholder, submit) = form.fields();
                body = body.child(description)
                    .child(Input::new(input).small().aria_label(placeholder))
                    .when(matches!(form, Form::Mark(_) | Form::Save), |body| {
                        body.child(self.variable_choices(dialog, input, colors, cx))
                    })
                    .child(match form {
                        Form::Save | Form::Mark(_) => "Select up to 32 names or type them with commas. SQL results need a target variable. Files and external connections stay shared.",
                        Form::Fork(_) => "Only saved names are restored. Python and SQL run in a separate session. External files and services can still change.",
                        Form::Budget => "Review pinned checkpoints and delete unused data to free space.",
                    })
                    .when_some(match form {
                        Form::Mark(id) if state.marks.contains_key(id) => Some(id.clone()),
                        _ => None,
                    }, |body, cell| body.child(operation("unmark", "Stop saving after runs", Action::MarkCheckpoint { cell, names: vec![] }, cx)))
                    .child(Button::new("submit-branch").small().label(submit).disabled(self.branches.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.submit_branch_form(window, cx))));
                "Branch settings"
            }
            Page::Compare(review) => {
                body = review.render(body, colors, self.branches.busy, window, cx);
                "Compare branches"
            }
        };
        let max_height = (window.viewport_size().height - px(130.)).max(px(130.));
        Some(
            div()
                .id("branch-dialog")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::black().opacity(0.36))
                .flex()
                .items_start()
                .justify_center()
                .pt_10()
                .track_focus(&dialog.focus)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.dismiss_branches(window, cx)),
                )
                .child(
                    div()
                        .w(px(if matches!(dialog.page, Page::Compare(_)) {
                            1140.
                        } else {
                            690.
                        }))
                        .max_w_full()
                        .rounded_lg()
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.overlay)
                        .shadow_lg()
                        .text_sm()
                        .text_color(colors.foreground)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            row()
                                .child(div().flex_1().child(title))
                                .when(!matches!(dialog.page, Page::Library), |r| {
                                    r.child(button("all-branches", "All branches").on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.branch_command(
                                                BranchCommand::Library,
                                                String::new(),
                                                window,
                                                cx,
                                            );
                                        }),
                                    ))
                                })
                                .child(button("close-branches", "Done  Esc").on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.dismiss_branches(window, cx)
                                    }),
                                )),
                        )
                        .children(
                            dialog
                                .success
                                .clone()
                                .map(|n| div().text_color(colors.accent).text_xs().child(n)),
                        )
                        .children(
                            dialog
                                .error
                                .clone()
                                .map(|e| div().text_color(colors.danger).text_xs().child(e)),
                        )
                        .children(
                            state
                                .notice
                                .clone()
                                .map(|n| div().text_color(colors.warning).text_xs().child(n)),
                        )
                        .when(self.branches.busy, |d| d.child("Waiting for the runtime…"))
                        .child(
                            div()
                                .id("branch-scroll")
                                .max_h(max_height)
                                .overflow_y_scroll()
                                .text_xs()
                                .child(body),
                        ),
                )
                .into_any_element(),
        )
    }

    fn branch_list(&self, mut body: Div, colors: Colors, cx: &Context<Self>) -> Div {
        let state = &self.branches.catalog;
        let branch_name = |id: &str| {
            state
                .branches
                .iter()
                .find(|b| b.id == id)
                .map(|b| b.name.as_str())
                .unwrap_or("Unknown")
        };
        body = body.child(
            row()
                .child(div().flex_1().child(format!(
                    "{} used of {}",
                    format_size_bytes(state.used_bytes),
                    format_size_bytes(state.budget_bytes)
                )))
                .child(button("budget", "Storage limit…").on_click(
                    cx.listener(|this, _, window, cx| this.branch_form(Form::Budget, window, cx)),
                ))
                .child(button("refresh-branches", "Refresh").on_click(
                    cx.listener(|this, _, window, cx| this.refresh_branches(window, cx)),
                )),
        );
        if let Some(running) = &state.running {
            let waiting = state
                .queue
                .iter()
                .map(|id| branch_name(id))
                .collect::<Vec<_>>()
                .join(", ");
            body = body.child(format!(
                "Running {} · Waiting {waiting}",
                branch_name(running)
            ));
        }
        if state.branches.len() < 2 {
            body = body.child("Save a checkpoint, then select Fork to start a branch.");
        }
        for branch in &state.branches {
            let id = branch.id.clone();
            let active = id == state.current;
            let direct = branch.parent.as_ref() == Some(&state.current);
            let mut line = row()
                .id(gpui_kit::SharedString::from(format!("branch-{id}")))
                .py_1()
                .border_t_1()
                .border_color(colors.stroke())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_color(if active {
                                    colors.accent
                                } else {
                                    colors.foreground
                                })
                                .child(branch.name.clone()),
                        )
                        .child(div().text_color(colors.muted).truncate().child(format!(
                            "{} · {}",
                            branch.compute,
                            if active {
                                "Current"
                            } else if !branch.available {
                                "Unavailable"
                            } else if branch.session.is_some() {
                                "Open"
                            } else {
                                "Closed"
                            }
                        ))),
                );
            if !active {
                if branch.parent.is_some() {
                    line = line.child(operation(
                        "open",
                        "Open",
                        Action::OpenBranch { branch: id.clone() },
                        cx,
                    ));
                }
                line = line.child(operation(
                    "compare",
                    "Compare",
                    Action::CompareBranches { branch: id.clone() },
                    cx,
                ));
                if direct {
                    if branch.session.is_some() {
                        line = line.child(operation(
                            "close",
                            "Close",
                            Action::CloseBranch { branch: id.clone() },
                            cx,
                        ));
                    }
                    if branch.session.is_none() && self.branches.downloaded_inputs.contains(&id) {
                        line = line.child(operation(
                            "restore-local",
                            "Restore on this host",
                            Action::RestoreDownloaded { branch: id.clone() },
                            cx,
                        ));
                    }
                    let name = branch.name.clone();
                    line = line.child(button("delete", "Delete…").on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.confirm_branch_delete(
                                &name,
                                Action::DeleteBranch {
                                    branch: id.clone(),
                                    confirm: true,
                                },
                                window,
                                cx,
                            )
                        },
                    )));
                }
            }
            body = body.child(line);
        }
        body
    }

    fn checkpoint_list(
        &self,
        mut body: Div,
        cell: Option<&String>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> Div {
        let state = &self.branches.catalog;
        body = body.child(
            row()
                .child(div().flex_1().child("Checkpoints"))
                .when_some(cell.cloned(), |r, id| {
                    r.child(button("mark", "Save after run…").on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.branch_command(BranchCommand::Mark, id.clone(), window, cx)
                        },
                    )))
                })
                .child(button("save-now", "Save now…").on_click(
                    cx.listener(|this, _, window, cx| this.branch_form(Form::Save, window, cx)),
                )),
        );
        let mut found = false;
        for point in state
            .checkpoints
            .iter()
            .rev()
            .filter(|p| p.branch == state.current && cell.is_none_or(|id| id == &p.cell))
        {
            found = true;
            let id = point.id.clone();
            let date = chrono::DateTime::from_timestamp_millis(point.created_ms)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%b %d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| point.run.clone());
            let name = format!("checkpoint {date}");
            let checkpoint = id.clone();
            let mut line =
                row()
                    .id(gpui_kit::SharedString::from(format!("checkpoint-{id}")))
                    .py_1()
                    .border_t_1()
                    .border_color(colors.stroke())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().child(format!("{date} · {}", point.names.join(", "))))
                            .child(div().text_color(colors.muted).child(format!(
                                "{} · {}{}",
                                format_size_bytes(point.size_bytes),
                                point.location,
                                if !point.available {
                                    " · Unavailable"
                                } else if point.downloaded {
                                    " · Downloaded"
                                } else {
                                    ""
                                }
                            ))),
                    )
                    .child(button("fork", "Fork…").disabled(!point.available).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.branch_form(Form::Fork(checkpoint.clone()), window, cx)
                        }),
                    ))
                    .child(operation(
                        "pin",
                        if point.pinned { "Unpin" } else { "Pin" },
                        Action::PinCheckpoint {
                            checkpoint: id.clone(),
                            pinned: !point.pinned,
                        },
                        cx,
                    ));
            if !point.downloaded && point.colab {
                line = line.child(
                    operation(
                        "download",
                        "Download",
                        Action::DownloadCheckpoint {
                            checkpoint: id.clone(),
                        },
                        cx,
                    )
                    .disabled(!point.available),
                );
            }
            if self.checkpoint_can_prune(point) {
                let prune_id = id.clone();
                let prune_name = name.clone();
                line = line.child(
                    button("prune", "Delete local data…")
                        .disabled(point.pinned)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_checkpoint_prune(&prune_name, prune_id.clone(), window, cx)
                        })),
                );
            }
            line = line.child(button("delete", "Delete…").disabled(point.pinned).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.confirm_branch_delete(
                        &name,
                        Action::DeleteCheckpoint {
                            checkpoint: id.clone(),
                        },
                        window,
                        cx,
                    )
                }),
            ));
            body = body.child(line);
        }
        if !found {
            body = body.child(div().text_color(colors.muted).child("No checkpoint here yet. Mark a cell before running it or save the latest successful run now."));
        }
        body
    }
}

fn toggle_source(data: &mut Comparison, id: &str) {
    data.token = None;
    if data.selected.iter().any(|cell| cell == id) {
        data.selected.retain(|cell| cell != id);
    } else {
        data.selected.push(id.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[test]
    fn checkpoint_forms_require_names_and_explicit_unmark() {
        let form = Form::Mark("selected".into());
        assert!(form.action(" , ").is_err());
        assert_eq!(
            form.action("sales, score").unwrap(),
            Action::MarkCheckpoint {
                cell: "selected".into(),
                names: vec!["sales".into(), "score".into()],
            }
        );
        assert_eq!(
            Form::Save.action("metrics").unwrap(),
            Action::CreateCheckpoint {
                names: vec!["metrics".into()]
            }
        );
        assert!(Form::Budget.action("0").is_err());
        assert!(Form::Budget.action("18446744073709551615").is_err());
        assert_eq!(
            Form::Budget.action("2").unwrap(),
            Action::SetBudget { bytes: 2 << 20 }
        );
    }

    #[test]
    fn changing_a_selection_requires_another_preview() {
        let mut comparison = Comparison {
            current: vec![],
            other: vec![],
            selected: vec!["first".into()],
            parent_changed: true,
            token: Some("reviewed".into()),
        };
        toggle_source(&mut comparison, "second");
        assert!(comparison.token.is_none());
        assert_eq!(comparison.selected, ["first", "second"]);
        toggle_source(&mut comparison, "first");
        assert_eq!(comparison.selected, ["second"]);
    }

    #[test]
    fn local_restore_requires_the_latest_child_inputs() {
        use turbobook::branches::CheckpointInfo;
        let point = CheckpointInfo {
            id: "source".into(),
            branch: "root".into(),
            cell: "train".into(),
            run: "run".into(),
            created_ms: 1,
            names: vec!["loss".into()],
            size_bytes: 256,
            pinned: false,
            available: true,
            location: "Colab".into(),
            downloaded: true,
            colab: true,
        };
        let mut state = BranchState {
            current: point.branch.clone(),
            branches: vec![BranchInfo {
                id: "trial".into(),
                name: "Trial".into(),
                parent: Some(point.branch.clone()),
                checkpoint: Some(point.id.clone()),
                inherited: 1,
                path: None,
                session: None,
                available: true,
                last_run: None,
                compute: "Colab".into(),
            }],
            checkpoints: vec![point.clone()],
            ..BranchState::default()
        };
        let mut branches = Branches::default();
        branches.replace_catalog(state.clone());
        assert!(branches.forkable.contains("train"));
        assert!(branches.downloaded_inputs.contains("trial"));
        state.checkpoints.push(CheckpointInfo {
            id: "next".into(),
            branch: "trial".into(),
            downloaded: false,
            ..point
        });
        branches.replace_catalog(state);
        assert!(!branches.downloaded_inputs.contains("trial"));
    }

    #[gpui_kit::test]
    fn branch_opens_first_editable_cell_and_inherited_source_stays_read_only(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(940.), px(640.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = super::super::tests::state(1, "score = 4");
            let mut own = snapshot.cells[0].clone();
            own.id = "own".into();
            own.source.clear();
            snapshot.cells.push(own);
            book.branches.attached = Some(BranchInfo {
                id: "branch".into(),
                name: "Try a different score".into(),
                parent: Some("parent".into()),
                checkpoint: Some("saved".into()),
                inherited: 1,
                path: None,
                session: Some("s".into()),
                available: true,
                last_run: None,
                compute: "Local".into(),
            });
            book.receive(snapshot, w, cx);
            book.enter_first_editable(w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                assert_eq!(book.tab_title(), "Try a different score");
                assert_eq!(book.active, "own");
                assert!(book.source_readonly("cell"));
                assert!(!book.source_readonly("own"));
                book.enter("cell", true, w, cx);
                book.apply_cell_text_replacement("cell", "overwritten".into(), w, cx);
                assert_eq!(book.active, "own");
                assert_eq!(book.collect_live_cells(cx)[0].source, "score = 4");
                book.branch_command(BranchCommand::Mark, "own".into(), w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(*window, "escape");
        window
            .update(cx, |book, _, _| {
                assert!(!book.branch_dialog_open());
                assert_eq!(book.active, "own");
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn colab_or_unavailable_checkpoints_expose_prune_from_catalog(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(940.), px(640.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(super::super::tests::state(1, "x = 1"), w, cx);
            book
        });
        let local_point = CheckpointInfo {
            id: "cp-local".into(),
            branch: "root".into(),
            cell: "cell".into(),
            run: "run-1".into(),
            created_ms: 1,
            names: vec!["x".into()],
            size_bytes: 64,
            pinned: false,
            available: true,
            location: "Local".into(),
            downloaded: true,
            colab: false,
        };
        let colab_point = CheckpointInfo {
            id: "cp-colab".into(),
            location: "Colab GPU (T4)".into(),
            downloaded: false,
            colab: true,
            ..local_point.clone()
        };
        let unavailable_local = CheckpointInfo {
            id: "cp-missing".into(),
            available: false,
            ..local_point.clone()
        };
        window
            .update(cx, |book, w, cx| {
                // Local available checkpoint does not show prune until deletion fails.
                assert!(!book.checkpoint_can_prune(&local_point));
                // Detached Colab checkpoint and unavailable checkpoint expose prune.
                assert!(book.checkpoint_can_prune(&colab_point));
                assert!(book.checkpoint_can_prune(&unavailable_local));

                // When attached to Colab, a healthy Colab checkpoint hides prune until delete fails.
                book.state.as_mut().unwrap().backend = turbobook::colab::KernelBackend::Colab {
                    runtime_name: "rt-1".into(),
                    variant: "gpu".into(),
                    accelerator: "T4".into(),
                    shape: "standard".into(),
                    label: "Colab GPU (T4)".into(),
                    kernel_id: Some("k-1".into()),
                };
                assert!(!book.checkpoint_can_prune(&colab_point));
                book.branches
                    .pruneable_checkpoints
                    .insert(colab_point.id.clone());
                assert!(book.checkpoint_can_prune(&colab_point));

                // Confirming prune opens the catalog-removal prompt and dispatches cleanly.
                book.confirm_checkpoint_prune("checkpoint test", colab_point.id.clone(), w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let prompt = cx.pending_prompt().unwrap();
        assert_eq!(prompt.0, "Delete local data for checkpoint test?");
        let detail = prompt.1.as_str();
        assert!(detail.contains("permanently deletes"));
        assert!(detail.contains("saved notebook copy on disk"));
        cx.simulate_prompt_answer("Delete local data");
        cx.run_until_parked();
        // Unconnected notebook reports reconnect error from send_branch without panicking.
        window
            .update(cx, |book, _, _| {
                assert_eq!(
                    book.message.as_deref(),
                    Some("Reconnect to the notebook first.")
                );
            })
            .unwrap();
    }
}

#[cfg(test)]
mod live;
