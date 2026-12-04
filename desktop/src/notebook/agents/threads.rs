use super::*;
use super::{
    conversation::{Turn, Turns},
    navigator::thread_title,
};
use crate::{
    agent_runtime::activity_label,
    agent_ui::{LiveTurn, ThreadChange, configured_agent_name},
};
use gpui_kit::{
    Role,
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
    Draft,
    Message { row: usize, turn: String },
}

struct AttachmentLabel<'a> {
    title: &'a str,
    details: Option<String>,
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
        let name = link
            .notebook
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let label = if link.edit.is_some() {
            "Review edit".into()
        } else if link.run.is_some() {
            "Inspect run".into()
        } else {
            link.cell.as_ref().map_or_else(
                || "Open notebook".into(),
                |id| {
                    self.open_notebook_for(&link.notebook, cx)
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
        target: &ThreadId,
        position: AttachmentPosition,
        index: usize,
        attachment: &Attachment,
        cx: &Context<Self>,
    ) -> Div {
        let target = target.clone();
        let uri = attachment.uri.clone();
        let session = attachment.session.clone();
        let label = if matches!(position, AttachmentPosition::Draft) {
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
                    AttachmentPosition::Draft => project
                        .attachments
                        .get(&target.0)
                        .and_then(|attachments| attachments.get(index))
                        .map(|source| (source, None)),
                    AttachmentPosition::Message { row, turn } => {
                        Self::conversation_turns(project, &target)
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
                        .title("Attached source")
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
            let Some(ThreadId(id)) = self.agents.selected.as_ref() else {
                return;
            };
            let Some(input) = self
                .agents
                .thread_prompt
                .as_ref()
                .filter(|_| self.agents.composer_thread.as_deref() == Some(id.as_str()))
            else {
                return;
            };
            if input.read(cx).value().trim().is_empty() {
                return;
            }
            if self.agents.runtime_context.enabled && self.needs_runtime_vars_refresh() {
                self.agents.runtime_context.pending_thread_send = Some(self.generation);
                self.fetch_runtime_vars_then(
                    Box::new(|this, window, cx| {
                        this.agents.runtime_context.pending_thread_send = None;
                        this.dispatch_thread_send(false, window, cx);
                    }),
                    window,
                    cx,
                );
                return;
            }
        }
        self.dispatch_thread_send(fresh, window, cx);
    }

    fn dispatch_thread_send(&mut self, fresh: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.agents.project.clone() else {
            return;
        };
        let Some(ThreadId(id)) = self.agents.selected.clone() else {
            return;
        };
        let target = ThreadId(id.clone());
        let p = project.read(cx);
        if p.busy(&target) {
            return;
        }
        let Some(thread) = p.thread(&id) else {
            return;
        };
        let config = thread.agent.clone();
        let retry = thread
            .turns
            .last()
            .filter(|t| matches!(t.status, TurnStatus::NeedsNewSession(_)));
        let (text, context) = if fresh {
            let Some(previous) = retry else { return };
            (previous.prompt.clone(), previous.context.clone())
        } else {
            let Some(input) = self
                .agents
                .thread_prompt
                .as_ref()
                .filter(|_| self.agents.composer_thread.as_deref() == Some(id.as_str()))
            else {
                return;
            };
            let text = input.read(cx).value().to_string();
            if text.trim().is_empty() {
                return;
            }
            let mut attachments = p.attachments.get(&id).cloned().unwrap_or_default();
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
                        .origin()
                        .and_then(|context| context.notebook.clone())
                        .or_else(|| self.path.clone()),
                    attachments,
                    ..Default::default()
                },
            )
        };
        let result = project.update(cx, |p, cx| {
            p.start(Some(id.clone()), config, text, context, fresh, cx)?;
            if !fresh && p.attachments.remove(&id).is_some() {
                p.turn_changed(&target, false, cx);
            }
            Ok::<_, anyhow::Error>(())
        });
        match result {
            Ok(()) if !fresh => {
                self.agents.thread_prompt = Some(prompt("Message this agent…", window, cx));
                self.focus_thread_composer(&id, window, cx);
            }
            Ok(()) => {}
            Err(e) => self.message = Some(e.to_string()),
        }
        cx.notify();
    }

    fn attach_context(&mut self, whole: bool, cx: &mut Context<Self>) {
        let Some(project) = self.agents.project.clone() else {
            return;
        };
        let Some(ThreadId(id)) = self.agents.selected.clone() else {
            return;
        };
        let Some(path) = &self.path else {
            self.message = Some("Save the notebook before attaching it.".into());
            cx.notify();
            return;
        };
        let attachment = if whole {
            let Some(state) = &self.state else { return };
            let Ok(mut uri) = url::Url::from_file_path(path) else {
                return;
            };
            uri.set_fragment(Some(&format!("revision={}", state.revision)));
            Attachment {
                uri: uri.to_string(),
                title: path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                text: format!(
                    "Notebook {} at shared revision {}. Use the notebook tools to inspect its cells.",
                    path.display(),
                    state.revision
                ),
                session: Some(state.id.clone()),
            }
        } else {
            let Some(context) = self.inline_context(&self.active, None) else {
                self.message = Some("Select an applied cell to attach its source.".into());
                cx.notify();
                return;
            };
            context.attachments.into_iter().next().unwrap()
        };
        project.update(cx, |p, cx| {
            let list = p.attachments.entry(id.clone()).or_default();
            if !list
                .iter()
                .any(|a| a.is_capture(&attachment.uri, attachment.session.as_deref()))
            {
                list.push(attachment);
                p.turn_changed(&ThreadId(id), false, cx);
            }
        });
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
            .map(|row| (row + 1).min(self.cell_count()))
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

    pub(super) fn create_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = Preferences::current(cx).adapter else {
            crate::appearance::open_agent_settings(cx);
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
        links: &[NotebookLink],
        cx: &Context<Self>,
    ) -> Div {
        let mut bar = row();
        for (i, link) in links.iter().enumerate() {
            let label = self.link_label(link, Some(context), cx);
            let link = link.clone();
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
                    n.follow_link(link.clone(), w, cx);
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
        live: &LiveTurn,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if live.status == TurnStatus::Running && !live.cancel_requested {
            let mut view = stack();
            let colors = Colors::from(cx);
            let permissions = live.permissions.clone();
            let target = target.clone();
            for (i, permission) in permissions.into_iter().enumerate() {
                let crate::agent_ui::Permission { id, title, choices } = permission;
                let mut options = row();
                for (j, (option, title)) in choices
                    .into_iter()
                    .map(|(v, l)| (Some(v), l))
                    .chain(std::iter::once((None, "Dismiss".into())))
                    .enumerate()
                {
                    let p = project.clone();
                    let k = target.clone();
                    let r = id.clone();
                    options = options.child(
                        action(
                            (
                                ElementId::from(("permission", i)),
                                SharedString::from(j.to_string()),
                            ),
                            title,
                            move |_, _, cx| {
                                p.update(cx, |p, cx| p.answer(&k, &r, option.as_deref(), cx))
                            },
                            cx,
                        )
                        .secondary(),
                    );
                }
                view = view.child(
                    stack()
                        .p_2()
                        .bg(colors.warning.opacity(0.08))
                        .border_1()
                        .border_color(colors.warning)
                        .child(div().text_color(colors.warning).child("Permission needed"))
                        .child(title)
                        .child(options),
                );
            }
            let p = project.clone();
            view = view.child(action(
                "agent-cancel",
                "Cancel request",
                move |_, _, cx| p.update(cx, |p, cx| p.cancel(&target, cx)),
                cx,
            ));
            return Some(view);
        }
        None
    }

    fn ensure_thread_composer(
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
        let project_data = project.read(cx);
        let Some(turn) = Self::conversation_turns(project_data, target).get(index) else {
            return div().into_any_element();
        };
        let id = turn.id().to_owned();
        let revision = turn.revision();
        let (prompt, context, text, status, activity, links, controls) = match turn {
            Turn::Saved(turn) => (
                &turn.prompt,
                &turn.context,
                &turn.response,
                &turn.status,
                &turn.activity,
                &turn.links,
                None,
            ),
            Turn::Live(turn) => (
                &turn.prompt,
                &turn.context,
                &turn.text,
                &turn.status,
                &turn.activity,
                &turn.links,
                self.live_controls(project, target, turn, cx),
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
            .child(div().text_color(colors.accent).child(prompt.clone()))
            .children((!context.attachments.is_empty()).then(|| {
                stack().children(context.attachments.iter().enumerate().map(
                    |(attachment_index, attachment)| {
                        self.attachment_control(
                            target,
                            AttachmentPosition::Message {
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
        let status_label = if matches!(turn, Turn::Live(turn) if turn.cancel_requested && turn.status == TurnStatus::Running)
        {
            "Cancelling…".into()
        } else {
            status_text(status)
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
                        view.toggle_activity(&turn, index);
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
        let receipts = (!links.is_empty()).then(|| self.links_view(&id, context, links, cx));
        let running = *status == TurnStatus::Running;
        let status_color = if matches!(status, TurnStatus::Failed(_)) {
            cx.theme().danger
        } else {
            colors.muted
        };
        if !text.is_empty() {
            let body = if running {
                SelectableText::new("live-agent-text", text.clone()).into_any_element()
            } else {
                let conversation = self
                    .agents
                    .conversations
                    .get_mut(target)
                    .expect("conversation exists");
                if let Some(body) =
                    conversation.cached_markdown(index, &id, revision, text, colors, cx)
                {
                    body
                } else {
                    let source = SharedString::from(text.clone());
                    conversation.prepare_markdown(index, &id, revision, source, window, cx)
                }
            };
            item = item.child(body);
        }
        item.id((ElementId::from("agent-turn"), SharedString::from(id)))
            .role(Role::ListItem)
            .children(retained_activity)
            .child(div().text_xs().text_color(status_color).child(status_label))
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
        let mut pane = stack()
            .flex_1()
            .min_h_0()
            .w_full()
            .p_3()
            .text_sm()
            .text_color(colors.foreground);
        let Some(project) = self.agents.project.clone() else {
            return pane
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
        if let Some(error) = &project.read(cx).error {
            let p = project.clone();
            pane = pane.child(
                row()
                    .flex_nowrap()
                    .items_start()
                    .p_2()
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
            let p = project.read(cx);
            if p.threads.is_empty() && p.live.is_empty() {
                let mut empty = div()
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
                            .border_1()
                            .border_color(colors.stroke())
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(colors.muted)
                            .child(Icon::new(IconName::Bot).xsmall()),
                    )
                    .child(div().text_xs().text_color(colors.muted).child("No threads"));
                if !p.creating {
                    empty = empty.child(
                        action(
                            "empty-new-thread",
                            "New thread",
                            |n, w, cx| n.create_thread(w, cx),
                            cx,
                        )
                        .primary(),
                    );
                }
                pane = pane.child(empty);
            } else {
                pane = pane.child(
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
                                .border_1()
                                .border_color(colors.stroke())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.muted)
                                .child(Icon::new(IconName::Bot).xsmall()),
                        )
                        .child(
                            action(
                                "threads-open-navigator",
                                "Projects (⌘B)",
                                Self::show_project_picker,
                                cx,
                            )
                            .secondary(),
                        ),
                );
            }
            return pane.into_any_element();
        };
        self.render_thread(pane, &project, &target, &target.0, window, cx)
    }

    fn render_thread(
        &mut self,
        pane: Div,
        project: &Entity<Project>,
        target: &ThreadId,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = project.read(cx);
        let Some(thread) = p.thread(id) else {
            return pane.child("This thread is unavailable.").into_any_element();
        };
        let busy = p.busy(target);
        let title = thread_title(thread, p.live.get(target));
        let agent_name = configured_agent_name(&thread.agent);
        let source = thread
            .origin()
            .and_then(|context| {
                Some(NotebookLink {
                    notebook: context.notebook.clone()?,
                    session: context.session.clone()?,
                    cell: context.cell.clone(),
                    revision: context.revision,
                    edit: None,
                    run: None,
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
        let mut attachments = stack();
        for (index, attachment) in p.attachments.get(id).into_iter().flatten().enumerate() {
            let uri = attachment.uri.clone();
            let session = attachment.session.clone();
            let id = id.to_owned();
            let project = project.clone();
            attachments = attachments.child(
                row()
                    .flex_nowrap()
                    .items_start()
                    .child(self.attachment_control(
                        target,
                        AttachmentPosition::Draft,
                        index,
                        attachment,
                        cx,
                    ))
                    .child(
                        action(
                            ("remove-attachment", index),
                            "×",
                            move |_, _, cx| {
                                project.update(cx, |p, cx| {
                                    if let Some(items) = p.attachments.get_mut(&id) {
                                        let count = items.len();
                                        items.retain(|a| !a.is_capture(&uri, session.as_deref()));
                                        if items.len() != count {
                                            p.turn_changed(&ThreadId(id.clone()), false, cx);
                                        }
                                    }
                                });
                            },
                            cx,
                        )
                        .accessibility_label("Remove attachment"),
                    ),
            );
        }
        let body = if empty {
            div()
                .flex_1()
                .text_color(Colors::from(cx).muted)
                .child("Send the first message.")
                .into_any_element()
        } else {
            self.conversation_view(target, project, window, cx)
        };
        let input = self.ensure_thread_composer(id, window, cx);
        let weak = cx.weak_entity();
        let colors = Colors::from(cx);
        let mut controls = row().justify_between().child(
            row()
                .child(
                    Button::new("attach-context")
                        .small()
                        .ghost()
                        .label("Attach…")
                        .dropdown_menu_with_anchor(gpui_kit::Anchor::TopLeft, move |menu, _, _| {
                            let cell = weak.clone();
                            let notebook = weak.clone();
                            menu.item(PopupMenuItem::new("Current cell").on_click(
                                move |_, _, cx| {
                                    let _ = cell.update(cx, |n, cx| n.attach_context(false, cx));
                                },
                            ))
                            .item(
                                PopupMenuItem::new("Notebook").on_click(move |_, _, cx| {
                                    let _ = notebook.update(cx, |n, cx| n.attach_context(true, cx));
                                }),
                            )
                        }),
                )
                .child(self.render_runtime_context_chip("thread-runtime-context", cx)),
        );
        if !busy {
            controls = controls.child(
                action(
                    "thread-send",
                    "Send",
                    |n, w, cx| n.send_thread(false, w, cx),
                    cx,
                )
                .primary(),
            );
        }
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
                        )),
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
                        .text_size(px(13.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .truncate()
                        .child(title),
                )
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
        let composer_dock = stack()
            .gap_1()
            .p_2()
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(true))
            .child(attachments)
            .child(self.composer(&input, false, cx))
            .child(controls);
        pane.child(
            stack()
                .gap_1()
                .pb_2()
                .border_b_1()
                .border_color(colors.hairline())
                .child(header)
                .child(
                    row()
                        .gap_1()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .bg(colors.ink(0.06))
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(agent_name),
                        )
                        .children(source),
                ),
        )
        .child(body)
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
    fn rename_and_confirmed_deletion_update_two_windows(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let thread = store
            .create(
                "Original",
                AdapterConfig {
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
}
