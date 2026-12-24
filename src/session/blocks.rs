use super::*;

#[derive(Clone)]
pub(super) struct UndoGuard {
    pub actor: String,
    pub after: Vec<(String, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StructureAction {
    Undo,
    UndoBlock,
    Redo,
}

impl StructureAction {
    fn history(self, session: &mut Session) -> &mut VecDeque<StructureSnapshot> {
        match self {
            Self::Undo | Self::UndoBlock => &mut session.undo_stack,
            Self::Redo => &mut session.redo_stack,
        }
    }
}

impl Session {
    pub(super) fn structure_key(&self) -> Vec<(String, u64)> {
        self.notebook
            .cells
            .iter()
            .map(|c| (c.id.clone(), self.revisions[&c.id]))
            .collect()
    }

    pub(super) fn structure_guard(&self, actor: &str) -> UndoGuard {
        UndoGuard {
            actor: actor.to_owned(),
            after: self.structure_key(),
        }
    }

    pub(super) fn restore_structure(&mut self, actor: &str, action: StructureAction) -> Response {
        let local = action == StructureAction::UndoBlock;
        let expected = self.structure_key();
        let history = action.history(self);
        let guard = history
            .back()
            .and_then(|s| s.undo.as_ref())
            .ok_or_else(|| {
                Fault::conflict(match action {
                    StructureAction::Redo => "nothing to redo",
                    _ => "nothing to undo",
                })
            })?;
        if (local && guard.actor != actor) || guard.after != expected {
            return Err(Fault::conflict(
                "The notebook changed after this operation. Review the cells first.",
            ));
        }
        let mut target = history.pop_back().expect("validated structure history");
        let mut current = self.capture_structure();
        if target.worker_generation != self.worker_generation {
            target.results.clear();
        }
        let mut selection = Vec::new();
        // An execution can change results without changing the source revision.
        let live: HashMap<_, _> = current
            .cells
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.as_str(), i))
            .collect();
        for cell in &mut target.cells {
            if let Some(&index) = live
                .get(cell.id.as_str())
                .filter(|_| self.revisions.get(&cell.id) == target.revisions.get(&cell.id))
            {
                std::mem::swap(cell, &mut self.notebook.cells[index]);
                target.results.remove(&cell.id);
                if let Some(&result) = self.results.get(&cell.id) {
                    target.results.insert(cell.id.clone(), result);
                }
            } else if local {
                selection.push(cell.id.clone());
            }
        }
        self.notebook.cells = target.cells;
        self.revisions = target.revisions;
        self.results = target.results;
        self.kept = target.kept;
        self.revision += 1;
        if let Err(error) = self.checkpoint() {
            let mut reverted = self.capture_structure();
            reverted.undo = target.undo;
            self.notebook.cells = current.cells;
            self.revisions = current.revisions;
            self.results = current.results;
            self.kept = current.kept;
            self.revision -= 1;
            action.history(self).push_back(reverted);
            return Err(error.into());
        }
        current.undo = Some(self.structure_guard(actor));
        let (inverse, event) = if action == StructureAction::Redo {
            (&mut self.undo_stack, "structure_redone")
        } else {
            (&mut self.redo_stack, "structure_undone")
        };
        Self::retain_structure(inverse, current);
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        self.emit(event, None, Some(actor), None);
        self.replay.invalidate();
        if local {
            return Ok(Reply::BlockAccepted {
                cursor: self.cursor(),
                selection,
            });
        }
        Ok(Reply::Snapshot(self.snapshot()))
    }

