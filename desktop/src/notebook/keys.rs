//! Notebook commands live outside the text editor. A run changes focus only
//! after the shared session has accepted the revision and the view has caught up.
use super::*;
use turbobook::protocol::{BlockAction, Cursor, Outcome};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    Stay,
    Next,
    Insert,
}

pub(crate) enum Inspector {
    Keys,
    Output(String),
}

pub(crate) struct Overlay {
    pub content: Inspector,
    pub focus: FocusHandle,
    pub prior: Option<FocusHandle>,
    pub scroll: gpui_kit::ScrollHandle,
}

struct PendingBlock {
    cursor: Cursor,
    selection: Vec<String>,
    previous: String,
    row: usize,
    focus: Option<FocusHandle>,
}

#[derive(Default)]
pub(crate) struct Controls {
    pub anchor: Option<String>,
    pub compact: HashSet<String>,
    pub latest: Option<String>,
    pub overlay: Option<Overlay>,
    block: Option<PendingBlock>,
    pub advance: usize,
    pub reading: Option<Pixels>,
    layout: Option<LayoutAnchor>,
    #[cfg(feature = "scroll-benchmark")]
    pub(super) benchmark_started: bool,
}

struct LayoutAnchor {
    id: String,
    offset: ListOffset,
    y: Pixels,
    reading: Option<Pixels>,
}

impl Notebook {
    pub(crate) fn selection(&self) -> std::ops::RangeInclusive<usize> {
        let head = self.row(&self.active);
        let tail = self
            .controls
            .anchor
            .as_ref()
            .and_then(|id| self.positions.get(id))
            .copied()
            .unwrap_or(head);
        head.min(tail)..=head.max(tail)
    }

    pub(crate) fn inherited_selection(&self) -> bool {
        *self.selection().start() < self.inherited_count()
    }

    pub(crate) fn cancel_cell_keys(&mut self) {
        self.pending_delete = false;
        self.pending_yank = false;
        self.pending_fold = false;
        self.controls.anchor = None;
        self.controls.advance = 0;
    }

    pub(super) fn move_selection(
        &mut self,
        down: bool,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = self.row(&self.active);
        if extend && row < self.cell_count() {
            self.controls
                .anchor
                .get_or_insert_with(|| self.active.clone());
        } else {
            self.controls.anchor = None;
        }
        let limit = if extend {
            self.cell_count().saturating_sub(1)
        } else {
            self.rows.len().saturating_sub(1)
        };
        let next = if down {
            (row + 1).min(limit)
        } else {
            row.saturating_sub(1)
        };
        self.controls.reading = None;
        self.navigate_to_cell(next, window, cx);
        cx.notify();
    }

    pub(super) fn send_block(
        &mut self,
        operation: BlockAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.publishing
            || (!matches!(operation, BlockAction::Undo) && self.inherited_selection())
        {
            return;
        }
        if self.block_if_destructive_drive_pull_active("changing cells", cx) {
            return;
        }
        if self.has_draft() {
            self.message = Some("Finish editing before changing the selection.".into());
            cx.notify();
            return;
        }
        let Some(state) = &self.state else { return };
        let cells = self
            .selection()
            .filter_map(|i| state.cells.get(i))
            .map(|c| (c.id.clone(), c.revision))
            .collect::<Vec<_>>();
        let previous = self.active.clone();
        let focus = window.focused(cx);
        let row = *self.selection().start();
        if !self.connected() {
            self.message = Some("Reconnect to Python before changing the selection.".into());
            cx.notify();
            return;
        }
        self.publishing = true;
        self.remote(
            move |client| request(&client, Request::CellBlock { cells, operation }),
            move |this, result, window, cx| match result {
                Ok(Reply::BlockAccepted { cursor, selection }) => {
                    this.controls.block = Some(PendingBlock {
                        cursor,
                        selection,
                        previous,
                        row,
                        focus,
                    });
                    this.finish_block(window, cx);
                }
                Ok(Reply::Ok) => this.finish_publish_step(true, |_, _, _| {}, window, cx),
                Ok(_) => this.finish_publish_step(
                    true,
                    |this, _, _| {
                        this.message =
                            Some("The server did not confirm the selected cells.".into());
                    },
                    window,
                    cx,
                ),
                Err(err) => this.finish_publish_step(
                    true,
                    move |this, _, _| {
                        this.message = Some(format!("Could not change cells. {err}"));
                    },
                    window,
                    cx,
                ),
            },
            window,
            cx,
        );
    }

