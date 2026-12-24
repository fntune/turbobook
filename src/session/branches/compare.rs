//! Review ordered branch source against the current parent revision.
use super::*;

// Reserve space for both columns and branch metadata in one 64 MiB reply.
// Keep complete outputs nearest the new work. Never truncate cell source.
const COLUMN_LIMIT: usize = 28 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

fn review_column(mut cells: Vec<Cell>, notebook: &Notebook, outputs: bool) -> Result<Vec<Cell>> {
    if outputs {
        let mut left = OUTPUT_LIMIT;
        for (view, stored) in cells.iter_mut().zip(&notebook.cells).rev() {
            if stored.outputs.is_empty() {
                continue;
            }
            if left > 0
                && let Ok(bytes) = client::encoded_size(&stored.outputs, left)
            {
                left -= bytes;
                view.outputs = stored.outputs.clone();
            } else {
                view.outputs.push(Output {
                    kind: "stdout".into(),
                    text: Some("Open the notebook to see this output. The comparison reached its preview limit.".into()),
                    ..Output::default()
                });
            }
        }
    }
    client::encoded_size(&cells, COLUMN_LIMIT)
        .context("Too much source to compare in one view. Open the notebooks separately.")?;
    Ok(cells)
}

impl Session {
    pub(super) fn notebook_version(&self) -> NotebookVersion {
        NotebookVersion::Open {
            session: self.config.id.clone(),
            revision: self.revision,
            variables: self.vars_generation,
        }
    }

    pub(in crate::session) fn branch_snapshot(&self, outputs: bool) -> Result<Snapshot> {
        let cells = review_column(self.source_views(), &self.notebook, outputs)?;
        Ok(self.state().into_snapshot(&self.cursor(), cells))
    }

    fn other_cells(
        &self,
        info: &BranchInfo,
        outputs: bool,
    ) -> Result<(Vec<Cell>, NotebookVersion)> {
        ensure!(info.id != self.branch.id, "Choose another notebook.");
        let client = if let Some(path) = &info.path {
            client::Client::for_notebook(path)?
        } else {
            Some(client::Client::connect(
                None,
                Some(
                    info.session
                        .as_deref()
                        .context("Untitled parent was closed.")?,
                ),
            )?)
        };
        if let Some(client) = client {
            let Reply::Snapshot(snapshot) = peer_snapshot(&client, outputs)? else {
                anyhow::bail!("Unexpected branch response.")
            };
            ensure!(
                snapshot.path == info.path
                    && !snapshot.recovery_available
                    && snapshot.drafts.is_empty()
                    && snapshot.recovered_drafts.is_empty(),
                "Finish editing the other notebook and resolve pending recovery."
            );
            Ok((
                snapshot.cells,
                NotebookVersion::Open {
                    session: snapshot.id,
                    revision: snapshot.revision,
                    variables: snapshot.vars_generation,
                },
            ))
        } else {
            let (notebook, hash) =
                storage::read_notebook(info.path.as_ref().context("Missing branch path.")?)?;
            Ok((
                review_column(
                    notebook
                        .cells
                        .iter()
                        .map(|c| c.source_view(c.source_revision(), c.result_revision(), true))
                        .collect(),
                    &notebook,
                    outputs,
                )?,
                NotebookVersion::Closed(hash),
            ))
        }
    }

    pub(super) fn compare(
        &mut self,
        id: &str,
        selection: Option<Vec<String>>,
        actor: &str,
    ) -> Result<Comparison> {
        let family = self.branch.read()?;
        let info = &family.node(id)?.info;
        let (other, version) = self.other_cells(info, true)?;
        let current = review_column(self.source_views(), &self.notebook, true)?;
        let current_version = self.notebook_version();
        let parent_changed = if info.parent.as_ref() == Some(&self.branch.id) {
            let point = family.point(
                info.checkpoint
                    .as_deref()
                    .context("Missing branch origin.")?,
            )?;
            point.parent_hash != digest_inputs(&current, &current_version)?
                || family.node(&self.branch.id)?.info.last_run.as_ref() != Some(&point.info.run)
        } else if family.node(&self.branch.id)?.info.parent.as_deref() == Some(id) {
            let point = family.point(
                family
                    .node(&self.branch.id)?
                    .info
                    .checkpoint
                    .as_deref()
                    .context("Missing branch origin.")?,
            )?;
            point.parent_hash != digest_inputs(&other, &version)?
                || info.last_run.as_ref() != Some(&point.info.run)
        } else {
            false
        };
        let mut selected = vec![];
        let mut token = None;
        if let Some(cells) = selection {
            ensure!(
                info.parent.as_ref() == Some(&self.branch.id),
                "Review the selection from its immediate parent."
            );
            ensure!(
                self.draft_ids().is_empty(),
                "Finish editing the parent before reviewing."
            );
            let wanted: HashSet<&str> = cells.iter().map(String::as_str).collect();
            selected = other
                .iter()
                .skip(info.inherited)
                .filter(|c| wanted.contains(c.id.as_str()))
                .map(|c| c.id.clone())
                .collect();
            ensure!(
                !selected.is_empty() && selected.len() == cells.len(),
                "Select distinct editable branch cells."
            );
            let key = new_id();
            self.branch.preview = Some(Preview {
                token: key.clone(),
                actor: actor.into(),
                parent_version: current_version,
                child: id.to_owned(),
                child_version: version,
                cells: selected.clone(),
            });
            token = Some(key);
        }
        Ok(Comparison {
            current,
            other,
            selected,
            parent_changed,
            token,
        })
    }

