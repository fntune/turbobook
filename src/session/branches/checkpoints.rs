//! Capture selected data and commit its private context only after verification.
use super::*;

#[derive(Deserialize)]
struct CaptureReceipt {
    manifest_sha256: String,
    size_bytes: u64,
}

pub(in crate::session) enum CaptureCommitOutcome {
    Committed,
    CommittedWithDurabilityWarning(String),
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

pub(in crate::session) enum PendingReconnectCheckpoint {
    Download {
        checkpoint_id: String,
        manifest: String,
        op_id: Option<String>,
    },
    Delete {
        checkpoint_id: String,
        runtime_name: String,
        manifest: String,
        py_hint: Option<PathBuf>,
        was_unresolved: bool,
        op_id: Option<String>,
    },
}

pub(in crate::session) enum ReconnectWorkerOutcome {
    Ready {
        worker: Box<Worker>,
        rx: Receiver<WorkerEvent>,
        restored: bool,
    },
    RestoreFailed {
        error: anyhow::Error,
        worker: Option<Box<Worker>>,
    },
    LaunchFailed(anyhow::Error),
}

pub(in crate::session) struct ReconnectWorkerOp {
    pub(in crate::session) action: PendingReconnectCheckpoint,
    pub(in crate::session) backend: KernelBackend,
    pub(in crate::session) python: PathBuf,
    pub(in crate::session) cwd: PathBuf,
    pub(in crate::session) child: bool,
    pub(in crate::session) restart: bool,
    pub(in crate::session) expected_generation: u64,
    pub(in crate::session) restore_inputs: Option<(PathBuf, String, String)>,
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
        op_id: Option<String>,
    },
    ReconnectWorker(Box<ReconnectWorkerOp>),
}

enum DeletePlan {
    CompletedLocally,
    RemoteWorker {
        manifest: String,
        was_unresolved: bool,
        op_id: String,
    },
    ReconnectColabWorker {
        runtime_name: String,
        manifest: String,
        py_hint: Option<PathBuf>,
        was_unresolved: bool,
        op_id: String,
    },
    ProbeExpiredColab {
        runtime_name: String,
        py_hint: Option<PathBuf>,
        op_id: String,
    },
}

const PRUNE_PERMANENT_DELETE_HINT: &str = "Use --prune (or --local-only) to permanently delete local checkpoint data, saved notebook copies, and the catalog entry without contacting Colab.";
const CONFIRMED_DELETE_LOCK_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_DOWNLOAD_MANIFEST_BYTES: u64 = 256 * 1024;

#[derive(Deserialize)]
struct DownloadedManifest {
    version: u32,
    checkpoint_id: String,
    items: Vec<DownloadedManifestItem>,
    size_bytes: u64,
}

#[derive(Deserialize)]
struct DownloadedManifestItem {
    format: String,
    file: String,
    size_bytes: u64,
    sha256: String,
}

fn verify_downloaded_checkpoint_dir(
    dir: &Path,
    checkpoint_id: &str,
    expected_manifest_sha256: &str,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;

    let dir_meta =
        fs::symlink_metadata(dir).context("Downloaded checkpoint directory is missing.")?;
    ensure!(
        !dir_meta.file_type().is_symlink() && dir_meta.is_dir(),
        "Downloaded checkpoint directory is invalid."
    );
    let manifest_path = dir.join("manifest.json");
    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .context("Downloaded checkpoint manifest is missing.")?;
    ensure!(
        !manifest_meta.file_type().is_symlink() && manifest_meta.is_file(),
        "Downloaded checkpoint manifest is invalid."
    );
    ensure!(
        manifest_meta.len() <= MAX_DOWNLOAD_MANIFEST_BYTES,
        "Downloaded checkpoint manifest exceeds maximum size."
    );
    let manifest_bytes =
        fs::read(&manifest_path).context("Read downloaded checkpoint manifest.")?;
    ensure!(
        storage::digest(&manifest_bytes) == expected_manifest_sha256,
        "Downloaded checkpoint manifest checksum mismatch."
    );
    let manifest: DownloadedManifest =
        serde_json::from_slice(&manifest_bytes).context("Parse downloaded checkpoint manifest.")?;
    ensure!(
        manifest.version == 1 && manifest.checkpoint_id == checkpoint_id,
        "Downloaded checkpoint manifest metadata mismatch."
    );
    ensure!(
        !manifest.items.is_empty(),
        "Downloaded checkpoint manifest contains no items."
    );
    let mut total_size: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    for (idx, item) in manifest.items.iter().enumerate() {
        ensure!(
            matches!(item.format.as_str(), "json" | "npy" | "arrow"),
            "Invalid downloaded checkpoint item format."
        );
        ensure!(
            item.file == format!("{idx}.{}", item.format),
            "Invalid downloaded checkpoint item filename."
        );
        ensure!(
            item.size_bytes > 0,
            "Invalid downloaded checkpoint item size."
        );
        ensure!(
            item.sha256.len() == 64
                && item
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "Invalid downloaded checkpoint item checksum."
        );
        let item_path = dir.join(&item.file);
        let item_meta = fs::symlink_metadata(&item_path)
            .with_context(|| format!("Downloaded checkpoint file '{}' is missing.", item.file))?;
        ensure!(
            !item_meta.file_type().is_symlink() && item_meta.is_file(),
            "Downloaded checkpoint file '{}' is invalid.",
            item.file
        );
        ensure!(
            item_meta.len() == item.size_bytes,
            "Downloaded checkpoint file '{}' size mismatch.",
            item.file
        );
        let mut file = File::open(&item_path)
            .with_context(|| format!("Open downloaded checkpoint file '{}'.", item.file))?;
        let mut hasher = Sha256::new();
        let mut read_bytes: u64 = 0;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            read_bytes = read_bytes
                .checked_add(n as u64)
                .context("Downloaded checkpoint file size overflow.")?;
            hasher.update(&buf[..n]);
        }
        ensure!(
            read_bytes == item.size_bytes && format!("{:x}", hasher.finalize()) == item.sha256,
            "Downloaded checkpoint file '{}' checksum mismatch.",
            item.file
        );
        total_size = total_size
            .checked_add(item.size_bytes)
            .context("Downloaded checkpoint total size overflow.")?;
    }
    ensure!(
        total_size == manifest.size_bytes,
        "Downloaded checkpoint total size mismatch."
    );
    Ok(())
}

fn remove_dir_if_exists(path: &Path) -> Result<bool> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("Remove checkpoint data"),
    }
}

fn checkpoint_timeout_fault(message: impl Into<String>) -> Fault {
    Fault {
        cause: Some(ErrorCause::Disconnected),
        code: "unavailable",
        message: message.into(),
    }
}

