use std::{path::PathBuf, time::Duration};

use anyhow::{Result, anyhow, bail, ensure};
use ratatui::text::Line;
use turbobook::{
    editor::{Editor, Mode, merge_sources},
    export,
    feedback::Action,
    protocol::{
        Cell, CellKind, CellState, ErrorCause, Lifetime, Reply, Request, RunScope, SessionRefusal,
    },
};

use super::{
    Focus, InlineScreen, Notebook, PendingSqlConnection, PublishOutcome, Target, color_enabled,
    highlight, is_cause, style_markdown_header,
};

impl Notebook {
    pub(super) fn displayed_sql_connection(&self, target_id: Option<&str>) -> &str {
        if let Some(id) = target_id {
            if let Some(pending) = self.pending_sql_connections.get(id) {
                return pending.as_str();
            }
            if let Some(target) = self.target.as_ref().filter(|t| t.id == id) {
                let stream_rev = self.cells.iter().find(|c| c.id == id).map(|c| c.revision);
                if stream_rev.is_none_or(|rev| rev < target.revision) {
                    return target
                        .sql_connection
                        .as_deref()
                        .filter(|c| !c.is_empty())
                        .unwrap_or("local");
                }
            }
            return self
                .cells
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.sql_connection.as_deref())
                .filter(|c| !c.is_empty())
                .unwrap_or("local");
        }
        &self.default_sql_connection
    }

    pub(super) fn record_pending_sql_connection(
        &mut self,
        cell_id: &str,
        connection: &str,
        min_revision: u64,
    ) {
        let floor = self
            .pending_sql_connections
            .get(cell_id)
            .map_or(min_revision, |existing| {
                existing.min_revision.max(min_revision)
            });
        self.pending_sql_connections.insert(
            cell_id.to_owned(),
            PendingSqlConnection::new(connection, floor),
        );
    }

    pub(super) fn sync_pending_sql_connection_for_cell(&mut self, cell: &CellState) {
        let Some(pending) = self.pending_sql_connections.get(&cell.id) else {
            return;
        };
        if cell.revision < pending.min_revision {
            return;
        }
        if cell.kind != CellKind::Sql {
            self.pending_sql_connections.remove(&cell.id);
            return;
        }
        let server_conn = cell
            .sql_connection
            .as_deref()
            .filter(|c| !c.is_empty())
            .unwrap_or("local");
        if pending.connection == server_conn {
            self.pending_sql_connections.remove(&cell.id);
        }
    }

    /// Authoritatively verify via `Request::GetCell` before discarding a pending SQL connection
    /// when a stream `CellChange::Delete` or mid-session `Projection` omits the cell, so a
    /// delayed delete/projection for a deleted-then-undone cell NEVER drops the pending
    /// connection needed by `:ours`.
    pub(super) fn verify_and_prune_missing_pending_sql_connection(&mut self, cell_id: &str) {
        let Some(pending) = self.pending_sql_connections.get(cell_id).cloned() else {
            return;
        };
        match self.request_raw(Request::GetCell {
            id: cell_id.to_owned(),
        }) {
            Ok(Reply::Cell(current)) => {
                if current.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(cell_id);
                    return;
                }
                let server_conn = current
                    .sql_connection
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .unwrap_or("local");
                if current.revision >= pending.min_revision && pending.connection == server_conn {
                    self.pending_sql_connections.remove(cell_id);
                } else if let Some(entry) = self.pending_sql_connections.get_mut(cell_id) {
                    entry.min_revision = entry.min_revision.max(current.revision);
                }
            }
            Err(error)
                if error
                    .downcast_ref::<SessionRefusal>()
                    .is_some_and(|r| r.code == "not_found") =>
            {
                self.pending_sql_connections.remove(cell_id);
            }
            _ => {
                // Fail safe: preserve the pending SQL connection if authoritative absence
                // could not be confirmed.
            }
        }
    }

    pub(super) fn configure_sql_cell_connection(
        &mut self,
        cell: Cell,
        connection: &str,
        deferred_run_id: Option<String>,
    ) -> Result<Cell> {
        self.configure_sql_cell_connection_by_id(
            &cell.id,
            cell.revision,
            cell.sql_into.clone(),
            connection,
            deferred_run_id,
        )
    }

    pub(super) fn configure_sql_cell_connection_by_id(
        &mut self,
        cell_id: &str,
        expected_revision: u64,
        sql_into: Option<String>,
        connection: &str,
        deferred_run_id: Option<String>,
    ) -> Result<Cell> {
        let meta_request = Request::SetSqlMeta {
            id: cell_id.to_owned(),
            connection: Some(connection.to_owned()),
            into: sql_into,
            expected_revision: Some(expected_revision),
        };
        let meta_action = Action::for_request(&meta_request);
        let meta_reply = self.request_raw(meta_request);
        let updated = match meta_reply {
            Ok(Reply::Cell(updated)) => {
                if let Some(target) = self.target.as_ref().filter(|t| t.id == updated.id)
                    && (updated.source != target.base || updated.kind != target.kind)
                {
                    if updated.kind != CellKind::Sql {
                        self.pending_sql_connections.remove(&updated.id);
                    } else {
                        self.record_pending_sql_connection(cell_id, connection, updated.revision);
                    }
                    self.conflict = Some(Target::from(&updated));
                    bail!(
                        "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before running."
                    );
                }
                if updated.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(&updated.id);
                    bail!(
                        "Cell type changed from SQL; refusing to run with the pending SQL connection."
                    );
                }
                self.pending_sql_connections.remove(&updated.id);
                if self.target.as_ref().is_some_and(|t| t.id == updated.id) {
                    self.target = Some(Target::from(&updated));
                }
                updated
            }
            Ok(_) => {
                let min_rev = self
                    .cells
                    .iter()
                    .find(|c| c.id == cell_id)
                    .map_or(expected_revision, |c| c.revision.max(expected_revision));
                self.record_pending_sql_connection(cell_id, connection, min_rev);
                bail!("Could not configure the SQL connection.");
            }
            Err(error) => {
                if is_cause(&error, ErrorCause::CellChanged) {
                    if let Ok(Reply::Cell(current)) = self.request_raw(Request::GetCell {
                        id: cell_id.to_owned(),
                    }) {
                        if current.kind != CellKind::Sql {
                            self.pending_sql_connections.remove(cell_id);
                        } else {
                            self.record_pending_sql_connection(
                                cell_id,
                                connection,
                                current.revision,
                            );
                        }
                        // Preserve the original edit base (`self.target`: base_revision, base_source,
                        // base_kind) so the old local buffer can NEVER be submitted against the newer
                        // server revision or silently replaced with another editor's source on retry.
                        // Record `self.conflict` on ANY revision or content divergence (including
                        // metadata-only SQL connection/result-var changes) so `:ours`/`:theirs` work!
                        if self.target.as_ref().is_some_and(|target| {
                            target.id == cell_id
                                && (current.revision != target.revision
                                    || current.source != target.base
                                    || current.kind != target.kind)
                        }) {
                            self.conflict = Some(Target::from(&current));
                        }
                    } else {
                        let min_rev = self
                            .cells
                            .iter()
                            .find(|c| c.id == cell_id)
                            .map_or(expected_revision, |c| c.revision.max(expected_revision));
                        self.record_pending_sql_connection(cell_id, connection, min_rev);
                    }
                    bail!(
                        "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before running."
                    );
                }
                let drop_pending = error
                    .downcast_ref::<SessionRefusal>()
                    .is_some_and(|r| r.code == "not_found" || r.message.contains("SQL cell"));
                if drop_pending {
                    self.pending_sql_connections.remove(cell_id);
                } else {
                    let min_rev = self
                        .cells
                        .iter()
                        .find(|c| c.id == cell_id)
                        .map_or(expected_revision, |c| c.revision.max(expected_revision));
                    self.record_pending_sql_connection(cell_id, connection, min_rev);
                }
                return Err(anyhow!(meta_action.message(&error)));
            }
        };
        if let Some(req_id) = deferred_run_id {
            let _ = self.request(Request::Run {
                cell: updated.id.clone(),
                revision: updated.revision,
                request_id: req_id,
            })?;
        }
        Ok(updated)
    }

    pub(super) fn check_range_sql_connections(
        &self,
        scope: RunScope,
        anchor: Option<&str>,
    ) -> Result<Vec<(String, u64)>> {
        let slice = match scope {
            RunScope::All => &self.cells[..],
            RunScope::Above => {
                let pos = anchor
                    .and_then(|id| self.cells.iter().position(|c| c.id == id))
                    .ok_or_else(|| anyhow!("Cell no longer exists in this notebook."))?;
                &self.cells[..pos]
            }
            RunScope::Below => {
                let pos = anchor
                    .and_then(|id| self.cells.iter().position(|c| c.id == id))
                    .ok_or_else(|| anyhow!("Cell no longer exists in this notebook."))?;
                &self.cells[pos..]
            }
        };
        if !self.pending_sql_connections.is_empty() {
            if matches!(scope, RunScope::All) {
                if let Some((cell_id, pending)) = self.pending_sql_connections.iter().next() {
                    let pending_conn = pending.as_str();
                    bail!(
                        "Cannot run all cells while SQL cell '{cell_id}' has an unapplied connection ('{pending_conn}'); apply or retry that cell's SQL connection first."
                    );
                }
            } else {
                for cell in slice {
                    if let Some(pending) = self.pending_sql_connections.get(&cell.id) {
                        let pending_conn = pending.as_str();
                        bail!(
                            "Cannot run range while SQL cell '{}' has an unapplied connection ('{pending_conn}'); apply or retry that cell's SQL connection first.",
                            cell.id
                        );
                    }
                }
            }
        }
        Ok(slice.iter().map(|c| (c.id.clone(), c.revision)).collect())
    }

    pub(super) fn discard_draft_with_screen(
        &mut self,
        screen: Option<&mut InlineScreen>,
    ) -> Result<()> {
        self.drain_stream_opt(screen)?;
        if let Some(target) = &self.target {
            self.pending_sql_connections.remove(&target.id);
        }
        if let Some(conflict) = &self.conflict {
            self.pending_sql_connections.remove(&conflict.id);
        }
        let target = self.target.as_ref().map(|target| {
            self.cells
                .iter()
                .find(|cell| cell.id == target.id)
                .filter(|cell| cell.revision >= target.revision)
                .map(Target::from)
                .unwrap_or_else(|| target.clone())
        });
        self.activate(target, false, None);
        self.send_draft()?;
        self.notice = "Draft discarded".into();
        Ok(())
    }

    pub(super) fn resolve_conflict_with_screen(
        &mut self,
        accept_theirs: bool,
        screen: Option<&mut InlineScreen>,
    ) -> Result<()> {
        let published = self
            .conflict
            .take()
            .ok_or_else(|| anyhow::anyhow!("No edit conflict"))?;
        if accept_theirs {
            // Accepting `:theirs` discards any pending local SQL connection for this cell so a
            // later save/run uses the remote connection instead of overwriting it!
            self.pending_sql_connections.remove(&published.id);
            self.activate(Some(published), false, None);
        } else {
            // Explicitly choosing `:ours` retains any pending local SQL connection (advancing its
            // minimum validated revision so older delayed stream frames cannot cancel it) and publishes!
            if let Some(pending) = self.pending_sql_connections.get_mut(&published.id) {
                pending.min_revision = pending.min_revision.max(published.revision);
            }
            self.target = Some(published);
            self.publish_with_screen(false, screen)?;
        }
        Ok(())
    }

    pub(super) fn navigate(&mut self, id: Option<String>) {
        let id = id.or_else(|| self.cells.last().map(|cell| cell.id.clone()));
        let target = id
            .as_ref()
            .and_then(|id| self.cells.iter().find(|cell| cell.id == *id))
            .map(Target::from);
        self.activate(target, false, None);
        self.focus = Focus::Cells {
            id,
            deleting: false,
        };
    }

    pub(super) fn resolve_target_merge(
        &mut self,
        target: &Target,
        source: &mut String,
        published: Target,
        run: bool,
    ) -> Result<()> {
        if published.revision <= target.revision {
            // Never run concurrent-edit merge logic against a lagged stream revision or the
            // already-validated target revision.
            return Ok(());
        }
        let has_pending_sql = self.pending_sql_connections.contains_key(&target.id);
        let has_conflict = self.conflict.as_ref().is_some_and(|c| c.id == target.id);
        // Check kind divergence BEFORE any automatic merge or adoption!
        if published.kind != target.kind {
            if published.kind != CellKind::Sql {
                self.pending_sql_connections.remove(&target.id);
            }
            self.conflict = Some(published);
            bail!(
                "Cell type changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
            );
        }
        // If source diverged on the server, never silently auto-adopt or auto-execute
        // another editor's source (nor auto-merge across a pending SQL connection retry
        // or an unresolved concurrent conflict).
        if published.base != target.base {
            if *source == target.base {
                if run || has_pending_sql || has_conflict {
                    self.conflict = Some(published);
                    bail!(
                        "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                    );
                }
                *source = published.base.clone();
            } else if has_pending_sql {
                self.conflict = Some(published);
                bail!(
                    "This SQL cell changed in another editor before its SQL connection could be applied. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                );
            } else if has_conflict {
                self.conflict = Some(published);
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                );
            } else {
                *source = match merge_sources(&target.base, source, &published.base) {
                    Ok(merged) => merged,
                    Err(_) => {
                        self.conflict = Some(published);
                        bail!(
                            "Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                        );
                    }
                };
            }
        } else if has_pending_sql {
            // Another editor updated SQL metadata on this cell while a pending SQL connection
            // retry was outstanding; require explicit resolution before overwriting it.
            self.conflict = Some(published);
            bail!(
                "This SQL cell's metadata changed in another editor before its SQL connection could be applied. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
            );
        }
        self.draft_kind = published.kind;
        self.target = Some(published);
        self.editor.sync(
            source,
            self.editor.cursor(),
            self.editor.mode() == Mode::Insert,
        );
        Ok(())
    }

    pub(super) fn submit_publish_requests(
        &mut self,
        run: bool,
        source: &mut String,
        mut screen: Option<&mut InlineScreen>,
    ) -> Result<Option<PublishOutcome>> {
        let mut attempt = 0;
        let result = loop {
            let kind = self.active_kind();
            let should_execute = run && kind.is_executable();
            let is_markdown_submit = run && kind == CellKind::Markdown;
            let before_seq = self.cursor.sequence;
            let request_id = should_execute.then(|| uuid::Uuid::new_v4().simple().to_string());
            let mut deferred_sql_run_id = None;
            let mut pending_sql_conn: Option<String> = None;
            let request = if let Some(target) = self.target.clone() {
                let pending_for_target = (kind == CellKind::Sql)
                    .then(|| {
                        self.pending_sql_connections
                            .get(&target.id)
                            .map(|pending| pending.connection.clone())
                    })
                    .flatten();
                if *source == target.base {
                    if let Some(desired_conn) = pending_for_target {
                        if let Some(live_cell) = self.cells.iter().find(|c| c.id == target.id)
                            && live_cell.revision >= target.revision
                        {
                            if live_cell.kind != CellKind::Sql {
                                self.pending_sql_connections.remove(&target.id);
                                bail!(
                                    "This cell is no longer a SQL cell; review the latest cell before running."
                                );
                            }
                            if live_cell.revision > target.revision {
                                self.conflict = Some(Target::from(live_cell));
                                bail!(
                                    "This SQL cell changed in another editor; review the latest cell (:ours, :theirs, or :keep) before applying its SQL connection or running."
                                );
                            }
                        }
                        // Use authoritative SQL result metadata from `target` (same revision as
                        // `target.revision`) so a lagged stream never overwrites a newer `sql_into`.
                        let sql_into = target.sql_into.clone();
                        let updated = self.configure_sql_cell_connection_by_id(
                            &target.id,
                            target.revision,
                            sql_into,
                            &desired_conn,
                            request_id,
                        )?;
                        let id = updated.id.clone();
                        let rev = updated.revision;
                        self.target = Some(Target::from(&updated));
                        break PublishOutcome {
                            id: Some(id.clone()),
                            expect_cell_rev: Some((id, rev)),
                            mutated_seq: Some(before_seq),
                            is_markdown_submit: false,
                        };
                    }
                    let Some(request_id) = request_id else {
                        break PublishOutcome {
                            id: Some(target.id),
                            expect_cell_rev: None,
                            mutated_seq: None,
                            is_markdown_submit,
                        };
                    };
                    Request::Run {
                        cell: target.id,
                        revision: target.revision,
                        request_id,
                    }
                } else {
                    let run_id = if let Some(desired_conn) = pending_for_target {
                        pending_sql_conn = Some(desired_conn);
                        deferred_sql_run_id = request_id;
                        None
                    } else {
                        request_id
                    };
                    Request::Edit {
                        cell: target.id,
                        revision: target.revision,
                        source: source.clone(),
                        run: run_id,
                    }
                }
            } else {
                if source.trim().is_empty() {
                    return Ok(None);
                }
                let run_id = if kind == CellKind::Sql && self.default_sql_connection != "local" {
                    pending_sql_conn = Some(self.default_sql_connection.clone());
                    deferred_sql_run_id = request_id;
                    None
                } else {
                    request_id
                };
                Request::Add {
                    kind,
                    source: source.clone(),
                    index: self.insert_at,
                    run: run_id,
                }
            };

            let mutated_cell = matches!(request, Request::Add { .. } | Request::Edit { .. });
            let action = Action::for_request(&request);
            match self.request_raw(request) {
                Ok(Reply::Cell(mut cell)) => {
                    self.target = Some(Target::from(&cell));
                    self.insert_at = None;
                    if cell.kind == CellKind::Sql
                        && let Some(desired_conn) = pending_sql_conn
                    {
                        match self.configure_sql_cell_connection(
                            cell.clone(),
                            &desired_conn,
                            deferred_sql_run_id,
                        ) {
                            Ok(updated) => cell = updated,
                            Err(error) => {
                                if let Some(screen) = screen.as_deref_mut() {
                                    let _ = self.sync_stream_until(
                                        screen,
                                        Duration::from_millis(250),
                                        |nb| nb.cells.iter().any(|c| c.id == cell.id),
                                    );
                                }
                                return Err(error);
                            }
                        }
                    }
                    let id = cell.id.clone();
                    let rev = cell.revision;
                    let md_submit = run && cell.kind == CellKind::Markdown;
                    self.target = Some(Target::from(&cell));
                    break PublishOutcome {
                        id: Some(id.clone()),
                        expect_cell_rev: Some((id, rev)),
                        mutated_seq: Some(before_seq),
                        is_markdown_submit: md_submit,
                    };
                }
                Ok(Reply::Run(run_reply)) => {
                    let expect_cell_rev = if mutated_cell
                        && let (Some(cid), Some(rev)) = (run_reply.cell.clone(), run_reply.revision)
                    {
                        let (sql_connection, sql_into) = self
                            .target
                            .as_ref()
                            .filter(|t| t.id == cid)
                            .map(|t| (t.sql_connection.clone(), t.sql_into.clone()))
                            .unwrap_or((None, None));
                        self.target = Some(Target {
                            id: cid.clone(),
                            kind,
                            revision: rev,
                            base: run_reply.source,
                            sql_connection,
                            sql_into,
                        });
                        self.insert_at = None;
                        Some((cid, rev))
                    } else {
                        None
                    };
                    break PublishOutcome {
                        id: run_reply.cell,
                        expect_cell_rev,
                        mutated_seq: Some(before_seq),
                        is_markdown_submit: false,
                    };
                }
                Ok(_) => bail!("Could not confirm the cell edit."),
                Err(error)
                    if attempt == 0
                        && is_cause(&error, ErrorCause::CellChanged)
                        && self.target.is_some() =>
                {
                    attempt += 1;
                    let target = self.target.clone().expect("target checked");
                    match self.request_raw(Request::GetCell {
                        id: target.id.clone(),
                    }) {
                        Ok(Reply::Cell(cell)) => {
                            let published = Target::from(&cell);
                            self.resolve_target_merge(&target, source, published, run)?;
                        }
                        _ => bail!(
                            "This cell was deleted. Use :keep to copy your draft into a new cell."
                        ),
                    }
                }
                Err(error) => return Err(anyhow!(action.message(&error))),
            }
        };
        Ok(Some(result))
    }

    pub(super) fn prepare_and_submit_publish(
        &mut self,
        run: bool,
        screen: Option<&mut InlineScreen>,
    ) -> Result<Option<PublishOutcome>> {
        let mut source = self.editor.source();
        let expected = self.target.clone();
        if let Some(target) = &expected {
            let published = match self.cells.iter().find(|cell| cell.id == target.id) {
                Some(cell) if cell.revision >= target.revision => Target::from(cell),
                Some(_) => {
                    // Cached stream state lagged behind our already-validated `target.revision`.
                    // Refresh authoritative server state via `GetCell` (or retain `target` if the
                    // server still matches `target.revision`) so a delayed stream never triggers a
                    // false conflict against an older cached revision.
                    match self.request_raw(Request::GetCell {
                        id: target.id.clone(),
                    }) {
                        Ok(Reply::Cell(cell)) => Target::from(&cell),
                        Err(error)
                            if error
                                .downcast_ref::<SessionRefusal>()
                                .is_some_and(|r| r.code == "not_found") =>
                        {
                            bail!(
                                "This cell was deleted. Use :keep to copy your draft into a new cell."
                            );
                        }
                        _ => target.clone(),
                    }
                }
                None => match self.request_raw(Request::GetCell {
                    id: target.id.clone(),
                }) {
                    Ok(Reply::Cell(cell)) => Target::from(&cell),
                    _ => bail!(
                        "This cell was deleted. Use :keep to copy your draft into a new cell."
                    ),
                },
            };
            if published.revision > target.revision {
                self.resolve_target_merge(target, &mut source, published, run)?;
            }
        }
        self.submit_publish_requests(run, &mut source, screen)
    }

    pub(super) fn reconcile_target_after_publish_stream(&mut self, id: Option<&str>) {
        let Some(cid) = id else {
            return;
        };
        let Some(cell) = self.cells.iter().find(|cell| cell.id == cid).cloned() else {
            return;
        };
        match self.target.as_ref() {
            Some(target) if target.id == cid => {
                if cell.revision <= target.revision {
                    // Retain the exact validated revision and base from our RPC reply
                    // (never regress if stream lagged behind).
                    return;
                }
                // Stream delivered a newer revision (`cell.revision > target.revision`) from a
                // concurrent mutation (e.g., another editor merged or edited this cell) before
                // post-publish stream sync completed.
                if cell.source == target.base && cell.kind == target.kind {
                    if !self.pending_sql_connections.contains_key(cid) {
                        self.target = Some(Target::from(&cell));
                    }
                    return;
                }
                // Source or kind changed concurrently! NEVER blindly bump `target.revision`
                // while retaining the old editor buffer text (the next save would send an Edit
                // at the newer revision and erase the concurrent edit/merge!). Retain the exact
                // validated target revision/base and record the conflict for explicit resolution.
                self.conflict = Some(Target::from(&cell));
            }
            Some(_) => {}
            None => {
                if self.editor.source() == cell.source {
                    self.target = Some(Target::from(&cell));
                }
            }
        }
    }

    pub(super) fn publish(
        &mut self,
        run: bool,
        screen: &mut InlineScreen,
    ) -> Result<Option<String>> {
        self.publish_with_screen(run, Some(screen))
    }

    pub(super) fn publish_with_screen(
        &mut self,
        run: bool,
        mut screen: Option<&mut InlineScreen>,
    ) -> Result<Option<String>> {
        self.drain_stream_opt(screen.as_deref_mut())?;
        let Some(PublishOutcome {
            id,
            expect_cell_rev,
            mutated_seq,
            is_markdown_submit,
        }) = self.prepare_and_submit_publish(run, screen.as_deref_mut())?
        else {
            self.send_draft()?;
            return Ok(None);
        };

        if let Some(before_seq) = mutated_seq {
            self.sync_stream_until_opt(screen.as_deref_mut(), Duration::from_millis(250), |nb| {
                if nb.cursor.sequence <= before_seq {
                    return false;
                }
                if let Some((ref cid, rev)) = expect_cell_rev {
                    nb.cells
                        .iter()
                        .any(|cell| cell.id == *cid && cell.revision >= rev)
                } else {
                    true
                }
            })?;
        }
        self.reconcile_target_after_publish_stream(id.as_deref());
        self.send_draft()?;

        if is_markdown_submit
            && let Some(ref cid) = id
            && let Some(screen) = screen
        {
            self.print_markdown_cell(cid, screen)?;
        }
        Ok(id)
    }

    pub(super) fn print_markdown_cell(
        &mut self,
        cell_id: &str,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let Some((index, cell)) = self
            .cells
            .iter()
            .enumerate()
            .find(|(_, c)| c.id == cell_id)
            .map(|(i, c)| (i, c.clone()))
        else {
            return Ok(());
        };
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("Md [{}]", index + 1),
            style_markdown_header(),
        ));
        lines.extend(highlight::render_markdown_lines(
            &cell.source,
            color_enabled(),
        ));
        self.emit_lines(screen, lines)
    }

    pub(super) fn save(
        &mut self,
        path: Option<PathBuf>,
        overwrite: bool,
        strip_outputs: bool,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let path = path.as_deref().map(std::path::absolute).transpose()?;
        self.publish(false, screen)?;
        self.drain_stream(screen)?;
        let mut attempts = 0;
        let (revision, saved_path, drafts) = loop {
            let request = Request::Save {
                revision: self.state.revision,
                path: path.clone(),
                overwrite,
                strip_outputs,
            };
            let action = Action::for_request(&request);
            match self.request_raw(request) {
                Ok(Reply::Saved {
                    revision,
                    path,
                    drafts,
                }) => break (revision, path, drafts),
                Ok(_) => bail!("Could not confirm the save. Keep the notebook open."),
                Err(error) if attempts == 0 && is_cause(&error, ErrorCause::NotebookChanged) => {
                    attempts += 1;
                    let before_seq = self.cursor.sequence;
                    self.sync_stream_until(screen, Duration::from_millis(150), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
                Err(error) => return Err(anyhow!(action.message(&error))),
            }
        };
        self.state.revision = revision;
        self.state.saved_revision = revision;
        self.state.path = Some(saved_path.clone());
        self.state.drafts = drafts;
        let label = if strip_outputs {
            "Saved clean"
        } else {
            "Saved"
        };
        self.notice = format!(
            "{label} {}",
            saved_path.file_name().unwrap_or_default().to_string_lossy()
        );
        Ok(())
    }

    pub(super) fn export_ipynb(
        &mut self,
        argument: &str,
        force: bool,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let Some(notebook_path) = self.state.path.clone() else {
            bail!("Save the notebook first with /save <path.tb> before exporting.");
        };
        if self.dirty() || self.draft().is_some() || !notebook_path.is_file() {
            self.save(None, false, false, screen)?;
        }
        let destination = (!argument.is_empty()).then(|| PathBuf::from(argument));
        let report = export::export_file(&notebook_path, destination.as_deref(), None, force)?;
        self.notice = format!(
            "Exported {} ({} cells)",
            report
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            report.cells
        );
        Ok(())
    }

    pub(super) fn require_close(&self) -> Result<()> {
        ensure!(self.draft().is_none(), "Unsaved draft. Use :w or :q!.");
        if self.state.lifetime == Lifetime::Editor && self.state.editor_count <= 1 {
            ensure!(!self.dirty(), "Unsaved changes. Use :w or :q!.");
            ensure!(
                self.state.recovered_drafts.is_empty(),
                "Recovered drafts are available. Use :draft or :q!."
            );
            let active = self.state.active.is_some();
            let waiting = self.state.pending.len();
            ensure!(
                !active && waiting == 0,
                "{} active · {waiting} waiting. Use :q! to close and end work if no editor remains.",
                usize::from(active)
            );
        }
        Ok(())
    }

    pub(super) fn activate_recovered(&mut self) -> Result<()> {
        let Some(draft) = self.state.recovered_drafts.first().cloned() else {
            self.focus = Focus::Input;
            self.notice = "No recovered drafts".into();
            return Ok(());
        };
        let matched_cell = draft
            .cell
            .as_ref()
            .and_then(|id| self.cells.iter().find(|cell| cell.id == *id));
        let kind = matched_cell.map_or(CellKind::Code, |cell| cell.kind);
        let sql_connection = matched_cell.and_then(|cell| cell.sql_connection.clone());
        let sql_into = matched_cell.and_then(|cell| cell.sql_into.clone());
        self.target = draft
            .cell
            .zip(draft.base_revision)
            .map(|(id, revision)| Target {
                id,
                kind,
                revision,
                base: draft.base,
                sql_connection,
                sql_into,
            });
        self.draft_kind = kind;
        self.editor = Editor::new(&draft.source, true);
        self.focus = Focus::Input;
        self.notice = "Recovered draft".into();
        self.send_draft()
    }

    pub(super) fn set_cell_kind(
        &mut self,
        kind: CellKind,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        self.set_cell_kind_with_screen(kind, Some(screen))
    }

    pub(super) fn set_cell_kind_with_screen(
        &mut self,
        kind: CellKind,
        mut screen: Option<&mut InlineScreen>,
    ) -> Result<()> {
        let label = match kind {
            CellKind::Code => "Code",
            CellKind::Markdown => "Markdown",
            CellKind::Sql => "SQL",
        };
        if let Some(target) = self.target.clone() {
            if self.conflict.is_some() {
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                );
            }
            if target.kind == kind {
                self.notice = format!("Already a {label} cell");
                return Ok(());
            }
            if matches!(self.focus, Focus::Input) {
                self.publish_with_screen(false, screen.as_deref_mut())?;
            } else {
                self.drain_stream_opt(screen.as_deref_mut())?;
            }
            if self.conflict.is_some() {
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                );
            }
            let validated_target = self
                .target
                .clone()
                .ok_or_else(|| anyhow!("The selected cell is no longer available."))?;
            if validated_target.kind == kind {
                self.notice = format!("Already a {label} cell");
                return Ok(());
            }
            if matches!(self.focus, Focus::Input) && self.editor.source() != validated_target.base {
                bail!(
                    "Cell edits could not be confirmed before changing the cell type. Save or resolve conflicts first."
                );
            }
            let live_target = match self
                .cells
                .iter()
                .find(|cell| cell.id == validated_target.id)
            {
                Some(cell) if cell.revision >= validated_target.revision => Target::from(cell),
                _ => match self.request_raw(Request::GetCell {
                    id: validated_target.id.clone(),
                }) {
                    Ok(Reply::Cell(cell)) => Target::from(&cell),
                    _ => bail!("The selected cell is no longer available."),
                },
            };
            if live_target.revision != validated_target.revision
                || live_target.base != validated_target.base
                || live_target.kind != validated_target.kind
            {
                if live_target.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(&validated_target.id);
                }
                // Record ANY divergence (including metadata-only revision bumps such as a
                // remote SQL connection/result-var change) as a real `self.conflict` so `:ours`
                // and `:theirs` execute cleanly instead of failing with `No edit conflict`!
                self.conflict = Some(live_target);
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                );
            }
            let before_seq = self.cursor.sequence;
            let set_kind_req = Request::SetCellKind {
                cell: validated_target.id.clone(),
                revision: validated_target.revision,
                kind,
            };
            let set_kind_action = Action::for_request(&set_kind_req);
            let mut updated = match self.request_raw(set_kind_req) {
                Ok(Reply::Cell(updated)) => updated,
                Ok(_) => bail!("Could not change the cell type."),
                Err(error) if is_cause(&error, ErrorCause::CellChanged) => {
                    if let Ok(Reply::Cell(current)) = self.request_raw(Request::GetCell {
                        id: validated_target.id.clone(),
                    }) {
                        if current.kind != CellKind::Sql {
                            self.pending_sql_connections.remove(&validated_target.id);
                        }
                        self.conflict = Some(Target::from(&current));
                    }
                    bail!(
                        "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                    );
                }
                Err(error) => return Err(anyhow!(set_kind_action.message(&error))),
            };
            if updated.kind != CellKind::Sql {
                self.pending_sql_connections.remove(&updated.id);
            }
            self.adopt_target_cell(&updated);
            if kind == CellKind::Sql
                && updated.sql_connection.is_none()
                && self.default_sql_connection != "local"
            {
                let desired_conn = self.default_sql_connection.clone();
                match self.configure_sql_cell_connection(updated.clone(), &desired_conn, None) {
                    Ok(with_conn) => {
                        updated = with_conn;
                        self.adopt_target_cell(&updated);
                    }
                    Err(error) => {
                        let _ = self.sync_stream_until_opt(
                            screen.as_deref_mut(),
                            Duration::from_millis(250),
                            |nb| {
                                nb.cursor.sequence > before_seq
                                    && nb.cells.iter().any(|c| {
                                        c.id == updated.id && c.revision >= updated.revision
                                    })
                            },
                        );
                        self.reconcile_target_after_publish_stream(Some(&updated.id));
                        return Err(error);
                    }
                }
            }
            self.sync_stream_until_opt(screen, Duration::from_millis(250), |nb| {
                nb.cursor.sequence > before_seq
                    && nb
                        .cells
                        .iter()
                        .any(|c| c.id == updated.id && c.revision >= updated.revision)
            })?;
            self.reconcile_target_after_publish_stream(Some(&updated.id));
            self.send_draft()?;
            self.notice = format!("Switched to {label} cell");
        } else {
            self.draft_kind = kind;
            self.notice = format!("New {label} cell");
        }
        Ok(())
    }

    pub(super) fn connect_sql(&mut self, argument: &str, screen: &mut InlineScreen) -> Result<()> {
        self.connect_sql_apply(argument, Some(screen))
    }

    pub(super) fn connect_sql_apply(
        &mut self,
        argument: &str,
        screen: Option<&mut InlineScreen>,
    ) -> Result<()> {
        let name = argument.trim();
        if name.is_empty() {
            self.notice = format!("Active SQL connection: {}", self.default_sql_connection);
            return Ok(());
        }
        let Reply::Connections(conns) = self.request(Request::Connections)? else {
            bail!("Could not load SQL connections.");
        };
        if !conns.iter().any(|c| c.name == name) {
            let names: Vec<&str> = conns.iter().map(|c| c.name.as_str()).collect();
            bail!(
                "Unknown SQL connection '{name}'. Available: {}",
                names.join(", ")
            );
        }
        if let Some(target) = self.target.clone() {
            if self.conflict.as_ref().is_some_and(|c| c.id == target.id) {
                bail!(
                    "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before changing its SQL connection."
                );
            }
            let live = self.cells.iter().find(|c| c.id == target.id).cloned();
            if let Some(live) = live.as_ref()
                && ((live.revision > target.revision)
                    || (live.revision == target.revision
                        && (live.source != target.base || live.kind != target.kind)))
            {
                if live.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(&target.id);
                }
                self.conflict = Some(Target::from(live));
                bail!(
                    "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before changing its SQL connection."
                );
            }
            self.default_sql_connection = name.to_owned();
            if target.kind == CellKind::Sql {
                // Always take `sql_into` from the authoritative `target` revision rather than a
                // potentially lagged stream frame (`live.revision < target.revision`)!
                let sql_into = target.sql_into.clone();
                let before_seq = self.cursor.sequence;
                self.configure_sql_cell_connection_by_id(
                    &target.id,
                    target.revision,
                    sql_into,
                    name,
                    None,
                )?;
                if let Some(screen) = screen {
                    self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
                self.reconcile_target_after_publish_stream(Some(&target.id));
            }
        } else {
            self.default_sql_connection = name.to_owned();
            if let Some(cell) = self
                .current_cell_for_op()
                .filter(|c| c.kind == CellKind::Sql)
            {
                let before_seq = self.cursor.sequence;
                self.configure_sql_cell_connection_by_id(
                    &cell.id,
                    cell.revision,
                    cell.sql_into.clone(),
                    name,
                    None,
                )?;
                if let Some(screen) = screen {
                    self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
            }
        }
        self.notice = format!("SQL connection: {name}");
        Ok(())
    }
}
