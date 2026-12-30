//! Capture selected data and commit its private context only after verification.
use super::*;

#[derive(Deserialize)]
struct CaptureReceipt {
    manifest_sha256: String,
    size_bytes: u64,
}

pub(in crate::session) struct PendingCapture {
    pub(in crate::session) checkpoint_id: String,
    pub(in crate::session) cell: String,
    pub(in crate::session) run: String,
    pub(in crate::session) names: Vec<String>,
    pub(in crate::session) frozen_cells: Vec<StoredCell>,
    pub(in crate::session) parent_hash: String,
    pub(in crate::session) backend: KernelBackend,
    pub(in crate::session) review: Option<(String, String)>,
}

pub(in crate::session) enum DeferredBranchOp {
    Immediate(Box<Reply>),
    WorkerRpc {
        request_id: String,
        kind: WorkerRpcKind,
        timeout: Duration,
    },
    SpawnColabDeleteProbe {
        checkpoint_id: String,
        runtime_name: String,
        py_hint: Option<PathBuf>,
    },
}

enum DeletePlan {
    CompletedLocally,
    RemoteWorker {
        manifest: String,
    },
    ProbeExpiredColab {
        runtime_name: String,
        py_hint: Option<PathBuf>,
    },
}

fn remove_dir_if_exists(path: &Path) -> Result<bool> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("Remove checkpoint data"),
    }
}

fn fault_to_reply(fault: Fault) -> Reply {
    Reply::Error {
        cause: fault.cause,
        code: fault.code.into(),
        message: fault.message,
    }
}

impl Session {
    fn prepare_capture(
        &mut self,
        names: &[String],
        review: Option<(String, String)>,
    ) -> Result<(PendingCapture, u64), Fault> {
        reviews::check_names(names)?;
        let run = self
            .branch
            .last
            .as_ref()
            .and_then(|id| self.runs.get(id))
            .filter(|r| r.outcome == Some(Outcome::Succeeded) && r.started)
            .ok_or_else(|| {
                Fault::conflict("Run a saved cell successfully in this runtime first.")
            })?;
        let index = self
            .notebook
            .cells
            .iter()
            .position(|cell| {
                Some(&cell.id) == run.cell.as_ref()
                    && Some(cell.source_revision()) == run.revision
                    && cell.source == run.source
                    && SqlRunSpec::from_cell(cell).as_ref() == self.run_sql.get(&run.id)
            })
            .ok_or_else(|| {
                Fault::conflict("The executed cell changed. Run it again before saving inputs.")
            })?;
        let run_id = run.id.clone();
        let cell_id = self.notebook.cells[index].id.clone();
        self.init_family()?;
        let remaining = {
            let _budget = storage::lock(&self.branch.project().join("budget.lock"))?;
            self.branch.budget()?.saturating_sub(self.branch.usage(
                &self.config.root,
                Some(&self.config.id),
                None,
            )?)
        };
        if remaining == 0 {
            return Err(Fault::conflict(
                "Checkpoint storage is full. Delete an unused checkpoint or increase the limit.",
            ));
        }
        if self.worker.is_none() {
            return Err(Fault::conflict("The runtime is unavailable."));
        }
        let mut backend = self.backend.clone();
        if let KernelBackend::Colab { kernel_id, .. } = &mut backend {
            *kernel_id = None;
        }
        let pending = PendingCapture {
            checkpoint_id: new_id(),
            cell: cell_id,
            run: run_id,
            names: names.to_vec(),
            frozen_cells: self.notebook.cells[..=index].to_vec(),
            parent_hash: digest_inputs(&self.source_views(), &self.notebook_version())?,
            backend,
            review,
        };
        Ok((pending, remaining))
    }

