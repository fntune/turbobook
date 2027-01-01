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
            Self::Undo | Self::UndoBlock => &mut session.history.undo_stack,
            Self::Redo => &mut session.history.redo_stack,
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
        let history_ref = match action {
            StructureAction::Undo | StructureAction::UndoBlock => &self.history.undo_stack,
            StructureAction::Redo => &self.history.redo_stack,
        };
        let guard = history_ref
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
        // Pre-validate and compute strictly monotonic revisions BEFORE popping the undo/redo
        // entry so overflow aborts cleanly without mutating history or notebook state.
        let live: HashMap<_, _> = self
            .notebook
            .cells
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.as_str(), i))
            .collect();
        let resolved_revs: Vec<Option<u64>> = {
            let target_ref = history_ref.back().expect("validated structure history");
            let mut revs = vec![None; target_ref.cells.len()];
            for (idx, cell) in target_ref.cells.iter().enumerate() {
                let same_content_in_live = live.get(cell.id.as_str()).and_then(|&live_idx| {
                    let live_cell = &self.notebook.cells[live_idx];
                    (live_cell.kind == cell.kind
                        && live_cell.source == cell.source
                        && live_cell.sql_connection() == cell.sql_connection()
                        && live_cell.sql_into() == cell.sql_into())
                    .then_some(live_idx)
                });
                let target_rev = target_ref
                    .revisions
                    .get(&cell.id)
                    .copied()
                    .unwrap_or_else(|| cell.source_revision());
                let highest = self.highest_reserved_revisions.get(&cell.id).copied();
                if let Some(live_idx) = same_content_in_live {
                    // Cell content/kind/SQL metadata is identical to live: preserve live revision
                    // (never regressing it backwards if an earlier undo monotonically bumped it).
                    let live_rev = self.revisions[&self.notebook.cells[live_idx].id];
                    let kept_rev = live_rev.max(target_rev);
                    if kept_rev != target_rev {
                        revs[idx] = Some(kept_rev);
                    }
                } else if highest.is_some_and(|h| target_rev <= h)
                    || live.contains_key(cell.id.as_str())
                {
                    // Cell content/kind/SQL metadata changed OR previously known cell ID is being
                    // restored after deletion/removal: strictly advance past session high-water
                    // mark AND any retained stale result_revision so new source_revision never
                    // collides with a stale result_revision!
                    let retained_stale = cell
                        .result_revision()
                        .filter(|&res_rev| res_rev != target_rev)
                        .unwrap_or(0);
                    let next = highest
                        .unwrap_or(0)
                        .max(target_rev)
                        .max(retained_stale)
                        .checked_add(1)
                        .ok_or_else(|| {
                            Fault::conflict(format!("cell '{}' revision reached u64::MAX", cell.id))
                        })?;
                    revs[idx] = Some(next);
                }
            }
            revs
        };
        let mut target = action
            .history(self)
            .pop_back()
            .expect("validated structure history");
        // Preserve the untouched original history entry BEFORE mutating revisions so a failed
        // journal checkpoint restores the exact pre-bump snapshot (keeping prior undo guards valid).
        let original_target = target.clone();
        let mut current = self.capture_structure();
        if target.worker_generation != self.supervisor.worker_generation
            || target.kernel_generation != self.supervisor.kernel_generation
        {
            target.results.clear();
        }
        let pre_bump_key: Vec<(String, u64)> = target
            .cells
            .iter()
            .map(|c| {
                let rev = target
                    .revisions
                    .get(&c.id)
                    .copied()
                    .unwrap_or_else(|| c.source_revision());
                (c.id.clone(), rev)
            })
            .collect();
        let live: HashMap<_, _> = current
            .cells
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.as_str(), i))
            .collect();
        let mut selection = Vec::new();
        let mut preserved_output_generations = HashMap::new();
        // An execution can change results without changing the source revision.
        for (idx, cell) in target.cells.iter_mut().enumerate() {
            if let Some(&index) = live.get(cell.id.as_str()).filter(|&&live_idx| {
                let live_cell = &self.notebook.cells[live_idx];
                live_cell.kind == cell.kind
                    && live_cell.source == cell.source
                    && live_cell.sql_connection() == cell.sql_connection()
                    && live_cell.sql_into() == cell.sql_into()
            }) {
                let prev_gen = self.cell_generation(&cell.id);
                preserved_output_generations.insert(cell.id.clone(), prev_gen);
                std::mem::swap(cell, &mut self.notebook.cells[index]);
                target.results.remove(&cell.id);
                if let Some(&result) = self.results.get(&cell.id) {
                    target.results.insert(cell.id.clone(), result);
                }
                let live_rev = self.revisions[&cell.id];
                let old_source_rev = cell.source_revision();
                target.revisions.insert(cell.id.clone(), live_rev);
                if old_source_rev != live_rev {
                    if cell.result_revision() == Some(old_source_rev) {
                        cell.set_result_revision(live_rev);
                    }
                    if target.results.get(&cell.id).copied() == Some(old_source_rev) {
                        target.results.insert(cell.id.clone(), live_rev);
                    }
                    cell.set_source_revision(live_rev);
                }
            } else {
                if let Some(&live_idx) = live.get(cell.id.as_str())
                    && self.notebook.cells[live_idx].outputs == cell.outputs
                    && self.results.get(&cell.id) == target.results.get(&cell.id)
                {
                    let prev_gen = self.cell_generation(&cell.id);
                    preserved_output_generations.insert(cell.id.clone(), prev_gen);
                }
                if let Some(next_rev) = resolved_revs[idx] {
                    let restored_source_rev = target
                        .revisions
                        .get(&cell.id)
                        .copied()
                        .unwrap_or_else(|| cell.source_revision());
                    // Translate fresh result_revision (`result_revision == restored_source_rev`)
                    // to the monotonically bumped revision in BOTH stored cell metadata and the
                    // live `results` map; leave genuinely stale results untouched!
                    if cell.result_revision() == Some(restored_source_rev) {
                        cell.set_result_revision(next_rev);
                    }
                    if target.results.get(&cell.id).copied() == Some(restored_source_rev) {
                        target.results.insert(cell.id.clone(), next_rev);
                    }
                    if cell.source_revision() != next_rev {
                        cell.set_source_revision(next_rev);
                    }
                    target.revisions.insert(cell.id.clone(), next_rev);
                }
                if local {
                    selection.push(cell.id.clone());
                }
            }
        }
        self.notebook.cells = target.cells;
        self.revisions = target.revisions;
        self.results = target.results;
        self.queue.kept = target.kept;
        self.revision += 1;
        if let Err(error) = self.checkpoint() {
            self.notebook.cells = current.cells;
            self.revisions = current.revisions;
            self.results = current.results;
            self.queue.kept = current.kept;
            self.revision -= 1;
            action.history(self).push_back(original_target);
            return Err(error.into());
        }
        self.record_all_current_revisions();
        let post_bump_key = self.structure_key();
        if post_bump_key != pre_bump_key
            && let Some(next) = action.history(self).back_mut()
            && let Some(next_guard) = next.undo.as_mut()
            && next_guard.after == pre_bump_key
        {
            next_guard.after = post_bump_key;
        }
        current.undo = Some(self.structure_guard(actor));
        let (inverse, event) = if action == StructureAction::Redo {
            (&mut self.history.undo_stack, "structure_redone")
        } else {
            (&mut self.history.redo_stack, "structure_undone")
        };
        Self::retain_structure(inverse, current);
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations = preserved_output_generations;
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
            if let Some((prior, ids)) = self.queue.batch_requests.get(&request_id) {
                if prior != &request {
                    return Err(Fault::conflict("request ID already used"));
                }
                return Ok(Reply::Runs(
                    ids.iter()
                        .map(|id| self.get_run(id).cloned())
                        .collect::<Result<_, _>>()?,
                ));
            }
            if self.queue.requests.contains_key(&request_id) {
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
                self.queue
                    .kept
                    .retain(|_, id| self.revisions.contains_key(id));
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
                let mut next_revs = Vec::new();
                for cell in &self.notebook.cells[start..end] {
                    if cell.kind == to {
                        continue;
                    }
                    let current_rev = self.revisions[&cell.id];
                    let next_rev = self.bump_revision_value(&cell.id, current_rev)?;
                    next_revs.push((cell.id.clone(), next_rev));
                }
                let next_map: HashMap<String, u64> = next_revs.into_iter().collect();
                for cell in &mut self.notebook.cells[start..end] {
                    if cell.kind == to {
                        continue;
                    }
                    cell.kind = to;
                    cell.clear_result();
                    self.results.remove(&cell.id);
                    let next_rev = next_map[&cell.id];
                    self.revisions.insert(cell.id.clone(), next_rev);
                    cell.set_source_revision(next_rev);
                }
            }
            BlockAction::Run { .. } | BlockAction::Undo => unreachable!(),
        }
        self.revision += 1;
        if let Err(error) = self.checkpoint() {
            self.notebook.cells = before.cells;
            self.revisions = before.revisions;
            self.results = before.results;
            self.queue.kept = before.kept;
            self.revision -= 1;
            return Err(error.into());
        }
        self.record_all_current_revisions();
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
