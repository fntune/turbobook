use super::*;
use gpui_kit::{
    Role, ScrollHandle, TestSupportExt as _, assets::IconName, component::ActiveTheme as _, point,
};
use turbobook::guided::{Action, BranchProposal, Decision, Mode as AgentMode, Policy, fx};

// The preview belongs to the active pending review. Moving or changing an
// edited cell also changes the label or the diff, even with the same request.
pub(super) struct ReviewPreview {
    review_id: String,
    targets: Vec<Option<(usize, u64)>>,
    text: SharedString,
    focus: FocusHandle,
    scroll: ScrollHandle,
}

impl ReviewPreview {
    fn targets<'a>(
        action: &'a Action,
        book: &'a Notebook,
    ) -> impl Iterator<Item = Option<(usize, u64)>> + 'a {
        let cells = match action {
            Action::Cells { cells, .. } => cells.as_slice(),
            _ => &[],
        };
        cells
            .iter()
            .filter_map(|c| c.cell.as_deref())
            .map(|id| book.cell(id).map(|cell| (book.row(id), cell.revision)))
    }

    fn new(review_id: String, action: &Action, book: &Notebook, cx: &Context<Notebook>) -> Self {
        let text = match action {
            Action::Branch { proposal } => match proposal {
                BranchProposal::CreateCheckpoint { names } => {
                    format!(
                        "Save these variables in a checkpoint.\n{}",
                        names.join("\n")
                    )
                }
                BranchProposal::CreateBranch { checkpoint, name } => {
                    format!(
                        "Open a new branch named {name} from checkpoint {checkpoint}. The new tab starts in Ask."
                    )
                }
                BranchProposal::CompareBranches { branch } => {
                    format!(
                        "Compare this notebook with the child below. Only you can see the comparison.\n{}",
                        book.branch_label(branch)
                    )
                }
                BranchProposal::KeepCells { branch, cells } => {
                    format!(
                        "Preview only. You decide separately whether to insert the source.\n{}\nSelected cells\n{}",
                        book.branch_label(branch),
                        cells.join("\n")
                    )
                }
                BranchProposal::CloseBranch { branch } => {
                    format!(
                        "Stop this branch and release its live variables.\n{}",
                        book.branch_label(branch)
                    )
                }
                BranchProposal::DeleteBranch { branch } => {
                    format!(
                        "Permanently delete this branch. You cannot undo this action.\n{}",
                        book.branch_label(branch)
                    )
                }
            },
            Action::Preview { name } => name.clone(),
            Action::Import { names, .. } => names.join(", "),
            Action::Experiment { source, .. } => source.clone(),
            Action::Cells { cells, .. } => cells
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let Some(target) = &c.cell else {
                        return format!("{}. {:?}\n{}", i + 1, c.kind, c.source);
                    };
                    let Some(old) = book.cell(target) else {
                        return format!("Cell deleted\n{}", c.source);
                    };
                    let diff = similar::TextDiff::from_lines(&old.source, &c.source);
                    format!(
                        "Edit cell {}\n{}",
                        book.row(target) + 1,
                        diff.unified_diff()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        };
        Self {
            review_id,
            targets: Self::targets(action, book).collect(),
            text: text.into(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }
}

pub(super) fn activity_caption(text: &str) -> &'static str {
    let (tool, state) = text.rsplit_once(" · ").unwrap_or((text, ""));
    if state == "Failed" {
        return "Tool failed. Open the request for details.";
    }
    let complete = state == "Completed";
    match tool {
        "inspect_runtime" | "schema" | "list_branches" | "list_checkpoints" => {
            if complete {
                "Inspected metadata"
            } else {
                "Inspecting metadata…"
            }
        }
        "create_checkpoint" | "create_branch" | "compare_branches" | "keep_cells"
        | "close_branch" | "delete_branch" => {
            if complete {
                "Branch request reviewed"
            } else {
                "Waiting for branch approval…"
            }
        }
        "inspect_variable" => {
            if complete {
                "Preview received"
            } else {
                "Requesting a preview…"
            }
        }
        "create_exploration" => {
            if complete {
                "Explore is ready"
            } else {
                "Starting Explore…"
            }
        }
        "close_exploration" => {
            if complete {
                "Closed Explore"
            } else {
                "Closing Explore…"
            }
        }
        "import_variables" => {
            if complete {
                "Copied selected variables"
            } else {
                "Requesting variables…"
            }
        }
        "run_experiment" => {
            if complete {
                "Experiment complete"
            } else {
                "Running in Explore…"
            }
        }
        "propose_cells" => {
            if complete {
                "Submitted cells"
            } else {
                "Preparing cells…"
            }
        }
        _ => "Running a tool…",
    }
}

pub(super) enum ReviewDock {
    Card(AnyElement),
    Banner(AnyElement),
    CardWithBanner {
        card: AnyElement,
        banner: AnyElement,
    },
}

impl Notebook {
    pub(super) fn has_remote_agent_choices(&self, cx: &App) -> bool {
        self.remote_connection().is_some()
            && self
                .agents
                .project
                .as_ref()
                .is_some_and(|p| !p.read(cx).available_agents.is_empty())
    }

    pub(super) fn agent_config(&self, cx: &App) -> Option<crate::preferences::AdapterConfig> {
        if let Some(choice) = self.agents.choice.as_ref() {
            return Some(choice.clone());
        }
        if self.remote_connection().is_some() {
            return self
                .agents
                .project
                .as_ref()?
                .read(cx)
                .remote_fx()
                .map(|p| fx::adapter(p.to_owned()));
        }
        let prefs = cx.try_global::<Preferences>()?;
        if let Some(default) = prefs.default_cli {
            return self
                .agents
                .project
                .as_ref()?
                .read(cx)
                .available_agents
                .iter()
                .find(|a| a.cli == Some(default))
                .cloned();
        }
        prefs.adapter.clone()
    }

    fn policy_key(&self, cx: &App) -> Option<String> {
        let state = self.state.as_ref()?;
        let host = self
            .remote_connection()
            .map(|c| (&c.destination, &c.executable));
        let compute = match &state.backend {
            turbobook::colab::KernelBackend::Local => ("local", state.python.to_str()?),
            turbobook::colab::KernelBackend::Sandbox => ("sandbox", ""),
            turbobook::colab::KernelBackend::Colab { runtime_name, .. } => {
                ("colab", runtime_name.as_str())
            }
        };
        serde_json::to_string(&(host, compute, self.bound_project_root(cx)?)).ok()
    }

    pub(in crate::notebook) fn reset_branch_agent(&mut self, cx: &mut Context<Self>) {
        self.agents.branch_policy = Some(Policy::default());
        self.agents.selected = None;
        self.agents.choice = None;
        self.agents.runtime_context = Default::default();
        self.agents.output_preview = None;
        self.agents.draft_sources.clear();
        self.agents.inline = None;
        self.agents.review = None;
        self.agents.pending_reviews.clear();
        self.agents.review_preview = None;
        self.agents.review_generation += 1;
        cx.notify();
    }

    pub(super) fn agent_policy(&self, cx: &App) -> Policy {
        if let Some(policy) = self.agents.branch_policy {
            return policy;
        }
        self.policy_key(cx)
            .and_then(|k| {
                cx.try_global::<Preferences>()?
                    .agent_policies
                    .get(&k)
                    .copied()
            })
            .unwrap_or_default()
    }

    pub(super) fn set_agent_policy(
        &mut self,
        mode: AgentMode,
        turbo: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let mut policy = self.agent_policy(cx);
        if policy.mode == mode && turbo.is_none_or(|value| value == policy.turbo()) {
            return;
        }
        policy.mode = mode;
        if mode != AgentMode::Ask {
            self.agents.output_preview = None;
        }
        if let Some(value) = turbo {
            match mode {
                AgentMode::Explore => policy.explore_turbo = value,
                AgentMode::Live => policy.live_turbo = value,
                AgentMode::Ask => return,
            }
        }
        if self.agents.branch_policy.is_some() {
            self.agents.branch_policy = Some(policy);
        } else if let Some(key) = self.policy_key(cx) {
            let mut prefs = Preferences::current(cx);
            prefs.agent_policies.insert(key, policy);
            if let Err(error) = prefs.save(cx) {
                self.message = Some(error.to_string());
            }
        } else {
            self.message = Some("Connect to the notebook first.".into());
        }
        if let Some(detail) = &self.agents.detail {
            detail.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    pub(in crate::notebook) fn refresh_reviews(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.agents.review_generation += 1;
        let generation = self.agents.review_generation;
        self.request_remote(
            |client| request(&client, Request::PendingReviews),
            move |this, result, window, cx| {
                if generation != this.agents.review_generation {
                    return;
                }
                match result {
                    Ok(Reply::Reviews(reviews)) => {
                        this.apply_pending_reviews(reviews, window, cx);
                    }
                    Err(error) => {
                        this.message = Some(format!("Could not check pending reviews. {error}"));
                        cx.notify();
                    }
                    _ => {}
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn apply_pending_reviews(
        &mut self,
        reviews: Vec<turbobook::guided::Review>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.agents.pending_reviews == reviews {
            return;
        }
        let previous_active = self.selected_review(cx).map(|r| r.id.clone());
        let previous_ids: HashSet<String> = self
            .agents
            .pending_reviews
            .iter()
            .map(|r| r.id.clone())
            .collect();
        self.agents.pending_reviews = reviews;
        let next_active = self.selected_review(cx).map(|r| r.id.clone());
        if previous_active != next_active {
            self.agents.review_preview = None;
        }
        if let Some(detail) = &self.agents.detail {
            detail.update(cx, |_, cx| cx.notify());
        }
        let newly_arrived = self
            .agents
            .pending_reviews
            .iter()
            .any(|review| !previous_ids.contains(&review.id));
        if !self.agents.pending_reviews.is_empty()
            && newly_arrived
            && self.agents.review.is_none()
            && self.agents.navigation.is_none()
        {
            // Never let an older pending review from another thread steal the
            // currently selected thread, and never clobber an explicitly opened
            // receipt (which instead displays a pending-proposal indicator until
            // the user chooses to inspect the proposal).
            if self.agents.selected.is_none()
                && !self.shell.pane_open
                && let Some(owner) = self
                    .agents
                    .pending_reviews
                    .iter()
                    .rev()
                    .find_map(|r| self.review_owner(&r.item.turn, cx))
            {
                self.select_agent(owner, window, cx);
            } else {
                self.shell.tab = PaneTab::Threads;
                self.shell.pane_open = true;
                self.persist_workspace_chrome(cx);
            }
        }
        cx.notify();
    }

    fn selected_review(&self, cx: &App) -> Option<&turbobook::guided::Review> {
        if let Some(selected) = self.agents.selected.as_ref()
            && let Some(review) = self
                .agents
                .pending_reviews
                .iter()
                .find(|r| self.review_owner(&r.item.turn, cx).as_ref() == Some(selected))
        {
            return Some(review);
        }
        self.agents
            .pending_reviews
            .iter()
            .find(|r| self.review_owner(&r.item.turn, cx).is_none())
    }

    fn other_thread_review(&self, cx: &App) -> Option<(&turbobook::guided::Review, ThreadId)> {
        self.agents.pending_reviews.iter().find_map(|r| {
            let owner = self.review_owner(&r.item.turn, cx)?;
            (self.agents.selected.as_ref() != Some(&owner)).then_some((r, owner))
        })
    }

    pub(super) fn review_owner(&self, turn: &str, cx: &App) -> Option<ThreadId> {
        let project = self.agents.project.as_ref()?.read(cx);
        project
            .live
            .iter()
            .find_map(|(thread, live)| (live.id.as_deref() == Some(turn)).then(|| thread.clone()))
            .or_else(|| {
                project.threads.iter().find_map(|thread| {
                    thread
                        .turns
                        .iter()
                        .any(|record| record.id == turn)
                        .then(|| ThreadId(thread.id.clone()))
                })
            })
    }

    fn other_thread_review_banner(&self, owner: ThreadId, cx: &Context<Self>) -> AnyElement {
        let colors = Colors::from(cx);
        row()
            .flex_shrink_0()
            .justify_between()
            .px_2()
            .py_1()
            .rounded(px(9.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.panel)
            .child(
                div()
                    .text_xs()
                    .text_color(colors.muted)
                    .child("Pending request in another thread"),
            )
            .child(
                action(
                    "show-pending-review",
                    "Review pending request…",
                    move |n, w, cx| n.select_agent(owner.clone(), w, cx),
                    cx,
                )
                .primary(),
            )
            .into_any_element()
    }

    pub(super) fn review_dock(
        &mut self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<ReviewDock> {
        let card = self
            .selected_review(cx)
            .map(|r| r.id.clone())
            .and_then(|id| self.review_card_for_id(&id, window, cx));
        let banner = self
            .other_thread_review(cx)
            .map(|(_, owner)| self.other_thread_review_banner(owner, cx));
        match (card, banner) {
            (Some(card), Some(banner)) => Some(ReviewDock::CardWithBanner { card, banner }),
            (Some(card), None) => Some(ReviewDock::Card(card)),
            (None, Some(banner)) => Some(ReviewDock::Banner(banner)),
            (None, None) => None,
        }
    }

    pub(super) fn review_card(
        &mut self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(id) = self.selected_review(cx).map(|r| r.id.clone()) {
            return self.review_card_for_id(&id, window, cx);
        }
        let (_, owner) = self.other_thread_review(cx)?;
        Some(
            action(
                "show-pending-review",
                "Review pending request…",
                move |n, w, cx| n.select_agent(owner.clone(), w, cx),
                cx,
            )
            .primary()
            .into_any_element(),
        )
    }

    fn review_card_for_id(
        &mut self,
        review_id: &str,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let review = self
            .agents
            .pending_reviews
            .iter()
            .find(|r| r.id == review_id)?
            .clone();
        let colors = Colors::from(cx);
        let mut card = stack()
            .flex_shrink_0()
            .p_2()
            .rounded(px(12.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.panel);
        let mut actions = row().flex_shrink_0();
        let button = |label: &'static str, decision: Decision| {
            let id = review.id.clone();
            decision_button(
                SharedString::from(format!("panel-{id}-{label}")),
                label,
                move |n, w, cx| {
                    let Some(review) = n.agents.pending_reviews.iter().find(|r| r.id == id) else {
                        return;
                    };
                    if decision == Decision::Allow
                        && let Action::Branch { proposal } = &review.item.action
                    {
                        n.approve_branch_request(id.clone(), proposal.clone(), w, cx);
                        return;
                    }
                    if decision != Decision::Reject
                        && let Action::Cells { cells, .. } = &review.item.action
                        && cells
                            .iter()
                            .filter_map(|c| c.cell.as_ref())
                            .any(|cell| n.fields.get(cell).is_some_and(|f| f.dirty(cell, cx)))
                    {
                        n.message =
                            Some("Finish editing this cell before accepting the proposal.".into());
                        cx.notify();
                        return;
                    }
                    let command = Request::ResolveReview {
                        id: id.clone(),
                        decision,
                    };
                    n.request_remote(
                        move |client| request(&client, command),
                        |this, outcome, w, cx| {
                            if let Err(error) = outcome {
                                this.message = Some(error.to_string());
                            }
                            this.refresh_reviews(w, cx);
                            cx.notify();
                        },
                        w,
                        cx,
                    );
                },
                cx,
            )
        };
        let request = &review.item.action;
        if self.agents.review_preview.as_ref().is_none_or(|cached| {
            cached.review_id != review.id
                || !cached
                    .targets
                    .iter()
                    .copied()
                    .eq(ReviewPreview::targets(request, self))
        }) {
            self.agents.review_preview =
                Some(ReviewPreview::new(review.id.clone(), request, self, cx));
        }
        let preview = self.agents.review_preview.as_ref()?;
        let text = preview.text.clone();
        let scroll = preview.scroll.clone();
        let focus = preview.focus.clone();
        let preview_text_size = crate::preferences::FontSize::current(cx).px();
        let title = match request {
            Action::Branch { proposal } => {
                let label = match proposal {
                    BranchProposal::CreateCheckpoint { .. } => "Save checkpoint",
                    BranchProposal::CreateBranch { .. } => "Create branch",
                    BranchProposal::CompareBranches { .. } => "Compare branches",
                    BranchProposal::KeepCells { .. } => "Preview cells",
                    BranchProposal::CloseBranch { .. } => "Close branch",
                    BranchProposal::DeleteBranch { .. } => "Delete branch",
                };
                actions = actions.child(button(label, Decision::Allow));
                "Review branch request"
            }
            Action::Preview { .. } => "Share a preview with the model",
            Action::Import { .. } => "Copy into Explore",
            Action::Experiment { .. } => "Run in Explore",
            Action::Cells { cells, .. } => {
                actions = actions.child(
                    button(
                        if cells.iter().any(|c| c.cell.is_some()) {
                            "Apply"
                        } else {
                            "Add cells"
                        },
                        Decision::Add,
                    )
                    .primary(),
                );
                if cells.iter().any(|c| c.kind.is_executable()) {
                    actions = actions.child(button("Add & Run", Decision::Run));
                }
                "Proposed notebook cells"
            }
        };
        if !matches!(
            &review.item.action,
            Action::Cells { .. } | Action::Branch { .. }
        ) {
            actions = actions.child(button("Allow once", Decision::Allow).primary());
        }
        card = card
            .child(
                row()
                    .flex_shrink_0()
                    .justify_between()
                    .child(
                        div()
                            .id("review-title")
                            .role(Role::Heading)
                            .aria_label(title)
                            .test_support()
                            .text_size(agent_text_size(14., cx))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .children(review.item.anchor.as_ref().map(|(cell, _)| {
                        let label = self.agent_cell_label(cell);
                        div()
                            .id("review-cell")
                            .role(Role::Label)
                            .aria_label(label.clone())
                            .test_support()
                            .text_size(agent_text_size(12., cx))
                            .text_color(colors.muted)
                            .child(label)
                    })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("panel-source-{}", review.id)))
                    .role(Role::Label)
                    .aria_label(text.clone())
                    .test_support()
                    .track_focus(&preview.focus)
                    .tab_stop(true)
                    .focus_visible(|style| style.border_color(colors.accent))
                    .overflow_y_scroll()
                    .track_scroll(&preview.scroll)
                    .min_h(preview_text_size + px(12.))
                    .max_h(px(if short_agent_pane(window) { 62. } else { 225. }))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .rounded(px(8.))
                    .bg(colors.ink(0.035))
                    .p(px(5.))
                    .text_size(preview_text_size)
                    .font_family(cx.theme().mono_font_family.clone())
                    .on_key_down(move |event, window, cx| {
                        if !focus.is_focused(window) || event.keystroke.modifiers.modified() {
                            return;
                        }
                        let offset = scroll.offset();
                        let page = scroll.bounds().size.height;
                        let y = match event.keystroke.key.as_str() {
                            "up" => offset.y + px(24.),
                            "down" => offset.y - px(24.),
                            "pageup" => offset.y + page,
                            "pagedown" => offset.y - page,
                            "home" => px(0.),
                            "end" => -scroll.max_offset().y,
                            _ => return,
                        };
                        scroll.set_offset(point(offset.x, y.clamp(-scroll.max_offset().y, px(0.))));
                        window.refresh();
                        cx.stop_propagation();
                    })
                    .child(text),
            )
            .child(actions.child(button("Reject", Decision::Reject)));
        Some(card.into_any_element())
    }

    pub(super) fn experiment_evidence(
        &mut self,
        target: &ThreadId,
        turn: &str,
        index: usize,
        experiments: &[experiments::Experiment],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let latest = experiments.last()?;
        let elapsed = self
            .experiment_duration(&latest.result)
            .map(crate::view::format_duration);
        let colors = Colors::from(cx);
        let expanded = self
            .agents
            .conversations
            .get(target)?
            .experiments
            .contains(turn);
        let all_saved = experiments
            .iter()
            .all(|run| matches!(run.result, experiments::ResultView::Saved(_)));
        let title = if expanded {
            "Hide experiments".into()
        } else if all_saved && experiments.len() == 1 {
            "Show saved experiment".into()
        } else if all_saved {
            format!("Show {} saved experiments", experiments.len())
        } else if experiments.len() == 1 {
            "Show experiment".into()
        } else {
            format!("Show {} experiments", experiments.len())
        };
        let target = target.clone();
        let key = turn.to_owned();
        let toggle = action(
            "toggle-experiments",
            title,
            move |n, window, cx| {
                if let Some(view) = n.agents.conversations.get_mut(&target) {
                    view.toggle(conversation::Section::Experiments, &key, index);
                }
                n.refresh_experiment_history(window, cx);
                if let Some(detail) = &n.agents.detail {
                    detail.update(cx, |_, cx| cx.notify());
                }
            },
            cx,
        )
        .icon(if expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        });
        let mut content = stack().child(row().justify_between().child(toggle).children(
            elapsed.map(|duration| {
                let label = if experiments.len() == 1 {
                    duration
                } else {
                    format!("Latest · {duration}")
                };
                div().text_xs().text_color(colors.muted).child(label)
            }),
        ));
        for (index, experiment) in experiments.iter().enumerate() {
            let number = index + 1;
            let latest = number == experiments.len();
            if !experiment.visible(expanded, latest) {
                continue;
            }
            let result = match &experiment.result {
                experiments::ResultView::Live(id) if expanded => {
                    self.run_detail(id, colors, window, cx)
                }
                experiments::ResultView::Live(id) => {
                    let Some(result) = self.experiment_result(id, colors, window, cx) else {
                        continue;
                    };
                    result
                }
                experiments::ResultView::Saved(reference) => {
                    self.saved_experiment_preview(reference, colors, window, cx)
                }
            };
            if experiments.len() > 1 || experiment.chart {
                let kind = if experiment.chart {
                    " · Interactive chart"
                } else if latest {
                    " · Latest result"
                } else {
                    ""
                };
                content = content.child(
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .child(format!("Experiment {number}{kind}")),
                );
            }
            content = content.child(result);
        }
        Some(content.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notebook::tests::state;
    use gpui_kit::TestAppContext;
    use turbobook::guided::{Candidate, Review, Submission};

    #[gpui_kit::test]
    fn branch_review_identifies_the_target_and_explains_the_effect(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|_, cx| Notebook::unconnected(None, cx));
        window
            .update(cx, |book, _, cx| {
                let preview = |proposal| {
                    ReviewPreview::new(
                        "branch-preview".into(),
                        &Action::Branch { proposal },
                        book,
                        cx,
                    )
                    .text
                };
                let keep = preview(BranchProposal::KeepCells {
                    branch: "trial".into(),
                    cells: vec!["cell-1".into(), "cell-2".into()],
                });
                assert!(keep.contains("Preview only"));
                assert!(keep.contains("trial"));
                assert!(keep.contains("cell-1\ncell-2"));
                let delete = preview(BranchProposal::DeleteBranch {
                    branch: "trial".into(),
                });
                assert!(delete.contains("Permanently delete"));
                assert!(delete.contains("trial"));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn a_branch_starts_with_ask_and_does_not_keep_prior_approvals(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(state(1, "x = 1\n"), window, cx);
            book
        });
        window
            .update(cx, |book, _, cx| {
                book.agents.selected = Some(ThreadId("previous".into()));
                book.agents.runtime_context.enabled = true;
                book.agents.branch_policy = Some(Policy {
                    mode: AgentMode::Live,
                    live_turbo: true,
                    explore_turbo: true,
                });
                book.reset_branch_agent(cx);
                assert!(book.agents.selected.is_none());
                assert!(!book.agents.runtime_context.enabled);
                assert_eq!(book.agent_policy(cx), Policy::default());
                book.set_agent_policy(AgentMode::Explore, Some(true), cx);
                assert!(book.agent_policy(cx).explore_turbo);
                book.reset_branch_agent(cx);
                assert_eq!(book.agent_policy(cx), Policy::default());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn a_pending_edit_tracks_changes_to_the_saved_target(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(state(1, "x = 1\n"), window, cx);
            book.agents.pending_reviews.push(Review {
                id: "edit".into(),
                actor: "agent".into(),
                item: Submission {
                    turn: "turn".into(),
                    request_id: "request".into(),
                    policy: Policy::default(),
                    anchor: None,
                    action: Action::Cells {
                        cells: vec![Candidate {
                            kind: CellKind::Code,
                            source: "x = 2\n".into(),
                            cell: Some("cell".into()),
                            revision: Some(1),
                        }],
                        run: false,
                    },
                },
                decision: None,
                runs: vec![],
                cells: vec![],
            });
            book
        });
        window
            .update(cx, |book, w, cx| {
                let render = |book: &mut Notebook, window: &Window, cx: &Context<Notebook>| {
                    book.review_card(window, cx).unwrap();
                    book.agents.review_preview.as_ref().unwrap().text.clone()
                };
                let old = render(book, w, cx);
                assert!(old.contains("-x = 1\n+x = 2"));
                assert_eq!(render(book, w, cx), old);
                book.receive(state(2, "x = 3\n"), w, cx);
                assert!(render(book, w, cx).contains("-x = 3\n+x = 2"));
                let mut empty = state(3, "");
                empty.cells.clear();
                book.receive(empty, w, cx);
                assert!(render(book, w, cx).starts_with("Cell deleted"));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn pending_explore_proposal_shows_non_hijacking_banner_in_other_threads(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let owner_thread: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": "owner-thread",
                "title": "Owner",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": "proposal-turn",
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": "Proposed a cell.",
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": "Complete"
                }]
            }))
            .unwrap();
        let other_thread: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": "other-thread",
                "title": "Other",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": []
            }))
            .unwrap();
        let project =
            cx.new(|_| Project::with_threads("/proj".into(), vec![owner_thread, other_thread]));
        let window = cx.add_window(|window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(state(1, "x = 1\n"), window, cx);
            book.set_agent_project(Some(project), window, cx);
            book.agents.pending_reviews.push(Review {
                id: "explore-prop".into(),
                actor: "agent".into(),
                item: Submission {
                    turn: "proposal-turn".into(),
                    request_id: "req-1".into(),
                    policy: Policy {
                        mode: AgentMode::Explore,
                        ..Policy::default()
                    },
                    anchor: None,
                    action: Action::Cells {
                        cells: vec![Candidate {
                            kind: CellKind::Code,
                            source: "x = 2\n".into(),
                            cell: None,
                            revision: None,
                        }],
                        run: false,
                    },
                },
                decision: None,
                runs: vec![],
                cells: vec![],
            });
            book
        });
        window
            .update(cx, |book, w, cx| {
                // Saved-thread fallback identifies owner-thread even when not in project.live.
                assert_eq!(
                    book.review_owner("proposal-turn", cx),
                    Some(ThreadId("owner-thread".into()))
                );
                // On the owning thread, show the full review card.
                book.agents.selected = Some(ThreadId("owner-thread".into()));
                assert!(matches!(book.review_dock(w, cx), Some(ReviewDock::Card(_))));
                // On an unrelated thread, show a compact banner instead of hijacking the composer.
                book.agents.selected = Some(ThreadId("other-thread".into()));
                assert!(matches!(
                    book.review_dock(w, cx),
                    Some(ReviewDock::Banner(_))
                ));
                // On the draft view, also show a compact banner.
                book.agents.selected = None;
                assert!(matches!(
                    book.review_dock(w, cx),
                    Some(ReviewDock::Banner(_))
                ));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn older_explore_proposal_does_not_steal_selection_from_active_thread_review(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let explore_thread: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": "explore-thread",
                "title": "Explore",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": "explore-turn",
                    "actor": "agent",
                    "prompt": "Explore",
                    "response": "Proposed cells.",
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": "Complete"
                }]
            }))
            .unwrap();
        let active_thread: crate::agent_runtime::AgentThread =
            serde_json::from_value(serde_json::json!({
                "id": "active-thread",
                "title": "Active",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 2,
                "turns": [{
                    "id": "active-turn",
                    "actor": "agent",
                    "prompt": "Inspect",
                    "response": "",
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": "Running"
                }]
            }))
            .unwrap();
        let project =
            cx.new(|_| Project::with_threads("/proj".into(), vec![explore_thread, active_thread]));
        let explore_review = Review {
            id: "explore-prop".into(),
            actor: "agent".into(),
            item: Submission {
                turn: "explore-turn".into(),
                request_id: "req-explore".into(),
                policy: Policy {
                    mode: AgentMode::Explore,
                    ..Policy::default()
                },
                anchor: None,
                action: Action::Cells {
                    cells: vec![Candidate {
                        kind: CellKind::Code,
                        source: "explore_val = 1\n".into(),
                        cell: None,
                        revision: None,
                    }],
                    run: false,
                },
            },
            decision: None,
            runs: vec![],
            cells: vec![],
        };
        let active_review = Review {
            id: "active-preview".into(),
            actor: "agent".into(),
            item: Submission {
                turn: "active-turn".into(),
                request_id: "req-active".into(),
                policy: Policy {
                    mode: AgentMode::Explore,
                    ..Policy::default()
                },
                anchor: None,
                action: Action::Preview {
                    name: "active_df".into(),
                },
            },
            decision: None,
            runs: vec![],
            cells: vec![],
        };

        let window = cx.add_window(|window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(state(1, "x = 1\n"), window, cx);
            book.set_agent_project(Some(project), window, cx);
            book.agents.pending_reviews = vec![explore_review.clone()];
            book.agents.selected = Some(ThreadId("active-thread".into()));
            book
        });
        window
            .update(cx, |book, w, cx| {
                // Active thread receives its own pending review while explore-thread still has an older one.
                book.apply_pending_reviews(
                    vec![explore_review.clone(), active_review.clone()],
                    w,
                    cx,
                );
                // Selection stays on active-thread instead of being stolen by explore-thread.
                assert_eq!(book.agents.selected, Some(ThreadId("active-thread".into())));
                // Active thread renders its own review card FIRST and keeps explore-thread in the banner.
                assert!(matches!(
                    book.review_dock(w, cx),
                    Some(ReviewDock::CardWithBanner { .. })
                ));
                let preview = book.agents.review_preview.as_ref().expect("preview cached");
                assert_eq!(preview.review_id, "active-preview");
                assert_eq!(preview.text.as_ref(), "active_df");
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn remote_project_with_detected_agents_offers_picker_without_auto_selecting(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let project = cx.new(|_| {
            let mut p = Project::with_threads("/remote/proj".into(), vec![]);
            p.available_agents.push(crate::preferences::AdapterConfig {
                cli: Some(turbobook::agent_runtime::CliAgent::Codex),
                executable: "/usr/local/bin/codex".into(),
                arguments: vec![],
            });
            p
        });
        let window = cx.add_window(|window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.remote = Some(crate::workspace_state::RemoteTab {
                connection: turbobook::hosting::SshConnection {
                    destination: "gpu-box".into(),
                    executable: "/usr/local/bin/turbobook".into(),
                },
                session: None,
            });
            book.set_agent_project(Some(project), window, cx);
            book
        });
        window
            .update(cx, |book, w, cx| {
                assert!(book.agent_config(cx).is_none());
                assert!(book.has_remote_agent_choices(cx));
                book.create_thread(w, cx);
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|msg| msg.contains("Choose a detected agent"))
                );
            })
            .unwrap();
    }
}