    fn commit_capture(
        &mut self,
        pending: &PendingCapture,
        receipt: Value,
        async_cleanup: bool,
    ) -> Result<(), Fault> {
        if receipt["checkpoint_id"] != pending.checkpoint_id {
            return Err(anyhow::anyhow!("checkpoint reply ID mismatch").into());
        }
        let CaptureReceipt {
            manifest_sha256: manifest,
            size_bytes,
        } = serde_json::from_value(receipt).context("Invalid checkpoint receipt.")?;
        let mut publish = || -> Result<()> {
            let _budget = storage::lock(&self.branch.project().join("budget.lock"))?;
            let _lock = self.branch.transaction()?;
            let mut family = self.branch.read()?;
            let remaining = self.branch.budget()?.saturating_sub(self.branch.usage(
                &self.config.root,
                Some(&self.config.id),
                Some(&family),
            )?);
            ensure!(
                size_bytes <= remaining,
                "Checkpoint storage is full. Delete an unused checkpoint or increase the limit."
            );
            ensure!(
                manifest.len() == 64 && manifest.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid checkpoint size or checksum."
            );
            let mut frozen = Notebook {
                cells: pending.frozen_cells.clone(),
                ..Notebook::default()
            };
            let context_hash =
                storage::write_notebook(&self.branch.frozen(&pending.checkpoint_id), &mut frozen)?;
            let point = Point {
                info: CheckpointInfo {
                    id: pending.checkpoint_id.clone(),
                    branch: self.branch.id.clone(),
                    cell: pending.cell.clone(),
                    run: pending.run.clone(),
                    created_ms: chrono::Utc::now().timestamp_millis(),
                    names: pending.names.clone(),
                    size_bytes,
                    pinned: false,
                    available: true,
                    location: label(&pending.backend),
                    downloaded: false,
                    colab: pending.backend.is_colab(),
                },
                manifest: manifest.clone(),
                context_hash,
                parent_hash: pending.parent_hash.clone(),
                backend: pending.backend.clone(),
                python: self.config.python.clone(),
                pending_op: None,
            };
            let node = family.node_mut(&self.branch.id)?;
            node.info.last_run = Some(point.info.run.clone());
            node.info.compute = point.info.location.clone();
            family.points.push(point);
            self.branch.write(&family)
        };
        if let Err(error) = publish() {
            let _ = storage::remove(&self.branch.frozen(&pending.checkpoint_id));
            if !pending.backend.is_colab() {
                if let Err(cleanup) =
                    remove_dir_if_exists(&self.branch.data().join(&pending.checkpoint_id))
                {
                    return Err(cleanup
                        .context(format!(
                            "Checkpoint publication failed ({error:#}). Could not remove unpublished data."
                        ))
                        .into());
                }
            } else if let Some(worker) = self.worker.as_ref() {
                if async_cleanup {
                    let cleanup_req = new_id();
                    let _ = worker.start_checkpoint(
                        &cleanup_req,
                        &self.branch.data(),
                        &pending.checkpoint_id,
                        CheckpointCommand::Delete {
                            manifest_sha256: &manifest,
                        },
                    );
                } else {
                    worker
                        .checkpoint(
                            &self.branch.data(),
                            &pending.checkpoint_id,
                            CheckpointCommand::Delete {
                                manifest_sha256: &manifest,
                            },
                        )
                        .with_context(|| {
                            format!(
                                "Checkpoint publication failed ({error:#}). Could not remove unpublished data."
                            )
                        })?;
                }
            }
            return Err(error.into());
        }
        self.branch.notice = None;
        Ok(())
    }

    pub(super) fn capture_inputs(&mut self, names: &[String]) -> Result<(), Fault> {
        let (pending, remaining) = self.prepare_capture(names, None)?;
        let worker = self
            .worker
            .as_ref()
            .ok_or_else(|| Fault::conflict("The runtime is unavailable."))?;
        let receipt = worker.checkpoint(
            &self.branch.data(),
            &pending.checkpoint_id,
            CheckpointCommand::Capture {
                names: &pending.names,
                budget_bytes: remaining,
            },
        )?;
        self.commit_capture(&pending, receipt, false)
    }

