use super::*;
use turbobook::{
    guided::Mode,
    protocol::{EXPERIMENT_EVIDENCE_BATCH, ExperimentEvidence, ExperimentRef, Run as SavedRun},
};

pub(super) enum ResultView {
    Live(String),
    Saved(ExperimentRef),
}

pub(super) struct Experiment {
    pub result: ResultView,
    pub chart: bool,
}

impl Experiment {
    pub fn visible(&self, expanded: bool, latest: bool) -> bool {
        // Saved runs are fetched on explicit expansion, never by opening a thread.
        expanded || (matches!(self.result, ResultView::Live(_)) && (self.chart || latest))
    }
}

pub(super) fn reference(
    context: &TurnContext,
    actor: &str,
    link: &NotebookLink,
) -> Option<ExperimentRef> {
    if context.policy?.mode != Mode::Explore
        || !actor.starts_with("agent:")
        || link.notebook.is_none()
        || link.notebook != context.notebook
        || context.session.as_deref() != Some(&link.session)
        || link.cell.is_some()
        || link.revision.is_some()
        || link.edit.is_some()
    {
        return None;
    }
    let reference = ExperimentRef {
        id: link.run.clone()?,
        session: link.session.clone(),
        actor: actor.into(),
    };
    reference.is_valid().then_some(reference)
}

pub(super) enum Entry {
    Loading(Arc<()>),
    Ready(Box<(RunView, LoadedOutput)>),
    Unavailable,
    Failed,
}

#[derive(Default)]
pub(super) struct Cache {
    scope: Option<(PathBuf, String)>,
    entries: HashMap<ExperimentRef, Entry>,
    rows: HashMap<ExperimentRef, usize>,
}

impl Notebook {
    pub(in crate::notebook) fn reset_experiment_history(&mut self) {
        self.agents.experiments = Cache::default();
    }

    pub(in crate::notebook) fn retry_failed_experiment_history(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.agents
            .experiments
            .entries
            .retain(|_, entry| !matches!(entry, Entry::Failed));
        self.refresh_experiment_history(window, cx);
    }

    pub(in crate::notebook) fn refresh_experiment_history(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = &self.path else {
            return;
        };
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let mut references = Vec::new();
        if let Some(selected) = &self.agents.selected
            && let Some(view) = self.agents.conversations.get(selected)
            && !view.experiments.is_empty()
            && let Some(project) = &self.agents.project
            && let Some(thread) = project.read(cx).thread(&selected.0)
        {
            for (row, turn) in thread
                .turns
                .iter()
                .enumerate()
                .filter(|(_, turn)| view.experiments.contains(&turn.id))
            {
                references.extend(turn.links.iter().filter_map(|link| {
                    if link.notebook.as_ref() == Some(path)
                        && !self.has_live_experiment(link, Some(&turn.actor), &state.id)
                    {
                        reference(&turn.context, &turn.actor, link)
                            .map(|reference| (reference, Some(row)))
                    } else {
                        None
                    }
                }));
            }
        }
        if let Some(review) = &self.agents.review
            && review.link.notebook.as_ref() == Some(path)
            && let Some(reference) = &review.origin.experiment
            && !self.has_live_experiment(&review.link, Some(&reference.actor), &state.id)
        {
            references.push((reference.clone(), None));
        }
        self.load_experiment_history(references, window, cx);
    }

