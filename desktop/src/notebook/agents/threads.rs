use super::*;
use super::{
    conversation::{Turn, Turns},
    navigator::thread_title,
};
use crate::{
    agent_runtime::{ConversationFork, activity_label},
    agent_ui::{Permission, ThreadChange, configured_agent_name},
};
use gpui_kit::{
    Role, TestSupportExt as _,
    assets::IconName,
    base::SelectableText,
    component::{
        ActiveTheme as _, Disableable as _, Icon, WindowExt as _,
        clipboard::Clipboard,
        dialog::{DialogClose, DialogFooter},
        input::Input,
        menu::{DropdownMenu as _, PopupMenuItem},
    },
};

fn attachment_title(title: &str) -> &str {
    // History from older versions already has the revision in the title.
    title
        .rsplit_once(" · r")
        .filter(|(_, suffix)| suffix.parse::<u64>().is_ok())
        .map_or(title, |(title, _)| title)
}

enum AttachmentPosition {
    Draft(Option<ThreadId>),
    Message {
        target: ThreadId,
        row: usize,
        turn: String,
    },
}

struct AttachmentLabel<'a> {
    title: &'a str,
    details: Option<String>,
}

struct PermissionFocus {
    handle: FocusHandle,
    focused: std::cell::Cell<bool>,
}

impl AttachmentLabel<'_> {
    fn text(&self) -> String {
        self.details.as_ref().map_or_else(
            || self.title.into(),
            |details| format!("{} · {details}", self.title),
        )
    }
}

pub(super) fn captured_cell_label(context: &TurnContext) -> Option<&str> {
    let attachment = context.attachments.first()?;
    let (_, title) = attachment_title(&attachment.title).rsplit_once(" · ")?;
    title
        .strip_prefix("Cell ")?
        .parse::<usize>()
        .ok()
        .map(|_| title)
}

impl Notebook {
    pub(super) fn agent_cell_label(&self, id: &str) -> String {
        if self.cell(id).is_some() {
            format!("Cell {}", self.row(id) + 1)
        } else {
            "Deleted cell".into()
        }
    }