    #[cfg(test)]
    pub(super) fn arm_pending_block_for_test(
        &mut self,
        cursor: Cursor,
        previous: String,
        focus: Option<FocusHandle>,
    ) {
        self.publishing = true;
        self.controls.block = Some(PendingBlock {
            cursor,
            selection: Vec::new(),
            previous,
            row: 0,
            focus,
        });
    }

    pub(super) fn finish_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(pending), Some(state)) = (&self.controls.block, &self.state) else {
            return;
        };
        if pending.cursor.session != state.id {
            self.controls.block = None;
            self.finish_publish_step(true, |_, _, _| {}, window, cx);
            return;
        }
        if pending.cursor.sequence > state.event {
            return;
        }
        let pending = self.controls.block.take().expect("accepted block");
        self.finish_publish_step(
            false,
            move |this, window, cx| {
                if pending.focus != window.focused(cx)
                    || (this.active != pending.previous && this.cell(&pending.previous).is_some())
                {
                    return;
                }
                let target = pending
                    .selection
                    .last()
                    .cloned()
                    .or_else(|| this.cell(&pending.previous).map(|c| c.id.clone()))
                    .unwrap_or_else(|| this.rows[pending.row.min(this.rows.len() - 1)].clone());
                if !pending.selection.is_empty() || this.cell(&pending.previous).is_none() {
                    this.controls.anchor = pending
                        .selection
                        .first()
                        .filter(|id| **id != target)
                        .cloned();
                }
                this.navigate_to_cell(this.row(&target), window, cx);
                this.focus.focus(window, cx);
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(crate) fn run_selected(
        &mut self,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rows.is_empty() || self.controls.overlay.is_some() || self.inherited_selection() {
            return;
        }
        if self.block_if_destructive_drive_pull_active("running cells", cx) {
            self.controls.advance = 0;
            return;
        }
        if self.publishing {
            if destination == Destination::Next && self.controls.advance > 0 {
                self.controls.advance =
                    self.controls.advance.saturating_add(1).min(self.rows.len());
            }
            return;
        }
        if destination == Destination::Next {
            self.controls.advance = self.controls.advance.max(1);
        }
        let id = self.active.clone();
        let prior = window.focused(cx);
        let selection = self.selection();
        let end = self.rows[*selection.end()].clone();
        let is_markdown = self.cell(&id).is_some_and(|c| c.kind == CellKind::Markdown);
        if selection.start() != selection.end() {
            if let Some(row) = selection.clone().find(|&row| {
                let id = &self.rows[row];
                self.fields.get(id).is_some_and(|field| field.dirty(id, cx))
            }) {
                self.message = Some(format!(
                    "Cell {} has an unsaved edit. Save it before running the selection.",
                    row + 1
                ));
                self.controls.advance = 0;
                cx.notify();
                return;
            }
            if !self.connected() {
                self.message = Some("Reconnect to Python before running a cell.".into());
                self.controls.advance = 0;
                cx.notify();
                return;
            }
            let cells = selection
                .filter_map(|ix| self.cell(&self.rows[ix]))
                .map(|c| (c.id.clone(), c.revision))
                .collect();
            let operation = BlockAction::Run {
                request_id: uuid::Uuid::new_v4().to_string(),
            };
            self.publishing = true;
            self.remote(
                move |client| request(&client, Request::CellBlock { cells, operation }),
                move |this, result, window, cx| {
                    this.finish_selection_run_reply(
                        result,
                        destination,
                        &id,
                        &end,
                        prior,
                        window,
                        cx,
                    );
                },
                window,
                cx,
            );
            return;
        }
        if !is_markdown && !self.connected() {
            self.controls.advance = 0;
            self.message = Some("Reconnect to Python before running a cell.".into());
            cx.notify();
            return;
        }
        if id.is_empty() && !self.has_active_draft() {
            self.controls.advance = 0;
            return;
        }
        let finish: Action = Box::new(move |this, window, cx| {
            if is_markdown && this.editing_markdown.as_ref() == Some(&id) {
                this.editing_markdown = None;
                this.remeasure(&id);
            }
            let target = if id.is_empty() {
                this.controls.latest.clone().unwrap_or_default()
            } else {
                id.clone()
            };
            if !is_markdown {
                this.track_result(&target, destination);
            }
            this.after_run(destination, &id, &target, prior, window, cx);
        });
        if is_markdown && !self.connected() {
            finish(self, window, cx)
        } else {
            self.publish(!is_markdown, finish, window, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_selection_run_reply(
        &mut self,
        result: Result<Reply>,
        destination: Destination,
        id: &str,
        end: &str,
        prior: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Reply::Runs(runs)) => {
                self.finish_publish_step(
                    false,
                    move |this, window, cx| {
                        for run in runs {
                            if let Some(cell_id) = run.cell {
                                this.track_result(&cell_id, destination);
                            }
                        }
                        this.after_run(destination, id, end, prior, window, cx);
                    },
                    window,
                    cx,
                );
            }
            _ => {
                self.finish_publish_step(
                    true,
                    |this, _, _| {
                        this.message = Some(
                            "Could not run the selection. Check the connection and selected revisions."
                                .into(),
                        );
                    },
                    window,
                    cx,
                );
            }
        }
    }

    pub(super) fn track_result(&mut self, id: &str, destination: Destination) {
        self.controls.latest = Some(id.to_owned());
        if destination == Destination::Stay {
            self.controls.compact.remove(id);
        } else if self.cell_outputs.get(id).is_none_or(|r| r.count == 0) {
            self.controls.compact.insert(id.to_owned());
        }
    }

    fn after_run(
        &mut self,
        destination: Destination,
        id: &str,
        end: &str,
        prior: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active != id || window.focused(cx) != prior || self.cell(end).is_none() {
            self.controls.advance = 0;
            return;
        }
        let count = std::mem::take(&mut self.controls.advance);
        self.controls.reading = None;
        if destination != Destination::Stay {
            self.controls.anchor = None;
        }
        match destination {
            Destination::Stay => {
                if id.is_empty() {
                    self.enter_now(end, true, false, window, cx);
                } else if self.cell(id).is_some_and(|c| c.kind == CellKind::Markdown) {
                    self.focus.focus(window, cx);
                }
            }
            Destination::Next => {
                let next = (self.row(end) + 1).min(self.cell_count());
                self.navigate_to_cell(next, window, cx);
                self.focus.focus(window, cx);
                if count > 1 && next < self.cell_count() {
                    self.controls.advance = count - 1;
                    self.run_selected(Destination::Next, window, cx)
                }
            }
            Destination::Insert => self.insert_cell_below(end, window, cx),
        }
        cx.notify();
    }

    pub(crate) fn inspect(
        &mut self,
        content: Inspector,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prior = window.focused(cx);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.controls.overlay = Some(Overlay {
            content,
            focus,
            prior,
            scroll: gpui_kit::ScrollHandle::new(),
        });
        cx.notify();
    }

    pub(crate) fn dismiss_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(overlay) = self.controls.overlay.take() {
            overlay
                .prior
                .unwrap_or_else(|| self.focus.clone())
                .focus(window, cx);
            cx.notify()
        }
    }

    fn active_run(&self, id: &str) -> Option<&RunView> {
        self.state
            .as_ref()?
            .active
            .as_ref()
            .and_then(|key| self.runs.get(key))
            .filter(|view| view.run.cell.as_deref() == Some(id))
    }

    pub(crate) fn result_range(&self, id: &str) -> Option<OutputRange> {
        let run = self.active_run(id).or_else(|| {
            self.runs_by_cell
                .get(id)
                .and_then(|r| r.latest.as_ref())
                .filter(|run_id| !self.is_run_output_expired(run_id))
                .and_then(|r| self.runs.get(r))
                .filter(|view| !self.output_owner_has_error(&view.outputs.owner))
        });
        run.filter(|r| r.outputs.count > 0)
            .map(|r| r.outputs.clone())
            .or_else(|| self.cell_outputs.get(id).cloned())
    }

    pub(crate) fn result_status(&self, id: &str) -> &'static str {
        if self.active_run(id).is_some() {
            return "Running";
        }
        if let Some(index) = self.runs_by_cell.get(id) {
            if !index.waiting.is_empty() {
                return "Queued";
            }
            if let Some(run) = index.latest.as_ref().and_then(|r| self.runs.get(r)) {
                match run.run.outcome {
                    None => return "Running",
                    Some(Outcome::Failed) => return "Error",
                    Some(Outcome::Interrupted) => return "Interrupted",
                    Some(Outcome::Unknown) => return "Unknown",
                    _ => {}
                }
            }
        }
        if self.cell_outputs.get(id).is_some_and(|r| r.count > 0) {
            "Output"
        } else {
            "No output"
        }
    }
}