    fn load_experiment_history(
        &mut self,
        references: Vec<(ExperimentRef, Option<usize>)>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(path), Some(state), Some(client)) = (
            self.path.as_ref(),
            self.state.as_ref(),
            self.connection_client(),
        ) else {
            return;
        };
        if state.path.as_ref() != Some(path) || client.id() != state.id {
            return;
        }
        let cache = &mut self.agents.experiments;
        if cache
            .scope
            .as_ref()
            .is_none_or(|(cached_path, session)| cached_path != path || session != &state.id)
        {
            cache.entries.clear();
            cache.scope = Some((path.clone(), state.id.clone()));
        }
        let selected: HashSet<_> = references.iter().map(|(reference, _)| reference).collect();
        cache
            .entries
            .retain(|reference, _| selected.contains(reference));
        let token = Arc::new(());
        cache.rows.clear();
        let pending: Vec<_> = references
            .into_iter()
            .filter_map(|(reference, row)| {
                if let Some(row) = row {
                    cache.rows.insert(reference.clone(), row);
                }
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    cache.entries.entry(reference.clone())
                {
                    entry.insert(Entry::Loading(token.clone()));
                    return Some(reference);
                }
                None
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let path = path.clone();
        cx.spawn_in(window, async move |weak, cx| {
            for batch in pending.chunks(EXPERIMENT_EVIDENCE_BATCH) {
                let Ok(references) = weak.update_in(cx, |this, _, _| {
                    this.agents.experiments.pending(batch, &token)
                }) else {
                    break;
                };
                if references.is_empty() {
                    continue;
                }
                let notebook = path.clone();
                let client = client.clone();
                let task = cx.background_spawn(async move {
                    let reply = request(
                        &client,
                        Request::ExperimentEvidence {
                            notebook,
                            references,
                        },
                    )?;
                    let Reply::ExperimentEvidence(evidence) = reply else {
                        bail!("unexpected experiment evidence response");
                    };
                    Ok(evidence.into_iter().map(prepare).collect())
                });
                let result = task.await;
                if weak
                    .update_in(cx, |this, _, cx| {
                        this.finish_experiment_history(&token, batch, result, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn finish_experiment_history(
        &mut self,
        token: &Arc<()>,
        references: &[ExperimentRef],
        mut results: Result<HashMap<ExperimentRef, (RunView, Vec<PresentedOutput>)>>,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut found = false;
        let mut visible = false;
        let mut review_changed = false;
        for reference in references {
            let Some(entry) = self.agents.experiments.entries.get_mut(reference) else {
                continue;
            };
            if !matches!(entry, Entry::Loading(pending) if Arc::ptr_eq(pending, token)) {
                continue;
            }
            *entry = match results.as_mut().map(|saved| saved.remove(reference)) {
                Ok(Some((view, values))) => {
                    let mut loaded = LoadedOutput::default();
                    loaded.append(values, &view.outputs.owner, cx);
                    Entry::Ready(Box::new((view, loaded)))
                }
                Ok(None) => Entry::Unavailable,
                Err(_) => Entry::Failed,
            };
            found = true;
            if let Some(selected) = &self.agents.selected
                && let Some(view) = self.agents.conversations.get(selected)
                && let Some(row) = self.agents.experiments.rows.get(reference)
            {
                visible = true;
                view.invalidate(*row);
            }
            review_changed |= self
                .agents
                .review
                .as_ref()
                .and_then(|review| review.origin.experiment.as_ref())
                == Some(reference);
        }
        if review_changed {
            cx.notify();
        } else if visible && let Some(detail) = &self.agents.detail {
            detail.update(cx, |_, cx| cx.notify());
        }
        found
    }

    pub(super) fn saved_experiment(&self, reference: &ExperimentRef) -> Option<&Entry> {
        let cache = &self.agents.experiments;
        let (path, session) = cache.scope.as_ref()?;
        (self.path.as_ref() == Some(path) && self.state.as_ref()?.id == *session)
            .then(|| cache.entries.get(reference))
            .flatten()
    }

    pub(super) fn conversation_experiment(
        &self,
        context: &TurnContext,
        actor: Option<&str>,
        link: &NotebookLink,
    ) -> Option<ResultView> {
        let id = link.run.as_ref()?;
        if self.path != link.notebook {
            return None;
        }
        if self
            .state
            .as_ref()
            .is_some_and(|s| self.has_live_experiment(link, actor, &s.id))
        {
            return Some(ResultView::Live(id.clone()));
        }
        let reference = reference(context, actor?, link)?;
        Some(ResultView::Saved(reference))
    }

    fn has_live_experiment(&self, link: &NotebookLink, actor: Option<&str>, session: &str) -> bool {
        session == link.session
            && link.run.as_ref().is_some_and(|id| {
                self.runs.get(id).is_some_and(|view| {
                    view.run.cell.is_none() && actor.is_none_or(|actor| view.run.actor == actor)
                })
            })
    }

    pub(super) fn experiment_duration(&self, result: &ResultView) -> Option<u64> {
        match result {
            ResultView::Live(id) => self.runs.get(id)?.run.duration_ms,
            ResultView::Saved(reference) => match self.saved_experiment(reference)? {
                Entry::Ready(saved) => saved.0.run.duration_ms,
                _ => None,
            },
        }
    }

    pub(super) fn saved_experiment_detail(
        &mut self,
        reference: &ExperimentRef,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let details = match self.saved_experiment(reference) {
            Some(Entry::Ready(saved)) => Some(self.run_detail_contents(&saved.0, colors, cx)),
            _ => None,
        };
        let body = stack()
            .children(details)
            .child(self.saved_experiment_preview(reference, colors, window, cx));
        self.run_detail_container(&reference.id, body, colors, window)
    }

    pub(super) fn saved_experiment_preview(
        &mut self,
        reference: &ExperimentRef,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.saved_experiment(reference) {
            Some(Entry::Ready(saved)) => {
                let range = saved.0.outputs.clone();
                let output = OutputView {
                    values: saved.1.values.clone(),
                    loading: false,
                    error: None,
                };
                stack()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.muted)
                            .child("Saved Explore experiment"),
                    )
                    .child(self.render_experiment_outputs(&range, output, colors, window, cx))
                    .into_any_element()
            }
            Some(Entry::Loading(_)) => div()
                .text_xs()
                .text_color(colors.muted)
                .child("Loading saved experiment…")
                .into_any_element(),
            Some(Entry::Failed) => div()
                .text_xs()
                .text_color(colors.warning)
                .child("Could not load the saved experiment.")
                .into_any_element(),
            _ => div()
                .text_xs()
                .text_color(colors.muted)
                .child("Saved experiment output is unavailable.")
                .into_any_element(),
        }
    }
}

impl Cache {
    fn pending(&self, batch: &[ExperimentRef], token: &Arc<()>) -> Vec<ExperimentRef> {
        batch
            .iter()
            .filter(|reference| {
                matches!(self.entries.get(*reference), Some(Entry::Loading(pending)) if Arc::ptr_eq(pending, token))
            })
            .cloned()
            .collect()
    }
}

fn prepare(evidence: ExperimentEvidence) -> (ExperimentRef, (RunView, Vec<PresentedOutput>)) {
    let SavedRun { outputs, .. } = evidence.run;
    let reference = ExperimentRef {
        id: evidence.run.id.clone(),
        session: evidence.session,
        actor: evidence.run.actor.clone(),
    };
    let range = OutputRange {
        owner: OutputOwner::Run {
            id: reference.id.clone(),
        },
        count: outputs.len(),
    };
    let view = RunView {
        run: SavedRun {
            outputs: Vec::new(),
            ..evidence.run
        },
        outputs: range,
        kind: ActorKind::Cli,
    };
    (
        reference,
        (
            view,
            outputs
                .into_iter()
                .map(PresentedOutput::prepare_saved)
                .collect(),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_runtime::{AgentThread, TurnRecord},
        notebook::tests::state,
    };
    use gpui_kit::{TestAppContext, base::test_support::snapshots, size};
    use serde_json::json;
    use turbobook::protocol::{Outcome, Output};

    #[test]
    fn summary_keeps_chart_runs_and_the_latest_text_result() {
        let mut results = vec![
            Experiment {
                result: ResultView::Live("curves".into()),
                chart: true,
            },
            Experiment {
                result: ResultView::Live("intermediate".into()),
                chart: false,
            },
            Experiment {
                result: ResultView::Live("accuracy".into()),
                chart: false,
            },
        ];
        let visible = |runs: &[Experiment], expanded| {
            runs.iter()
                .enumerate()
                .filter(|(index, run)| run.visible(expanded, *index + 1 == runs.len()))
                .map(|(index, _)| index + 1)
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(&results, false), [1, 3]);
        assert_eq!(visible(&results, true), [1, 2, 3]);
        results.push(Experiment {
            result: ResultView::Live("comparison".into()),
            chart: true,
        });
        assert_eq!(visible(&results, false), [1, 4]);
    }

    #[gpui_kit::test]
    fn saved_explore_chart_uses_the_thread_and_receipt_without_a_kernel(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let path = PathBuf::from("/test-project/training.ipynb");
        let target = ThreadId("explore-thread".into());
        let reference = ExperimentRef {
            id: "a2345678901234567890123456789012".into(),
            session: "12345678901234567890123456789012".into(),
            actor: "agent:result@codex".into(),
        };
        let link = NotebookLink {
            notebook: Some(path.clone()),
            session: reference.session.clone(),
            cell: None,
            revision: None,
            edit: None,
            run: Some(reference.id.clone()),
            interactive_chart: Some(true),
        };
        let turn: TurnRecord = serde_json::from_value(json!({
            "id": "result", "actor": reference.actor, "prompt": "Plot training loss",
            "response": "Training loss decreased.",
            "context": {
                "notebook": path, "session": reference.session, "attachments": [],
                "policy": { "mode": "explore", "explore_turbo": false, "live_turbo": false },
            },
            "activity": [], "links": [link], "status": "Complete"
        }))
        .unwrap();
        assert_eq!(
            super::reference(&turn.context, &turn.actor, &link),
            Some(reference.clone())
        );
        let project = cx.new(|_| {
            Project::with_threads(
                PathBuf::from("/test-project"),
                vec![AgentThread {
                    id: target.0.clone(),
                    title: "Training".into(),
                    title_custom: false,
                    agent: crate::preferences::AdapterConfig {
                        cli: None,
                        executable: "/test-adapter".into(),
                        arguments: vec![],
                    },
                    turns: vec![turn.clone()],
                    session: None,
                    updated: 0,
                }],
            )
        });
        let window = cx.open_window(size(px(920.), px(650.)), |window, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            let mut local = state(1, "history = []");
            local.path = Some(path.clone());
            book.receive(local, window, cx);
            book.agents.binding_attempted = true;
            book.agents.bound_path = Some(path.clone());
            book.set_agent_project(Some(project), window, cx);
            book.select_agent(target.clone(), window, cx);
            book
        });
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4//8/AAX+Av4N70a4AAAAAElFTkSuQmCC";
        let chart = json!({
            "version": 1, "title": "Training loss", "xlabel": "Epoch", "ylabel": "Loss",
            "x": [1, 2],
            "series": [{"name": "Loss", "values": [0.7, 0.3]}]
        });
        let evidence = ExperimentEvidence {
            session: reference.session.clone(),
            run: SavedRun {
                id: reference.id.clone(),
                cell: None,
                revision: None,
                source: "plt.show()".into(),
                actor: reference.actor.clone(),
                started: true,
                outcome: Some(Outcome::Succeeded),
                outputs: vec![
                    Output {
                        kind: "display_data".into(),
                        data: [
                            (crate::chart::MIME.into(), chart.to_string()),
                            ("image/png".into(), png.into()),
                        ]
                        .into(),
                        ..Output::default()
                    },
                    Output {
                        kind: "display_data".into(),
                        data: [
                            (
                                "application/vnd.turbobook.widget+json".into(),
                                r#"{"widget_id":"saved","kind":"input","label":"Live input","value":"old"}"#.into(),
                            ),
                            ("text/plain".into(), "Original input value".into()),
                        ]
                        .into(),
                        ..Output::default()
                    },
                ],
                duration_ms: Some(289),
            },
        };
        cx.run_until_parked();
        window
            .update(cx, |book, _, cx| {
                let result = prepare(evidence);
                assert!(matches!(&result.1.1[..], [PresentedOutput::Chart(..), PresentedOutput::Text(text)] if text == "Original input value"));
                let token = Arc::new(());
                let cache = &mut book.agents.experiments;
                cache.scope = Some((path.clone(), "test".into()));
                cache.rows.insert(reference.clone(), 0);
                cache.entries.insert(reference.clone(), Entry::Loading(token.clone()));
                assert!(book.finish_experiment_history(
                    &token,
                    std::slice::from_ref(&reference),
                    Ok([result].into()),
                    cx,
                ));
                assert!(matches!(
                    book.conversation_experiment(&turn.context, Some(&turn.actor), &link),
                    Some(ResultView::Saved(_))
                ));
                assert!(book.runs.is_empty());
                assert!(book.connection.is_none());
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let verify_chart = |window: &Window| {
            let nodes = snapshots(window);
            assert!(
                nodes
                    .iter()
                    .any(|node| node.label() == Some("Zoom in around the selected point"))
            );
            assert!(
                !nodes
                    .iter()
                    .any(|node| { node.label().is_some_and(|label| label.starts_with("Keep")) })
            );
        };
        window
            .update(cx, |book, window, cx| {
                let nodes = snapshots(window);
                assert!(
                    nodes
                        .iter()
                        .any(|node| node.label() == Some("Show saved experiment"))
                );
                assert!(
                    !nodes
                        .iter()
                        .any(|node| node.label() == Some("Zoom in around the selected point"))
                );
                book.agents.conversations.get_mut(&target).unwrap().toggle(
                    conversation::Section::Experiments,
                    &turn.id,
                    0,
                );
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, window, cx| {
                verify_chart(window);
                book.follow_agent_receipt(link.clone(), Some(reference.clone()), window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, window, cx| {
                verify_chart(window);
                book.path = Some(PathBuf::from("/test-project/other.ipynb"));
                assert!(book.saved_experiment(&reference).is_none());
                assert!(
                    book.conversation_experiment(&turn.context, Some(&turn.actor), &link)
                        .is_none()
                );
                book.path = Some(path);
                let token = Arc::new(());
                book.agents
                    .experiments
                    .entries
                    .insert(reference.clone(), Entry::Loading(token.clone()));
                assert!(book.finish_experiment_history(
                    &token,
                    std::slice::from_ref(&reference),
                    Err(anyhow::anyhow!("session disconnected")),
                    cx,
                ));
                assert!(matches!(
                    book.saved_experiment(&reference),
                    Some(Entry::Failed)
                ));
                book.agents
                    .experiments
                    .entries
                    .insert(reference.clone(), Entry::Loading(token.clone()));
                assert!(book.finish_experiment_history(
                    &token,
                    std::slice::from_ref(&reference),
                    Ok(HashMap::new()),
                    cx,
                ));
                assert!(matches!(
                    book.saved_experiment(&reference),
                    Some(Entry::Unavailable)
                ));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |_, window, _| {
                assert!(
                    !snapshots(window)
                        .iter()
                        .any(|node| node.label() == Some("Zoom in around the selected point"))
                );
            })
            .unwrap();
    }

    #[test]
    fn keeping_a_pending_receipt_does_not_require_the_earlier_batch() {
        let old = ExperimentRef {
            id: "a2345678901234567890123456789012".into(),
            session: "12345678901234567890123456789012".into(),
            actor: "agent:result@codex".into(),
        };
        let current = ExperimentRef {
            id: "b2345678901234567890123456789012".into(),
            ..old.clone()
        };
        let token = Arc::new(());
        let cache = Cache {
            entries: [(current.clone(), Entry::Loading(token.clone()))].into(),
            ..Cache::default()
        };
        assert!(cache.pending(&[old], &token).is_empty());
        assert_eq!(
            cache.pending(std::slice::from_ref(&current), &token),
            [current]
        );
    }
}