    pub(super) fn cell_block(
        &mut self,
        cells: Vec<(String, u64)>,
        operation: BlockAction,
        actor: &str,
    ) -> Response {
        if matches!(operation, BlockAction::Undo) {
            return self.restore_structure(actor, StructureAction::UndoBlock);
        }
        let start = match cells.first() {
            Some((first, revision)) => self.require_cell(first, *revision)?,
            None if matches!(operation, BlockAction::Paste { .. }) => self.notebook.cells.len(),
            None => return Err(Fault::invalid("select at least one cell")),
        };
        if start < self.branch.inherited
            || (start == self.branch.inherited
                && start != 0
                && matches!(operation, BlockAction::Move { down: false }))
        {
            return Err(Fault::conflict("Inherited cells are read-only."));
        }
        let end = start + cells.len();
        let len = self.notebook.cells.len();
        if end > len
            || cells
                .iter()
                .zip(&self.notebook.cells[start..end])
                .any(|((id, r), c)| c.id != *id || self.revisions[id] != *r)
        {
            return Err(Fault::conflict(
                "The selected cells changed. Select them again.",
            ));
        }
        if let BlockAction::Run { request_id } = &operation {
            if request_id.is_empty() || request_id.len() > 256 {
                return Err(Fault::invalid("invalid request ID"));
            }
            let request_id = request_id.clone();
            let request = Request::CellBlock { cells, operation };
            if let Some((prior, ids)) = self.batch_requests.get(&request_id) {
                if prior != &request {
                    return Err(Fault::conflict("request ID already used"));
                }
                return Ok(Reply::Runs(
                    ids.iter()
                        .map(|id| self.get_run(id).cloned())
                        .collect::<Result<_, _>>()?,
                ));
            }
            if self.requests.contains_key(&request_id) {
                return Err(Fault::conflict("request ID already used"));
            }
            return self.queue_range(start..end, request_id, request, actor);
        }
        let before = self.capture_structure();
        let mut selection = Vec::new();
        match operation {
            BlockAction::Move { down } => {
                if down && end < len {
                    self.notebook.cells[start..=end].rotate_right(1);
                } else if !down && start > 0 {
                    self.notebook.cells[start - 1..end].rotate_left(1);
                } else {
                    return Ok(Reply::Ok);
                }
            }
            BlockAction::Delete => {
                for cell in self.notebook.cells.drain(start..end) {
                    self.revisions.remove(&cell.id);
                    self.results.remove(&cell.id);
                }
                self.kept.retain(|_, id| self.revisions.contains_key(id));
                if let Some(cell) = self
                    .notebook
                    .cells
                    .get(start.min(self.notebook.cells.len().saturating_sub(1)))
                {
                    selection.push(cell.id.clone());
                }
            }
            BlockAction::Paste { above, cells } => {
                if cells.is_empty() {
                    return Err(Fault::invalid("nothing to paste"));
                }
                let index = if above { start } else { end };
                let copied = cells
                    .into_iter()
                    .map(|(kind, source)| {
                        let cell = StoredCell::new_with_kind(kind, source);
                        self.revisions.insert(cell.id.clone(), 1);
                        selection.push(cell.id.clone());
                        cell
                    })
                    .collect::<Vec<_>>();
                self.notebook.cells.splice(index..index, copied);
            }
            BlockAction::Convert { to } => {
                if self.notebook.cells[start..end].iter().all(|c| c.kind == to) {
                    return Ok(Reply::Ok);
                }
                for cell in &mut self.notebook.cells[start..end] {
                    if cell.kind == to {
                        continue;
                    }
                    cell.kind = to;
                    cell.clear_result();
                    self.results.remove(&cell.id);
                    let revision = self
                        .revisions
                        .get_mut(&cell.id)
                        .expect("selected cell revision");
                    *revision += 1;
                    cell.set_source_revision(*revision);
                }
            }
            BlockAction::Run { .. } | BlockAction::Undo => unreachable!(),
        }
        self.revision += 1;
        if let Err(error) = self.checkpoint() {
            self.notebook.cells = before.cells;
            self.revisions = before.revisions;
            self.results = before.results;
            self.kept = before.kept;
            self.revision -= 1;
            return Err(error.into());
        }
        self.push_structure_undo(before, actor);
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        self.emit("cells_changed", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::BlockAccepted {
            cursor: self.cursor(),
            selection,
        })
    }
}