    pub(in crate::session) fn start_async_capture(
        &mut self,
        names: &[String],
        review: Option<(String, String)>,
    ) -> Result<DeferredBranchOp, Fault> {
        self.idle()?;
        let (pending, remaining) = self.prepare_capture(names, review)?;
        let req_id = new_id();
        self.worker
            .as_ref()
            .ok_or_else(|| Fault::conflict("The runtime is unavailable."))?
            .start_checkpoint(
                &req_id,
                &self.branch.data(),
                &pending.checkpoint_id,
                CheckpointCommand::Capture {
                    names: &pending.names,
                    budget_bytes: remaining,
                },
            )?;
        Ok(DeferredBranchOp::WorkerRpc {
            request_id: req_id,
            kind: WorkerRpcKind::CheckpointCapture(Box::new(pending)),
            timeout: CHECKPOINT_TIMEOUT,
        })
    }

    pub(in crate::session) fn finish_async_capture(
        &mut self,
        pending: PendingCapture,
        result: Value,
        error: Option<String>,
    ) -> Reply {
        let reply = if let Some(message) = error {
            Err(Fault::from(anyhow::anyhow!("{message}")))
        } else {
            self.commit_capture(&pending, result, true)
                .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
        };
        if let Some((review_id, reviewer)) = pending.review {
            self.finalize_deferred_branch_review(&review_id, &reviewer, reply.is_ok());
        }
        reply.unwrap_or_else(fault_to_reply)
    }

    pub(in crate::session) fn fail_async_capture(
        &mut self,
        pending: PendingCapture,
        message: String,
    ) -> Reply {
        if let Some((review_id, reviewer)) = pending.review {
            self.finalize_deferred_branch_review(&review_id, &reviewer, false);
        }
        Reply::Error {
            code: "unavailable".into(),
            cause: Some(ErrorCause::Disconnected),
            message,
        }
    }

    pub(in crate::session) fn branch_finished(
        &mut self,
        id: &str,
        outcome: Outcome,
    ) -> Result<(), Fault> {
        if self.runs[id].started
            && let Some(cell) = self.runs[id].cell.clone()
        {
            self.branch.last = Some(id.into());
            if self.branch.enabled {
                let marks = {
                    let _lock = self.branch.transaction()?;
                    let mut family = self.branch.read()?;
                    let node = family.node_mut(&self.branch.id)?;
                    node.info.last_run = Some(id.into());
                    node.info.compute = label(&self.backend);
                    let names = node.marks.get(&cell).cloned();
                    // Run events already update the active notebook. A marked capture below
                    // publishes a catalog change only when the new checkpoint is committed.
                    self.branch.persist(&family)?;
                    names
                };
                if self.branch.child() {
                    self.ensure_notebook_saved("branch")?;
                }
                if outcome == Outcome::Succeeded
                    && let Some(names) = marks
                {
                    self.capture_inputs(&names)?;
                }
            }
        }
        Ok(())
    }

    fn reserve_download(&mut self, id: &str) -> Result<String, Fault> {
        self.idle()?;
        if self.backend.is_colab() && self.worker.is_none() {
            self.ensure_worker()?;
        }
        let _budget = storage::lock(&self.branch.project().join("budget.lock"))?;
        let _lock = self.branch.transaction()?;
        let mut family = self.branch.read()?;
        let usage = self
            .branch
            .usage(&self.config.root, Some(&self.config.id), Some(&family))?;
        let budget = self.branch.budget()?;
        let point = family.point(id)?;
        if point.info.branch != self.branch.id {
            return Err(Fault::conflict(
                "Open the notebook that owns this checkpoint.",
            ));
        }
        if point
            .active_pending_op(&self.config.root, Some(&self.config.id))
            .is_some()
        {
            return Err(Fault::conflict(
                "A checkpoint operation is already in progress.",
            ));
        }
        if !point.backend.is_colab()
            || point.info.downloaded
            || self.backend.runtime_name() != point.backend.runtime_name()
        {
            return Err(Fault::conflict(
                "Select a checkpoint on the attached Colab runtime that has no downloaded copy.",
            ));
        }
        if usage.saturating_add(point.info.size_bytes) > budget {
            return Err(Fault::conflict(
                "Insufficient space for the downloaded copy.",
            ));
        }
        let digest = point.manifest.clone();
        family
            .points
            .iter_mut()
            .find(|p| p.info.id == id)
            .expect("known checkpoint")
            .pending_op = Some(PendingPointOp {
            kind: PendingOpKind::Downloading,
            session: self.config.id.clone(),
        });
        self.branch.persist(&family)?;
        Ok(digest)
    }

