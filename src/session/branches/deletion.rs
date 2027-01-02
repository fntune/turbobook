//! Deleting a branch requires the same clean child the user reviewed.
use super::*;
use sha2::{Digest, Sha256};

pub(in crate::session) enum DeletionTarget {
    Open(client::Client, BranchDeletionVersion),
    Closed(String),
}

fn saved_hash(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

impl Session {
    pub(in crate::session) fn branch_deletion_version(&self) -> Result<BranchDeletionVersion> {
        ensure!(self.branch.child(), "Select a notebook branch.");
        ensure!(
            self.recovery.pending.is_none()
                && self.recovery_clean()
                && self.queue.pending.is_empty(),
            "Finish pending runs, resolve recovery and save unsaved branch work before deletion."
        );
        Ok(BranchDeletionVersion {
            branch: self.branch.id.clone(),
            session: self.config.id.clone(),
            revision: self.revision,
            variables: self.vars_generation,
            file_hash: self.file_hash.clone().context("Missing saved branch.")?,
        })
    }

    pub(in crate::session) fn deletion_target(&self, id: &str) -> Result<DeletionTarget> {
        let family = self.branch.read()?;
        let path = family.child_path(&self.branch.id, id)?;
        family.removable(id)?;
        if let Some(client) = client::Client::for_notebook(path)? {
            let Reply::BranchDeletionVersion(version) =
                client.call(Request::BranchDeletionVersion)?.checked()?
            else {
                anyhow::bail!("Unexpected branch reply.")
            };
            ensure!(
                version.branch == id && version.session == client.id(),
                "The branch changed. Review deletion again."
            );
            Ok(DeletionTarget::Open(client, version))
        } else {
            self.require_no_recovery(path)?;
            Ok(DeletionTarget::Closed(saved_hash(path)?))
        }
    }

    fn require_no_recovery(&self, path: &Path) -> Result<()> {
        ensure!(
            !recovery_path(&self.config, Some(path))?.try_exists()?,
            "Open the branch and resolve pending recovery before deletion."
        );
        Ok(())
    }

    pub(in crate::session) fn delete_child(
        &mut self,
        id: &str,
        target: DeletionTarget,
    ) -> Response {
        self.remove_child(id, target)?;
        Ok(Reply::Branch(Box::new(self.branch_state(false)?)))
    }

    fn remove_child(&mut self, id: &str, target: DeletionTarget) -> Result<()> {
        let expected_hash = match target {
            DeletionTarget::Open(client, expected) => {
                // The child might need the registry to finish a save. Stop it before locking.
                let family = self.branch.read()?;
                family.child_path(&self.branch.id, id)?;
                family.removable(id)?;
                let hash = expected.file_hash.clone();
                client
                    .call(Request::StopForBranchDeletion { expected })
                    .context("The branch closed or restarted. Review deletion again.")?
                    .checked()?;
                hash
            }
            DeletionTarget::Closed(hash) => hash,
        };
        // A new session must not open between the recovery check and file removal.
        let _registry = ipc::registry_lock(&self.config.root)?;
        let _lock = self.branch.transaction()?;
        let mut family = self.branch.read()?;
        let path = family.child_path(&self.branch.id, id)?;
        family.removable(id)?;
        ensure!(
            ipc::lookup_live_session_id(&self.config.root, path)?.is_none(),
            "The branch was reopened. Review deletion again."
        );
        self.require_no_recovery(path)?;
        ensure!(
            saved_hash(path)? == expected_hash,
            "The saved branch changed. Review deletion again."
        );
        family.nodes.retain(|n| n.info.id != id);
        self.branch.write(&family)?;
        fs::remove_dir_all(self.branch.dir.join(id))?;
        let history = self.history_state()?.join("executions").join(id);
        match fs::remove_dir_all(history) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}
