use super::*;

const PAGE: usize = 24;

#[derive(Default)]
pub(super) struct Edits {
    entries: Vec<EditRef>,
    latest: HashMap<String, String>,
    ids: HashSet<String>,
    more: bool,
    loading: bool,
    selected: Option<String>,
    diff: Option<Diff>,
    shown: usize,
}

#[derive(Clone, Copy)]
pub(super) enum DiffSurface {
    Cell,
    Activity,
    Review,
}

pub(super) struct Diff {
    id: String,
    cell: String,
    header: String,
    actor: String,
    lines: Vec<(similar::ChangeTag, String)>,
}

fn revision(r: Option<u64>) -> String {
    r.map(|n| format!("r{n}")).unwrap_or_else(|| "∅".into())
}
fn title(edit: &EditRef) -> String {
    let verb = match edit.kind {
        EditKind::Add => "Added",
        EditKind::Edit => "Edited",
        EditKind::Delete => "Deleted",
    };
    let actor = match edit.actor.kind {
        ActorKind::Mac => "Mac app",
        ActorKind::Terminal => "Terminal",
        ActorKind::Editor => "Notebook editor",
        ActorKind::Cli => crate::agent_ui::actor_name(&edit.actor.id),
    };
    format!(
        "{verb} · {actor} · {} → {}",
        revision(edit.before_revision),
        revision(edit.after_revision)
    )
}

impl Notebook {
    pub(in crate::notebook) fn record_edit(&mut self, edit: EditRef) {
        let e = &mut self.agents.edits;
        if !e.ids.insert(edit.id.clone()) {
            return;
        }
        e.latest.insert(edit.cell.clone(), edit.id.clone());
        e.entries.insert(0, edit);
    }
    pub(in crate::notebook) fn load_edit_index(
        &mut self,
        new_session: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_session {
            self.agents.edits = Default::default();
        }
        if self.connection.is_some() {
            self.fetch_edits(None, window, cx);
        }
    }

