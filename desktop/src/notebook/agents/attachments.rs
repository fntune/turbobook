use super::*;
use crate::agent_ui::{DraftSource, Project, ThreadId};
use gpui_kit::{
    base::SelectableText,
    component::{
        ActiveTheme as _, WindowExt as _,
        clipboard::Clipboard,
        dialog::{DialogClose, DialogFooter},
    },
};

pub(super) enum AttachmentPosition {
    Draft(Option<ThreadId>),
    Message {
        target: ThreadId,
        row: usize,
        turn: String,
    },
}

pub(super) struct AttachmentLabel<'a> {
    pub(super) title: &'a str,
    pub(super) details: Option<String>,
}

impl AttachmentLabel<'_> {
    pub(super) fn text(&self) -> String {
        self.details.as_ref().map_or_else(
            || self.title.into(),
            |details| format!("{} · {details}", self.title),
        )
    }
}

pub(super) fn attachment_title(title: &str) -> &str {
    // History from older versions already has the revision in the title.
    title
        .rsplit_once(" · r")
        .filter(|(_, suffix)| suffix.parse::<u64>().is_ok())
        .map_or(title, |(title, _)| title)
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
    pub(super) fn attachment_label<'a>(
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

    pub(super) fn attachment_control(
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

    pub(super) fn sources_for<'a>(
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

    pub(super) fn source_controls(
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{TestAppContext, size};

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
}
