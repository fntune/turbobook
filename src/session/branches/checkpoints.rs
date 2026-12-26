//! Capture selected data and commit its private context only after verification.
use super::*;

#[derive(Deserialize)]
struct CaptureReceipt {
    manifest_sha256: String,
    size_bytes: u64,
}

impl Session {
    pub(super) fn capture_inputs(&mut self, names: &[String]) -> Result<(), Fault> {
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
        let run = run.id.clone();
        let cell = self.notebook.cells[index].id.clone();
        self.init_family()?;
        let _budget = storage::lock(&self.branch.project().join("budget.lock"))?;
        let remaining = self
            .branch
            .budget()?
            .saturating_sub(self.branch.usage(None)?);
        if remaining == 0 {
            return Err(Fault::conflict(
                "Checkpoint storage is full. Delete an unused checkpoint or increase the limit.",
            ));
        }
        let worker = self
            .worker
            .as_ref()
            .ok_or_else(|| Fault::conflict("The runtime is unavailable."))?;
        let id = new_id();
        let receipt = worker.checkpoint(
            &self.branch.data(),
            &id,
            CheckpointCommand::Capture {
                names,
                budget_bytes: remaining,
            },
        )?;
        let CaptureReceipt {
            manifest_sha256: manifest,
            size_bytes,
        } = serde_json::from_value(receipt).context("Invalid checkpoint receipt.")?;
        let publish = || -> Result<()> {
            ensure!(
                size_bytes <= remaining
                    && manifest.len() == 64
                    && manifest.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid checkpoint size or checksum."
            );
            let mut frozen = Notebook {
                cells: self.notebook.cells[..=index].to_vec(),
                ..Notebook::default()
            };
            let context_hash = storage::write_notebook(&self.branch.frozen(&id), &mut frozen)?;
            let mut backend = self.backend.clone();
            if let KernelBackend::Colab { kernel_id, .. } = &mut backend {
                *kernel_id = None;
            }
            let point = Point {
                info: CheckpointInfo {
                    id: id.clone(),
                    branch: self.branch.id.clone(),
                    cell,
                    run,
                    created_ms: chrono::Utc::now().timestamp_millis(),
                    names: names.to_vec(),
                    size_bytes,
                    pinned: false,
                    available: true,
                    location: label(&backend),
                    downloaded: false,
                    colab: backend.is_colab(),
                },
                manifest: manifest.to_owned(),
                context_hash,
                parent_hash: digest_inputs(&self.source_views(), &self.notebook_version())?,
                backend,
                python: self.config.python.clone(),
            };
            let _lock = self.branch.transaction()?;
            let mut family = self.branch.read()?;
            let node = family.node_mut(&self.branch.id)?;
            node.info.last_run = Some(point.info.run.clone());
            node.info.compute = point.info.location.clone();
            family.points.push(point);
            self.branch.write(&family)
        };
        if let Err(error) = publish() {
            let _ = storage::remove(&self.branch.frozen(&id));
            self.worker.as_ref().expect("checkpoint worker").checkpoint(
                &self.branch.data(),
                &id,
                CheckpointCommand::Delete { manifest_sha256: &manifest },
            )
                .with_context(|| format!("Checkpoint publication failed ({error:#}). Could not remove unpublished data."))?;
            return Err(error.into());
        }
        self.branch.notice = None;
        Ok(())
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

    pub(super) fn manage_point(&mut self, id: &str, download: bool) -> Result<(), Fault> {
        self.idle()?;
        if self.backend.is_colab() && self.worker.is_none() {
            self.ensure_worker()?;
        }
        let _budget = storage::lock(&self.branch.project().join("budget.lock"))?;
        let _lock = self.branch.transaction()?;
        let mut family = self.branch.read()?;
        let point = family.point(id)?;
        if point.info.branch != self.branch.id {
            return Err(Fault::conflict(
                "Open the notebook that owns this checkpoint.",
            ));
        }
        if download {
            if !point.backend.is_colab()
                || point.info.downloaded
                || self.backend.runtime_name() != point.backend.runtime_name()
            {
                return Err(Fault::conflict(
                    "Select a checkpoint on the attached Colab runtime that has no downloaded copy.",
                ));
            }
            if self
                .branch
                .usage(Some(&family))?
                .saturating_add(point.info.size_bytes)
                > self.branch.budget()?
            {
                return Err(Fault::conflict(
                    "Insufficient space for the downloaded copy.",
                ));
            }
            let digest = &point.manifest;
            self.worker.as_ref().expect("worker").checkpoint(
                &self.branch.data(),
                id,
                CheckpointCommand::Download {
                    manifest_sha256: digest,
                },
            )?;
            family
                .points
                .iter_mut()
                .find(|p| p.info.id == id)
                .expect("known checkpoint")
                .info
                .downloaded = true;
        } else {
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
            if point.backend.is_colab() {
                if self.backend.runtime_name() != point.backend.runtime_name() {
                    return Err(Fault::conflict(
                        "Attach the original Colab runtime to delete this checkpoint.",
                    ));
                }
                self.worker.as_ref().expect("worker").checkpoint(
                    &self.branch.data(),
                    id,
                    CheckpointCommand::Delete {
                        manifest_sha256: &point.manifest,
                    },
                )?;
            }
            if !point.backend.is_colab() || point.info.downloaded {
                fs::remove_dir_all(self.branch.data().join(id))
                    .context("Remove checkpoint data")?;
            }
            storage::remove(&self.branch.frozen(id))?;
            family.points.retain(|p| p.info.id != id);
        }
        self.branch.write(&family)?;
        Ok(())
    }
}
