use super::*;
use gpui_kit::{
    ScrollHandle,
    base::{ElementExt as _, Scrollbar, SelectableText, TextSelectionScopeId},
};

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
    activity_scroll: ScrollHandle,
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
    before_revision: Option<u64>,
    after_revision: Option<u64>,
    lines: Vec<(similar::ChangeTag, String)>,
    selection: [TextSelectionScopeId; 3],
    scroll: [ScrollHandle; 3],
}

fn actor_display_name(actor: &turbobook::protocol::Actor) -> &'static str {
    match actor.kind {
        ActorKind::Mac => "Mac app",
        ActorKind::Terminal => "Terminal",
        ActorKind::Editor => "Another editor",
        ActorKind::Cli => crate::agent_ui::actor_name(&actor.id),
    }
}

fn title(edit: &EditRef) -> String {
    let verb = match edit.kind {
        EditKind::Add => "Added",
        EditKind::Edit => "Edited",
        EditKind::Delete => "Deleted",
    };
    format!("{verb} by {}", actor_display_name(&edit.actor))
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
                    Ok(_) => n.message = Some("Could not load the change history.".into()),
                    Err(err) => {
                        n.message = Some(crate::agent_runtime::user_error(
                            &err,
                            "Could not load the change history.",
                        ))
                    }
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn show_edit(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.agents.edits.selected = Some(id.clone());
        if let Some(diff) = self.agents.edits.diff.take() {
            self.remeasure(&diff.cell);
        }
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
            Ok::<_, anyhow::Error>((edit.change, lines))
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await.map(|(change, lines)| Diff {
                header: title(&change),
                id: change.id,
                cell: change.cell,
                actor: change.actor.id,
                before_revision: change.before_revision,
                after_revision: change.after_revision,
                lines,
                selection: std::array::from_fn(|_| TextSelectionScopeId::new()),
                scroll: std::array::from_fn(|_| ScrollHandle::new()),
            });
            let _ = weak.update_in(cx, |n, _, cx| {
                if review {
                    if let Some(review) = &mut n.agents.review
                        && review.link.edit.as_ref() == Some(&expected)
                    {
                        match result {
                            Ok(diff) => review.diff = Some(diff),
                            Err(error) => {
                                review.error = Some(crate::agent_runtime::user_error(
                                    &error,
                                    "Could not load the change.",
                                ))
                            }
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
                    Err(e) => {
                        n.message = Some(crate::agent_runtime::user_error(
                            &e,
                            "Could not load the change.",
                        ))
                    }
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
            let mut details = format!(
                "Actor ID: {}\nEdit ID: {}\nCell ID: {}",
                diff.actor, diff.id, diff.cell
            );
            if let Some(before) = diff.before_revision {
                details.push_str(&format!("\nPrevious revision: {before}"));
            }
            if let Some(after) = diff.after_revision {
                details.push_str(&format!("\nUpdated revision: {after}"));
            }
            pane = pane.child(row().child(action(
                "edit-details",
                "Technical details…",
                move |_, window, cx| {
                    crate::view::technical_details(
                        "Edit technical details",
                        details.clone(),
                        window,
                        cx,
                    );
                },
                cx,
            )));
        }
        let scroll = &diff.scroll[surface as usize];
        let mut lines = div()
            .id(match surface {
                DiffSurface::Cell => "cell-diff-lines",
                DiffSurface::Activity => "activity-diff-lines",
                DiffSurface::Review => "review-diff-lines",
            })
            .max_h(px(170.))
            .overflow_y_scroll()
            .track_scroll(scroll)
            .pr_2()
            .font_family(cx.theme().mono_font_family.clone());
        for (index, (tag, line)) in diff.lines.iter().take(shown).enumerate() {
            let (prefix, color) = match tag {
                similar::ChangeTag::Insert => ("+", cx.theme().success),
                similar::ChangeTag::Delete => ("−", cx.theme().danger),
                similar::ChangeTag::Equal => (" ", colors.muted),
            };
            lines = lines.child(div().text_color(color).child(
                SelectableText::new(index, format!("{prefix} {line}")).document_order(index as u64),
            ));
        }
        pane = pane.child(
            div()
                .relative()
                .child(lines)
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(scroll)
                            .id("diff-scrollbar")
                            .viewport_from_layout(),
                    ),
                )
                .text_selection_scope(diff.selection[surface as usize]),
        );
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

    fn close_edit(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(diff) = self.agents.edits.diff.take() {
            self.remeasure(&diff.cell);
        }
        self.agents.edits.selected = None;
        cx.notify();
    }

    pub(crate) fn render_edits(
        &self,
        cell: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let e = &self.agents.edits;
        if let Some(diff) = e.diff.as_ref().filter(|d| d.cell == cell) {
            return Some(
                stack()
                    .child(self.diff_view(diff, DiffSurface::Cell, e.shown, cx))
                    .child(row().child(action(
                        "close-cell-diff",
                        "Close change",
                        Self::close_edit,
                        cx,
                    )))
                    .into_any_element(),
            );
        }
        let id = e.latest.get(cell)?;
        let edit = e.entries.iter().find(|entry| entry.id == *id)?;
        if edit.actor.kind == ActorKind::Mac {
            return None;
        }
        let id = id.clone();
        Some(
            row()
                .child(action(
                    (
                        ElementId::from("cell-edit"),
                        SharedString::from(cell.to_owned()),
                    ),
                    "View change",
                    move |n, w, cx| n.show_edit(id.clone(), w, cx),
                    cx,
                ))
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
            .overflow_y_scroll()
            .track_scroll(&e.activity_scroll)
            .pr_2();
        for edit in &e.entries {
            let id = edit.id.clone();
            let cell = edit.cell.clone();
            let name = self.cell(&cell).map_or_else(
                || "Deleted cell".into(),
                |_| format!("Cell {}", self.row(&cell) + 1),
            );
            list = list.child(
                action(
                    (ElementId::from("show-edit"), SharedString::from(id.clone())),
                    format!("{name} · {}", title(edit)),
                    move |n, w, cx| {
                        n.reveal_row(&cell, cx);
                        n.show_edit(id.clone(), w, cx);
                    },
                    cx,
                )
                .w_full()
                .justify_start(),
            );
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
        let mut pane = stack().child(
            div().relative().child(list).child(
                div().absolute().inset_0().child(
                    Scrollbar::vertical(&e.activity_scroll)
                        .id("activity-edits-scrollbar")
                        .viewport_from_layout(),
                ),
            ),
        );
        if let Some(diff) = &e.diff {
            let id = diff.id.clone();
            pane = pane
                .child(
                    div()
                        .id((ElementId::from("selected-edit"), SharedString::from(id)))
                        .child(self.diff_view(diff, DiffSurface::Activity, e.shown, cx)),
                )
                .child(row().child(action("close-diff", "Close change", Self::close_edit, cx)));
        }
        Some(pane.into_any_element())
    }
}

use gpui_kit::component::ActiveTheme as _;