    fn fetch_edits(&mut self, before: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.edits.loading {
            return;
        }
        let session = self.state.as_ref().map(|s| s.id.clone());
        self.agents.edits.loading = true;
        let refresh = before.is_none();
        let watermark = self.agents.edits.entries.first().map(|e| e.id.clone());
        self.remote(
            move |c| {
                request(
                    &c,
                    Request::ListEdits {
                        cell: None,
                        before,
                        limit: PAGE,
                    },
                )
            },
            move |n, result, _, _| {
                if n.state.as_ref().map(|s| &s.id) != session.as_ref() {
                    return;
                }
                let e = &mut n.agents.edits;
                e.loading = false;
                match result {
                    Ok(Reply::Edits(rows)) => {
                        if refresh {
                            let cutoff = watermark
                                .as_ref()
                                .and_then(|id| e.entries.iter().position(|x| x.id == *id))
                                .unwrap_or(e.entries.len());
                            e.entries.truncate(cutoff);
                            e.ids = e.entries.iter().map(|entry| entry.id.clone()).collect();
                            e.latest = e
                                .entries
                                .iter()
                                .rev()
                                .map(|r| (r.cell.clone(), r.id.clone()))
                                .collect();
                        }
                        e.more = rows.len() == PAGE;
                        for edit in rows {
                            if !e.ids.insert(edit.id.clone()) {
                                continue;
                            }
                            e.latest
                                .entry(edit.cell.clone())
                                .or_insert_with(|| edit.id.clone());
                            e.entries.push(edit);
                        }
                    }
                    Ok(_) => n.message = Some("The session returned an invalid edit list.".into()),
                    Err(err) => n.message = Some(err.to_string()),
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn show_edit(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.agents.edits.selected = Some(id.clone());
        self.agents.edits.diff = None;
        self.agents.edits.shown = 40;
        self.load_diff(id, false, window, cx);
    }

    pub(super) fn load_diff(
        &mut self,
        id: String,
        review: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = &self.connection else {
            if review && let Some(review) = &mut self.agents.review {
                review.error = Some("Reconnect to load the applied edit.".into());
                cx.notify();
            }
            return;
        };
        let expected = id.clone();
        let client = conn.client();
        let task = cx.background_spawn(async move {
            let Reply::Edit(edit) = request(&client, Request::GetEdit { id: id.clone() })? else {
                bail!("The session returned an invalid edit.");
            };
            let before = edit.before.as_deref().unwrap_or("");
            let after = edit.after.as_deref().unwrap_or("");
            let diff = similar::TextDiff::from_lines(before, after);
            let mut lines = Vec::new();
            for (i, group) in diff.grouped_ops(2).into_iter().enumerate() {
                if i > 0 {
                    lines.push((similar::ChangeTag::Equal, "…".into()));
                }
                for op in group {
                    for change in diff.iter_changes(&op) {
                        lines.push((
                            change.tag(),
                            change.value().trim_end_matches('\n').to_owned(),
                        ));
                    }
                }
            }
            Ok::<_, anyhow::Error>(Diff {
                id,
                cell: edit.change.cell.clone(),
                header: title(&edit.change),
                actor: edit.change.actor.id.clone(),
                lines,
            })
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |n, _, cx| {
                if review {
                    if let Some(review) = &mut n.agents.review
                        && review.link.edit.as_ref() == Some(&expected)
                    {
                        match result {
                            Ok(diff) => review.diff = Some(diff),
                            Err(error) => review.error = Some(error.to_string()),
                        }
                        cx.notify();
                    }
                    return;
                }
                if n.agents.edits.selected.as_ref() != Some(&expected) {
                    return;
                }
                match result {
                    Ok(diff) => {
                        n.remeasure(&diff.cell);
                        n.agents.edits.diff = Some(diff);
                    }
                    Err(e) => n.message = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn diff_view(
        &self,
        diff: &Diff,
        surface: DiffSurface,
        shown: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = Colors::from(cx);
        let mut pane = stack()
            .text_xs()
            .border_l_1()
            .border_color(colors.border)
            .pl_2()
            .child(diff.header.clone());
        if !matches!(surface, DiffSurface::Cell) {
            let details = format!(
                "Actor ID: {}\nEdit ID: {}\nCell ID: {}",
                diff.actor, diff.id, diff.cell
            );
            pane = pane.child(action(
                "edit-details",
                "Edit details",
                move |_, window, cx| {
                    let _answer = window.prompt(
                        PromptLevel::Info,
                        "Edit details",
                        Some(&details),
                        &["OK"],
                        cx,
                    );
                },
                cx,
            ));
        }
        let mut lines = div()
            .id(match surface {
                DiffSurface::Cell => "cell-diff-lines",
                DiffSurface::Activity => "activity-diff-lines",
                DiffSurface::Review => "review-diff-lines",
            })
            .max_h(px(170.))
            .overflow_y_scroll()
            .font_family("Menlo");
        for (tag, line) in diff.lines.iter().take(shown) {
            let (prefix, color) = match tag {
                similar::ChangeTag::Insert => ("+", cx.theme().success),
                similar::ChangeTag::Delete => ("−", cx.theme().danger),
                similar::ChangeTag::Equal => (" ", colors.muted),
            };
            lines = lines.child(div().text_color(color).child(format!("{prefix} {line}")));
        }
        pane = pane.child(lines);
        if diff.lines.len() > shown {
            pane = pane.child(action(
                "more-diff",
                "Show more lines",
                move |n, _, cx| {
                    if matches!(surface, DiffSurface::Review) {
                        if let Some(review) = &mut n.agents.review {
                            review.shown += 80;
                        }
                    } else {
                        n.agents.edits.shown += 80;
                    }
                    cx.notify();
                },
                cx,
            ));
        }
        pane.into_any_element()
    }

    pub(crate) fn render_edits(
        &self,
        cell: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let e = &self.agents.edits;
        if let Some(diff) = e.diff.as_ref().filter(|d| d.cell == cell) {
            return Some(self.diff_view(diff, DiffSurface::Cell, e.shown, cx));
        }
        let id = e.latest.get(cell)?.clone();
        Some(
            action(
                (
                    ElementId::from("cell-edit"),
                    SharedString::from(cell.to_owned()),
                ),
                "View change",
                move |n, w, cx| n.show_edit(id.clone(), w, cx),
                cx,
            )
            .into_any_element(),
        )
    }

    pub(crate) fn render_edit_activity(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let e = &self.agents.edits;
        if e.entries.is_empty() && e.selected.is_none() {
            return None;
        }
        let mut list = stack()
            .id("activity-edits")
            .max_h(px(152.))
            .overflow_y_scroll();
        for edit in &e.entries {
            let id = edit.id.clone();
            let cell = edit.cell.clone();
            let name = self.cell(&cell).map_or_else(
                || "Deleted cell".into(),
                |_| format!("Cell {}", self.row(&cell) + 1),
            );
            list = list.child(action(
                (ElementId::from("show-edit"), SharedString::from(id.clone())),
                format!("{name} · {}", title(edit)),
                move |n, w, cx| {
                    n.reveal_row(&cell, cx);
                    n.show_edit(id.clone(), w, cx);
                },
                cx,
            ));
        }
        if e.more && !e.loading {
            list = list.child(action(
                "earlier-edits",
                "Earlier changes",
                |n, w, cx| {
                    let before = n.agents.edits.entries.last().map(|e| e.id.clone());
                    n.fetch_edits(before, w, cx);
                },
                cx,
            ));
        }
        let mut pane = stack().child(list);
        if let Some(diff) = &e.diff {
            let id = diff.id.clone();
            pane = pane
                .child(
                    div()
                        .id((ElementId::from("selected-edit"), SharedString::from(id)))
                        .child(self.diff_view(diff, DiffSurface::Activity, e.shown, cx)),
                )
                .child(action(
                    "close-diff",
                    "Close change",
                    |n, _, cx| {
                        if let Some(d) = n.agents.edits.diff.take() {
                            n.remeasure(&d.cell);
                        }
                        n.agents.edits.selected = None;
                        cx.notify();
                    },
                    cx,
                ));
        }
        Some(pane.into_any_element())
    }
}

use gpui_kit::component::ActiveTheme as _;