    fn commit_download(&mut self, id: &str) -> Result<(), Fault> {
        let _budget = storage::lock(&self.branch.project().join("budget.lock"))?;
        let _lock = self.branch.transaction()?;
        let mut family = self.branch.read()?;
        let budget = self.branch.budget()?;
        let usage = self
            .branch
            .usage(&self.config.root, Some(&self.config.id), Some(&family))?;
        if usage > budget {
            if let Some(point) = family.points.iter_mut().find(|p| p.info.id == id) {
                point.pending_op = None;
                let _ = self.branch.persist(&family);
            }
            let _ = remove_dir_if_exists(&self.branch.data().join(id));
            return Err(Fault::conflict(
                "Insufficient space for the downloaded copy.",
            ));
        }
        let Some(point) = family
            .points
            .iter_mut()
            .find(|p| p.info.id == id && p.info.branch == self.branch.id)
        else {
            let _ = remove_dir_if_exists(&self.branch.data().join(id));
            return Err(Fault::missing("Checkpoint no longer exists."));
        };
        point.pending_op = None;
        point.info.downloaded = true;
        self.branch.write(&family)?;
        Ok(())
    }

    fn clear_pending_op(&mut self, id: &str, kind: PendingOpKind) {
        if let Ok(_lock) = self.branch.transaction()
            && let Ok(mut family) = self.branch.read()
            && let Some(point) = family.points.iter_mut().find(|p| p.info.id == id)
            && point
                .pending_op
                .as_ref()
                .is_some_and(|op| op.kind == kind && op.session == self.config.id)
        {
            point.pending_op = None;
            let _ = self.branch.persist(&family);
        }
    }

    fn abort_download(&mut self, id: &str) {
        let _ = remove_dir_if_exists(&self.branch.data().join(id));
        self.clear_pending_op(id, PendingOpKind::Downloading);
    }

