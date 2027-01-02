use super::*;
use gpui_kit::{component::ActiveTheme as _, list};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Side {
    Current,
    Other,
}

pub(super) struct Review {
    generation: u64,
    branch: String,
    name: String,
    pub(super) data: Comparison,
    editable: Option<usize>,
    cursor: usize,
    current: ListState,
    other: ListState,
    prepared: HashMap<(Side, usize), Vec<Arc<PresentedOutput>>>,
    preparing: HashSet<(Side, usize)>,
}

impl Review {
    pub(super) fn new(generation: u64, info: &BranchInfo, current: &str, data: Comparison) -> Self {
        let editable = (info.parent.as_deref() == Some(current)).then_some(info.inherited);
        let cursor = data
            .other
            .iter()
            .position(|cell| data.selected.first() == Some(&cell.id))
            .unwrap_or(editable.unwrap_or(0));
        let column = |count| ListState::new(count, ListAlignment::Top, px(100.));
        let review = Self {
            generation,
            branch: info.id.clone(),
            name: info.name.clone(),
            cursor,
            editable,
            current: column(data.current.len()),
            other: column(data.other.len()),
            data,
            prepared: HashMap::new(),
            preparing: HashSet::new(),
        };
        review.align();
        review
    }

    fn align(&self) {
        for (list, count) in [
            (&self.current, self.data.current.len()),
            (&self.other, self.data.other.len()),
        ] {
            if count > 0 {
                list.scroll_to(ListOffset {
                    item_ix: self.cursor.min(count - 1),
                    offset_in_item: px(0.),
                });
            }
        }
    }

    fn toggle(&mut self, index: usize) {
        if let Some(start) = self.editable
            && index >= start
            && let Some(cell) = self.data.other.get(index)
        {
            let id = cell.id.clone();
            self.cursor = index;
            toggle_source(&mut self.data, &id);
        }
    }

    fn take_action(&mut self) -> Option<Action> {
        if self.data.selected.is_empty() || self.editable.is_none() {
            return None;
        }
        // The server can reject a stale review. The next submission must preview again.
        Some(match self.data.token.take() {
            Some(token) => Action::KeepCells { token },
            None => Action::PreviewKeep {
                branch: self.branch.clone(),
                cells: self.data.selected.clone(),
            },
        })
    }

    pub(super) fn render(
        &self,
        mut body: Div,
        colors: Colors,
        busy: bool,
        window: &Window,
        cx: &Context<Notebook>,
    ) -> Div {
        if self.data.parent_changed {
            body=body.child(div().text_color(colors.warning).child("Parent inputs changed. Review the selected source. Run it separately against the current inputs."));
        }
        let instruction = if self.editable.is_none() {
            "Compare from the direct parent to copy source."
        } else if self.data.token.is_some() {
            "Review the highlighted cells. ⌘↩ inserts source only. The cells will not run."
        } else {
            "Use ↑ and ↓ to move, Space to select, and ⌘↩ to preview. Results stay in the branch."
        };
        body = body.child(instruction);
        let mut sides = row()
            .items_start()
            .h((window.viewport_size().height - px(280.)).max(px(120.)));
        for (side, id, name, scroll) in [
            (
                Side::Current,
                "review-current",
                "Current notebook",
                &self.current,
            ),
            (Side::Other, "review-other", self.name.as_str(), &self.other),
        ] {
            let weak = cx.weak_entity();
            sides = sides.child(
                div()
                    .id(id)
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .child(
                        div()
                            .text_color(colors.accent)
                            .py_1()
                            .child(name.to_owned()),
                    )
                    .child(
                        list(scroll.clone(), move |index, window, cx| {
                            weak.update(cx, |this, cx| {
                                this.review_row(side, index, colors, window, cx)
                            })
                            .unwrap_or_else(|_| div().into_any_element())
                        })
                        .flex_1()
                        .min_h_0()
                        .w_full(),
                    ),
            );
        }
        body = body.child(sides);
        if self.editable.is_some() {
            let count = self.data.selected.len();
            let label = if self.data.token.is_some() {
                "Insert unexecuted cells"
            } else {
                "Preview selected source"
            };
            body = body.child(
                row()
                    .justify_between()
                    .child(format!("{count} selected"))
                    .child(
                        Button::new("review-submit")
                            .small()
                            .disabled(count == 0 || busy)
                            .label(label)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.submit_review(window, cx)),
                            ),
                    ),
            );
        }
        body
    }
}

