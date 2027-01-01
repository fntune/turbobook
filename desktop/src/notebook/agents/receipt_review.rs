use super::*;

#[derive(Clone)]
pub(super) struct ReviewReturn {
    pub(super) window: gpui_kit::AnyWindowHandle,
    pub(super) target: ThreadId,
    pub(super) receipt: Option<ReceiptFocus>,
    pub(super) position: Option<conversation::ReadingPosition>,
    pub(super) experiment: Option<ExperimentRef>,
}

#[derive(Clone)]
pub(super) struct ReceiptFocus {
    pub(super) turn: String,
    pub(super) index: usize,
    pub(super) focus: FocusHandle,
}

pub(super) struct Review {
    pub(super) link: NotebookLink,
    pub(super) origin: ReviewReturn,
    pub(super) back: FocusHandle,
    pub(super) diff: Option<edits::Diff>,
    pub(super) error: Option<String>,
    pub(super) shown: usize,
}

impl Notebook {
    pub(super) fn follow_link(
        &mut self,
        link: NotebookLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.follow_agent_receipt(link, None, window, cx);
    }

    pub(super) fn follow_agent_receipt(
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

    pub(in crate::notebook) fn finish_agent_navigation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(in crate::notebook) fn reviewing_run(&self, id: &str, _window: &Window) -> bool {
        self.shell.tab == PaneTab::Threads
            && self.shell.pane_open
            && self
                .agents
                .review
                .as_ref()
                .is_some_and(|r| r.link.run.as_deref() == Some(id))
    }

    pub(super) fn back_to_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(super) fn render_agent_review(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