fn lock_fault(error: anyhow::Error, message: &str) -> Fault {
    if error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == ErrorKind::TimedOut)
    {
        checkpoint_timeout_fault(message)
    } else {
        Fault::from(error)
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
        deadline: Option<Instant>,
    ) -> Result<(PendingCapture, u64), Fault> {
        reviews::check_names(names)?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint capture timed out before preparing capture",
            ));
        }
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
        self.init_family_with_deadline(deadline)?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint capture timed out before acquiring storage-budget lock",
            ));
        }
        let remaining = {
            let budget_lock_path = self.branch.project().join("budget.lock");
            let _budget = match deadline {
                Some(d) => storage::lock_with_deadline(&budget_lock_path, d).map_err(|err| {
                    lock_fault(
                        err,
                        "checkpoint capture timed out while waiting for storage-budget lock",
                    )
                })?,
                None => storage::lock(&budget_lock_path)?,
            };
            self.branch.budget()?.saturating_sub(self.branch.usage(
                &self.config.root,
                Some(&self.config.id),
                None,
            )?)
        };
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint capture timed out after reading storage budget",
            ));
        }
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
        deadline: Option<Instant>,
    ) -> Result<CaptureCommitOutcome, Fault> {
        if receipt["checkpoint_id"] != pending.checkpoint_id {
            return Err(anyhow::anyhow!("checkpoint reply ID mismatch").into());
        }
        let CaptureReceipt {
            manifest_sha256: manifest,
            size_bytes,
        } = serde_json::from_value(receipt).context("Invalid checkpoint receipt.")?;
        let mut write_replaced = false;
        let mut publish = || -> Result<()> {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "checkpoint capture timed out before publishing to catalog",
                )
                .into());
            }
            let budget_lock_path = self.branch.project().join("budget.lock");
            let _budget = match deadline {
                Some(d) => storage::lock_with_deadline(&budget_lock_path, d)?,
                None => storage::lock(&budget_lock_path)?,
            };
            let _lock = self.branch.transaction_with_deadline(deadline)?;
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "checkpoint capture timed out before writing catalog entry",
                )
                .into());
            }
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
            if let Err(err) = self.branch.write_checked(&family) {
                write_replaced = err.replaced;
                if err.replaced {
                    // Catalog replacement already succeeded on disk before parent-dir `sync_all()`
                    // failed; publish catalog-change metadata right away without re-locking.
                    self.branch.catalog_changed(&family);
                }
                return Err(err.source);
            }
            Ok(())
        };
        if let Err(error) = publish() {
            // `write_checked` tracks `replaced: bool` across atomic replacement vs post-replace
            // parent-dir `sync_all()` failure: when `replaced == true`, the checkpoint catalog
            // commit ALREADY succeeded, so preserve approval (returning `Ok` with durability
            // warning) even when `family.lock` is immediately contended by another process!
            if write_replaced {
                let detail = format!(
                    "Checkpoint {} was committed to the catalog before sync failed ({error:#}); preserved checkpoint data.",
                    pending.checkpoint_id
                );
                self.branch.report(&detail);
                return Ok(CaptureCommitOutcome::CommittedWithDurabilityWarning(detail));
            }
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
            } else {
                // Route BOTH synchronous and asynchronous publication failures through the exact
                // same tracked `schedule_remote_capture_cleanup` / `in_flight_remote_capture_cleanups`
                // path so delayed confirmations and worker replacements are tracked identically,
                // bounding cleanup-file locking by `deadline` so timeout returns immediately!
                self.schedule_remote_capture_cleanup_with_deadline(
                    &pending.checkpoint_id,
                    &pending.backend,
                    None,
                    &manifest,
                    "unpublished",
                    deadline,
                );
            }
            return Err(lock_fault(
                error,
                "checkpoint capture timed out while publishing to catalog",
            ));
        }
        self.branch.notice = None;
        Ok(CaptureCommitOutcome::Committed)
    }

    pub(in crate::session) fn capture_inputs(
        &mut self,
        names: &[String],
    ) -> Result<CaptureCommitOutcome, Fault> {
        let (pending, remaining) = self.prepare_capture(names, None, None)?;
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
        self.commit_capture(&pending, receipt, None)
    }

    pub(in crate::session) fn start_async_capture(
        &mut self,
        names: &[String],
        review: Option<(String, String)>,
        deadline: Option<Instant>,
    ) -> Result<DeferredBranchOp, Fault> {
        let (req_id, pending) =
            self.start_async_capture_internal(names, review, false, deadline)?;
        Ok(DeferredBranchOp::WorkerRpc {
            request_id: req_id,
            kind: WorkerRpcKind::CheckpointCapture(Box::new(pending)),
            timeout: CHECKPOINT_TIMEOUT,
        })
    }

    fn start_async_capture_internal(
        &mut self,
        names: &[String],
        review: Option<(String, String)>,
        allow_pending_queue: bool,
        deadline: Option<Instant>,
    ) -> Result<(String, PendingCapture), Fault> {
        if allow_pending_queue {
            if self.active.is_some()
                || self.has_checkpoint_in_flight()
                || self.switch_backend_in_flight
                || self.drive_sync_in_flight
            {
                return Err(Fault::conflict("Wait for execution to finish first."));
            }
        } else {
            self.idle()?;
        }
        self.ensure_expired_checkpoint_capacity()?;
        let (pending, remaining) = self.prepare_capture(names, review, deadline)?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint capture timed out before dispatching to runtime",
            ));
        }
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
        Ok((req_id, pending))
    }

    pub(in crate::session) fn finish_async_capture(
        &mut self,
        pending: PendingCapture,
        result: Value,
        error: Option<String>,
        deadline: Option<Instant>,
    ) -> Reply {
        let committed = if let Some(message) = error {
            Err(Fault::from(anyhow::anyhow!("{message}")))
        } else {
            self.commit_capture(&pending, result, deadline)
        };
        // Separate confirmed catalog commit (even with a post-persist durability warning) from
        // pre-commit failure or display-refresh errors so a committed checkpoint records Allow.
        if let Some((review_id, reviewer)) = pending.review {
            self.finalize_deferred_branch_review(&review_id, &reviewer, committed.is_ok());
        }
        let reply = match committed {
            Ok(CaptureCommitOutcome::Committed) => self
                .branch_state(false)
                .map(|state| Reply::Branch(Box::new(state)))
                .map_err(Fault::from),
            Ok(CaptureCommitOutcome::CommittedWithDurabilityWarning(detail)) => {
                Err(Fault::from(anyhow::anyhow!("{detail}")))
            }
            Err(fault) => Err(fault),
        };
        reply.unwrap_or_else(fault_to_reply)
    }

    pub(in crate::session) fn fail_async_capture(
        &mut self,
        pending: PendingCapture,
        message: String,
    ) -> Reply {
        let _ = storage::remove(&self.branch.frozen(&pending.checkpoint_id));
        if !pending.backend.is_colab() {
            let _ = remove_dir_if_exists(&self.branch.data().join(&pending.checkpoint_id));
        }
        if let Some((review_id, reviewer)) = pending.review {
            self.finalize_deferred_branch_review(&review_id, &reviewer, false);
        }
        Reply::Error {
            code: "unavailable".into(),
            cause: Some(ErrorCause::Disconnected),
            message,
        }
    }

    pub(in crate::session) fn schedule_remote_capture_cleanup_with_deadline(
        &mut self,
        checkpoint_id: &str,
        backend: &KernelBackend,
        target_runtime_name: Option<&str>,
        manifest_sha256: &str,
        reason_label: &str,
        deadline: Option<Instant>,
    ) {
        if !backend.is_colab() {
            return;
        }
        let recorded_runtime = target_runtime_name
            .or_else(|| backend.runtime_name())
            .map(crate::colab::normalize_runtime_name);
        let Some(target_rt) = recorded_runtime else {
            return;
        };
        if self.is_remote_capture_cleanup_completed(checkpoint_id, &target_rt, manifest_sha256) {
            return;
        }
        // Always retain (and persist) the unresolved cleanup entry until a matching successful
        // checkpoint-delete receipt arrives from the target runtime's worker!
        self.record_unresolved_remote_capture_cleanup_with_deadline(
            UnresolvedRemoteCaptureCleanup {
                checkpoint_id: checkpoint_id.to_owned(),
                runtime_name: target_rt.clone(),
                manifest_sha256: manifest_sha256.to_owned(),
            },
            deadline,
        );
        if self.dispatch_remote_capture_cleanup_with_deadline(
            checkpoint_id,
            &target_rt,
            manifest_sha256,
            deadline,
        ) {
            return;
        }
        // Active worker is missing, bound to a different runtime, or socket write failed:
        // NEVER send remote deletion to the wrong runtime; retain unresolved cleanup!
        self.branch.report(format!(
            "Retained unresolved remote cleanup for {reason_label} checkpoint {checkpoint_id} on Colab runtime {target_rt} because that runtime is not ready to confirm deletion."
        ));
    }

    pub(in crate::session) fn cleanup_expired_capture_with_deadline(
        &mut self,
        checkpoint_id: &str,
        backend: &KernelBackend,
        target_runtime_name: Option<&str>,
        manifest_sha256: Option<&str>,
        deadline: Option<Instant>,
    ) {
        let _ = storage::remove(&self.branch.frozen(checkpoint_id));
        let _ = remove_dir_if_exists(&self.branch.data().join(checkpoint_id));
        if backend.is_colab()
            && let Some(manifest) = manifest_sha256
        {
            self.schedule_remote_capture_cleanup_with_deadline(
                checkpoint_id,
                backend,
                target_runtime_name,
                manifest,
                "timed-out",
                deadline,
            );
        }
    }

    pub(in crate::session) fn cleanup_expired_download_with_deadline(
        &mut self,
        checkpoint_id: &str,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) {
        // Hold `family.lock` continuously from ownership verification THROUGH directory removal
        // and owned-reservation clearing. NEVER delete the shared published directory unless this
        // exact `(PendingOpKind::Downloading, session_id, op_id)` reservation still owns it!
        let result = (|| -> Result<()> {
            let _lock = self.branch.transaction_with_deadline(deadline)?;
            let mut family = self.branch.read()?;
            let owns_reservation = family
                .points
                .iter()
                .find(|p| p.info.id == checkpoint_id)
                .is_some_and(|point| {
                    point.owns_pending_op(PendingOpKind::Downloading, &self.config.id, op_id)
                });
            let should_remove_published = family
                .points
                .iter()
                .find(|p| p.info.id == checkpoint_id)
                .is_some_and(|point| {
                    !point.info.downloaded
                        && point.owns_pending_op(PendingOpKind::Downloading, &self.config.id, op_id)
                });
            if let Some(oid) = op_id
                && let Some(staging_root) = self.branch.download_staging_root(checkpoint_id, oid)
            {
                remove_dir_if_exists(&staging_root)?;
            }
            if should_remove_published {
                remove_dir_if_exists(&self.branch.data().join(checkpoint_id))?;
            }
            if owns_reservation
                && let Some(point) = family
                    .points
                    .iter_mut()
                    .find(|p| p.info.id == checkpoint_id)
            {
                point.pending_op = None;
                if !self.branch.data().join(checkpoint_id).exists() {
                    point.info.downloaded = false;
                }
                self.branch.persist(&family)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                let key = (checkpoint_id.to_owned(), op_id.map(str::to_owned));
                self.branch.deferred_download_clears.remove(&key);
                self.branch.deferred_download_cleanups.remove(&key);
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::TimedOut) =>
            {
                self.branch.defer_download_clear(checkpoint_id, op_id);
                self.branch.defer_download_cleanup(checkpoint_id, op_id);
                self.branch.report(format!(
                    "Deferred late download cleanup for checkpoint {checkpoint_id} because catalog lock was busy past deadline."
                ));
            }
            Err(_) => {
                self.branch.defer_download_clear(checkpoint_id, op_id);
                self.branch.defer_download_cleanup(checkpoint_id, op_id);
            }
        }
    }

    pub(in crate::session) fn branch_finished_with_deadline(
        &mut self,
        id: &str,
        outcome: Outcome,
        deadline: Option<Instant>,
    ) -> Result<(), Fault> {
        if self.runs[id].started
            && let Some(cell) = self.runs[id].cell.clone()
        {
            self.branch.last = Some(id.into());
            if self.branch.enabled {
                let compute = label(&self.backend);
                let marks = match self.branch.transaction_with_deadline(deadline) {
                    Ok(_lock) => {
                        let mut family = self.branch.read()?;
                        let node = family.node_mut(&self.branch.id)?;
                        node.info.last_run = Some(id.into());
                        node.info.compute = compute;
                        let names = node.marks.get(&cell).cloned();
                        // Run events already update the active notebook. A marked capture below
                        // publishes a catalog change only when the new checkpoint is committed.
                        self.branch.persist(&family)?;
                        self.branch.clear_deferred_finish();
                        names
                    }
                    Err(error)
                        if deadline.is_some()
                            && error
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|io| io.kind() == ErrorKind::TimedOut) =>
                    {
                        self.branch.defer_finish(id, compute);
                        None
                    }
                    Err(error) => return Err(error.into()),
                };
                if self.branch.child() {
                    self.ensure_notebook_saved("branch")?;
                }
                if outcome == Outcome::Succeeded
                    && let Some(names) = marks
                {
                    let deadline = Instant::now() + CHECKPOINT_OP_TIMEOUT;
                    let (req_id, pending) =
                        self.start_async_capture_internal(&names, None, true, Some(deadline))?;
                    let actor = Actor {
                        id: self.runs[id].actor.clone(),
                        kind: self.run_actor_kinds[id],
                    };
                    self.pending_worker_rpcs.insert(
                        req_id,
                        PendingWorkerRpc {
                            kind: WorkerRpcKind::CheckpointCapture(Box::new(pending)),
                            recipient: WorkerRpcRecipient::MarkedCapture {
                                run_id: id.to_owned(),
                                actor,
                                cell: cell.clone(),
                            },
                            deadline,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    fn reserve_download(
        &mut self,
        id: &str,
        deadline: Option<Instant>,
    ) -> Result<(String, bool, String), Fault> {
        self.idle()?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint download timed out before acquiring catalog lock",
            ));
        }
        let needs_reconnect = self.backend.is_colab() && self.worker.is_none();
        let budget_lock_path = self.branch.project().join("budget.lock");
        let _budget = match deadline {
            Some(d) => storage::lock_with_deadline(&budget_lock_path, d).map_err(|err| {
                lock_fault(
                    err,
                    "checkpoint download timed out while waiting for budget lock",
                )
            })?,
            None => storage::lock(&budget_lock_path)?,
        };
        let _lock = self
            .branch
            .transaction_with_deadline(deadline)
            .map_err(|err| {
                lock_fault(
                    err,
                    "checkpoint download timed out while waiting for catalog lock",
                )
            })?;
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
        if self.branch.is_unresolved_delete(id)
            || point
                .active_pending_op(
                    &self.config.root,
                    Some(&self.config.id),
                    &self.branch.active_point_ops,
                )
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
        let op_id = new_id();
        family
            .points
            .iter_mut()
            .find(|p| p.info.id == id)
            .expect("known checkpoint")
            .pending_op = Some(PendingPointOp {
            kind: PendingOpKind::Downloading,
            session: self.config.id.clone(),
            unresolved: false,
            remote_deleted: false,
            op_id: Some(op_id.clone()),
        });
        self.branch.persist(&family)?;
        self.branch
            .deferred_download_cleanups
            .retain(|(cp, _)| cp != id);
        self.branch
            .set_active_point_op(id, PendingOpKind::Downloading, Some(op_id.clone()));
        Ok((digest, needs_reconnect, op_id))
    }

    fn commit_download(
        &mut self,
        id: &str,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<(), Fault> {
        let mut write_attempted = false;
        let mut write_replaced = false;
        let mut reservation_mismatch = false;
        let result = (|| -> Result<(), Fault> {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(checkpoint_timeout_fault(
                    "checkpoint download timed out before committing to catalog",
                ));
            }
            let budget_lock_path = self.branch.project().join("budget.lock");
            let _budget = match deadline {
                Some(d) => storage::lock_with_deadline(&budget_lock_path, d).map_err(|err| {
                    lock_fault(
                        err,
                        "checkpoint download timed out while waiting for budget lock",
                    )
                })?,
                None => storage::lock(&budget_lock_path)?,
            };
            let _lock = self
                .branch
                .transaction_with_deadline(deadline)
                .map_err(|err| {
                    lock_fault(
                        err,
                        "checkpoint download timed out while waiting for catalog lock",
                    )
                })?;
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(checkpoint_timeout_fault(
                    "checkpoint download timed out before updating catalog",
                ));
            }
            let mut family = self.branch.read()?;
            let budget = self.branch.budget()?;
            let usage =
                self.branch
                    .usage(&self.config.root, Some(&self.config.id), Some(&family))?;
            if usage > budget {
                return Err(Fault::conflict(
                    "Insufficient space for the downloaded copy.",
                ));
            }
            let Some(point) = family
                .points
                .iter_mut()
                .find(|p| p.info.id == id && p.info.branch == self.branch.id)
            else {
                return Err(Fault::missing("Checkpoint no longer exists."));
            };
            if !point.owns_pending_op(PendingOpKind::Downloading, &self.config.id, op_id) {
                reservation_mismatch = true;
                return Err(Fault::conflict(
                    "Checkpoint download reservation is no longer owned by this operation.",
                ));
            }
            let expected_manifest = point.manifest.clone();
            let final_dir = self.branch.data().join(id);
            let staging_root = op_id.and_then(|oid| self.branch.download_staging_root(id, oid));
            if let Some(ref root) = staging_root {
                let staged_dir = root.join(id);
                if staged_dir.exists() {
                    verify_downloaded_checkpoint_dir(&staged_dir, id, &expected_manifest)?;
                    if final_dir.exists() {
                        if verify_downloaded_checkpoint_dir(&final_dir, id, &expected_manifest)
                            .is_err()
                        {
                            remove_dir_if_exists(&final_dir)?;
                            fs::rename(&staged_dir, &final_dir)
                                .context("Publish downloaded checkpoint data")?;
                        }
                    } else {
                        fs::rename(&staged_dir, &final_dir)
                            .context("Publish downloaded checkpoint data")?;
                    }
                    let _ = remove_dir_if_exists(root);
                }
            }
            // ALWAYS verify that the published checkpoint directory exists and passes full
            // manifest + checksum verification under `family.lock` BEFORE recording `downloaded: true`!
            verify_downloaded_checkpoint_dir(&final_dir, id, &expected_manifest)?;
            point.pending_op = None;
            point.info.downloaded = true;
            write_attempted = true;
            if let Err(err) = self.branch.write_checked(&family) {
                write_replaced = err.replaced;
                return Err(Fault::from(err.source));
            }
            Ok(())
        })();
        self.branch
            .clear_active_point_op_if_matches(id, PendingOpKind::Downloading, op_id);
        let key = (id.to_owned(), op_id.map(str::to_owned));
        if result.is_ok() {
            self.branch.deferred_download_clears.remove(&key);
            self.branch.deferred_download_cleanups.remove(&key);
        }
        if let Err(error) = result {
            if reservation_mismatch {
                // Clean up ONLY our own operation-specific staging dir (never touching the shared
                // checkpoint dir or another operation's staging dir!).
                if let Some(oid) = op_id
                    && let Some(staging_root) = self.branch.download_staging_root(id, oid)
                {
                    let _ = remove_dir_if_exists(&staging_root);
                }
                return Err(error);
            }
            // Re-read committed catalog under lock ONLY when `self.branch.write_checked` replaced
            // `family.json` before failing (e.g., post-replace parent directory fsync failure).
            // If that verification read itself fails (e.g., lock held past deadline), schedule
            // BOTH deferred reservation clearing AND ownership-checked directory cleanup before
            // returning!
            if write_attempted && write_replaced {
                let committed_state = (|| -> Result<Option<Family>> {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        anyhow::bail!("checkpoint download timed out before catalog verification");
                    }
                    let _lock = self.branch.transaction_with_deadline(deadline)?;
                    let family = self.branch.read()?;
                    if family
                        .points
                        .iter()
                        .any(|p| p.info.id == id && p.info.downloaded && p.pending_op.is_none())
                    {
                        Ok(Some(family))
                    } else {
                        Ok(None)
                    }
                })();
                match committed_state {
                    Ok(Some(family)) => {
                        self.branch.catalog_changed(&family);
                        let detail = format!(
                            "Checkpoint {id} download was committed to the catalog before sync failed ({}); preserved downloaded data.",
                            error.message
                        );
                        self.branch.report(&detail);
                        return Err(Fault {
                            cause: error.cause,
                            code: error.code,
                            message: detail,
                        });
                    }
                    Err(reconcile_err) => {
                        self.branch.defer_download_clear(id, op_id);
                        self.branch.defer_download_cleanup(id, op_id);
                        let detail = format!(
                            "Checkpoint {id} download commit failed ({}) and catalog verification failed ({reconcile_err:#}); deferred ownership-checked reservation clearing and directory cleanup.",
                            error.message
                        );
                        self.branch.report(&detail);
                        return Err(Fault {
                            cause: error.cause,
                            code: error.code,
                            message: detail,
                        });
                    }
                    Ok(None) => {}
                }
            }
            // ALWAYS verify catalog ownership under `family.lock` before removing the checkpoint
            // directory (even in live sessions, because another session with a separate runtime
            // directory may have taken over & completed the download while we couldn't acquire
            // `family.lock`!). If locking fails/times out, defer BOTH dir removal AND clear!
            if let Err(rollback_err) = self.abort_dispatched_download_locked(id, op_id, deadline) {
                self.branch.defer_download_clear(id, op_id);
                self.branch.defer_download_cleanup(id, op_id);
                let detail = format!(
                    "Checkpoint {id} download commit failed ({}) and catalog rollback/cleanup deferred or failed: {rollback_err:#}",
                    error.message
                );
                self.branch.report(&detail);
                return Err(Fault {
                    cause: error.cause,
                    code: error.code,
                    message: detail,
                });
            }
            return Err(error);
        }
        Ok(())
    }

    /// Hold `family.lock` continuously from ownership verification THROUGH checkpoint directory
    /// removal and reservation clearing so another session cannot acquire & complete the download
    /// in between. NEVER remove the shared published directory unless this exact
    /// `(PendingOpKind::Downloading, session_id, op_id)` reservation still owns it!
    fn abort_dispatched_download_locked(
        &mut self,
        id: &str,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<()> {
        self.branch
            .clear_active_point_op_if_matches(id, PendingOpKind::Downloading, op_id);
        let _lock = self.branch.transaction_with_deadline(deadline)?;
        let mut family = self.branch.read()?;
        let owns_reservation =
            family
                .points
                .iter()
                .find(|p| p.info.id == id)
                .is_some_and(|point| {
                    point.owns_pending_op(PendingOpKind::Downloading, &self.config.id, op_id)
                });
        let should_remove_published =
            family
                .points
                .iter()
                .find(|p| p.info.id == id)
                .is_some_and(|point| {
                    !point.info.downloaded
                        && point.owns_pending_op(PendingOpKind::Downloading, &self.config.id, op_id)
                });
        if let Some(oid) = op_id
            && let Some(staging_root) = self.branch.download_staging_root(id, oid)
        {
            remove_dir_if_exists(&staging_root)?;
        }
        if should_remove_published {
            remove_dir_if_exists(&self.branch.data().join(id))?;
        }
        if owns_reservation && let Some(point) = family.points.iter_mut().find(|p| p.info.id == id)
        {
            point.pending_op = None;
            if !self.branch.data().join(id).exists() {
                point.info.downloaded = false;
            }
            self.branch.persist(&family)?;
        }
        let key = (id.to_owned(), op_id.map(str::to_owned));
        self.branch.deferred_download_clears.remove(&key);
        self.branch.deferred_download_cleanups.remove(&key);
        Ok(())
    }

    fn clear_pending_op_checked(
        &mut self,
        id: &str,
        kind: PendingOpKind,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<()> {
        self.branch
            .clear_active_point_op_if_matches(id, kind, op_id);
        let _lock = self.branch.transaction_with_deadline(deadline)?;
        let mut family = self.branch.read()?;
        if let Some(point) = family.points.iter_mut().find(|p| p.info.id == id)
            && point.owns_pending_op(kind, &self.config.id, op_id)
        {
            point.pending_op = None;
            if kind == PendingOpKind::Downloading && !self.branch.data().join(id).exists() {
                point.info.downloaded = false;
            }
            self.branch.persist(&family)?;
        }
        if kind == PendingOpKind::Downloading {
            self.branch
                .deferred_download_clears
                .remove(&(id.to_owned(), op_id.map(str::to_owned)));
        }
        Ok(())
    }

    fn clear_pending_op(
        &mut self,
        id: &str,
        kind: PendingOpKind,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) {
        if let Err(error) = self.clear_pending_op_checked(id, kind, op_id, deadline) {
            if kind == PendingOpKind::Downloading {
                self.branch.defer_download_clear(id, op_id);
            }
            self.branch.report(format!(
                "Could not clear pending checkpoint state for {id}: {error:#}"
            ));
        }
    }

    /// Persist `unresolved: true` BEFORE transmitting a remote delete command to a worker so that
    /// even if the session crashes or the catalog stays unreadable through shutdown, a restarted
    /// session STILL blocks `pin` and `branch`.
    fn persist_unresolved_delete_before_transmit(
        &mut self,
        id: &str,
        was_unresolved: bool,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<(), Fault> {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint delete timed out before persisting unresolved delete state",
            ));
        }
        let _lock = self
            .branch
            .transaction_with_deadline(deadline)
            .map_err(|err| {
                lock_fault(
                    err,
                    "checkpoint delete timed out while waiting for catalog lock",
                )
            })?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint delete timed out before persisting unresolved delete state",
            ));
        }
        let mut family = self.branch.read()?;
        let point = family
            .points
            .iter_mut()
            .find(|p| p.info.id == id && p.info.branch == self.branch.id)
            .ok_or_else(|| Fault::missing("Checkpoint no longer exists."))?;
        if !point.owns_pending_op(PendingOpKind::Deleting, &self.config.id, op_id) {
            self.branch
                .clear_active_point_op_if_matches(id, PendingOpKind::Deleting, op_id);
            return Err(Fault::conflict(
                "Checkpoint delete reservation is no longer owned by this operation.",
            ));
        }
        let existing_remote_deleted = point.is_remote_deleted();
        point.pending_op = Some(PendingPointOp {
            kind: PendingOpKind::Deleting,
            session: self.config.id.clone(),
            unresolved: true,
            remote_deleted: existing_remote_deleted,
            op_id: op_id.map(str::to_owned),
        });
        if let Err(err) = self.branch.persist_checked(&family) {
            let replaced = err.replaced;
            let fault = Fault::from(err.source);
            drop(_lock);
            if replaced {
                self.abort_pre_transmit_delete(id, was_unresolved, op_id, deadline);
            }
            return Err(fault);
        }
        self.branch.mark_unresolved_delete(id);
        Ok(())
    }

    /// Roll back a remote delete reservation ONLY when proven that NO remote delete command was
    /// transmitted (e.g. deadline expired before send or worker missing before transmit).
    /// Preserves `unresolved: true` if the checkpoint was already unresolved before this attempt.
    fn abort_pre_transmit_delete(
        &mut self,
        id: &str,
        was_unresolved: bool,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) {
        if was_unresolved {
            self.branch.mark_unresolved_delete(id);
            return;
        }
        let cleared = (|| -> Result<()> {
            let _lock = self.branch.transaction_with_deadline(deadline)?;
            let mut family = self.branch.read()?;
            if let Some(point) = family.points.iter_mut().find(|p| p.info.id == id)
                && point.owns_pending_op(PendingOpKind::Deleting, &self.config.id, op_id)
            {
                point.pending_op = None;
                self.branch.persist(&family)?;
            }
            Ok(())
        })();
        match cleared {
            Ok(()) => {
                self.branch
                    .clear_active_point_op_if_matches(id, PendingOpKind::Deleting, op_id);
                self.branch
                    .deferred_delete_clears
                    .remove(&(id.to_owned(), op_id.map(str::to_owned)));
                if let Some(oid) = op_id {
                    self.branch
                        .deferred_unsent_delete_clears
                        .retain(|(cp, o)| !(cp == id && o == oid));
                }
            }
            Err(error) => {
                // Proven unsent & NOT previously unresolved: remove from in-memory unresolved set
                // and track `(checkpoint_id, op_id)` in `deferred_unsent_delete_clears` so the next
                // catalog reconciliation under `family.lock` clears ONLY our exact reservation!
                self.branch
                    .clear_active_point_op_if_matches(id, PendingOpKind::Deleting, op_id);
                if let Some(oid) = op_id {
                    self.branch
                        .deferred_delete_clears
                        .remove(&(id.to_owned(), Some(oid.to_owned())));
                    if !self
                        .branch
                        .deferred_unsent_delete_clears
                        .iter()
                        .any(|(cp, o)| cp == id && o == oid)
                    {
                        self.branch
                            .deferred_unsent_delete_clears
                            .push((id.to_owned(), oid.to_owned()));
                    }
                } else {
                    self.branch
                        .deferred_delete_clears
                        .insert((id.to_owned(), None));
                }
                self.branch.report(format!(
                    "Deferred pre-transmission checkpoint delete rollback for {id}: {error:#}"
                ));
            }
        }
    }

    /// Atomically clear a non-unresolved pending delete under a single catalog lock transaction,
    /// OR keep a previously persisted `unresolved: true` delete blocking `pin` and `branch`.
    /// Fails CLOSED if reading or updating the catalog fails so `pin`/`branch` are never unblocked
    /// on an unreadable catalog.
    #[cfg(test)]
    pub(in crate::session) fn clear_or_preserve_unresolved_delete(&mut self, id: &str) {
        self.clear_or_preserve_unresolved_delete_with_deadline(id, None, None);
    }

    fn clear_or_preserve_unresolved_delete_with_deadline(
        &mut self,
        id: &str,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) {
        let in_memory_unresolved = self.branch.is_unresolved_delete(id);
        let result = (|| -> Result<bool> {
            let _lock = self.branch.transaction_with_deadline(deadline)?;
            let mut family = self.branch.read()?;
            if let Some(point) = family.points.iter_mut().find(|p| p.info.id == id) {
                if point.is_unresolved_delete()
                    || (in_memory_unresolved
                        && point.owns_pending_op(PendingOpKind::Deleting, &self.config.id, op_id))
                {
                    if point.owns_pending_op(PendingOpKind::Deleting, &self.config.id, op_id)
                        && let Some(op) = point.pending_op.as_mut()
                        && !op.unresolved
                    {
                        op.unresolved = true;
                        self.branch.persist(&family)?;
                    }
                    return Ok(true);
                }
                if point.owns_pending_op(PendingOpKind::Deleting, &self.config.id, op_id) {
                    point.pending_op = None;
                    self.branch.persist(&family)?;
                }
            }
            Ok(false)
        })();
        match result {
            Ok(true) => {
                self.branch.mark_unresolved_delete(id);
            }
            Ok(false) => {
                self.branch
                    .clear_active_point_op_if_matches(id, PendingOpKind::Deleting, op_id);
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::TimedOut) =>
            {
                if in_memory_unresolved {
                    self.branch.mark_unresolved_delete(id);
                } else {
                    self.branch.clear_active_point_op_if_not_unresolved(id);
                    self.branch
                        .deferred_delete_clears
                        .insert((id.to_owned(), op_id.map(str::to_owned)));
                }
                self.branch.report(format!(
                    "Timed out reconciling pending checkpoint delete state for {id}: {error:#}"
                ));
            }
            Err(error) => {
                self.branch.mark_unresolved_delete(id);
                self.branch.report(format!(
                    "Could not verify or clear pending checkpoint delete state for {id}; preserving unresolved delete lock: {error:#}"
                ));
            }
        }
    }

    fn abort_download(&mut self, id: &str, op_id: Option<&str>) {
        self.abort_download_with_deadline(id, op_id, None);
    }

    fn abort_download_with_deadline(
        &mut self,
        id: &str,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) {
        if let Err(error) = self.abort_dispatched_download_locked(id, op_id, deadline) {
            self.branch.defer_download_clear(id, op_id);
            self.branch.defer_download_cleanup(id, op_id);
            self.branch.report(format!(
                "Deferred checkpoint download rollback/cleanup for {id}: {error:#}"
            ));
        }
    }

    fn prepare_delete(&mut self, id: &str, deadline: Option<Instant>) -> Result<DeletePlan, Fault> {
        self.idle()?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint delete timed out before acquiring catalog lock",
            ));
        }
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.clone());
        let (is_colab, remote_runtime, manifest, was_unresolved, will_transmit_now, op_id) = {
            let _lock = self
                .branch
                .transaction_with_deadline(deadline)
                .map_err(|err| {
                    lock_fault(
                        err,
                        "checkpoint delete timed out while waiting for catalog lock",
                    )
                })?;
            let mut family = self.branch.read()?;
            let point = family.point(id)?;
            if point.info.branch != self.branch.id {
                return Err(Fault::conflict(
                    "Open the notebook that owns this checkpoint.",
                ));
            }
            let active_op = point.active_pending_op(
                &self.config.root,
                Some(&self.config.id),
                &self.branch.active_point_ops,
            );
            let was_unresolved =
                point.is_unresolved_delete() || self.branch.is_unresolved_delete(id);
            let retrying_unresolved_delete = (active_op == Some(PendingOpKind::Deleting)
                || self.branch.is_unresolved_delete(id))
                && was_unresolved
                && !self.has_live_delete_rpc_for(id);
            if active_op.is_some() && !retrying_unresolved_delete {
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
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(checkpoint_timeout_fault(
                    "checkpoint delete timed out before mutating catalog",
                ));
            }
            let already_remote_deleted =
                point.is_remote_deleted() || self.branch.has_deferred_confirmed_delete(id);
            if !point.backend.is_colab() || already_remote_deleted {
                let data_dir = self.branch.data().join(id);
                let mut local_err = None;
                let existed = match remove_dir_if_exists(&data_dir) {
                    Ok(existed) => existed,
                    Err(error) => {
                        local_err = Some(error);
                        false
                    }
                };
                if local_err.is_none()
                    && let Err(error) = storage::remove(&self.branch.frozen(id))
                {
                    local_err = Some(error);
                }
                if let Some(error) = local_err {
                    if let Some(p) = family.points.iter_mut().find(|p| p.info.id == id) {
                        let changed = p.mark_remote_deleted(&self.config.id, None);
                        let cleared_dl = !data_dir.exists() && p.info.downloaded;
                        if cleared_dl {
                            p.info.downloaded = false;
                        }
                        if changed || cleared_dl {
                            let _ = self.branch.persist(&family);
                        }
                    }
                    return Err(error.into());
                }
                family.points.retain(|p| p.info.id != id);
                self.branch.notice = if already_remote_deleted {
                    Some(format!(
                        "Completed local cleanup for already-deleted remote checkpoint {id}."
                    ))
                } else if existed {
                    None
                } else {
                    Some(format!(
                        "Checkpoint {id} data directory was already missing; removed local catalog entry."
                    ))
                };
                self.branch.write(&family)?;
                self.branch.clear_active_point_op(id);
                self.branch.clear_deferred_confirmed_delete(id);
                return Ok(DeletePlan::CompletedLocally);
            }
            let remote_runtime = point
                .backend
                .runtime_name()
                .map(str::to_owned)
                .unwrap_or_default();
            let manifest = point.manifest.clone();
            let will_transmit_now = self.backend.runtime_name() == Some(remote_runtime.as_str())
                && self.worker.is_some();
            // Persist `unresolved: true` BEFORE transmitting any remote delete command so that if
            // the session dies or the catalog remains unreadable through shutdown, reopening STILL
            // blocks `pin` and `branch`! Track a fresh `op_id` for a previously resolved attempt
            // so pre-transmission rollback can clear ONLY this attempt without touching earlier
            // unresolved markers.
            let persist_unresolved = was_unresolved || will_transmit_now;
            let op_id = new_id();
            let point_mut = family
                .points
                .iter_mut()
                .find(|p| p.info.id == id)
                .expect("known checkpoint");
            point_mut.pending_op = Some(PendingPointOp {
                kind: PendingOpKind::Deleting,
                session: self.config.id.clone(),
                unresolved: persist_unresolved,
                remote_deleted: false,
                op_id: Some(op_id.clone()),
            });
            if let Err(err) = self.branch.persist_checked(&family) {
                let replaced = err.replaced;
                let fault = Fault::from(err.source);
                drop(_lock);
                if replaced {
                    self.abort_pre_transmit_delete(id, was_unresolved, Some(&op_id), deadline);
                }
                return Err(fault);
            }
            self.branch
                .set_active_point_op(id, PendingOpKind::Deleting, Some(op_id.clone()));
            if persist_unresolved {
                self.branch.mark_unresolved_delete(id);
            }
            (
                true,
                remote_runtime,
                manifest,
                was_unresolved,
                will_transmit_now,
                op_id,
            )
        };
        debug_assert!(is_colab);
        if self.backend.runtime_name() == Some(remote_runtime.as_str()) {
            if !will_transmit_now {
                return Ok(DeletePlan::ReconnectColabWorker {
                    runtime_name: remote_runtime,
                    manifest,
                    py_hint,
                    was_unresolved,
                    op_id,
                });
            }
            return Ok(DeletePlan::RemoteWorker {
                manifest,
                was_unresolved,
                op_id,
            });
        }
        Ok(DeletePlan::ProbeExpiredColab {
            runtime_name: remote_runtime,
            py_hint,
            op_id,
        })
    }

    fn commit_delete(
        &mut self,
        id: &str,
        op_id: Option<&str>,
        notice: Option<String>,
        deadline: Option<Instant>,
        remote_delete_confirmed: bool,
    ) -> Result<(), Fault> {
        let mut local_mutation_started = false;
        let mut lock_timed_out = false;
        let mut write_replaced = false;
        let mut handed_off_to_other_owner = false;
        let lock_deadline = if remote_delete_confirmed {
            Some(deadline.map_or_else(
                || Instant::now() + CONFIRMED_DELETE_LOCK_TIMEOUT,
                |d| d.min(Instant::now() + CONFIRMED_DELETE_LOCK_TIMEOUT),
            ))
        } else {
            deadline
        };
        let result = (|| -> Result<(), Fault> {
            if !remote_delete_confirmed && deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(checkpoint_timeout_fault(
                    "checkpoint delete timed out before acquiring catalog lock",
                ));
            }
            let _lock = match self.branch.transaction_with_deadline(lock_deadline) {
                Ok(lock) => lock,
                Err(err) => {
                    if err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::TimedOut)
                    {
                        lock_timed_out = true;
                    }
                    return Err(lock_fault(
                        err,
                        "checkpoint delete timed out while waiting for catalog lock",
                    ));
                }
            };
            let mut family = self.branch.read()?;
            let Some(idx) = family.points.iter().position(|p| p.info.id == id) else {
                if remote_delete_confirmed {
                    // Repeated confirmed-delete receipts are strictly idempotent once removed.
                    return Ok(());
                }
                return Err(Fault::missing("Checkpoint no longer exists."));
            };
            if family.points[idx].info.branch != self.branch.id {
                return Err(Fault::conflict(
                    "Open the notebook that owns this checkpoint.",
                ));
            }
            if remote_delete_confirmed {
                if let Some(existing) = family.points[idx].pending_op.as_ref() {
                    if existing.kind == PendingOpKind::Deleting
                        && (existing.session != self.config.id
                            || existing.op_id.as_deref() != op_id)
                    {
                        // Another session/op holds a newer delete reservation (e.g. Session B
                        // retried with a fresh `op_id`): NEVER delete its catalog entry or
                        // strip/overwrite its `session` or `op_id`! Record `remote_deleted: true`
                        // on its reservation so the confirmed remote deletion is preserved
                        // idempotently without corrupting B's ownership.
                        if family.points[idx].mark_remote_deleted(&self.config.id, op_id) {
                            self.branch.persist(&family)?;
                        }
                        handed_off_to_other_owner = true;
                        return Ok(());
                    }
                    if existing.kind != PendingOpKind::Deleting {
                        return Err(Fault::conflict(
                            "Checkpoint delete reservation is no longer owned by this operation.",
                        ));
                    }
                }
            } else if op_id.is_some()
                && !family.points[idx].owns_pending_op(
                    PendingOpKind::Deleting,
                    &self.config.id,
                    op_id,
                )
            {
                return Err(Fault::conflict(
                    "Checkpoint delete reservation is no longer owned by this operation.",
                ));
            }
            if family.points[idx].info.pinned
                || family
                    .nodes
                    .iter()
                    .any(|n| n.info.checkpoint.as_deref() == Some(id))
            {
                if remote_delete_confirmed
                    && family.points[idx].mark_remote_deleted(&self.config.id, op_id)
                {
                    let _ = self.branch.persist(&family);
                }
                return Err(Fault::conflict(
                    "This checkpoint is pinned or used by a branch.",
                ));
            }
            // Check deadline IMMEDIATELY before the first destructive filesystem operation when
            // no remote deletion has been confirmed (e.g. runtime-absence probe completion).
            if !remote_delete_confirmed && deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(checkpoint_timeout_fault(
                    "checkpoint delete timed out before modifying local checkpoint data",
                ));
            }
            local_mutation_started = true;
            let downloaded = family.points[idx].info.downloaded;
            let is_colab = family.points[idx].backend.is_colab();
            if (!is_colab || downloaded || self.branch.data().join(id).exists())
                && let Err(error) = remove_dir_if_exists(&self.branch.data().join(id))
            {
                let mut mutated = if remote_delete_confirmed {
                    family.points[idx].mark_remote_deleted(&self.config.id, op_id)
                } else {
                    match family.points[idx].pending_op.as_mut() {
                        Some(existing) if existing.kind == PendingOpKind::Deleting => {
                            let changed = !existing.unresolved;
                            existing.unresolved = true;
                            changed
                        }
                        None => {
                            family.points[idx].pending_op = Some(PendingPointOp {
                                kind: PendingOpKind::Deleting,
                                session: self.config.id.clone(),
                                unresolved: true,
                                remote_deleted: false,
                                op_id: op_id.map(str::to_owned),
                            });
                            true
                        }
                        Some(_) => false,
                    }
                };
                if !self.branch.data().join(id).exists() && family.points[idx].info.downloaded {
                    family.points[idx].info.downloaded = false;
                    mutated = true;
                }
                if mutated {
                    let _ = self.branch.persist(&family);
                }
                return Err(error.into());
            }
            if let Err(error) = storage::remove(&self.branch.frozen(id)) {
                let mut mutated = if remote_delete_confirmed {
                    family.points[idx].mark_remote_deleted(&self.config.id, op_id)
                } else {
                    match family.points[idx].pending_op.as_mut() {
                        Some(existing) if existing.kind == PendingOpKind::Deleting => {
                            let changed = !existing.unresolved;
                            existing.unresolved = true;
                            changed
                        }
                        None => {
                            family.points[idx].pending_op = Some(PendingPointOp {
                                kind: PendingOpKind::Deleting,
                                session: self.config.id.clone(),
                                unresolved: true,
                                remote_deleted: false,
                                op_id: op_id.map(str::to_owned),
                            });
                            true
                        }
                        Some(_) => false,
                    }
                };
                if family.points[idx].info.downloaded {
                    family.points[idx].info.downloaded = false;
                    mutated = true;
                }
                if mutated {
                    let _ = self.branch.persist(&family);
                }
                return Err(error.into());
            }
            family.points.remove(idx);
            self.branch.notice = notice.clone();
            if let Err(err) = self.branch.write_checked(&family) {
                write_replaced = err.replaced;
                if err.replaced {
                    self.branch.catalog_changed(&family);
                }
                return Err(Fault::from(err.source));
            }
            Ok(())
        })();
        if let Err(error) = result {
            if !remote_delete_confirmed && !local_mutation_started {
                self.clear_or_preserve_unresolved_delete_with_deadline(id, op_id, deadline);
                return Err(error);
            }
            if write_replaced {
                self.branch.clear_active_point_op(id);
                self.branch.clear_deferred_confirmed_delete(id);
                let detail = format!(
                    "Checkpoint {id} deletion was committed to the catalog before sync failed ({}).",
                    error.message
                );
                self.branch.report(&detail);
                return Err(Fault {
                    cause: error.cause,
                    code: error.code,
                    message: detail,
                });
            }
            if lock_timed_out && remote_delete_confirmed {
                // `family.lock` was busy past the bounded deadline: retain confirmed remote
                // deletion in memory for deferred local completion so the session is NEVER
                // blocked indefinitely AND remote deletion is NEVER repeated!
                self.branch.defer_confirmed_delete(id, op_id, notice);
                self.branch.mark_unresolved_delete(id);
                let detail = format!(
                    "Remote deletion of checkpoint {id} succeeded, but catalog lock was busy; deferred local cleanup."
                );
                self.branch.report(&detail);
                return Err(checkpoint_timeout_fault(detail));
            }
            // Remote deletion has already been confirmed (or local files were already removed), so
            // NEVER drop the deletion restriction or strip/overwrite another reservation's `op_id`!
            self.branch.mark_unresolved_delete(id);
            let persist_err = (|| -> Result<()> {
                let _lock = self.branch.transaction_with_deadline(lock_deadline)?;
                let mut family = self.branch.read()?;
                if let Some(point) = family.points.iter_mut().find(|p| p.info.id == id) {
                    let changed = if remote_delete_confirmed {
                        point.mark_remote_deleted(&self.config.id, op_id)
                    } else {
                        match point.pending_op.as_mut() {
                            Some(existing) if existing.kind == PendingOpKind::Deleting => {
                                let c = !existing.unresolved;
                                existing.unresolved = true;
                                c
                            }
                            None => {
                                point.pending_op = Some(PendingPointOp {
                                    kind: PendingOpKind::Deleting,
                                    session: self.config.id.clone(),
                                    unresolved: true,
                                    remote_deleted: false,
                                    op_id: op_id.map(str::to_owned),
                                });
                                true
                            }
                            Some(_) => false,
                        }
                    };
                    if changed {
                        self.branch.write(&family)?;
                    }
                }
                Ok(())
            })()
            .err();
            if remote_delete_confirmed
                && persist_err.as_ref().is_some_and(|err| {
                    err.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::TimedOut)
                })
            {
                self.branch.defer_confirmed_delete(id, op_id, notice);
            }
            let detail = match persist_err {
                Some(pe) => format!(
                    "Checkpoint {id} deletion commit failed ({}) and catalog reconciliation failed ({pe:#}); checkpoint remains blocked in unresolved deleting state.",
                    error.message
                ),
                None => format!(
                    "Checkpoint {id} deletion commit failed ({}); checkpoint remains blocked in unresolved deleting state.",
                    error.message
                ),
            };
            self.branch.report(&detail);
            return Err(Fault {
                cause: error.cause,
                code: error.code,
                message: detail,
            });
        }
        if handed_off_to_other_owner {
            self.branch
                .clear_active_point_op_if_matches(id, PendingOpKind::Deleting, op_id);
            self.branch.unresolved_deletes.remove(id);
            self.branch.clear_deferred_confirmed_delete(id);
        } else {
            self.branch.clear_active_point_op(id);
            self.branch.clear_deferred_confirmed_delete(id);
        }
        Ok(())
    }

    /// Check under a bounded `family.lock` whether remote deletion of `checkpoint_id` was ALREADY
    /// confirmed (e.g. by another session's delayed receipt recording `remote_deleted: true` on
    /// our reservation, or because the point is already removed). If so, complete local cleanup
    /// idempotently instead of reporting a remote error like "file missing".
    fn try_complete_if_already_remote_deleted(
        &mut self,
        checkpoint_id: &str,
        op_id: Option<&str>,
        deadline: Option<Instant>,
    ) -> Option<Result<(), Fault>> {
        let bounded = Some(deadline.map_or_else(
            || Instant::now() + CONFIRMED_DELETE_LOCK_TIMEOUT,
            |d| d.min(Instant::now() + CONFIRMED_DELETE_LOCK_TIMEOUT),
        ));
        let state = (|| -> Result<Option<bool>> {
            let _lock = self.branch.transaction_with_deadline(bounded)?;
            let family = self.branch.read()?;
            match family.points.iter().find(|p| p.info.id == checkpoint_id) {
                None => Ok(Some(false)),
                Some(point)
                    if point.is_remote_deleted()
                        && point.owns_pending_op(
                            PendingOpKind::Deleting,
                            &self.config.id,
                            op_id,
                        ) =>
                {
                    Ok(Some(true))
                }
                Some(_) => Ok(None),
            }
        })();
        match state {
            Ok(Some(false)) => {
                self.branch.clear_active_point_op(checkpoint_id);
                self.branch.clear_deferred_confirmed_delete(checkpoint_id);
                Some(Ok(()))
            }
            Ok(Some(true)) => Some(self.commit_delete(checkpoint_id, op_id, None, bounded, true)),
            _ => None,
        }
    }

    pub(in crate::session) fn prune_point(&mut self, id: &str) -> Result<(), Fault> {
        self.prune_point_with_deadline(id, None)
    }

    pub(in crate::session) fn prune_point_with_deadline(
        &mut self,
        id: &str,
        deadline: Option<Instant>,
    ) -> Result<(), Fault> {
        self.idle()?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint prune timed out before acquiring catalog lock",
            ));
        }
        let _lock = self
            .branch
            .transaction_with_deadline(deadline)
            .map_err(|err| {
                lock_fault(
                    err,
                    "checkpoint prune timed out while waiting for catalog lock",
                )
            })?;
        let mut family = self.branch.read()?;
        let point = family.point(id)?;
        if point.info.branch != self.branch.id {
            return Err(Fault::conflict(
                "Open the notebook that owns this checkpoint.",
            ));
        }
        let active_op = point.active_pending_op(
            &self.config.root,
            Some(&self.config.id),
            &self.branch.active_point_ops,
        );
        let pruning_unresolved_delete = (active_op == Some(PendingOpKind::Deleting)
            || self.branch.is_unresolved_delete(id))
            && (self.branch.is_unresolved_delete(id) || point.is_unresolved_delete())
            && !self.has_live_delete_rpc_for(id);
        if active_op.is_some() && !pruning_unresolved_delete {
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
        // Check deadline IMMEDIATELY before the first destructive filesystem operation!
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(checkpoint_timeout_fault(
                "checkpoint prune timed out before modifying checkpoint data",
            ));
        }
        let is_colab = point.backend.is_colab();
        let runtime_name = point.backend.runtime_name().map(str::to_owned);
        remove_dir_if_exists(&self.branch.data().join(id))?;
        storage::remove(&self.branch.frozen(id))?;
        family.points.retain(|p| p.info.id != id);
        self.branch.write(&family)?;
        self.branch.clear_active_point_op(id);
        self.clear_expired_delete_for(id);
        self.branch.notice = Some(if is_colab {
            format!(
                "Permanently deleted local checkpoint {id} data, saved notebook copy, and catalog entry without deleting remote Colab data ({}).",
                runtime_name.as_deref().unwrap_or("detached runtime")
            )
        } else {
            format!(
                "Permanently deleted local checkpoint {id} data, saved notebook copy, and catalog entry."
            )
        });
        Ok(())
    }

    fn apply_colab_delete_probe(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        op_id: Option<&str>,
        probe: crate::colab::RuntimeProbe,
        deadline: Option<Instant>,
    ) -> Result<(), Fault> {
        match probe {
            crate::colab::RuntimeProbe::ConfirmedNotFound => {
                let notice = Some(format!(
                    "Colab runtime {runtime_name} is no longer active; permanently deleted local checkpoint {checkpoint_id} data, saved notebook copy, and catalog entry."
                ));
                self.commit_delete(checkpoint_id, op_id, notice, deadline, false)
            }
            crate::colab::RuntimeProbe::Found(_) => {
                self.clear_or_preserve_unresolved_delete_with_deadline(
                    checkpoint_id,
                    op_id,
                    deadline,
                );
                Err(Fault::conflict(format!(
                    "Attach the original Colab runtime to delete this checkpoint. {PRUNE_PERMANENT_DELETE_HINT}"
                )))
            }
            crate::colab::RuntimeProbe::AmbiguousError(error) => {
                self.clear_or_preserve_unresolved_delete_with_deadline(
                    checkpoint_id,
                    op_id,
                    deadline,
                );
                Err(Fault::conflict(format!(
                    "Attach the original Colab runtime to delete this checkpoint (could not verify runtime '{runtime_name}': {error}). {PRUNE_PERMANENT_DELETE_HINT}"
                )))
            }
        }
    }

    pub(in crate::session) fn start_deferred_branch_op(
        &mut self,
        action: &BranchRequest,
        actor: &str,
        deadline: Instant,
    ) -> Result<Option<DeferredBranchOp>, Fault> {
        self.branch
            .reconcile_unresolved_deletes(&self.config.root, &self.config.id, Some(deadline))
            .map_err(|err| {
                lock_fault(
                    err,
                    "checkpoint operation timed out while reconciling unresolved deletes",
                )
            })?;
        if !matches!(
            action,
            BranchRequest::CreateCheckpoint { .. }
                | BranchRequest::DownloadCheckpoint { .. }
                | BranchRequest::DeleteCheckpoint { .. }
                | BranchRequest::PruneCheckpoint { .. }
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
        self.require_not_reopen_required()?;
        match action {
            BranchRequest::CreateCheckpoint { names } => {
                if Instant::now() >= deadline {
                    return Err(checkpoint_timeout_fault(
                        "checkpoint capture timed out before dispatching to runtime",
                    ));
                }
                Ok(Some(self.start_async_capture(
                    names,
                    None,
                    Some(deadline),
                )?))
            }
            BranchRequest::DownloadCheckpoint { checkpoint } => {
                if Instant::now() >= deadline {
                    return Err(checkpoint_timeout_fault(
                        "checkpoint download timed out before starting",
                    ));
                }
                self.ensure_expired_checkpoint_capacity()?;
                let (digest, needs_reconnect, op_id) =
                    self.reserve_download(checkpoint, Some(deadline))?;
                if Instant::now() >= deadline {
                    self.clear_pending_op(
                        checkpoint,
                        PendingOpKind::Downloading,
                        Some(&op_id),
                        Some(deadline),
                    );
                    return Err(checkpoint_timeout_fault(
                        "checkpoint download timed out before dispatching to runtime",
                    ));
                }
                if needs_reconnect {
                    if let Err(error) = self.ensure_python_verified_with_deadline(Some(deadline)) {
                        self.clear_pending_op(
                            checkpoint,
                            PendingOpKind::Downloading,
                            Some(&op_id),
                            Some(deadline),
                        );
                        return Err(
                            if Instant::now() >= deadline
                                || format!("{error:#}").contains("timed out")
                            {
                                checkpoint_timeout_fault(format!("{error:#}"))
                            } else {
                                error.into()
                            },
                        );
                    }
                    let restore_inputs = match self.branch.restore_inputs_spec() {
                        Ok(spec) => spec,
                        Err(error) => {
                            self.clear_pending_op(
                                checkpoint,
                                PendingOpKind::Downloading,
                                Some(&op_id),
                                Some(deadline),
                            );
                            return Err(error.into());
                        }
                    };
                    return Ok(Some(DeferredBranchOp::ReconnectWorker(Box::new(
                        ReconnectWorkerOp {
                            action: PendingReconnectCheckpoint::Download {
                                checkpoint_id: checkpoint.clone(),
                                manifest: digest,
                                op_id: Some(op_id),
                            },
                            backend: self.backend.clone(),
                            python: self.config.python.clone(),
                            cwd: self.config.cwd.clone(),
                            child: self.branch.child(),
                            restart: self.pending_colab_restart,
                            expected_generation: self.worker_generation,
                            restore_inputs,
                        },
                    ))));
                }
                let req_id = new_id();
                let staging_root = self
                    .branch
                    .download_staging_root(checkpoint, &op_id)
                    .unwrap_or_else(|| self.branch.data());
                if let Err(error) = self
                    .worker
                    .as_ref()
                    .ok_or_else(|| Fault::conflict("The runtime is unavailable."))
                    .and_then(|worker| {
                        worker
                            .start_checkpoint(
                                &req_id,
                                &staging_root,
                                checkpoint,
                                CheckpointCommand::Download {
                                    manifest_sha256: &digest,
                                },
                            )
                            .map_err(Fault::from)
                    })
                {
                    self.abort_download_with_deadline(checkpoint, Some(&op_id), Some(deadline));
                    return Err(error);
                }
                Ok(Some(DeferredBranchOp::WorkerRpc {
                    request_id: req_id,
                    kind: WorkerRpcKind::CheckpointDownload {
                        checkpoint_id: checkpoint.clone(),
                        op_id: Some(op_id),
                    },
                    timeout: CHECKPOINT_TIMEOUT,
                }))
            }
            BranchRequest::DeleteCheckpoint { checkpoint } => {
                self.ensure_expired_checkpoint_capacity()?;
                match self.prepare_delete(checkpoint, Some(deadline))? {
                    DeletePlan::CompletedLocally => Ok(Some(DeferredBranchOp::Immediate(
                        Box::new(Reply::Branch(Box::new(self.branch_state(false)?))),
                    ))),
                    DeletePlan::RemoteWorker {
                        manifest,
                        was_unresolved,
                        op_id,
                    } => {
                        if Instant::now() >= deadline {
                            self.abort_pre_transmit_delete(
                                checkpoint,
                                was_unresolved,
                                Some(&op_id),
                                Some(deadline),
                            );
                            return Err(checkpoint_timeout_fault(
                                "checkpoint delete timed out before dispatching to runtime",
                            ));
                        }
                        let Some(worker) = self.worker.as_ref() else {
                            self.abort_pre_transmit_delete(
                                checkpoint,
                                was_unresolved,
                                Some(&op_id),
                                Some(deadline),
                            );
                            return Err(Fault::conflict("The runtime is unavailable."));
                        };
                        let req_id = new_id();
                        if let Err(error) = worker
                            .start_checkpoint(
                                &req_id,
                                &self.branch.data(),
                                checkpoint,
                                CheckpointCommand::Delete {
                                    manifest_sha256: &manifest,
                                },
                            )
                            .map_err(Fault::from)
                        {
                            self.clear_or_preserve_unresolved_delete_with_deadline(
                                checkpoint,
                                Some(&op_id),
                                Some(deadline),
                            );
                            return Err(error);
                        }
                        Ok(Some(DeferredBranchOp::WorkerRpc {
                            request_id: req_id,
                            kind: WorkerRpcKind::CheckpointDelete {
                                checkpoint_id: checkpoint.clone(),
                                op_id: Some(op_id),
                            },
                            timeout: CHECKPOINT_TIMEOUT,
                        }))
                    }
                    DeletePlan::ReconnectColabWorker {
                        runtime_name,
                        manifest,
                        py_hint,
                        was_unresolved,
                        op_id,
                    } => {
                        if Instant::now() >= deadline {
                            self.clear_or_preserve_unresolved_delete_with_deadline(
                                checkpoint,
                                Some(&op_id),
                                Some(deadline),
                            );
                            return Err(checkpoint_timeout_fault(
                                "checkpoint delete timed out before reconnecting to runtime",
                            ));
                        }
                        if let Err(error) =
                            self.ensure_python_verified_with_deadline(Some(deadline))
                        {
                            self.clear_or_preserve_unresolved_delete_with_deadline(
                                checkpoint,
                                Some(&op_id),
                                Some(deadline),
                            );
                            return Err(
                                if Instant::now() >= deadline
                                    || format!("{error:#}").contains("timed out")
                                {
                                    checkpoint_timeout_fault(format!("{error:#}"))
                                } else {
                                    error.into()
                                },
                            );
                        }
                        let restore_inputs = match self.branch.restore_inputs_spec() {
                            Ok(spec) => spec,
                            Err(error) => {
                                self.clear_or_preserve_unresolved_delete_with_deadline(
                                    checkpoint,
                                    Some(&op_id),
                                    Some(deadline),
                                );
                                return Err(error.into());
                            }
                        };
                        Ok(Some(DeferredBranchOp::ReconnectWorker(Box::new(
                            ReconnectWorkerOp {
                                action: PendingReconnectCheckpoint::Delete {
                                    checkpoint_id: checkpoint.clone(),
                                    runtime_name,
                                    manifest,
                                    py_hint,
                                    was_unresolved,
                                    op_id: Some(op_id),
                                },
                                backend: self.backend.clone(),
                                python: self.config.python.clone(),
                                cwd: self.config.cwd.clone(),
                                child: self.branch.child(),
                                restart: self.pending_colab_restart,
                                expected_generation: self.worker_generation,
                                restore_inputs,
                            },
                        ))))
                    }
                    DeletePlan::ProbeExpiredColab {
                        runtime_name,
                        py_hint,
                        op_id,
                    } => {
                        if Instant::now() >= deadline {
                            self.clear_or_preserve_unresolved_delete_with_deadline(
                                checkpoint,
                                Some(&op_id),
                                Some(deadline),
                            );
                            return Err(checkpoint_timeout_fault(
                                "checkpoint delete timed out before probing Colab runtime",
                            ));
                        }
                        Ok(Some(DeferredBranchOp::SpawnColabDeleteProbe {
                            checkpoint_id: checkpoint.clone(),
                            runtime_name,
                            py_hint,
                            op_id: Some(op_id),
                        }))
                    }
                }
            }
            BranchRequest::PruneCheckpoint { checkpoint } => {
                self.prune_point_with_deadline(checkpoint, Some(deadline))?;
                Ok(Some(DeferredBranchOp::Immediate(Box::new(Reply::Branch(
                    Box::new(self.branch_state(false)?),
                )))))
            }
            _ => Ok(None),
        }
    }

    fn retire_reconnect_outcome_worker(&mut self, outcome: ReconnectWorkerOutcome) {
        match outcome {
            ReconnectWorkerOutcome::Ready { worker, .. } => {
                self.retire_uninstalled_worker(*worker);
            }
            ReconnectWorkerOutcome::RestoreFailed {
                worker: Some(worker),
                ..
            } => {
                self.retire_uninstalled_worker(*worker);
            }
            ReconnectWorkerOutcome::RestoreFailed { worker: None, .. }
            | ReconnectWorkerOutcome::LaunchFailed(_) => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::session) fn finish_checkpoint_worker_reconnect(
        &mut self,
        action: PendingReconnectCheckpoint,
        expected_generation: u64,
        expected_backend: KernelBackend,
        deadline: Instant,
        outcome: ReconnectWorkerOutcome,
        colab_probe: Option<crate::colab::RuntimeProbe>,
        respond: SyncSender<Reply>,
    ) {
        // No download was ever dispatched to a worker on these reconnect abort paths: clear ONLY
        // this session's exact reservation (NEVER deleting checkpoint data another session may own!).
        let abort_action = |session: &mut Self, action: &PendingReconnectCheckpoint| match action {
            PendingReconnectCheckpoint::Download {
                checkpoint_id,
                op_id,
                ..
            } => {
                session.clear_pending_op(
                    checkpoint_id,
                    PendingOpKind::Downloading,
                    op_id.as_deref(),
                    Some(deadline),
                );
            }
            PendingReconnectCheckpoint::Delete {
                checkpoint_id,
                op_id,
                ..
            } => {
                session.clear_or_preserve_unresolved_delete_with_deadline(
                    checkpoint_id,
                    op_id.as_deref(),
                    Some(deadline),
                );
            }
        };
        if self.stop {
            match &action {
                PendingReconnectCheckpoint::Download {
                    checkpoint_id,
                    op_id,
                    ..
                } => {
                    // Canceled reconnect NEVER dispatched a download — NEVER delete checkpoint
                    // directory data (another session may already have acquired & completed it!);
                    // clear ONLY this session's reservation during shutdown reconciliation!
                    self.branch.clear_active_point_op_if_matches(
                        checkpoint_id,
                        PendingOpKind::Downloading,
                        op_id.as_deref(),
                    );
                    self.branch
                        .defer_download_clear(checkpoint_id, op_id.as_deref());
                }
                PendingReconnectCheckpoint::Delete {
                    checkpoint_id,
                    was_unresolved,
                    op_id,
                    ..
                } => {
                    if *was_unresolved || self.branch.is_unresolved_delete(checkpoint_id) {
                        self.branch.mark_unresolved_delete(checkpoint_id);
                    } else {
                        self.branch
                            .clear_active_point_op_if_not_unresolved(checkpoint_id);
                        if let Some(oid) = op_id {
                            if !self
                                .branch
                                .deferred_unsent_delete_clears
                                .iter()
                                .any(|(cp, o)| cp == checkpoint_id && o == oid)
                            {
                                self.branch
                                    .deferred_unsent_delete_clears
                                    .push((checkpoint_id.clone(), oid.clone()));
                            }
                        } else {
                            self.branch
                                .deferred_delete_clears
                                .insert((checkpoint_id.clone(), None));
                        }
                    }
                }
            }
            let _ = respond.send(Reply::Error {
                cause: None,
                code: "conflict".into(),
                message: "session is closing".into(),
            });
            self.retire_reconnect_outcome_worker(outcome);
            return;
        }
        // Verify worker generation, absence of a competing worker, and backend identity before installing!
        if self.worker_generation != expected_generation
            || self.worker.is_some()
            || self.backend != expected_backend
        {
            abort_action(self, &action);
            let _ = respond.send(Reply::Error {
                cause: None,
                code: "conflict".into(),
                message: "runtime changed while reconnecting for checkpoint operation; retry the operation".into(),
            });
            self.retire_reconnect_outcome_worker(outcome);
            return;
        }
        match outcome {
            ReconnectWorkerOutcome::Ready {
                worker,
                rx,
                restored,
            } => {
                let worker = *worker;
                if self.branch.child() {
                    let restore_result = if restored {
                        Ok(())
                    } else {
                        self.branch.restore_with_deadline(&worker, Some(deadline))
                    };
                    if let Err(status_err) = self
                        .branch
                        .restore_status_with_deadline(restore_result.is_ok(), Some(deadline))
                    {
                        self.branch.report(status_err);
                    }
                    if let Err(error) = restore_result {
                        abort_action(self, &action);
                        self.branch.report(&error);
                        // Reply IMMEDIATELY within the client connection deadline, handing the
                        // failed worker's shutdown to the tracked background task (joined on exit)!
                        let _ = respond.send(fault_to_reply(Fault::from(error)));
                        self.retire_uninstalled_worker(worker);
                        return;
                    }
                }
                self.branch.last = None;
                self.worker_generation += 1;
                self.pending_colab_restart = false;
                self.install_worker_with_deadline(worker, Some(deadline));
                self.spawn_worker_forwarder(self.worker_generation, rx);
                if Instant::now() >= deadline {
                    abort_action(self, &action);
                    let _ = respond.send(Reply::Error {
                        cause: Some(ErrorCause::Disconnected),
                        code: "unavailable".into(),
                        message: "checkpoint operation timed out before dispatching to reconnected worker".into(),
                    });
                    return;
                }
                let req_id = new_id();
                match action {
                    PendingReconnectCheckpoint::Download {
                        checkpoint_id,
                        manifest,
                        op_id,
                    } => {
                        let staging_root = op_id
                            .as_deref()
                            .and_then(|oid| self.branch.download_staging_root(&checkpoint_id, oid))
                            .unwrap_or_else(|| self.branch.data());
                        if let Err(error) = self
                            .worker
                            .as_ref()
                            .ok_or_else(|| Fault::conflict("The runtime is unavailable."))
                            .and_then(|worker| {
                                worker
                                    .start_checkpoint(
                                        &req_id,
                                        &staging_root,
                                        &checkpoint_id,
                                        CheckpointCommand::Download {
                                            manifest_sha256: &manifest,
                                        },
                                    )
                                    .map_err(Fault::from)
                            })
                        {
                            self.abort_download_with_deadline(
                                &checkpoint_id,
                                op_id.as_deref(),
                                Some(deadline),
                            );
                            let _ = respond.send(fault_to_reply(error));
                            return;
                        }
                        self.pending_worker_rpcs.insert(
                            req_id,
                            PendingWorkerRpc {
                                kind: WorkerRpcKind::CheckpointDownload {
                                    checkpoint_id,
                                    op_id,
                                },
                                recipient: WorkerRpcRecipient::Client(respond),
                                deadline,
                            },
                        );
                    }
                    PendingReconnectCheckpoint::Delete {
                        checkpoint_id,
                        manifest,
                        was_unresolved,
                        op_id,
                        ..
                    } => {
                        if let Err(error) = self.persist_unresolved_delete_before_transmit(
                            &checkpoint_id,
                            was_unresolved,
                            op_id.as_deref(),
                            Some(deadline),
                        ) {
                            self.abort_pre_transmit_delete(
                                &checkpoint_id,
                                was_unresolved,
                                op_id.as_deref(),
                                Some(deadline),
                            );
                            let _ = respond.send(fault_to_reply(error));
                            return;
                        }
                        if Instant::now() >= deadline {
                            self.abort_pre_transmit_delete(
                                &checkpoint_id,
                                was_unresolved,
                                op_id.as_deref(),
                                Some(deadline),
                            );
                            let _ = respond.send(Reply::Error {
                                cause: Some(ErrorCause::Disconnected),
                                code: "unavailable".into(),
                                message: "checkpoint delete timed out before dispatching to reconnected worker".into(),
                            });
                            return;
                        }
                        let Some(worker) = self.worker.as_ref() else {
                            self.abort_pre_transmit_delete(
                                &checkpoint_id,
                                was_unresolved,
                                op_id.as_deref(),
                                Some(deadline),
                            );
                            let _ = respond.send(fault_to_reply(Fault::conflict(
                                "The runtime is unavailable.",
                            )));
                            return;
                        };
                        if let Err(error) = worker
                            .start_checkpoint(
                                &req_id,
                                &self.branch.data(),
                                &checkpoint_id,
                                CheckpointCommand::Delete {
                                    manifest_sha256: &manifest,
                                },
                            )
                            .map_err(Fault::from)
                        {
                            self.clear_or_preserve_unresolved_delete_with_deadline(
                                &checkpoint_id,
                                op_id.as_deref(),
                                Some(deadline),
                            );
                            let _ = respond.send(fault_to_reply(error));
                            return;
                        }
                        self.pending_worker_rpcs.insert(
                            req_id,
                            PendingWorkerRpc {
                                kind: WorkerRpcKind::CheckpointDelete {
                                    checkpoint_id,
                                    op_id,
                                },
                                recipient: WorkerRpcRecipient::Client(respond),
                                deadline,
                            },
                        );
                    }
                }
            }
            ReconnectWorkerOutcome::RestoreFailed { error, worker } => {
                if self.branch.child()
                    && let Err(status_err) = self
                        .branch
                        .restore_status_with_deadline(false, Some(deadline))
                {
                    self.branch.report(status_err);
                }
                abort_action(self, &action);
                self.branch.report(&error);
                // Reply IMMEDIATELY before waiting on worker shutdown (which can take up to 40s),
                // handing the failed worker to the session's tracked background shutdown task!
                let _ = respond.send(fault_to_reply(Fault::from(error)));
                if let Some(worker) = worker {
                    self.retire_uninstalled_worker(*worker);
                }
            }
            ReconnectWorkerOutcome::LaunchFailed(error) => {
                if self.branch.child()
                    && let Err(status_err) = self
                        .branch
                        .restore_status_with_deadline(false, Some(deadline))
                {
                    self.branch.report(status_err);
                }
                match action {
                    PendingReconnectCheckpoint::Download {
                        checkpoint_id,
                        op_id,
                        ..
                    } => {
                        self.clear_pending_op(
                            &checkpoint_id,
                            PendingOpKind::Downloading,
                            op_id.as_deref(),
                            Some(deadline),
                        );
                        let _ = respond.send(fault_to_reply(Fault::from(error)));
                    }
                    PendingReconnectCheckpoint::Delete {
                        checkpoint_id,
                        runtime_name,
                        op_id,
                        ..
                    } => {
                        // Require an explicit `RuntimeProbe::ConfirmedNotFound` confirmation before
                        // deleting local checkpoint data; never treat HTTP 503, auth errors, or
                        // arbitrary Jupyter kernel 404 errors as confirmed runtime expiration.
                        let reply = match colab_probe {
                            Some(crate::colab::RuntimeProbe::ConfirmedNotFound) => {
                                let notice = Some(format!(
                                    "Colab runtime {runtime_name} is no longer active; permanently deleted local checkpoint {checkpoint_id} data, saved notebook copy, and catalog entry."
                                ));
                                self.commit_delete(
                                    &checkpoint_id,
                                    op_id.as_deref(),
                                    notice,
                                    Some(deadline),
                                    false,
                                )
                                .and_then(|()| {
                                    Ok(Reply::Branch(Box::new(self.branch_state(false)?)))
                                })
                                .unwrap_or_else(fault_to_reply)
                            }
                            _ => {
                                self.clear_or_preserve_unresolved_delete_with_deadline(
                                    &checkpoint_id,
                                    op_id.as_deref(),
                                    Some(deadline),
                                );
                                fault_to_reply(Fault::conflict(format!(
                                    "Could not reconnect to Colab runtime '{runtime_name}' to delete checkpoint {checkpoint_id}: {error:#}. {PRUNE_PERMANENT_DELETE_HINT}"
                                )))
                            }
                        };
                        let _ = respond.send(reply);
                    }
                }
            }
        }
    }

    pub(in crate::session) fn finish_async_download(
        &mut self,
        checkpoint_id: &str,
        op_id: Option<&str>,
        result: Value,
        error: Option<String>,
        deadline: Option<Instant>,
    ) -> Reply {
        if let Some(message) = error {
            self.abort_download_with_deadline(checkpoint_id, op_id, deadline);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message,
            };
        }
        if result["checkpoint_id"] != checkpoint_id {
            self.abort_download_with_deadline(checkpoint_id, op_id, deadline);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message: "checkpoint reply ID mismatch".into(),
            };
        }
        self.commit_download(checkpoint_id, op_id, deadline)
            .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
            .unwrap_or_else(fault_to_reply)
    }

    pub(in crate::session) fn fail_async_download(
        &mut self,
        checkpoint_id: &str,
        op_id: Option<&str>,
        message: String,
        deadline: Option<Instant>,
    ) -> Reply {
        self.abort_download_with_deadline(checkpoint_id, op_id, deadline);
        Reply::Error {
            code: "unavailable".into(),
            cause: Some(ErrorCause::Disconnected),
            message,
        }
    }

    pub(in crate::session) fn finish_async_delete(
        &mut self,
        checkpoint_id: &str,
        op_id: Option<&str>,
        result: Value,
        error: Option<String>,
        deadline: Option<Instant>,
    ) -> Reply {
        if let Some(message) = error {
            if let Some(completed) =
                self.try_complete_if_already_remote_deleted(checkpoint_id, op_id, deadline)
            {
                return completed
                    .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
                    .unwrap_or_else(fault_to_reply);
            }
            self.clear_or_preserve_unresolved_delete_with_deadline(checkpoint_id, op_id, deadline);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message: format!(
                    "{message} If the remote Colab runtime expired or the checkpoint is inaccessible, run `turbobook checkpoint delete {checkpoint_id} --prune` to permanently delete local checkpoint data, saved notebook copies, and the catalog entry without contacting Colab."
                ),
            };
        }
        if result["checkpoint_id"] != checkpoint_id {
            self.clear_or_preserve_unresolved_delete_with_deadline(checkpoint_id, op_id, deadline);
            return Reply::Error {
                code: "session_error".into(),
                cause: None,
                message: "checkpoint reply ID mismatch".into(),
            };
        }
        self.commit_delete(checkpoint_id, op_id, None, deadline, true)
            .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
            .unwrap_or_else(fault_to_reply)
    }

    pub(in crate::session) fn fail_async_delete_unresolved(
        &mut self,
        checkpoint_id: &str,
        op_id: Option<&str>,
        message: String,
        deadline: Option<Instant>,
    ) -> Reply {
        // Persist the unresolved `Deleting` state in `family.json` independently of this
        // session's live socket so reopening the notebook continues blocking `pin` and `branch`
        // until remote state is confirmed by reconciliation/worker or explicitly pruned.
        // Always bound lock acquisition by `deadline` (since pre-transmit persistence already
        // wrote the persistent marker to `family.json` and `unresolved_deletes` keeps retrying
        // reconciliation later if the catalog lock is currently held).
        self.branch.mark_unresolved_delete(checkpoint_id);
        let persist_err = (|| -> Result<()> {
            let _lock = self.branch.transaction_with_deadline(deadline)?;
            let mut family = self.branch.read()?;
            if let Some(point) = family
                .points
                .iter_mut()
                .find(|p| p.info.id == checkpoint_id)
                && !point.is_unresolved_delete()
                && (point.pending_op.is_none()
                    || point.owns_pending_op(PendingOpKind::Deleting, &self.config.id, op_id))
            {
                let existing_remote_deleted = point.is_remote_deleted();
                point.pending_op = Some(PendingPointOp {
                    kind: PendingOpKind::Deleting,
                    session: self.config.id.clone(),
                    unresolved: true,
                    remote_deleted: existing_remote_deleted,
                    op_id: op_id.map(str::to_owned),
                });
                self.branch.write(&family)?;
            }
            Ok(())
        })()
        .err();
        let reported = match persist_err {
            Some(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::TimedOut) =>
            {
                format!(
                    "{message} (catalog lock busy past deadline; retaining persistent unresolved deletion marker and deferring remaining cleanup)"
                )
            }
            Some(err) => {
                format!("{message} (warning: failed to persist unresolved deletion state: {err:#})")
            }
            None => message.clone(),
        };
        self.branch.report(&reported);
        Reply::Error {
            code: "unavailable".into(),
            cause: Some(ErrorCause::Disconnected),
            message: reported,
        }
    }

    pub(in crate::session) fn finish_expired_delete(
        &mut self,
        checkpoint_id: &str,
        op_id: Option<&str>,
        result: Value,
        error: Option<String>,
        deadline: Option<Instant>,
    ) {
        if let Some(message) = error {
            if let Some(completed) = self.try_complete_if_already_remote_deleted(
                checkpoint_id,
                op_id,
                Some(Instant::now()),
            ) {
                if let Err(err) = completed {
                    self.branch.report(err.message);
                }
                return;
            }
            self.clear_or_preserve_unresolved_delete_with_deadline(checkpoint_id, op_id, deadline);
            self.branch.report(format!(
                "Delayed remote deletion of checkpoint {checkpoint_id} failed: {message}"
            ));
            return;
        }
        if result["checkpoint_id"] != checkpoint_id {
            self.branch.report(format!(
                "Delayed checkpoint deletion reply ID mismatch for {checkpoint_id}; checkpoint remains in deleting state."
            ));
            return;
        }
        let notice = Some(format!(
            "Completed delayed remote deletion of checkpoint {checkpoint_id}."
        ));
        if let Err(err) =
            self.commit_delete(checkpoint_id, op_id, notice, Some(Instant::now()), true)
        {
            self.branch.report(err.message);
        }
    }

    #[cfg(test)]
    pub(in crate::session) fn finish_colab_delete_probe(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        probe: crate::colab::RuntimeProbe,
    ) -> Reply {
        self.finish_colab_delete_probe_with_deadline(checkpoint_id, runtime_name, None, probe, None)
    }

    pub(in crate::session) fn finish_colab_delete_probe_with_deadline(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        op_id: Option<&str>,
        probe: crate::colab::RuntimeProbe,
        deadline: Option<Instant>,
    ) -> Reply {
        self.apply_colab_delete_probe(checkpoint_id, runtime_name, op_id, probe, deadline)
            .and_then(|()| Ok(Reply::Branch(Box::new(self.branch_state(false)?))))
            .unwrap_or_else(fault_to_reply)
    }

    pub(super) fn manage_point(&mut self, id: &str, download: bool) -> Result<(), Fault> {
        if download {
            let (digest, needs_reconnect, op_id) = self.reserve_download(id, None)?;
            if needs_reconnect && let Err(error) = self.ensure_worker() {
                self.abort_download(id, Some(&op_id));
                return Err(error.into());
            }
            let staging_root = self
                .branch
                .download_staging_root(id, &op_id)
                .unwrap_or_else(|| self.branch.data());
            let transfer = self
                .worker
                .as_ref()
                .ok_or_else(|| Fault::conflict("The runtime is unavailable."))
                .and_then(|worker| {
                    worker
                        .checkpoint(
                            &staging_root,
                            id,
                            CheckpointCommand::Download {
                                manifest_sha256: &digest,
                            },
                        )
                        .map_err(Fault::from)
                });
            if let Err(error) = transfer {
                self.abort_download(id, Some(&op_id));
                return Err(error);
            }
            return self.commit_download(id, Some(&op_id), None);
        }
        match self.prepare_delete(id, None)? {
            DeletePlan::CompletedLocally => Ok(()),
            DeletePlan::ReconnectColabWorker {
                runtime_name,
                manifest,
                py_hint,
                was_unresolved,
                op_id,
            } => {
                if let Err(error) = self.ensure_worker() {
                    let probe = crate::colab::probe_runtime(py_hint.as_deref(), &runtime_name);
                    if probe == crate::colab::RuntimeProbe::ConfirmedNotFound {
                        let notice = Some(format!(
                            "Colab runtime {runtime_name} is no longer active; permanently deleted local checkpoint {id} data, saved notebook copy, and catalog entry."
                        ));
                        return self.commit_delete(id, Some(&op_id), notice, None, false);
                    }
                    self.clear_or_preserve_unresolved_delete_with_deadline(id, Some(&op_id), None);
                    return Err(Fault::conflict(format!(
                        "Could not reconnect to Colab runtime '{runtime_name}' to delete checkpoint {id}: {error:#}. {PRUNE_PERMANENT_DELETE_HINT}"
                    )));
                }
                if let Err(error) = self.persist_unresolved_delete_before_transmit(
                    id,
                    was_unresolved,
                    Some(&op_id),
                    None,
                ) {
                    self.abort_pre_transmit_delete(id, was_unresolved, Some(&op_id), None);
                    return Err(error);
                }
                let Some(worker) = self.worker.as_ref() else {
                    self.abort_pre_transmit_delete(id, was_unresolved, Some(&op_id), None);
                    return Err(Fault::conflict("The runtime is unavailable."));
                };
                let delete = worker
                    .checkpoint(
                        &self.branch.data(),
                        id,
                        CheckpointCommand::Delete {
                            manifest_sha256: &manifest,
                        },
                    )
                    .map_err(Fault::from);
                if let Err(error) = delete {
                    if let Some(completed) =
                        self.try_complete_if_already_remote_deleted(id, Some(&op_id), None)
                    {
                        return completed;
                    }
                    self.clear_or_preserve_unresolved_delete_with_deadline(id, Some(&op_id), None);
                    return Err(Fault::from(anyhow::anyhow!(
                        "{} If the remote Colab runtime expired or the checkpoint is inaccessible, run `turbobook checkpoint delete {id} --prune` to permanently delete local checkpoint data, saved notebook copies, and the catalog entry without contacting Colab.",
                        error.message
                    )));
                }
                self.commit_delete(id, Some(&op_id), None, None, true)
            }
            DeletePlan::RemoteWorker {
                manifest,
                was_unresolved,
                op_id,
            } => {
                let Some(worker) = self.worker.as_ref() else {
                    self.abort_pre_transmit_delete(id, was_unresolved, Some(&op_id), None);
                    return Err(Fault::conflict("The runtime is unavailable."));
                };
                let delete = worker
                    .checkpoint(
                        &self.branch.data(),
                        id,
                        CheckpointCommand::Delete {
                            manifest_sha256: &manifest,
                        },
                    )
                    .map_err(Fault::from);
                if let Err(error) = delete {
                    if let Some(completed) =
                        self.try_complete_if_already_remote_deleted(id, Some(&op_id), None)
                    {
                        return completed;
                    }
                    self.clear_or_preserve_unresolved_delete_with_deadline(id, Some(&op_id), None);
                    return Err(Fault::from(anyhow::anyhow!(
                        "{} If the remote Colab runtime expired or the checkpoint is inaccessible, run `turbobook checkpoint delete {id} --prune` to permanently delete local checkpoint data, saved notebook copies, and the catalog entry without contacting Colab.",
                        error.message
                    )));
                }
                self.commit_delete(id, Some(&op_id), None, None, true)
            }
            DeletePlan::ProbeExpiredColab {
                runtime_name,
                py_hint,
                op_id,
            } => {
                let probe = crate::colab::probe_runtime(py_hint.as_deref(), &runtime_name);
                self.apply_colab_delete_probe(id, &runtime_name, Some(&op_id), probe, None)
            }
        }
    }
}