    pub(super) fn open_notebook_for<'a>(
        &'a self,
        path: &Path,
        cx: &'a App,
    ) -> Option<&'a Notebook> {
        if crate::workspace::same_notebook_path(self.path.as_deref(), path) {
            return Some(self);
        }
        let skip = Some(self.entity_id);
        if let Some(workspace) = self
            .workspace
            .as_ref()
            .and_then(gpui_kit::WeakEntity::upgrade)
            && let Some(book) = workspace
                .read(cx)
                .find_notebook_by_path_skip(path, skip, cx)
        {
            return Some(book.read(cx));
        }
        let (handle, _) = crate::notebook_windows(cx)
            .find(|(_, other)| crate::workspace::same_notebook_path(*other, path))?;
        let root = handle.downcast::<Root>()?.read(cx).ok()?;
        let view = root.view().clone();
        if let Ok(workspace) = view.clone().downcast::<crate::workspace::Workspace>() {
            return workspace
                .read(cx)
                .find_notebook_by_path_skip(path, skip, cx)
                .map(|book| book.read(cx));
        }
        let book = view.downcast::<Notebook>().ok()?;
        if Some(book.entity_id()) == skip {
            return Some(self);
        }
        Some(book.read(cx))
    }

    fn link_label(&self, link: &NotebookLink, fallback: Option<&TurnContext>, cx: &App) -> String {
        let name = link_name(link);
        let label = if link.edit.is_some() {
            "Review edit".into()
        } else if link.run.is_some() {
            "Inspect run".into()
        } else {
            link.cell.as_ref().map_or_else(
                || "Open notebook".into(),
                |id| {
                    link.notebook
                        .as_deref()
                        .and_then(|path| self.open_notebook_for(path, cx))
                        .filter(|book| book.state.is_some())
                        .map(|book| book.agent_cell_label(id))
                        .or_else(|| fallback.and_then(captured_cell_label).map(str::to_owned))
                        .unwrap_or_else(|| "Open cell".into())
                },
            )
        };
        format!("{label} · {name}")
    }

    fn attachment_label<'a>(
        &self,
        attachment: &'a Attachment,
        context: Option<&TurnContext>,
        cx: &App,
    ) -> AttachmentLabel<'a> {
        let Some((path, cell, revision)) = attachment.source() else {
            return AttachmentLabel {
                title: &attachment.title,
                details: None,
            };
        };
        let session = attachment.session.as_deref().or_else(|| {
            context
                .filter(|context| context.notebook.as_ref() == Some(&path))?
                .session
                .as_deref()
        });
        let status = if let Some(session) = session {
            self.open_notebook_for(&path, cx)
                .and_then(|book| {
                    let state = book.state.as_ref()?;
                    if session != state.id {
                        return Some(" · From a different Python session");
                    }
                    let current = match &cell {
                        Some(id) => book.cell(id).map(|cell| cell.revision),
                        None => Some(state.revision),
                    };
                    match current {
                        None => Some(" · Cell deleted"),
                        Some(current) if current > revision => Some(" · Newer source available"),
                        _ => None,
                    }
                })
                .unwrap_or_default()
        } else {
            " · Original Python session unknown"
        };
        AttachmentLabel {
            title: attachment_title(&attachment.title),
            details: Some(format!("Revision {revision}{status}")),
        }
    }

    fn attachment_control(
        &self,
        position: AttachmentPosition,
        index: usize,
        attachment: &Attachment,
        cx: &Context<Self>,
    ) -> Div {
        let uri = attachment.uri.clone();
        let session = attachment.session.clone();
        let label = if matches!(position, AttachmentPosition::Draft(_)) {
            self.attachment_label(attachment, None, cx)
        } else {
            AttachmentLabel {
                title: attachment_title(&attachment.title),
                details: None,
            }
        };
        let name = label.text();
        let colors = Colors::from(cx);
        let button = action(
            ("view-attachment", index),
            label.title.to_owned(),
            move |book, window, cx| {
                let Some(project) = book.agents.project.as_ref().map(|p| p.read(cx)) else {
                    return;
                };
                let source = match &position {
                    AttachmentPosition::Draft(target) => book
                        .sources_for(project, target.as_ref())
                        .get(index)
                        .map(|source| (&source.capture, None)),
                    AttachmentPosition::Message { target, row, turn } => {
                        Self::conversation_turns(project, target)
                            .get(*row)
                            .filter(|message| message.id() == turn)
                            .and_then(|message| {
                                let context = message.context();
                                context
                                    .attachments
                                    .get(index)
                                    .map(|source| (source, Some(context)))
                            })
                    }
                };
                let Some((source, context)) =
                    source.filter(|(source, _)| source.is_capture(&uri, session.as_deref()))
                else {
                    return;
                };
                let caption = book.attachment_label(source, context, cx).text();
                let text: SharedString = source.text.clone().into();
                window.open_dialog(cx, move |dialog, _, cx| {
                    dialog
                        .title("Shared context")
                        .w(px(520.))
                        .child(div().text_xs().child(caption.clone()))
                        .child(
                            div()
                                .id("attached-source")
                                .max_h(px(240.))
                                .overflow_y_scroll()
                                .p_2()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_sm()
                                .child(SelectableText::new("source-text", text.clone())),
                        )
                        .footer(
                            DialogFooter::new()
                                .child(
                                    Clipboard::new("copy-attached-source")
                                        .small()
                                        .value(text.clone())
                                        .accessibility_label("Copy attached source"),
                                )
                                .child(DialogClose::new().trigger(|button| button.label("Done"))),
                        )
                });
            },
            cx,
        )
        .justify_start()
        .max_w_full()
        .accessibility_label(name);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .items_start()
            .child(button)
            .children(label.details.map(|details| {
                div()
                    .px_2()
                    .text_xs()
                    .text_color(colors.muted)
                    .child(details)
            }))
    }

    pub(super) fn send_thread(&mut self, fresh: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !fresh {
            if self.agents.runtime_context.pending_thread_send == Some(self.generation) {
                return;
            }
            if self.agents.selected.is_none() && self.agents.pending_draft.is_some() {
                return;
            }
            let Some(input) = self.current_composer() else {
                return;
            };
            if !self.output_preview_ready(input.entity_id(), cx)
                || input.read(cx).value().trim().is_empty()
            {
                return;
            }
            if self.agents.runtime_context.enabled && self.needs_runtime_vars_refresh() {
                let input = input.clone();
                self.agents.runtime_context.pending_thread_send = Some(self.generation);
                self.fetch_runtime_vars_then(
                    Box::new(move |this, window, cx| {
                        this.agents.runtime_context.pending_thread_send = None;
                        if this.current_composer() == Some(&input) {
                            this.dispatch_thread_send(false, window, cx);
                        }
                    }),
                    window,
                    cx,
                );
                return;
            }
        }
        self.dispatch_thread_send(fresh, window, cx);
    }

    fn dispatch_thread_send(&mut self, fresh: bool, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.agents.project.clone() else {
            return;
        };
        let target = self.agents.selected.clone();
        let p = project.read(cx);
        let thread = match &target {
            Some(target) if p.busy(target) => return,
            Some(target) => {
                let Some(thread) = p.thread(&target.0) else {
                    return;
                };
                Some(thread)
            }
            None => None,
        };
        if let Some(thread) = thread {
            if let Some(branch) = thread.notebook_branch() {
                if self.branch_id() != Some(branch) {
                    self.message = Some("Open this conversation in its notebook branch.".into());
                    cx.notify();
                    return;
                }
            } else if self.branch_id().is_some()
                && thread
                    .turns
                    .first()
                    .is_some_and(|turn| turn.context.notebook != self.path)
            {
                self.message = Some("Choose Fork conversation at a completed reply first.".into());
                cx.notify();
                return;
            }
        }
        let policy = self.agent_policy(cx);
        if !self.connected() && (policy.mode != turbobook::guided::Mode::Ask || target.is_none()) {
            self.message = Some("Reconnect to the notebook before you ask the agent.".into());
            cx.notify();
            return;
        }
        let Some(config) = thread
            .map(|t| t.agent.clone())
            .or_else(|| self.agent_config(cx))
        else {
            if self.has_remote_agent_choices(cx) {
                self.message = Some("Choose a detected agent from the agent menu first.".into());
                cx.notify();
            } else {
                crate::appearance::open_agent_settings(cx);
            }
            return;
        };
        let retry = thread
            .and_then(|t| t.turns.last())
            .filter(|t| matches!(t.status, TurnStatus::NeedsNewSession(_)));
        let (text, mut context) = if fresh {
            let Some(previous) = retry else { return };
            let mut context = previous.context.clone();
            // A result preview is approved for one send, not a fresh agent session.
            context
                .attachments
                .retain(|item| item.uri != sharing::OUTPUT_URI);
            (previous.prompt.clone(), context)
        } else {
            let Some(input) = self.current_composer() else {
                return;
            };
            let text = input.read(cx).value().to_string();
            if text.trim().is_empty() {
                return;
            }
            let mut attachments: Vec<_> = self
                .sources_for(p, target.as_ref())
                .iter()
                .map(|source| source.capture.clone())
                .collect();
            if let Err(reason) = self.append_output_preview(input, &mut attachments, cx) {
                self.message = Some(reason.into());
                cx.notify();
                return;
            }
            if self.agents.runtime_context.enabled
                && let Some(runtime_ctx) = self.runtime_and_schema_context(cx)
                && !attachments.iter().any(|item| item.uri == runtime_ctx.uri)
            {
                attachments.push(runtime_ctx);
            }
            (
                text,
                TurnContext {
                    notebook: thread
                        .and_then(|t| t.origin())
                        .and_then(|context| context.notebook.clone())
                        .or_else(|| self.path.clone()),
                    attachments,
                    ..Default::default()
                },
            )
        };
        if context.notebook != self.path {
            self.message = Some("Open the original notebook before continuing this thread.".into());
            cx.notify();
            return;
        }
        let submitted_draft_sources: Vec<(String, Option<String>)> = if target.is_none() && !fresh {
            context
                .attachments
                .iter()
                .map(|attachment| (attachment.uri.clone(), attachment.session.clone()))
                .collect()
        } else {
            Vec::new()
        };
        context.policy = Some(policy);
        context.session = if self.connected() {
            self.state.as_ref().map(|s| s.id.clone())
        } else {
            None
        };
        let origin_submission = (!fresh)
            .then(|| {
                self.current_composer().map(|input| {
                    let input_id = input.entity_id();
                    PendingSubmission {
                        input: input_id,
                        prompt_version: self.prompt_version(input_id),
                        preview_version: self.current_preview_version(input_id),
                    }
                })
            })
            .flatten();
        if let Some(cell) = thread
            .and_then(|t| t.origin())
            .and_then(|origin| origin.cell.as_deref())
            .and_then(|id| self.cell(id))
        {
            context.cell = Some(cell.id.clone());
            context.revision = Some(cell.revision);
        }
        let result = project.update(cx, |p, cx| {
            p.start(
                target.as_ref().map(|t| t.0.clone()),
                config,
                text,
                context,
                fresh,
                cx,
            )
        });
        match result {
            Ok(id) if target.is_none() => {
                self.message = None;
                self.agents.pending_draft = Some(id);
                self.agents.pending_draft_submission = origin_submission;
                self.agents.pending_draft_sources = submitted_draft_sources;
            }
            Ok(submission) => {
                self.message = None;
                if let Some(pending) = origin_submission {
                    self.agents.pending_replies.insert(submission, pending);
                }
            }
            Err(e) => self.message = Some(e.to_string()),
        }
        cx.notify();
    }

    fn sources_for<'a>(
        &'a self,
        project: &'a Project,
        target: Option<&ThreadId>,
    ) -> &'a [DraftSource] {
        match target {
            Some(target) => project
                .attachments
                .get(&target.0)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            None => &self.agents.draft_sources,
        }
    }

    fn source_controls(
        &self,
        project: &Entity<Project>,
        target: Option<&ThreadId>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let items = self.sources_for(project.read(cx), target);
        if items.is_empty() {
            return None;
        }
        let mut controls = stack()
            .id("agent-sources")
            .max_h(px(116.))
            .overflow_y_scroll();
        for (index, source) in items.iter().enumerate() {
            let attachment = &source.capture;
            let uri = attachment.uri.clone();
            let session = attachment.session.clone();
            let remove_target = target.cloned();
            let project = project.clone();
            controls = controls.child(
                row()
                    .flex_nowrap()
                    .items_start()
                    .child(self.attachment_control(
                        AttachmentPosition::Draft(target.cloned()),
                        index,
                        attachment,
                        cx,
                    ))
                    .child(
                        action(
                            ("remove-attachment", index),
                            "×",
                            move |book, _, cx| {
                                let keep = |item: &DraftSource| {
                                    !item.capture.is_capture(&uri, session.as_deref())
                                };
                                if let Some(id) = &remove_target {
                                    project.update(cx, |p, cx| {
                                        if let Some(items) = p.attachments.get_mut(&id.0) {
                                            let count = items.len();
                                            items.retain(keep);
                                            if items.len() != count {
                                                p.turn_changed(id, false, cx);
                                            }
                                        }
                                    });
                                } else {
                                    book.agents.draft_sources.retain(keep);
                                    cx.notify();
                                }
                            },
                            cx,
                        )
                        .accessibility_label("Remove attachment"),
                    ),
            );
        }
        Some(div().child(controls))
    }

    pub(super) fn plan_insert_code_below(
        &self,
        code: String,
        language: Option<&str>,
    ) -> (usize, CellSubmission) {
        let kind = conversation::cell_kind_for_language(language);
        let index = self
            .positions
            .get(&self.active)
            .map(|row| (row + 1).max(self.inherited_count()).min(self.cell_count()))
            .unwrap_or_else(|| self.cell_count());
        (
            index,
            CellSubmission::Add {
                kind,
                source: code,
                index: Some(index),
                run: None,
            },
        )
    }

    pub(super) fn replace_active_cell_with_code(
        &mut self,
        code: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = if !self.active.is_empty()
            && (self.cell(&self.active).is_some() || self.fields.contains_key(&self.active))
        {
            self.active.clone()
        } else if self.fields.contains_key(EMPTY_CELL) {
            EMPTY_CELL.to_owned()
        } else if let Some(first) = self.rows.first() {
            first.clone()
        } else {
            EMPTY_CELL.to_owned()
        };
        self.apply_cell_text_replacement(&target, code, window, cx);
        if self.cell(&target).is_some() {
            self.reveal_notebook_cell(&target, window, cx);
        }
    }

    pub(super) fn insert_code_below_active_cell(
        &mut self,
        code: String,
        language: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_delete = false;
        self.pending_yank = false;
        self.pending_fold = false;
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                if !this.connected() {
                    this.message = Some("Reconnect before inserting a cell.".into());
                    cx.notify();
                    return;
                }
                let (_, submission) = this.plan_insert_code_below(code, language.as_deref());
                this.submit_cell(
                    submission,
                    Box::new(move |this, accepted, window, cx| {
                        this.active = accepted.id.clone();
                        this.reveal_row(&accepted.id, cx);
                        this.enter_now(&accepted.id, false, true, window, cx);
                    }),
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub(super) fn choose_remote_agent_button(
        &self,
        id: &'static str,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let button = Button::new(id)
            .small()
            .primary()
            .h(px(28.))
            .rounded(px(9.))
            .label("Choose agent")
            .accessibility_label("Choose remote agent");
        self.with_agent_picker_menu(button, false, None, cx)
    }

    pub(super) fn agent_picker(
        &self,
        id: &'static str,
        new_thread: bool,
        current: Option<crate::preferences::AdapterConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let mut button = Button::new(id).ghost().small();
        if new_thread {
            button = button
                .icon(IconName::Plus)
                .accessibility_label("New conversation")
                .disabled(
                    self.agents
                        .project
                        .as_ref()
                        .is_some_and(|p| p.read(cx).creating),
                )
                .tooltip("New conversation");
        } else {
            let name = current.as_ref().map_or("Agent", configured_agent_name);
            button = button
                .px(px(6.))
                .h(px(28.))
                .rounded(px(8.))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child(name),
                )
                .child(
                    Icon::new(IconName::ChevronDown)
                        .xsmall()
                        .text_color(Colors::from(cx).muted),
                )
                .tooltip(format!("{name} · Choose agent"))
                .accessibility_label("Choose notebook agent")
                .disabled(
                    self.agents.pending_draft.is_some()
                        || self
                            .agents
                            .inline
                            .as_ref()
                            .is_some_and(|i| i.pending.is_some()),
                );
        }
        self.with_agent_picker_menu(button, new_thread, current, cx)
    }

    fn with_agent_picker_menu(
        &self,
        button: Button,
        new_thread: bool,
        current: Option<crate::preferences::AdapterConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let weak = cx.weak_entity();
        button.dropdown_menu(move |mut menu, _, cx| {
            let Some(book) = weak.upgrade() else {
                return menu;
            };
            let n = book.read(cx);
            let Some(project) = &n.agents.project else {
                return menu;
            };
            let p = project.read(cx);
            let mut options = p.available_agents.clone();
            if p.is_remote() {
                options.extend(
                    p.remote_fx()
                        .map(|path| turbobook::guided::fx::adapter(path.to_owned())),
                );
            } else {
                let prefs = Preferences::current(cx);
                if !prefs
                    .adapter
                    .as_ref()
                    .is_some_and(turbobook::guided::fx::managed)
                {
                    options.extend(
                        turbobook::guided::fx::detect().map(turbobook::guided::fx::adapter),
                    );
                }
                options.extend(prefs.adapter);
            }
            for agent in options {
                let label = configured_agent_name(&agent);
                let label = if current.as_ref() == Some(&agent) {
                    format!("✓  {label}")
                } else {
                    label.into()
                };
                let weak = weak.clone();
                let project = project.clone();
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    let _ = weak.update(cx, |n, cx| {
                        if n.agents.project.as_ref() != Some(&project) {
                            return;
                        }
                        n.agents.choice = Some(agent.clone());
                        if new_thread {
                            n.create_thread(window, cx);
                        } else if let Some(inline) = &n.agents.inline {
                            inline.prompt.read(cx).focus_handle(cx).focus(window, cx);
                        } else if let Some(input) = &n.agents.draft {
                            input.read(cx).focus_handle(cx).focus(window, cx);
                        }
                        if let Some(detail) = &n.agents.detail {
                            detail.update(cx, |_, cx| cx.notify());
                        }
                        cx.notify();
                    });
                }));
            }
            menu.separator().item(
                PopupMenuItem::new("Connections…")
                    .on_click(|_, _, cx| crate::appearance::open_agent_settings(cx)),
            )
        })
    }

    pub(super) fn create_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.agent_config(cx) else {
            if self.has_remote_agent_choices(cx) {
                self.message = Some("Choose a detected agent from the agent menu first.".into());
                cx.notify();
            } else {
                crate::appearance::open_agent_settings(cx);
            }
            return;
        };
        if let Some(project) = self.agents.project.clone() {
            let requester = window.window_handle().window_id();
            project.update(cx, |p, cx| p.create(config, requester, cx));
        }
    }

    fn links_view(
        &self,
        turn: &str,
        context: &TurnContext,
        actor: Option<&str>,
        links: &[NotebookLink],
        cx: &Context<Self>,
    ) -> Div {
        let mut bar = row();
        for (i, link) in links.iter().enumerate() {
            let label = self.link_label(link, Some(context), cx);
            let link = link.clone();
            let experiment = actor.and_then(|actor| experiments::reference(context, actor, &link));
            let turn_id = turn.to_owned();
            let mut button = action(
                ("agent-receipt", i),
                label,
                move |n, w, cx| {
                    n.agents.receipt_focus = Some(ReceiptFocus {
                        turn: turn_id.clone(),
                        index: i,
                        focus: cx.focus_handle(),
                    });
                    n.follow_agent_receipt(link.clone(), experiment.clone(), w, cx);
                },
                cx,
            );
            if let Some(receipt) = self
                .agents
                .receipt_focus
                .as_ref()
                .filter(|receipt| receipt.turn == turn && receipt.index == i)
            {
                button = button.track_focus(&receipt.focus);
            }
            bar = bar.child(button);
        }
        bar
    }

    fn begin_rename_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.agents.selected.clone() else {
            return;
        };
        let Some(project) = self.agents.project.as_ref().map(|project| project.read(cx)) else {
            return;
        };
        let Some(thread) = project.thread(&target.0).filter(|_| !project.busy(&target)) else {
            return;
        };
        let title = thread_title(thread, project.live.get(&target));
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.agents.rename_thread = Some((target, input));
        cx.notify();
    }

    fn save_thread_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, input)) = self.agents.rename_thread.as_ref() else {
            return;
        };
        let title = input.read(cx).value().to_string();
        if title.trim().is_empty() || title.trim().chars().count() > 120 {
            self.message = Some("Enter a thread name with 1 to 120 characters.".into());
            cx.notify();
            return;
        }
        let target = target.clone();
        if let Some(project) = self.agents.project.clone() {
            project.update(cx, |p, cx| {
                p.change_thread(target.clone(), ThreadChange::Rename(title), cx)
            });
        }
        self.agents.rename_thread = None;
        self.focus_thread_composer(&target.0, window, cx);
        cx.notify();
    }

    fn confirm_fork_conversation(
        &mut self,
        target: &ThreadId,
        through_turn: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(project), Some(branch)) = (self.agents.project.clone(), self.branch_id()) else {
            return;
        };
        let Some(source) = project.read(cx).thread(&target.0) else {
            return;
        };
        let Some(agent) = self.agent_config(cx) else {
            crate::appearance::open_agent_settings(cx);
            return;
        };
        let change = source.agent != agent;
        let provider = configured_agent_name(&agent);
        let previous = configured_agent_name(&source.agent);
        let notice = if previous != provider {
            format!("The agent connection will change from {previous} to {provider}. ")
        } else if change {
            format!("This conversation will use a different connection for {provider}. ")
        } else {
            String::new()
        };
        let detail = format!(
            "{notice}Copy completed questions and replies through this reply to {}. When you send a message, the provider configured for {provider} will receive this text, including any private data in it. The app does not copy attachments or permissions. The new conversation starts in Ask with Turbo off.",
            self.branch_title().unwrap_or("this branch"),
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            if change {
                "Share earlier messages with another agent?"
            } else {
                "Fork conversation here?"
            },
            Some(&detail),
            &["Fork conversation", "Cancel"],
            cx,
        );
        let request = ConversationFork {
            thread: target.0.clone(),
            through_turn: through_turn.into(),
            branch: branch.to_owned(),
            agent,
            confirm_provider_change: change,
        };
        cx.spawn_in(window, async move |weak, cx| {
            if answer.await.ok() != Some(0) {
                return;
            }
            let _ = weak.update_in(cx, |notebook, window, cx| {
                if notebook.agents.project.as_ref() == Some(&project)
                    && notebook.branch_id() == Some(request.branch.as_str())
                {
                    notebook.agents.branch_policy = Some(Default::default());
                    notebook.agents.runtime_context = Default::default();
                    let owner = window.window_handle().window_id();
                    project.update(cx, |p, cx| p.fork(request, owner, cx));
                }
            });
        })
        .detach();
    }

    fn confirm_delete_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(project), Some(target)) =
            (self.agents.project.clone(), self.agents.selected.clone())
        else {
            return;
        };
        let p = project.read(cx);
        let Some(thread) = p.thread(&target.0).filter(|_| !p.busy(&target)) else {
            return;
        };
        let detail = format!(
            "Delete “{}” and its message history?",
            thread_title(thread, p.live.get(&target))
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            "Delete thread?",
            Some(&detail),
            &["Delete thread", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            if answer.await.ok() != Some(0) {
                return;
            }
            let _ = weak.update_in(cx, |notebook, _, cx| {
                if notebook.agents.project.as_ref() == Some(&project) {
                    project.update(cx, |p, cx| {
                        p.change_thread(target, ThreadChange::Delete, cx)
                    });
                }
            });
        })
        .detach();
    }

    fn live_controls(
        &self,
        project: &Entity<Project>,
        target: &ThreadId,
        permissions: Vec<Permission>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !permissions.is_empty() {
            let mut view = stack();
            let colors = Colors::from(cx);
            let target = target.clone();
            for (i, permission) in permissions.into_iter().enumerate() {
                let Permission { id, title, choices } = permission;
                let mut options = row();
                for (j, (option, title)) in choices
                    .into_iter()
                    .map(|(v, l)| (Some(v), l))
                    .chain(std::iter::once((None, "Dismiss".into())))
                    .enumerate()
                {
                    let p = project.clone();
                    let k = target.clone();
                    let thread = target.clone();
                    let notebook = cx.weak_entity();
                    let r = id.clone();
                    let request = SharedString::from(format!("{}:{id}", target.0));
                    let focus = window.use_keyed_state(
                        (ElementId::from(("permission-focus", j)), request.clone()),
                        cx,
                        |_, cx| PermissionFocus {
                            handle: cx.focus_handle(),
                            focused: std::cell::Cell::new(false),
                        },
                    );
                    options = options.child(
                        div()
                            .child(
                                decision_button(
                                    (ElementId::from(("permission", j)), request),
                                    title,
                                    move |_, _, cx| {
                                        p.update(cx, |p, cx| {
                                            p.answer(&k, &r, option.as_deref(), cx)
                                        })
                                    },
                                    cx,
                                )
                                .track_focus(&focus.read(cx).handle)
                                .secondary(),
                            )
                            .on_children_prepainted(move |bounds, w, cx| {
                                let focus = focus.read(cx);
                                let focused = focus.handle.is_focused(w);
                                let was_focused = focus.focused.replace(focused);
                                if !focused || was_focused {
                                    return;
                                }
                                let viewport = w.content_mask().bounds;
                                let button = bounds[0];
                                let distance = (button.top() - viewport.top() - px(2.)).min(px(0.))
                                    + (button.bottom() - viewport.bottom() + px(2.)).max(px(0.));
                                if distance == px(0.) {
                                    return;
                                }
                                let notebook = notebook.clone();
                                let thread = thread.clone();
                                w.defer(cx, move |w, cx| {
                                    if let Some(book) = notebook.upgrade()
                                        && let Some(conversation) =
                                            book.read(cx).agents.conversations.get(&thread)
                                    {
                                        conversation.scroll_to_reveal(distance);
                                        w.refresh();
                                    }
                                });
                            }),
                    );
                }
                view = view.child(
                    stack()
                        .p_2()
                        .rounded(px(9.))
                        .bg(colors.warning.opacity(0.08))
                        .border_1()
                        .border_color(colors.warning)
                        .child(
                            div()
                                .text_size(agent_text_size(12., cx))
                                .text_color(colors.warning)
                                .child("Permission needed"),
                        )
                        .child(
                            div()
                                .id(("permission-title", i))
                                .role(Role::Label)
                                .aria_label(title.clone())
                                .test_support()
                                .text_size(agent_text_size(13., cx))
                                .child(title),
                        )
                        .child(options),
                );
            }
            return Some(view);
        }
        None
    }

    fn current_composer(&self) -> Option<&Entity<TextareaState>> {
        match &self.agents.selected {
            Some(target) => self
                .agents
                .thread_prompt
                .as_ref()
                .filter(|_| self.agents.composer_thread.as_ref() == Some(&target.0)),
            None => self.agents.draft.as_ref(),
        }
    }

    pub(super) fn ensure_thread_composer(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if self.agents.composer_thread.as_deref() != Some(id) {
            if let (Some(old), Some(input)) = (
                self.agents.composer_thread.take(),
                self.agents.thread_prompt.take(),
            ) {
                self.agents.composers.insert(old, input);
            }
            self.agents.thread_prompt = Some(
                self.agents
                    .composers
                    .remove(id)
                    .unwrap_or_else(|| prompt("Message this agent…", window, cx)),
            );
            self.agents.composer_thread = Some(id.to_owned());
            self.refresh_runtime_context(window, cx);
        }
        self.agents
            .thread_prompt
            .as_ref()
            .expect("thread composer was initialized")
            .clone()
    }

    pub(super) fn focus_thread_composer(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_thread_composer(id, window, cx);
        input.read(cx).focus_handle(cx).focus(window, cx);
    }

    pub(super) fn conversation_turns<'a>(project: &'a Project, target: &ThreadId) -> Turns<'a> {
        let saved = project
            .thread(&target.0)
            .map_or(&[][..], |thread| thread.turns.as_slice());
        Turns::new(saved, project.live.get(target))
    }

    pub(super) fn render_conversation_turn(
        &mut self,
        project: &Entity<Project>,
        target: &ThreadId,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(turn) = Self::conversation_turns(project.read(cx), target).get(index) else {
            return div().into_any_element();
        };
        let id = turn.id().to_owned();
        let revision = turn.revision();
        let (prompt, context, text, status, activity, links, actor, permissions) = match turn {
            Turn::Saved(turn) => (
                &turn.prompt,
                &turn.context,
                &turn.response,
                &turn.status,
                &turn.activity,
                &turn.links,
                Some(turn.actor.as_str()),
                Vec::new(),
            ),
            Turn::Live(turn) => (
                &turn.prompt,
                &turn.context,
                &turn.text,
                &turn.status,
                &turn.activity,
                &turn.links,
                None,
                if turn.status == TurnStatus::Running && !turn.cancel_requested {
                    turn.permissions.clone()
                } else {
                    Vec::new()
                },
            ),
        };
        let colors = Colors::from(cx);
        let mut item = stack()
            .flex_none()
            .w_full()
            .min_h(px(46.))
            .pr_3()
            .border_b_1()
            .border_color(colors.border)
            .py_2()
            .text_sm()
            .child(
                div()
                    .rounded(px(12.))
                    .px_3()
                    .py_2()
                    .bg(colors.accent.opacity(if colors.dark { 0.16 } else { 0.10 }))
                    .text_color(colors.foreground)
                    .child(prompt.clone()),
            )
            .children((!context.attachments.is_empty()).then(|| {
                stack().children(context.attachments.iter().enumerate().map(
                    |(attachment_index, attachment)| {
                        self.attachment_control(
                            AttachmentPosition::Message {
                                target: target.clone(),
                                row: index,
                                turn: id.clone(),
                            },
                            attachment_index,
                            attachment,
                            cx,
                        )
                    },
                ))
            }));
        let show_footer = !matches!(turn, Turn::Live(turn) if turn.status == TurnStatus::Running && turn.provider_started.is_some());
        let connection_disconnected = matches!(
            turn,
            Turn::Live(live)
                if live.status == TurnStatus::Running
                    && matches!(live.connection_state, crate::agent_ui::ConnectionState::Disconnected(_))
        );
        let needs_manual_reconnect = matches!(
            turn,
            Turn::Live(live)
                if live.status == TurnStatus::Running
                    && live.manual_reconnect
                    && !live.unsaved
        );
        let status_label = match turn {
            Turn::Live(live) if live.cancel_requested && live.status == TurnStatus::Running => {
                "Cancelling…".into()
            }
            Turn::Live(live)
                if live.status == TurnStatus::Running
                    && matches!(
                        live.connection_state,
                        crate::agent_ui::ConnectionState::Reconnecting
                    ) =>
            {
                "Reconnecting to agent…".into()
            }
            Turn::Live(live) if live.status == TurnStatus::Running => {
                match &live.connection_state {
                    crate::agent_ui::ConnectionState::Disconnected(reason) => reason.clone(),
                    _ => activity.last().map_or_else(
                        || status_text(status),
                        |last| controls::activity_caption(last).to_owned(),
                    ),
                }
            }
            _ if *status == TurnStatus::Running => activity.last().map_or_else(
                || status_text(status),
                |last| controls::activity_caption(last).to_owned(),
            ),
            _ => status_text(status),
        };
        let retained_activity = (!activity.is_empty()).then(|| {
            let turn = id.clone();
            let expanded = self
                .agents
                .conversations
                .get(target)
                .is_some_and(|view| view.activity_open(&turn));
            let thread = target.clone();
            let header = if expanded {
                "Hide agent activity".into()
            } else {
                format!("Agent activity ({})", activity.len())
            };
            let mut log = stack().child(row().child(action(
                "toggle-agent-activity",
                header,
                move |n, _, cx| {
                    if let Some(view) = n.agents.conversations.get_mut(&thread) {
                        view.toggle(conversation::Section::Activity, &turn, index);
                    }
                    if let Some(detail) = &n.agents.detail {
                        detail.update(cx, |_, cx| cx.notify());
                    }
                },
                cx,
            )));
            if expanded {
                log = log.child(
                    stack()
                        .id("agent-activity-log")
                        .max_h(px(144.))
                        .overflow_y_scroll()
                        .children(activity.iter().map(|text| {
                            div()
                                .text_xs()
                                .text_color(colors.muted)
                                .child(activity_label(text))
                        })),
                );
            }
            log
        });
        let receipts = (!links.is_empty()).then(|| self.links_view(&id, context, actor, links, cx));
        let running = *status == TurnStatus::Running;
        let can_fork = self.branch_id().is_some() && *status == TurnStatus::Complete;
        let experiments: Vec<_> = links
            .iter()
            .filter_map(|link| {
                let result = self.conversation_experiment(context, actor, link)?;
                Some(experiments::Experiment {
                    result,
                    chart: link.interactive_chart == Some(true),
                })
            })
            .collect();
        let status_color = if connection_disconnected {
            colors.warning
        } else if running {
            colors.accent
        } else if matches!(status, TurnStatus::Failed(_)) {
            cx.theme().danger
        } else {
            colors.muted
        };
        if !text.is_empty() {
            let conversation = self
                .agents
                .conversations
                .get_mut(target)
                .expect("conversation exists");
            let body = if running {
                let change = conversation.text_change(&id, revision, text);
                conversation.stream_reply(index, &id, revision, change, window, cx)
            } else if let Some(body) =
                conversation.cached_markdown(index, &id, revision, text, colors, cx)
            {
                body
            } else {
                let source = SharedString::from(text.clone());
                conversation.prepare_markdown(index, &id, revision, source, window, cx)
            };
            item = item.child(body);
        }
        let evidence = self.experiment_evidence(target, &id, index, &experiments, window, cx);
        let controls = self.live_controls(project, target, permissions, window, cx);
        let fork = can_fork.then(|| {
            let target = target.clone();
            let turn = id.clone();
            action(
                ("fork-conversation", index),
                "Fork conversation…",
                move |n, w, cx| n.confirm_fork_conversation(&target, &turn, w, cx),
                cx,
            )
            .disabled(project.read(cx).creating)
        });
        let reconnect = needs_manual_reconnect.then(|| {
            let project = project.clone();
            let target = target.clone();
            action(
                ("agent-reconnect", index),
                "Reconnect",
                move |_, _, cx| project.update(cx, |p, cx| p.reconnect(&target, cx)),
                cx,
            )
            .secondary()
        });
        let footer = if show_footer {
            Some(
                row()
                    .child(div().text_xs().text_color(status_color).child(status_label))
                    .children(reconnect)
                    .children(fork),
            )
        } else {
            reconnect.map(|button| {
                row()
                    .child(div().text_xs().text_color(status_color).child(status_label))
                    .child(button)
            })
        };
        item.children(evidence)
            .id((ElementId::from("agent-turn"), SharedString::from(id)))
            .role(Role::ListItem)
            .children(retained_activity)
            .children(footer)
            .children(receipts)
            .children(controls)
            .into_any_element()
    }

    pub(crate) fn render_threads(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.bind_project(window, cx);
        let colors = Colors::from(cx);
        let short = short_agent_pane(window);
        let mut pane = stack()
            .flex_1()
            .min_h_0()
            .w_full()
            .p(px(if short { 8. } else { 12. }))
            .text_sm()
            .text_color(colors.foreground);

        let Some(project) = self.agents.project.clone() else {
            return pane
                .children(self.review_card(window, cx))
                .child(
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
                                .child(Icon::new(IconName::FolderOpen).xsmall()),
                        )
                        .child(div().text_xs().text_color(colors.muted).child("No folder"))
                        .child(
                            action(
                                "threads-open-folder",
                                "Open folder…",
                                Self::pick_project,
                                cx,
                            )
                            .secondary(),
                        ),
                )
                .into_any_element();
        };
        let weak = cx.weak_entity();
        let history = project.clone();
        let p = project.read(cx);
        let actions = row()
            .flex_nowrap()
            .flex_shrink_0()
            .child(
                Button::new("agent-history")
                    .small()
                    .ghost()
                    .icon(IconName::Clock)
                    .accessibility_label("Recent conversations")
                    .tooltip("Recent conversations")
                    .disabled(p.threads.is_empty())
                    .dropdown_menu(move |mut menu, _, cx| {
                        let history = history.read(cx);
                        for thread in history.threads.iter().take(12) {
                            let target = ThreadId(thread.id.clone());
                            let title = thread_title(thread, history.live.get(&target));
                            let book = weak.clone();
                            menu =
                                menu.item(PopupMenuItem::new(title).on_click(move |_, w, cx| {
                                    let _ = book.update(cx, |n, cx| {
                                        n.activate_agent(target.clone(), w, cx)
                                    });
                                }));
                        }
                        let book = weak.clone();
                        menu.item(PopupMenuItem::new("All conversations…").on_click(
                            move |_, w, cx| {
                                let _ = book.update(cx, |n, cx| n.show_conversations(w, cx));
                            },
                        ))
                    }),
            )
            .child(self.agent_picker("agent-new-thread", true, self.agent_config(cx), cx));
        let actions = if short && self.agents.selected.is_some() {
            Some(actions)
        } else {
            pane = pane.child(
                row()
                    .flex_nowrap()
                    .child(Icon::new(IconName::Bot).small().text_color(colors.accent))
                    .child(
                        div()
                            .flex_1()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Turbobook Agent"),
                    )
                    .child(actions),
            );
            None
        };
        if let Some(error) = &project.read(cx).error {
            let p = project.clone();
            pane = pane.child(
                row()
                    .flex_nowrap()
                    .items_start()
                    .p_2()
                    .rounded(px(9.))
                    .bg(colors.warning.opacity(0.08))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(colors.warning)
                            .child(error.clone()),
                    )
                    .child(
                        action(
                            "dismiss-thread-notice",
                            "×",
                            move |_, _, cx| {
                                p.update(cx, |state, cx| {
                                    state.error = None;
                                    cx.emit(ProjectEvent::Catalog);
                                });
                            },
                            cx,
                        )
                        .accessibility_label("Dismiss thread notice"),
                    ),
            );
        }
        let Some(target) = self.agents.selected.clone() else {
            let review_banner = match self.review_dock(window, cx) {
                Some(controls::ReviewDock::Card(card)) => {
                    return pane.child(div().flex_1()).child(card).into_any_element();
                }
                Some(controls::ReviewDock::CardWithBanner { card, banner }) => {
                    return pane
                        .child(div().flex_1())
                        .child(banner)
                        .child(card)
                        .into_any_element();
                }
                Some(controls::ReviewDock::Banner(banner)) => Some(banner),
                None => None,
            };
            if self.agents.draft.is_none() {
                self.agents.draft = Some(prompt("Ask about your notebook…", window, cx));
                self.refresh_runtime_context(window, cx);
            }
            let input = self.agents.draft.as_ref().expect("initialized draft");
            pane = pane
                .child(self.agent_welcome(colors, cx))
                .children(review_banner)
                .child(self.composer(
                    input,
                    Composer::Draft,
                    self.source_controls(&project, None, cx),
                    window,
                    cx,
                ));
            return pane.into_any_element();
        };
        self.render_thread(pane, &project, &target, actions, window, cx)
    }

    fn agent_welcome(&self, colors: Colors, cx: &Context<Self>) -> Div {
        stack()
            .flex_1()
            .min_h_0()
            .justify_center()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .child("Start with a cell"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(colors.muted)
                    .child("Share the selected code with your agent."),
            )
            .child(
                action(
                    "ask-selected",
                    "Ask about this cell   ⌘K",
                    Self::ask_active_agent,
                    cx,
                )
                .secondary(),
            )
    }

    fn render_thread(
        &mut self,
        pane: Div,
        project: &Entity<Project>,
        target: &ThreadId,
        actions: Option<Div>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = project.read(cx);
        let id = target.0.as_str();
        let Some(thread) = p.thread(id) else {
            return pane
                .children(actions)
                .child("This thread is unavailable.")
                .into_any_element();
        };
        let busy = p.busy(target);
        let live = p
            .live
            .get(target)
            .filter(|turn| turn.status == TurnStatus::Running);
        let running = live.map(|turn| turn.cancel_requested);
        let progress = live.and_then(|turn| {
            let pending = self.agents.pending_reviews.iter().any(|review| {
                turn.id.as_deref() == Some(review.item.turn.as_str()) && review.decision.is_none()
            });
            progress::bar(turn, pending)
        });
        let title = thread_title(thread, p.live.get(target));
        let agent_name = configured_agent_name(&thread.agent);
        let source = thread
            .origin()
            .and_then(|context| {
                Some(NotebookLink {
                    notebook: context.notebook.clone(),
                    session: context.session.clone()?,
                    cell: context.cell.clone(),
                    revision: context.revision,
                    edit: None,
                    run: None,
                    interactive_chart: None,
                })
            })
            .map(|link| {
                let label = self.link_label(&link, thread.origin(), cx);
                action(
                    "thread-origin",
                    label,
                    move |n, w, cx| n.follow_link(link.clone(), w, cx),
                    cx,
                )
            });
        let retry = !busy
            && thread
                .turns
                .last()
                .is_some_and(|t| matches!(t.status, TurnStatus::NeedsNewSession(_)));
        let empty = Self::conversation_turns(p, target).len() == 0;
        let attachments = self.source_controls(project, Some(target), cx);
        let (review_card, review_banner) = match self.review_dock(window, cx) {
            Some(controls::ReviewDock::Card(card)) => (Some(card), None),
            Some(controls::ReviewDock::Banner(banner)) => (None, Some(banner)),
            Some(controls::ReviewDock::CardWithBanner { card, banner }) => {
                (Some(card), Some(banner))
            }
            None => (None, None),
        };
        let short = short_agent_pane(window);
        let body = if empty {
            review_card
                .is_none()
                .then(|| self.agent_welcome(Colors::from(cx), cx).into_any_element())
        } else {
            let min_height = px(if short && review_card.is_some() {
                0.
            } else {
                56.
            });
            Some(self.conversation_view(target, project, window, cx, min_height))
        };
        let input = self.ensure_thread_composer(id, window, cx);
        let colors = Colors::from(cx);
        let rename = self
            .agents
            .rename_thread
            .as_ref()
            .filter(|(id, _)| id == target);
        let header = if let Some((target, input)) = rename {
            let id = target.0.clone();
            stack()
                .child(
                    Input::new(input)
                        .bg(colors.ink(0.04))
                        .aria_label("Thread name"),
                )
                .capture_action(cx.listener(|n, _: &Enter, w, cx| {
                    cx.stop_propagation();
                    n.save_thread_name(w, cx);
                }))
                .child(
                    row()
                        .child(
                            action("save-thread-name", "Save name", Self::save_thread_name, cx)
                                .primary(),
                        )
                        .child(action(
                            "cancel-rename",
                            "Cancel",
                            move |n, w, cx| {
                                n.agents.rename_thread = None;
                                n.focus_thread_composer(&id, w, cx);
                                cx.notify();
                            },
                            cx,
                        ))
                        .children(actions),
                )
        } else {
            let weak = cx.weak_entity();
            row()
                .flex_nowrap()
                .child(
                    div()
                        .id("selected-thread-title")
                        .role(Role::Heading)
                        .flex_1()
                        .min_w_0()
                        .text_size(agent_text_size(13., cx))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .truncate()
                        .child(title),
                )
                .children(
                    self.agents
                        .conversations
                        .get(target)
                        .and_then(|view| view.latest_button(cx)),
                )
                .children(actions)
                .child(
                    Button::new("thread-actions")
                        .small()
                        .ghost()
                        .label("…")
                        .accessibility_label("Thread actions")
                        .disabled(busy)
                        .dropdown_menu(move |menu, _, _| {
                            let rename = weak.clone();
                            let delete = weak.clone();
                            menu.item(PopupMenuItem::new("Rename thread…").on_click(
                                move |_, window, cx| {
                                    let _ = rename
                                        .update(cx, |n, cx| n.begin_rename_thread(window, cx));
                                },
                            ))
                            .item(
                                PopupMenuItem::new("Delete thread…").on_click(
                                    move |_, window, cx| {
                                        let _ = delete.update(cx, |n, cx| {
                                            n.confirm_delete_thread(window, cx)
                                        });
                                    },
                                ),
                            )
                        }),
                )
        };
        // A review replaces the composer, including its Stop button.
        let stop = running
            .filter(|_| review_card.is_some())
            .map(|stopping| composer::stop(project, target, stopping, cx));
        let composer_dock = review_card.unwrap_or_else(|| {
            self.composer(
                &input,
                Composer::Reply {
                    target,
                    project,
                    running,
                    busy,
                },
                attachments,
                window,
                cx,
            )
            .into_any_element()
        });
        pane.child(
            stack()
                .gap_1()
                .pb(px(if short { 4. } else { 8. }))
                .border_b_1()
                .border_color(colors.hairline())
                .child(header.children(stop))
                .children((!short || source.is_some()).then(|| {
                    row()
                        .gap_1()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded_full()
                                .bg(colors.ink(0.06))
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(agent_name),
                        )
                        .children(source)
                }))
                .children(progress),
        )
        .children(body)
        .children(retry.then(|| {
            stack()
                .child(
                    div()
                        .text_xs()
                        .child("The agent will start without earlier messages."),
                )
                .child(
                    row().child(
                        action(
                            "agent-continue",
                            "Resend message",
                            |n, w, cx| n.send_thread(true, w, cx),
                            cx,
                        )
                        .secondary(),
                    ),
                )
        }))
        .children(review_banner)
        .child(composer_dock)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent_runtime::ThreadStore, preferences::AdapterConfig};
    use gpui_kit::{TestAppContext, size};

    #[gpui_kit::test]
    fn changing_agent_discloses_the_recipient_before_a_fork(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = |name: &str| AdapterConfig {
            cli: None,
            executable: root.join(name),
            arguments: vec![],
        };
        let source = store.create("Original", adapter("codex")).unwrap();
        let project = cx.new(|_| Project::with_store(root.clone(), store.clone()));
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.agents.binding_attempted = true;
            book.set_agent_project(Some(project), window, cx);
            book.agents.choice = Some(adapter("claude"));
            book.branches.attached = Some(turbobook::branches::BranchInfo {
                id: "child".into(),
                name: "Trial".into(),
                parent: Some("original".into()),
                checkpoint: Some("saved".into()),
                inherited: 1,
                path: None,
                session: Some("session".into()),
                available: true,
                last_run: None,
                compute: "Local".into(),
            });
            book
        });
        window
            .update(cx, |book, window, cx| {
                book.confirm_fork_conversation(&ThreadId(source.id), "selected", window, cx);
            })
            .unwrap();
        let (title, detail) = cx.pending_prompt().unwrap();
        assert!(title.contains("another agent"));
        assert!(detail.contains("from Codex to Claude Code"));
        assert!(detail.contains("provider configured for Claude Code"));
        assert!(detail.contains("private data"));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[gpui_kit::test]
    fn rename_and_confirmed_deletion_update_two_windows(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let thread = store
            .create(
                "Original",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let project = cx.new(|_| Project::with_store(root, store.clone()));
        let target = ThreadId(thread.id.clone());
        let windows: Vec<_> = (0..2)
            .map(|_| {
                cx.open_window(size(px(850.), px(600.)), |window, cx| {
                    let mut notebook = Notebook::unconnected(None, cx);
                    notebook.agents.binding_attempted = true;
                    notebook.set_agent_project(Some(project.clone()), window, cx);
                    notebook.select_agent(target.clone(), window, cx);
                    notebook
                })
            })
            .collect();
        windows[0]
            .update(cx, |notebook, window, cx| {
                notebook.begin_rename_thread(window, cx);
                let (_, input) = notebook.agents.rename_thread.as_ref().unwrap();
                input.update(cx, |input, cx| {
                    input.set_value("Regression results", window, cx)
                });
                notebook.save_thread_name(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        for window in &windows {
            window
                .update(cx, |notebook, _, cx| {
                    assert_eq!(notebook.agents.selected.as_ref(), Some(&target));
                    let p = project.read(cx);
                    assert_eq!(
                        thread_title(p.thread(&thread.id).unwrap(), None),
                        "Regression results"
                    );
                })
                .unwrap();
        }
        for answer in ["Cancel", "Delete thread"] {
            windows[0]
                .update(cx, |notebook, window, cx| {
                    notebook.confirm_delete_thread(window, cx);
                })
                .unwrap();
            assert_eq!(cx.pending_prompt().unwrap().0, "Delete thread?");
            cx.simulate_prompt_answer(answer);
            cx.run_until_parked();
            assert_eq!(store.list().unwrap().is_empty(), answer == "Delete thread");
        }
        for window in &windows {
            window
                .update(cx, |notebook, _, _| {
                    assert!(notebook.agents.selected.is_none());
                })
                .unwrap();
        }
    }

    #[gpui_kit::test]
    fn attachment_keeps_its_revision_when_the_cell_changes(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let path = PathBuf::from("/fixtures/book.tb");
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(Some(path.clone()), cx);
            let mut state = crate::notebook::tests::state(2, "x = 2");
            state.path = Some(path);
            notebook.receive(state, window, cx);
            notebook
        });
        window
            .update(cx, |book, window, cx| {
                let attachment = Attachment {
                    uri: "file:///fixtures/book.tb#cell=cell&revision=1".into(),
                    title: "book.tb · Cell 1 · r1".into(),
                    text: "x = 1".into(),
                    session: Some(book.state.as_ref().unwrap().id.clone()),
                };
                assert_eq!(
                    book.attachment_label(&attachment, None, cx).text(),
                    "book.tb · Cell 1 · Revision 1 · Newer source available"
                );
                let mut updated = book.state.as_ref().unwrap().clone();
                updated.cells.clear();
                updated.revision += 1;
                book.receive(updated, window, cx);
                assert_eq!(
                    book.attachment_label(&attachment, None, cx).text(),
                    "book.tb · Cell 1 · Revision 1 · Cell deleted"
                );
                assert_eq!(attachment.text, "x = 1");
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn captured_sources_report_a_reopened_notebook_and_unknown_legacy_sessions(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let path = PathBuf::from("/fixtures/book.tb");
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(Some(path.clone()), cx);
            let mut state = crate::notebook::tests::state(1, "reopened source");
            state.path = Some(path.clone());
            state.id = "reopened".into();
            notebook.receive(state, window, cx);
            notebook
        });
        window
            .update(cx, |book, _, cx| {
                for fragment in ["revision=1", "cell=cell&revision=2"] {
                    let mut source = Attachment {
                        uri: format!("file:///fixtures/book.tb#{fragment}"),
                        title: "book.tb".into(),
                        text: "captured source".into(),
                        session: Some("old-session".into()),
                    };
                    assert!(
                        book.attachment_label(&source, None, cx)
                            .text()
                            .ends_with("From a different Python session")
                    );

                    source.session = None;
                    assert!(
                        book.attachment_label(&source, None, cx)
                            .text()
                            .ends_with("Original Python session unknown")
                    );
                    let context = TurnContext {
                        notebook: Some(path.clone()),
                        session: Some("old-session".into()),
                        ..Default::default()
                    };
                    assert!(
                        book.attachment_label(&source, Some(&context), cx)
                            .text()
                            .ends_with("From a different Python session")
                    );
                }
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn code_block_replace_and_insert_plan_target_active_cell_and_sql_kind(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(None, cx);
            notebook.receive(crate::notebook::tests::state(1, "x = 1"), window, cx);
            notebook.enter_now("cell", false, false, window, cx);
            notebook
        });

        window
            .update(cx, |book, window, cx| {
                book.replace_active_cell_with_code("x = 42\nprint(x)".into(), window, cx);
                assert_eq!(
                    book.fields["cell"].input.read(cx).value().as_ref(),
                    "x = 42\nprint(x)"
                );

                let (py_idx, py_sub) = book.plan_insert_code_below("y = 2".into(), Some("python"));
                assert_eq!(py_idx, 1);
                assert_eq!(
                    py_sub,
                    CellSubmission::Add {
                        kind: CellKind::Code,
                        source: "y = 2".into(),
                        index: Some(1),
                        run: None,
                    }
                );

                let (sql_idx, sql_sub) =
                    book.plan_insert_code_below("SELECT * FROM users".into(), Some("sql"));
                assert_eq!(sql_idx, 1);
                assert_eq!(
                    sql_sub,
                    CellSubmission::Add {
                        kind: CellKind::Sql,
                        source: "SELECT * FROM users".into(),
                        index: Some(1),
                        run: None,
                    }
                );

                book.insert_code_below_active_cell(
                    "SELECT 1".into(),
                    Some("sql".into()),
                    window,
                    cx,
                );
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|msg| msg.contains("Reconnect"))
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn insert_code_below_clamps_past_inherited_branch_cells(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = crate::notebook::tests::state(1, "base = 1");
            let mut second = snapshot.cells[0].clone();
            second.id = "inh-2".into();
            second.source = "inh = 2".into();
            let mut third = snapshot.cells[0].clone();
            third.id = "edit-3".into();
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
            book.select_cell_command_mode("cell", window, cx);
            book
        });
        window
            .update(cx, |book, _, _| {
                // Active cell is row 0 (inherited); row 0 + 1 = 1 is still inherited (< 2), so clamp to 2.
                let (idx, _) = book.plan_insert_code_below("z = 3".into(), Some("python"));
                assert_eq!(idx, 2);

                book.active = "edit-3".into();
                let (idx_after_editable, _) =
                    book.plan_insert_code_below("w = 4".into(), Some("python"));
                assert_eq!(idx_after_editable, 3);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn disconnected_explore_send_preserves_draft_and_attachments(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let project = cx.new(|_| Project::with_threads("/proj".into(), vec![]));
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut book = Notebook::unconnected(Some("/proj/book.tb".into()), cx);
            book.agents.bound_path = Some("/proj/book.tb".into());
            book.agents.binding_attempted = true;
            book.set_agent_project(Some(project), window, cx);
            book.agents.branch_policy = Some(turbobook::guided::Policy {
                mode: turbobook::guided::Mode::Explore,
                ..Default::default()
            });
            book.agents.choice = Some(AdapterConfig {
                cli: Some(turbobook::agent_runtime::CliAgent::Codex),
                executable: "/usr/bin/false".into(),
                arguments: vec![],
            });
            let draft = prompt("Ask…", window, cx);
            draft.update(cx, |state, cx| state.set_value("Inspect df", window, cx));
            book.agents.draft = Some(draft);
            book.agents.draft_sources.push(DraftSource {
                cells: 1,
                capture: Attachment {
                    uri: "file:///proj/book.tb#cell=c1&revision=1".into(),
                    title: "Cell 1".into(),
                    text: "x = 1".into(),
                    session: Some("sess".into()),
                },
            });
            book
        });
        window
            .update(cx, |book, window, cx| {
                book.send_thread(false, window, cx);
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|msg| msg.contains("Reconnect"))
                );
                assert_eq!(
                    book.agents
                        .draft
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .value()
                        .as_ref(),
                    "Inspect df"
                );
                assert_eq!(book.agents.draft_sources.len(), 1);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn reconnect_action_stays_visible_after_cli_provider_progress(cx: &mut TestAppContext) {
        use crate::{
            agent_runtime::{AgentThread, ProviderPhase},
            agent_ui::{ConnectionState, LiveTurn},
        };
        use gpui_kit::base::test_support::snapshots;
        use std::time::{Duration, SystemTime};

        cx.update(gpui_kit::init);
        let target = ThreadId("cli-reconnect-thread".into());
        let project = cx.new(|_| {
            Project::with_threads(
                PathBuf::from("/test-project"),
                vec![AgentThread {
                    id: target.0.clone(),
                    title: "CLI reconnect".into(),
                    title_custom: false,
                    agent: AdapterConfig {
                        cli: Some(turbobook::agent_runtime::CliAgent::Codex),
                        executable: "/usr/bin/false".into(),
                        arguments: vec![],
                    },
                    turns: vec![],
                    session: None,
                    updated: 0,
                }],
            )
        });
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.agents.binding_attempted = true;
            book.set_agent_project(Some(project.clone()), window, cx);
            book.select_agent(target.clone(), window, cx);
            book
        });

        let labels = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            window
                .update(cx, |_, win, _| {
                    snapshots(win)
                        .iter()
                        .filter_map(|e| e.label().map(str::to_owned))
                        .collect::<Vec<_>>()
                })
                .unwrap()
        };

        // 1. CLI provider progress event sets provider_started -> connected turn shows progress
        // bar and hides Reconnect while connected.
        project.update(cx, |p, cx| {
            let mut live = LiveTurn::fixture("turn-cli", "Analyze table");
            live.provider_started = Some(SystemTime::now() - Duration::from_secs(42));
            live.provider_phase = Some(ProviderPhase::Preparing { step: 1 });
            p.live.insert(target.clone(), live);
            p.turn_changed(&target, true, cx);
        });
        let connected = labels(cx);
        assert!(connected.iter().any(|s| s == "Agent · Preparing step 1"));
        assert!(
            !connected.iter().any(|s| s == "Reconnect"),
            "connected turn must not show Reconnect"
        );

        // 2. Host dies and manual_reconnect becomes true while provider_started is STILL Some:
        // the Reconnect action MUST be rendered independently of the progress footer condition!
        project.update(cx, |p, cx| {
            let live = p.live.get_mut(&target).unwrap();
            live.connection_state = ConnectionState::Disconnected(
                "The host agent is no longer running. Reconnect to check its status.".into(),
            );
            live.manual_reconnect = true;
            p.turn_changed(&target, true, cx);
        });
        let disconnected = labels(cx);
        assert!(
            disconnected.iter().any(|s| s == "Reconnect"),
            "Reconnect button MUST stay visible after CLI provider progress event, got labels: {disconnected:?}"
        );
        assert!(
            disconnected
                .iter()
                .any(|s| s == "Connection lost — reconnect to check status"),
            "sticky progress bar should also report reconnect status, got labels: {disconnected:?}"
        );
    }
}
