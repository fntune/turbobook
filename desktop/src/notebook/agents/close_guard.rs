use super::*;
use crate::agent_ui::{CloseVerification, Project, UnsavedHostedReplyVersion};

impl Notebook {
    pub(in crate::notebook) fn needs_agent_close_confirmation(&self, cx: &App) -> bool {
        self.agents.project.as_ref().is_some_and(|project| {
            let project = project.read(cx);
            project.has_unsaved_hosted_replies()
                || (!project.is_hosted()
                    && (project.has_running_turn() || project.unprotected_store().is_some()))
        })
    }

    pub(in crate::notebook) fn check_agent_before_leaving(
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
            self.set_close_prompting(true);
            let verify = project_entity.update(cx, |project, cx| {
                project.persist_and_verify_unsaved_replies(cx)
            });
            cx.spawn_in(window, async move |weak, cx| {
                let outcome = verify.await;
                let _ = weak.update_in(cx, |notebook, window, cx| {
                    notebook.set_close_prompting(false);
                    let remaining_project = notebook.last_agent_project(window, cx);
                    if outcome == CloseVerification::PromptUser
                        && remaining_project.is_some_and(Project::has_unsaved_hosted_replies)
                    {
                        notebook.unsaved_hosted_reply_prompt(false, None, window, cx, leave);
                    } else {
                        notebook.check_agent_before_leaving(window, cx, leave);
                    }
                });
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
        self.set_close_prompting(true);
        let retry = store.clone();
        let job = cx.background_spawn(async move { retry.protect_replies() });
        cx.spawn_in(window, async move |weak, cx| {
            if let Err(error) = job.await {
                eprintln!("Turbobook could not save the agent reply: {error:#}");
            }
            let _ = weak.update_in(cx, |notebook, window, cx| {
                notebook.set_close_prompting(false);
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
        self.set_close_prompting(true);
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
                notebook.set_close_prompting(false);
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
        confirmed_versions: Option<Vec<UnsavedHostedReplyVersion>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        leave: LeaveAction,
    ) {
        let confirmed = confirmed_versions.unwrap_or_else(|| {
            self.last_agent_project(window, cx)
                .map(Project::unsaved_hosted_reply_versions)
                .unwrap_or_default()
        });
        let count = UnsavedHostedReplyVersion::distinct_count(&confirmed);
        let plural = count > 1;
        self.set_close_prompting(true);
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
                notebook.set_close_prompting(false);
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
}