impl Notebook {
    fn review_mut(&mut self) -> Option<&mut Review> {
        match &mut self.branches.dialog.as_mut()?.page {
            Page::Compare(review) => Some(review),
            _ => None,
        }
    }

    fn submit_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.branches.busy
            && let Some(action) = self.review_mut().and_then(Review::take_action)
        {
            self.send_branch(action, window, cx);
        }
    }

    pub(in crate::notebook) fn review_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .branches
            .dialog
            .as_ref()
            .is_some_and(|d| d.focus.is_focused(window))
        {
            return false;
        }
        let busy = self.branches.busy;
        let Some(review) = self.review_mut() else {
            return false;
        };
        let key = &event.keystroke;
        match key.key.as_str() {
            "up" | "down" if !key.modifiers.modified() => {
                if key.key == "up" {
                    review.cursor = review.cursor.saturating_sub(1);
                } else {
                    review.cursor = (review.cursor + 1).min(
                        review
                            .data
                            .other
                            .len()
                            .max(review.data.current.len())
                            .saturating_sub(1),
                    );
                }
                review.align();
            }
            "space" if !busy && !key.modifiers.modified() && !event.is_held => {
                review.toggle(review.cursor)
            }
            "enter" if key.modifiers.platform && !event.is_held => self.submit_review(window, cx),
            _ => return false,
        }
        cx.notify();
        true
    }

    fn review_row(
        &mut self,
        side: Side,
        index: usize,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.branches.busy;
        let Some(review) = self.review_mut() else {
            return div().into_any_element();
        };
        let left = review.data.current.get(index);
        let right = review.data.other.get(index);
        let changed = left.zip(right).is_none_or(|(a, b)| {
            a.kind != b.kind
                || a.source != b.source
                || a.sql_into != b.sql_into
                || a.sql_connection != b.sql_connection
        });
        let cell = match side {
            Side::Current => review.data.current.get_mut(index),
            Side::Other => review.data.other.get_mut(index),
        };
        let Some(cell) = cell else {
            return div().into_any_element();
        };
        let selected = side == Side::Other && review.data.selected.contains(&cell.id);
        let selectable = side == Side::Other && review.editable.is_some_and(|start| index >= start);
        let kind = match cell.kind {
            CellKind::Code => "Python".into(),
            CellKind::Markdown => "Markdown".into(),
            CellKind::Sql => format!(
                "SQL @{} → {}",
                cell.sql_connection.as_deref().unwrap_or("local"),
                cell.sql_into.as_deref().unwrap_or("—")
            ),
        };
        let mut result = div()
            .id(("review-row", index))
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .border_t_1()
            .border_color(colors.stroke())
            .when(changed, |d| d.bg(colors.ink(0.04)))
            .when(selected, |d| d.bg(colors.accent.opacity(0.11)))
            .when(index == review.cursor, |d| {
                d.border_l_2().border_color(colors.accent)
            })
            .child(
                row()
                    .justify_between()
                    .h(px(26.))
                    .child(format!("{} · {kind}", index + 1))
                    .when(selectable, |r| {
                        r.child(
                            button("select", if selected { "✓ Selected" } else { "Select" })
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(review) = this.review_mut() {
                                        review.toggle(index);
                                        if let Some(dialog) = &this.branches.dialog {
                                            dialog.focus.focus(window, cx);
                                        }
                                        cx.notify();
                                    }
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(cell.source.clone()),
            );
        let review_generation = review.generation;
        let (prepared_outputs, pending_raw) =
            if let Some(ready) = review.prepared.get(&(side, index)) {
                (Some(ready.clone()), None)
            } else if review.preparing.contains(&(side, index)) {
                (None, None)
            } else if cell.outputs.is_empty() {
                review.prepared.insert((side, index), Vec::new());
                (Some(Vec::new()), None)
            } else {
                review.preparing.insert((side, index));
                (None, Some(std::mem::take(&mut cell.outputs)))
            };
        if let Some(raw_outputs) = pending_raw {
            let bg = cx.background_spawn(async move {
                raw_outputs
                    .into_iter()
                    .map(|output| Arc::new(PresentedOutput::prepare_saved(output)))
                    .collect::<Vec<_>>()
            });
            cx.spawn_in(window, async move |weak, cx| {
                let prepared = bg.await;
                let _ = weak.update_in(cx, |this, _, cx| {
                    this.complete_review_decode(review_generation, side, index, prepared, cx);
                });
            })
            .detach();
        }
        if let Some(outputs) = prepared_outputs {
            for (i, output) in outputs.into_iter().enumerate() {
                result = result.child(div().id(("review-output", i)).child(
                    crate::view::render_output_item(self, output, None, i, colors, window, cx),
                ));
            }
        } else {
            result = result.child(
                div()
                    .text_xs()
                    .text_color(colors.muted)
                    .child("Preparing output…"),
            );
        }
        result.into_any_element()
    }

    fn complete_review_decode(
        &mut self,
        generation: u64,
        side: Side,
        index: usize,
        prepared: Vec<Arc<PresentedOutput>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(review) = self.review_mut()
            && review.generation == generation
        {
            review.preparing.remove(&(side, index));
            review.prepared.insert((side, index), prepared);
            let scroll = match side {
                Side::Current => &review.current,
                Side::Other => &review.other,
            };
            scroll.remeasure_items(index..index + 1);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use gpui_kit::TestAppContext;
    use serde_json::json;
    use std::io::Cursor;
    use turbobook::protocol::Output;

    #[gpui_kit::test]
    fn review_renders_native_tables_and_charts_and_scrolls_columns_independently(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(1180.), px(850.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let snapshot = crate::notebook::tests::state(1, "score");
            let mut current = vec![snapshot.cells[0].clone(); 250];
            let mut other = current.clone();
            current[0].outputs.push(Output {
                data: [(
                    "application/vnd.turbobook.table+json".into(),
                    json!({
                        "total_rows":2,"total_columns":1,"truncated_values":0,
                        "columns":[{"name":"value","dtype":"int"}],"rows":[[5],[8]]
                    })
                    .to_string(),
                )]
                .into(),
                ..Default::default()
            });
            let mut png = Cursor::new(Vec::new());
            image::RgbaImage::new(1, 1)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            other[0].outputs.push(Output {
                data:[("image/png".into(),STANDARD.encode(png.into_inner())),
                (crate::chart::MIME.into(),json!({
                    "version":1,"title":"Score","xlabel":"Step","ylabel":"Score","x":[1,2,3],
                    "series":[{"name":"Score","values":[6,8,7]}]
                }).to_string())].into(),
                ..Default::default()
            });
            let branch = BranchInfo {
                id: "other".into(),
                name: "Experiment".into(),
                parent: Some("root".into()),
                checkpoint: None,
                inherited: 0,
                path: None,
                session: None,
                available: true,
                last_run: None,
                compute: "Local".into(),
            };
            let generation = book.branches.next_compare_generation();
            let review = Review::new(
                generation,
                &branch,
                "root",
                Comparison {
                    current,
                    other,
                    selected: vec![],
                    parent_changed: true,
                    token: None,
                },
            );
            book.receive(snapshot, w, cx);
            book.branch_page(Page::Compare(Box::new(review)), w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, _, cx| {
                let review = book.review_mut().unwrap();
                assert!(matches!(
                    review.prepared[&(Side::Current, 0)][0].as_ref(),
                    PresentedOutput::Table(_)
                ));
                assert!(matches!(
                    review.prepared[&(Side::Other, 0)][0].as_ref(),
                    PresentedOutput::Chart(..)
                ));
                assert!(review.current.bounds_for_item(0).unwrap().size.height > px(100.));
                assert!(review.other.bounds_for_item(0).unwrap().size.height > px(100.));
                assert!(review.other.bounds_for_item(249).is_none());
                review.current.scroll_to(ListOffset {
                    item_ix: 80,
                    offset_in_item: px(0.),
                });
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, _| {
                let review = book.review_mut().unwrap();
                assert_eq!(review.current.logical_scroll_top().item_ix, 80);
                assert_eq!(review.other.logical_scroll_top().item_ix, 0);
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "down");
        window
            .update(cx, |book, _, _| {
                let review = book.review_mut().unwrap();
                assert_eq!(review.current.logical_scroll_top().item_ix, 1);
                assert_eq!(review.other.logical_scroll_top().item_ix, 1);
                review.toggle(1);
                review.data.token = Some("one-use".into());
                assert!(matches!(
                    review.take_action(),
                    Some(Action::KeepCells { .. })
                ));
                assert!(matches!(
                    review.take_action(),
                    Some(Action::PreviewKeep { .. })
                ));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn stale_comparison_decode_does_not_overwrite_newer_comparison(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(1180.), px(850.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let snapshot = crate::notebook::tests::state(1, "score");
            book.receive(snapshot, w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                let snapshot = book.state.clone().unwrap();
                let mut cell_a = snapshot.cells[0].clone();
                cell_a.outputs.push(Output {
                    text: Some("old-branch-output".into()),
                    ..Default::default()
                });
                let mut cell_b = snapshot.cells[0].clone();
                cell_b.outputs.push(Output {
                    text: Some("new-branch-output".into()),
                    ..Default::default()
                });
                let branch_a = BranchInfo {
                    id: "branch-a".into(),
                    name: "Old".into(),
                    parent: Some("root".into()),
                    checkpoint: None,
                    inherited: 0,
                    path: None,
                    session: None,
                    available: true,
                    last_run: None,
                    compute: "Local".into(),
                };
                let branch_b = BranchInfo {
                    id: "branch-b".into(),
                    name: "New".into(),
                    ..branch_a.clone()
                };

                let gen_a = book.branches.next_compare_generation();
                let review_a = Review::new(
                    gen_a,
                    &branch_a,
                    "root",
                    Comparison {
                        current: vec![snapshot.cells[0].clone()],
                        other: vec![cell_a],
                        selected: vec![],
                        parent_changed: false,
                        token: None,
                    },
                );
                book.branch_page(Page::Compare(Box::new(review_a)), w, cx);

                // Immediately open a newer comparison before the older decode completes.
                let gen_b = book.branches.next_compare_generation();
                assert!(gen_b > gen_a);
                let review_b = Review::new(
                    gen_b,
                    &branch_b,
                    "root",
                    Comparison {
                        current: vec![snapshot.cells[0].clone()],
                        other: vec![cell_b],
                        selected: vec![],
                        parent_changed: false,
                        token: None,
                    },
                );
                book.branch_page(Page::Compare(Box::new(review_b)), w, cx);

                // Simulate late completion from gen_a arriving after gen_b became active.
                book.complete_review_decode(
                    gen_a,
                    Side::Other,
                    0,
                    vec![Arc::new(PresentedOutput::Text("stale-output".into()))],
                    cx,
                );
                let review = book.review_mut().unwrap();
                assert_eq!(review.generation, gen_b);
                assert!(
                    !review.prepared.contains_key(&(Side::Other, 0)),
                    "stale generation callback must be ignored"
                );

                // Matching generation callback is accepted.
                book.complete_review_decode(
                    gen_b,
                    Side::Other,
                    0,
                    vec![Arc::new(PresentedOutput::Text("fresh-output".into()))],
                    cx,
                );
                let review = book.review_mut().unwrap();
                assert!(matches!(
                    review.prepared[&(Side::Other, 0)][0].as_ref(),
                    PresentedOutput::Text(text) if text == "fresh-output"
                ));
            })
            .unwrap();
    }
}