impl Controls {
    pub(super) fn inspecting(&self, run: &Run) -> bool {
        matches!(self.overlay.as_ref().map(|o| &o.content),
            Some(Inspector::Output(id)) if run.cell.as_ref()==Some(id))
    }

    pub(super) fn inspecting_cell(&self, cell_id: &str) -> bool {
        matches!(
            self.overlay.as_ref().map(|o| &o.content),
            Some(Inspector::Output(id)) if id == cell_id
        )
    }

    pub(super) fn reset_requests(&mut self) {
        self.advance = 0;
        self.block = None;
    }
}

impl Notebook {
    pub(super) fn move_selected(
        &mut self,
        down: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controls.anchor.is_some() {
            self.send_block(BlockAction::Move { down }, window, cx);
        } else {
            self.move_cell(
                self.active.clone(),
                if down {
                    MoveTarget::Down
                } else {
                    MoveTarget::Up
                },
                window,
                cx,
            );
        }
    }

    pub(super) fn scroll_inspector(&self, key: &str, window: &Window, cx: &mut Context<Self>) {
        let Some(view) = &self.controls.overlay else {
            return;
        };
        let step = window.viewport_size().height * 0.55;
        let delta = match key {
            "up" => px(-26.),
            "down" => px(26.),
            "pageup" => -step,
            "pagedown" => step,
            "home" => px(-1e8),
            _ => px(1e8),
        };
        if let Inspector::Output(id) = &view.content
            && let Some(range) = self.result_range(id)
            && let Some(output) = self.outputs.get(&range.owner)
            && let Some(OutputItem::Stream(_, transcript)) = output.values.last()
        {
            let pane = Transcript::pane(transcript, crate::transcript::Pane::Inspector, cx);
            pane.update(cx, |p, cx| p.navigate(key, delta, cx));
        }
        if key == "end" {
            view.scroll.scroll_to_bottom();
        } else {
            let mut offset = view.scroll.offset();
            offset.y = (offset.y - delta).clamp(-view.scroll.max_offset().y, px(0.));
            view.scroll.set_offset(offset);
        }
        cx.notify();
    }