    pub(super) fn keep_reviewed(&mut self, token: &str, actor: &str) -> Result<Vec<String>, Fault> {
        self.idle()?;
        let preview = self
            .branch
            .preview
            .as_ref()
            .filter(|p| p.token == token && p.actor == actor)
            .ok_or_else(|| Fault::conflict("Review the branch selection again."))?;
        let family = self.branch.read()?;
        let info = &family.node(&preview.child)?.info;
        let (other, version) = self.other_cells(info, false)?;
        if preview.parent_version != self.notebook_version()
            || version != preview.child_version
            || !self.draft_ids().is_empty()
        {
            self.branch.preview = None;
            return Err(Fault::conflict(
                "A notebook or runtime changed. Review the selection again.",
            ));
        }
        let preview = self.branch.preview.take().expect("matched review");
        let ids: HashSet<_> = preview.cells.iter().collect();
        let cells: Vec<_> = other
            .into_iter()
            .skip(info.inherited)
            .filter(|c| ids.contains(&c.id))
            .map(|cell| {
                let mut new = StoredCell::new_with_kind(cell.kind, cell.source);
                if cell.kind == CellKind::Sql {
                    new.set_sql_connection(cell.sql_connection);
                    new.set_sql_into(cell.sql_into);
                }
                new
            })
            .collect();
        if cells.len() != preview.cells.len() {
            return Err(Fault::conflict("Selection changed."));
        }
        let before = self.capture_structure();
        let mut kept = Vec::with_capacity(cells.len());
        for cell in cells {
            self.revisions.insert(cell.id.clone(), 1);
            kept.push(cell.id.clone());
            self.notebook.cells.push(cell);
        }
        self.commit_candidates(before, actor)?;
        Ok(kept)
    }
}

pub(super) fn peer_snapshot(client: &client::Client, outputs: bool) -> Result<Reply> {
    // Two tabs may ask for each other's view at the same time.
    let mut stream = client.stream()?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    client::send(
        &mut stream,
        &Envelope {
            version: 1,
            actor: "comparison".into(),
            request: Request::BranchSnapshot { outputs },
        },
    )?;
    client::receive::<Reply>(&mut BufReader::new(stream))?
        .context("The branch closed during comparison.")?
        .checked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_keeps_sources_and_bounds_output_without_changing_the_notebook() -> Result<()> {
        let mut notebook = Notebook {
            cells: vec![
                StoredCell::new("large".into()),
                StoredCell::new("latest".into()),
            ],
            ..Notebook::default()
        };
        for (cell, text) in notebook
            .cells
            .iter_mut()
            .zip(["x".repeat(OUTPUT_LIMIT), "42".into()])
        {
            cell.outputs.push(Output {
                kind: "stdout".into(),
                text: Some(text),
                ..Output::default()
            });
        }
        let sources = || {
            notebook
                .cells
                .iter()
                .map(|c| c.source_view(1, None, false))
                .collect()
        };
        let review = review_column(sources(), &notebook, true)?;
        assert_eq!(review[0].source, "large");
        assert!(
            review[0].outputs[0]
                .text
                .as_deref()
                .unwrap()
                .contains("preview limit")
        );
        assert_eq!(review[1].outputs[0].text.as_deref(), Some("42"));
        assert_eq!(
            notebook.cells[0].outputs[0].text.as_ref().unwrap().len(),
            OUTPUT_LIMIT
        );
        assert!(
            review_column(sources(), &notebook, false)?
                .iter()
                .all(|cell| cell.outputs.is_empty())
        );
        Ok(())
    }
}
