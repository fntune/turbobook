use super::*;
use super::{
    conversation::{Turn, Turns},
    navigator::thread_title,
};
use crate::agent_ui::LiveTurn;
use gpui_kit::{
    Role,
    component::menu::{DropdownMenu as _, PopupMenuItem},
};

fn link_label(link: &NotebookLink) -> String {
    let name = link
        .notebook
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let kind = if link.edit.is_some() {
        "Review edit"
    } else if link.run.is_some() {
        "Inspect run"
    } else {
        "Cell"
    };
    let rev = link
        .revision
        .map(|r| format!(" · r{r}"))
        .unwrap_or_default();
    format!("{kind} · {name}{rev}")
}

impl Notebook {
    pub(super) fn send_thread(&mut self, fresh: bool, window: &mut Window, cx: &mut Context<Self>) {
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
            let attachments = p.attachments.get(&id).cloned().unwrap_or_default();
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
            Err(e) => self.message = Some(format!("{e:#}")),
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
                title: format!(
                    "{} · r{}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    state.revision
                ),
                text: format!(
                    "Notebook {} at shared revision {}. Use the notebook tools to inspect its cells.",
                    path.display(),
                    state.revision
                ),
            }
        } else {
            let Some(context) = self.inline_context(&self.active, None) else {
                self.message = Some("Select a published cell to attach its source.".into());
                cx.notify();
                return;
            };
            context.attachments.into_iter().next().unwrap()
        };
        project.update(cx, |p, cx| {
            let list = p.attachments.entry(id.clone()).or_default();
            if !list.iter().any(|a| a.uri == attachment.uri) {
                list.push(attachment);
                p.turn_changed(&ThreadId(id), false, cx);
            }
        });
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

    fn links_view(&self, turn: &str, links: &[NotebookLink], cx: &Context<Self>) -> Div {
        let mut bar = row();
        for (i, link) in links.iter().enumerate() {
            let label = link_label(link);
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

    fn live_controls(
        &self,
        project: &Entity<Project>,
        target: &ThreadId,
        live: &LiveTurn,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if live.status == TurnStatus::Running {
            let mut view = stack();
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
                    options = options.child(action(
                        (
                            ElementId::from(("permission", i)),
                            SharedString::from(j.to_string()),
                        ),
                        title,
                        move |_, _, cx| {
                            p.update(cx, |p, cx| p.answer(&k, &r, option.as_deref(), cx))
                        },
                        cx,
                    ));
                }
                view = view.child(title).child(options);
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
            .children(context.attachments.iter().map(|attachment| {
                div()
                    .text_xs()
                    .text_color(colors.muted)
                    .child(attachment.title.clone())
            }));
        let status_label = status_text(status);
        let activity = activity.last().cloned();
        let receipts = (!links.is_empty()).then(|| self.links_view(&id, links, cx));
        let running = *status == TurnStatus::Running;
        if !text.is_empty() {
            let body = if running {
                div().child(text.clone()).into_any_element()
            } else {
                let conversation = self
                    .agents
                    .conversations
                    .get_mut(target)
                    .expect("conversation exists");
                if let Some(body) = conversation.cached_markdown(index, &id, revision, text, cx) {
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
            .children(activity.map(|text| div().text_xs().text_color(colors.muted).child(text)))
            .child(div().text_xs().text_color(colors.muted).child(status_label))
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
            .p_2()
            .text_sm()
            .text_color(colors.foreground);
        let Some(project) = self.agents.project.clone() else {
            return pane
                .child("Save this notebook or open its project folder to use agent conversations.")
                .into_any_element();
        };
        if let Some(error) = &project.read(cx).error {
            pane = pane.child(div().text_color(colors.warning).child(error.clone()));
        }
        let Some(target) = self.agents.selected.clone() else {
            let p = project.read(cx);
            if p.threads.is_empty() && p.live.is_empty() {
                pane = pane.child(
                    div()
                        .text_color(colors.muted)
                        .child("Start a project conversation."),
                );
                if !p.creating {
                    pane = pane.child(action(
                        "empty-new-thread",
                        "New thread",
                        |n, w, cx| n.create_thread(w, cx),
                        cx,
                    ));
                }
            } else {
                pane = pane.child(
                    div()
                        .text_color(colors.muted)
                        .child("Select a conversation."),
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
                let label = format!("Open source · {}", link_label(&link));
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
        let mut attachments = row();
        for (index, attachment) in p.attachments.get(id).into_iter().flatten().enumerate() {
            let uri = attachment.uri.clone();
            let id = id.to_owned();
            let project = project.clone();
            attachments = attachments.child(action(
                ("remove-attachment", index),
                format!("{} ×", attachment.title),
                move |_, _, cx| {
                    project.update(cx, |p, cx| {
                        if let Some(items) = p.attachments.get_mut(&id) {
                            let count = items.len();
                            items.retain(|a| a.uri != uri);
                            if items.len() != count {
                                p.turn_changed(&ThreadId(id.clone()), false, cx);
                            }
                        }
                    });
                },
                cx,
            ));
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
        let mut controls = row().child(
            Button::new("attach-context")
                .small()
                .ghost()
                .label("Attach…")
                .dropdown_menu_with_anchor(gpui_kit::Anchor::TopLeft, move |menu, _, _| {
                    let cell = weak.clone();
                    let notebook = weak.clone();
                    menu.item(
                        PopupMenuItem::new("Current cell").on_click(move |_, _, cx| {
                            let _ = cell.update(cx, |n, cx| n.attach_context(false, cx));
                        }),
                    )
                    .item(PopupMenuItem::new("Notebook").on_click(move |_, _, cx| {
                        let _ = notebook.update(cx, |n, cx| n.attach_context(true, cx));
                    }))
                }),
        );
        if !busy {
            controls = controls.child(action(
                "thread-send",
                "Send",
                |n, w, cx| n.send_thread(false, w, cx),
                cx,
            ));
        }
        pane.child(
            div()
                .id("selected-thread-title")
                .role(Role::Heading)
                .truncate()
                .child(title),
        )
        .children(source)
        .child(body)
        .children(retry.then(|| {
            action(
                "agent-continue",
                "Continue in a new agent session",
                |n, w, cx| n.send_thread(true, w, cx),
                cx,
            )
        }))
        .child(attachments)
        .child(self.composer(&input, false, cx))
        .child(controls)
        .into_any_element()
    }
}