    fn prepare_delete(&mut self, id: &str) -> Result<DeletePlan, Fault> {
        self.idle()?;
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.clone());
        let (is_colab, remote_runtime, manifest) = {
            let _lock = self.branch.transaction()?;
            let mut family = self.branch.read()?;
            let point = family.point(id)?;
            if point.info.branch != self.branch.id {
                return Err(Fault::conflict(
                    "Open the notebook that owns this checkpoint.",
                ));
            }
            if point
                .active_pending_op(&self.config.root, Some(&self.config.id))
                .is_some()
            {
                return Err(Fault::conflict(
                    "A checkpoint operation is already in progress.",
                ));
            }
            if point.info.pinned
                || family
                    .nodes
                    .iter()
                    .any(|n| n.info.checkpoint.as_deref() == Some(id))
            {
                return Err(Fault::conflict(
                    "This checkpoint is pinned or used by a branch.",
                ));
            }
            if !point.backend.is_colab() {
                let existed = remove_dir_if_exists(&self.branch.data().join(id))?;
                storage::remove(&self.branch.frozen(id))?;
                family.points.retain(|p| p.info.id != id);
                self.branch.notice = if existed {
                    None
                } else {
                    Some(format!(
                        "Checkpoint {id} data directory was already missing; removed local catalog entry."
                    ))
                };
                self.branch.write(&family)?;
                return Ok(DeletePlan::CompletedLocally);
            }
            let remote_runtime = point
                .backend
                .runtime_name()
                .map(str::to_owned)
                .unwrap_or_default();
            let manifest = point.manifest.clone();
            family
                .points
                .iter_mut()
                .find(|p| p.info.id == id)
                .expect("known checkpoint")
                .pending_op = Some(PendingPointOp {
                kind: PendingOpKind::Deleting,
                session: self.config.id.clone(),
            });
            self.branch.persist(&family)?;
            (true, remote_runtime, manifest)
        };
        debug_assert!(is_colab);
        if self.backend.runtime_name() == Some(remote_runtime.as_str()) {
            if self.worker.is_none()
                && let Err(error) = self.ensure_worker()
            {
                if crate::colab::is_runtime_not_found(&error) {
                    let notice = Some(format!(
                        "Colab runtime {remote_runtime} is no longer active; removed checkpoint {id} from the local catalog."
                    ));
                    self.commit_delete(id, notice)?;
                    return Ok(DeletePlan::CompletedLocally);
                }
                self.clear_pending_op(id, PendingOpKind::Deleting);
                return Err(Fault::conflict(format!(
                    "Could not reconnect to Colab runtime '{remote_runtime}' to delete checkpoint {id}: {error:#}. Use --prune to remove only the local catalog entry."
                )));
            }
            return Ok(DeletePlan::RemoteWorker { manifest });
        }
        Ok(DeletePlan::ProbeExpiredColab {
            runtime_name: remote_runtime,
            py_hint,
        })
    }

    fn commit_delete(&mut self, id: &str, notice: Option<String>) -> Result<(), Fault> {
        let _lock = self.branch.transaction()?;
        let mut family = self.branch.read()?;
        let point = family.point(id)?;
        if point.info.branch != self.branch.id {
            return Err(Fault::conflict(
                "Open the notebook that owns this checkpoint.",
            ));
        }
        if point.info.pinned
            || family
                .nodes
                .iter()
                .any(|n| n.info.checkpoint.as_deref() == Some(id))
        {
            if let Some(p) = family.points.iter_mut().find(|p| p.info.id == id) {
                p.pending_op = None;
                let _ = self.branch.persist(&family);
            }
            return Err(Fault::conflict(
                "This checkpoint is pinned or used by a branch.",
            ));
        }
        let downloaded = point.info.downloaded;
        let is_colab = point.backend.is_colab();
        if !is_colab || downloaded || self.branch.data().join(id).exists() {
            remove_dir_if_exists(&self.branch.data().join(id))?;
        }
        storage::remove(&self.branch.frozen(id))?;
        family.points.retain(|p| p.info.id != id);
        self.branch.notice = notice;
        self.branch.write(&family)?;
        Ok(())
    }

    pub(super) fn prune_point(&mut self, id: &str) -> Result<(), Fault> {
        self.idle()?;
        let _lock = self.branch.transaction()?;
        let mut family = self.branch.read()?;
        let point = family.point(id)?;
        if point.info.branch != self.branch.id {
            return Err(Fault::conflict(
                "Open the notebook that owns this checkpoint.",
            ));
        }
        if point
            .active_pending_op(&self.config.root, Some(&self.config.id))
            .is_some()
        {
            return Err(Fault::conflict(
                "A checkpoint operation is already in progress.",
            ));
        }
        if point.info.pinned
            || family
                .nodes
                .iter()
                .any(|n| n.info.checkpoint.as_deref() == Some(id))
        {
            return Err(Fault::conflict(
                "This checkpoint is pinned or used by a branch.",
            ));
        }
        let is_colab = point.backend.is_colab();
        let runtime_name = point.backend.runtime_name().map(str::to_owned);
        remove_dir_if_exists(&self.branch.data().join(id))?;
        storage::remove(&self.branch.frozen(id))?;
        family.points.retain(|p| p.info.id != id);
        self.branch.notice = Some(if is_colab {
            format!(
                "Removed checkpoint {id} from the local catalog without deleting remote Colab data ({}).",
                runtime_name.as_deref().unwrap_or("detached runtime")
            )
        } else {
            format!("Removed checkpoint {id} from the local catalog.")
        });
        self.branch.write(&family)?;
        Ok(())
    }

    fn apply_colab_delete_probe(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        probe_result: Result<crate::colab::ColabRuntime>,
    ) -> Result<(), Fault> {
        match probe_result {
            Err(error) if crate::colab::is_runtime_not_found(&error) => {
                let notice = Some(format!(
                    "Colab runtime {runtime_name} is no longer active; removed checkpoint {checkpoint_id} from the local catalog."
                ));
                self.commit_delete(checkpoint_id, notice)
            }
            Ok(_) => {
                self.clear_pending_op(checkpoint_id, PendingOpKind::Deleting);
                Err(Fault::conflict(
                    "Attach the original Colab runtime to delete this checkpoint, or use --prune to remove only the local catalog entry.",
                ))
            }
            Err(error) => {
                self.clear_pending_op(checkpoint_id, PendingOpKind::Deleting);
                Err(Fault::conflict(format!(
                    "Attach the original Colab runtime to delete this checkpoint (could not verify runtime '{runtime_name}': {error:#}). Use --prune to remove only the local catalog entry."
                )))
            }
        }
    }

    pub(in crate::session) fn start_deferred_branch_op(
        &mut self,
        action: &BranchRequest,
        actor: &str,
    ) -> Result<Option<DeferredBranchOp>, Fault> {
        if !matches!(
            action,
            BranchRequest::CreateCheckpoint { .. }
                | BranchRequest::DownloadCheckpoint { .. }
                | BranchRequest::DeleteCheckpoint { .. }
        ) {
            return Ok(None);
        }
        if actor.starts_with("agent:") {
            return Err(Fault::conflict(
                "Branch operations require a user decision.",
            ));
        }
        if self.recovery.is_some() {
            return Err(Fault::conflict("Resolve notebook recovery first."));
        }
        match action {
            BranchRequest::CreateCheckpoint { names } => {
                Ok(Some(self.start_async_capture(names, None)?))
            }
            BranchRequest::DownloadCheckpoint { checkpoint } => {
                let digest = self.reserve_download(checkpoint)?;
                let req_id = new_id();
                if let Err(error) = self
                    .worker
                    .as_ref()
                    .ok_or_else(|| Fault::conflict("The runtime is unavailable."))
                    .and_then(|worker| {
                        worker
                            .start_checkpoint(
                                &req_id,
                                &self.branch.data(),
                                checkpoint,
                                CheckpointCommand::Download {
                                    manifest_sha256: &digest,
                                },
                            )
                            .map_err(Fault::from)
                    })
                {
                    self.abort_download(checkpoint);
                    return Err(error);
                }
                Ok(Some(DeferredBranchOp::WorkerRpc {
                    request_id: req_id,
                    kind: WorkerRpcKind::CheckpointDownload {
                        checkpoint_id: checkpoint.clone(),
                    },
                    timeout: CHECKPOINT_TIMEOUT,
                }))
            }
            BranchRequest::DeleteCheckpoint { checkpoint } => {
                match self.prepare_delete(checkpoint)? {
                    DeletePlan::CompletedLocally => Ok(Some(DeferredBranchOp::Immediate(
                        Box::new(Reply::Branch(Box::new(self.branch_state(false)?))),
                    ))),
                    DeletePlan::RemoteWorker { manifest } => {
                        let req_id = new_id();
                        if let Err(error) = self
                            .worker
                            .as_ref()
                            .ok_or_else(|| Fault::conflict("The runtime is unavailable."))
                            .and_then(|worker| {
                                worker
                                    .start_checkpoint(
                                        &req_id,
                                        &self.branch.data(),
                                        checkpoint,
                                        CheckpointCommand::Delete {
                                            manifest_sha256: &manifest,
                                        },
                                    )
                                    .map_err(Fault::from)
                            })
                        {
                            self.clear_pending_op(checkpoint, PendingOpKind::Deleting);
                            return Err(error);
                        }
                        Ok(Some(DeferredBranchOp::WorkerRpc {
                            request_id: req_id,
                            kind: WorkerRpcKind::CheckpointDelete {
                                checkpoint_id: checkpoint.clone(),
                            },
                            timeout: CHECKPOINT_TIMEOUT,
                        }))
                    }
                    DeletePlan::ProbeExpiredColab {
                        runtime_name,
                        py_hint,
                    } => Ok(Some(DeferredBranchOp::SpawnColabDeleteProbe {
                        checkpoint_id: checkpoint.clone(),
                        runtime_name,
                        py_hint,
                    })),
                }
            }
            _ => Ok(None),
        }
    }

    pub(in crate::session) fn finish_async_download(
        &mut self,
        checkpoint_id: &str,
        result: Value,
        error: Option<String>,
    ) -> Reply {
        if let Some(message) = error {
            self.abort_download(checkpoint_id);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message,
            };
        }
        if result["checkpoint_id"] != checkpoint_id {
            self.abort_download(checkpoint_id);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message: "checkpoint reply ID mismatch".into(),
            };
        }
        self.commit_download(checkpoint_id)
            .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
            .unwrap_or_else(fault_to_reply)
    }

    pub(in crate::session) fn fail_async_download(
        &mut self,
        checkpoint_id: &str,
        message: String,
    ) -> Reply {
        self.abort_download(checkpoint_id);
        Reply::Error {
            code: "unavailable".into(),
            cause: Some(ErrorCause::Disconnected),
            message,
        }
    }

    pub(in crate::session) fn finish_async_delete(
        &mut self,
        checkpoint_id: &str,
        result: Value,
        error: Option<String>,
    ) -> Reply {
        if let Some(message) = error {
            self.clear_pending_op(checkpoint_id, PendingOpKind::Deleting);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message: format!(
                    "{message} If the remote Colab runtime expired or the checkpoint is inaccessible, run `turbobook checkpoint delete {checkpoint_id} --prune` to remove the local catalog entry."
                ),
            };
        }
        if result["checkpoint_id"] != checkpoint_id {
            self.clear_pending_op(checkpoint_id, PendingOpKind::Deleting);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message: "checkpoint reply ID mismatch".into(),
            };
        }
        self.commit_delete(checkpoint_id, None)
            .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
            .unwrap_or_else(fault_to_reply)
    }

    pub(in crate::session) fn fail_async_delete(
        &mut self,
        checkpoint_id: &str,
        message: String,
    ) -> Reply {
        self.clear_pending_op(checkpoint_id, PendingOpKind::Deleting);
        Reply::Error {
            code: "unavailable".into(),
            cause: Some(ErrorCause::Disconnected),
            message,
        }
    }

    pub(in crate::session) fn finish_colab_delete_probe(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        probe_result: Result<crate::colab::ColabRuntime>,
    ) -> Reply {
        self.apply_colab_delete_probe(checkpoint_id, runtime_name, probe_result)
            .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
            .unwrap_or_else(fault_to_reply)
    }

    pub(super) fn manage_point(&mut self, id: &str, download: bool) -> Result<(), Fault> {
        if download {
            let digest = self.reserve_download(id)?;
            let transfer = self
                .worker
                .as_ref()
                .ok_or_else(|| Fault::conflict("The runtime is unavailable."))
                .and_then(|worker| {
                    worker
                        .checkpoint(
                            &self.branch.data(),
                            id,
                            CheckpointCommand::Download {
                                manifest_sha256: &digest,
                            },
                        )
                        .map_err(Fault::from)
                });
            if let Err(error) = transfer {
                self.abort_download(id);
                return Err(error);
            }
            return self.commit_download(id);
        }
        match self.prepare_delete(id)? {
            DeletePlan::CompletedLocally => Ok(()),
            DeletePlan::RemoteWorker { manifest } => {
                let delete = self
                    .worker
                    .as_ref()
                    .ok_or_else(|| Fault::conflict("The runtime is unavailable."))
                    .and_then(|worker| {
                        worker
                            .checkpoint(
                                &self.branch.data(),
                                id,
                                CheckpointCommand::Delete {
                                    manifest_sha256: &manifest,
                                },
                            )
                            .map_err(Fault::from)
                    });
                if let Err(error) = delete {
                    self.clear_pending_op(id, PendingOpKind::Deleting);
                    return Err(Fault::from(anyhow::anyhow!(
                        "{} If the remote Colab runtime expired or the checkpoint is inaccessible, run `turbobook checkpoint delete {id} --prune` to remove the local catalog entry.",
                        error.message
                    )));
                }
                self.commit_delete(id, None)
            }
            DeletePlan::ProbeExpiredColab {
                runtime_name,
                py_hint,
            } => {
                let probe = crate::colab::get_runtime(py_hint.as_deref(), &runtime_name);
                self.apply_colab_delete_probe(id, &runtime_name, probe)
            }
        }
    }
}