    // The GPUI list preserves its first row. When the reader or editor is below a
    // resizing row, preserve that row's screen position instead. Coalesce per frame.
    pub(super) fn keep_position(&mut self, changed: &str) {
        if self.controls.layout.is_some() || self.scroll.is_scrollbar_dragging() {
            return;
        }
        let Some(&index) = self.positions.get(changed) else {
            return;
        };
        let top = self.scroll.logical_scroll_top();
        if index < top.item_ix {
            return;
        }
        let viewport = self.scroll.viewport_bounds();
        let anchor = if let Some(y) = self.controls.reading {
            let mut i = top.item_ix;
            while let Some(b) = self.scroll.bounds_for_item(i) {
                if b.bottom() > y || b.bottom() >= viewport.bottom() {
                    break;
                }
                i += 1;
            }
            i
        } else {
            self.row(&self.active)
        };
        if anchor <= index {
            return;
        }
        let Some(bounds) = self
            .scroll
            .bounds_for_item(anchor)
            .filter(|b| b.intersects(&viewport))
        else {
            return;
        };
        self.controls.layout = Some(LayoutAnchor {
            id: self.rows[anchor].clone(),
            offset: top,
            y: bounds.top(),
            reading: self.controls.reading,
        });
    }

    pub(crate) fn take_layout_anchor(
        &mut self,
    ) -> Option<(usize, Pixels, gpui_kit::Bounds<Pixels>)> {
        let saved = self.controls.layout.take()?;
        let index = *self.positions.get(&saved.id)?;
        if self.controls.reading != saved.reading
            || self.scroll.logical_scroll_top() != saved.offset
            || (saved.reading.is_none() && self.active != saved.id)
        {
            return None;
        }
        let viewport = self.scroll.viewport_bounds();
        Some((index, saved.y, viewport))
    }
}
