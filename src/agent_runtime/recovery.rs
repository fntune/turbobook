//! Keep the completed turn and its original conversation when ordinary history cannot be written.
use super::{AgentThread, TurnRecord, UserError, event_log};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read as _},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

pub(super) struct ThreadLease(Option<File>);

impl ThreadLease {
    pub(super) fn new(file: File) -> Self {
        Self(Some(file))
    }

    pub(super) fn unlock(mut self) -> std::io::Result<()> {
        self.0.take().expect("active thread lock").unlock()
    }
}

impl Drop for ThreadLease {
    fn drop(&mut self) {
        // A concurrent child can inherit the descriptor until exec.
        if let Some(file) = self.0.take()
            && let Err(error) = file.unlock()
        {
            eprintln!("Turbobook thread history lock: {error}");
        }
    }
}

// Retain the writer's lease until at least one copy is durable. Another process
// must not mark this turn interrupted or start another turn from the older history.
struct Unsaved {
    thread: Arc<AgentThread>,
    lease: Mutex<Option<ThreadLease>>,
}

#[derive(Clone)]
pub(super) struct ReplyRecovery {
    root: PathBuf,
    unsaved: Arc<Mutex<BTreeMap<String, Arc<Unsaved>>>>,
}

impl ReplyRecovery {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            unsaved: Arc::default(),
        }
    }

    pub(super) fn thread_ids(&self) -> Result<Vec<String>> {
        let mut ids = self.unprotected_ids();
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(ids),
            Err(error) => return Err(error.into()),
        };
        self.validate_folder()?;
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(id) = path.file_stem().and_then(|s| s.to_str())
            {
                ids.push(id.to_owned());
            }
        }
        Ok(ids)
    }

    pub(super) fn is_present(&self, id: &str) -> Result<bool> {
        Uuid::parse_str(id).context("invalid local thread ID")?;
        if self
            .unsaved
            .lock()
            .expect("unsaved replies")
            .contains_key(id)
        {
            return Ok(true);
        }
        match fs::symlink_metadata(self.root.join(format!("{id}.json"))) {
            Ok(meta) => Ok(meta.is_file()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn get(&self, id: &str) -> Result<Option<Arc<AgentThread>>> {
        Uuid::parse_str(id).context("invalid local thread ID")?;
        if let Some(entry) = self.unsaved.lock().expect("unsaved replies").get(id) {
            return Ok(Some(entry.thread.clone()));
        }
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root.join(format!("{id}.json")))
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        self.validate_folder()?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.mode() & 0o077 == 0
                && metadata.uid() == unsafe { libc::geteuid() },
            "Reply recovery needs a private file."
        );
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let snapshot: AgentThread =
            serde_json::from_slice(&bytes).context("read agent reply recovery")?;
        ensure!(
            snapshot.id == id,
            "recovered thread does not match its filename"
        );
        finished(&snapshot)?;
        Ok(Some(Arc::new(snapshot)))
    }

    fn validate_folder(&self) -> Result<()> {
        let msg = "Reply recovery needs a private directory.";
        event_log::validate_private_dir(self.root.parent().expect("recovery base"), msg)?;
        event_log::validate_private_dir(&self.root, msg)
    }

    pub(super) fn write(&self, row: &AgentThread) -> Result<()> {
        // The desktop data directory exists. Sync each new directory entry.
        let msg = "Reply recovery needs a private directory.";
        event_log::private_dir_synced(self.root.parent().expect("recovery base"), msg)?;
        event_log::private_dir_synced(&self.root, msg)?;
        crate::write_atomic(
            &self.root.join(format!("{}.json", row.id)),
            &serde_json::to_vec(row)?,
        )
    }

    pub(super) fn keep_in_memory(&self, row: AgentThread, lease: ThreadLease) {
        let id = row.id.clone();
        let pending = Unsaved {
            thread: Arc::new(row),
            lease: Mutex::new(Some(lease)),
        };
        self.unsaved
            .lock()
            .expect("unsaved replies")
            .insert(id, Arc::new(pending));
    }

    pub(super) fn has_unprotected(&self) -> bool {
        !self.unsaved.lock().expect("unsaved replies").is_empty()
    }

    pub(super) fn unprotected_ids(&self) -> Vec<String> {
        self.unsaved
            .lock()
            .expect("unsaved replies")
            .keys()
            .cloned()
            .collect()
    }

    pub(super) fn unprotected_replies(&self) -> Vec<String> {
        self.unsaved
            .lock()
            .expect("unsaved replies")
            .values()
            .map(|entry| {
                entry
                    .thread
                    .turns
                    .last()
                    .expect("completed reply")
                    .response
                    .clone()
            })
            .collect()
    }

    pub(super) fn retry(
        &self,
        id: &str,
        save: impl FnOnce(&AgentThread) -> Result<()>,
    ) -> Result<()> {
        let pending = self
            .unsaved
            .lock()
            .expect("unsaved replies")
            .get(id)
            .cloned();
        if let Some(pending) = pending {
            let mut lease = pending.lease.lock().expect("reply lease");
            if lease.is_some() {
                // No other writer could modify this record since its final save failed.
                if let Err(error) = save(&pending.thread) {
                    eprintln!("Turbobook retrying reply in recovery: {error:#}");
                    self.write(&pending.thread)?;
                }
                self.unsaved.lock().expect("unsaved replies").remove(id);
                lease.take().expect("active reply lease").unlock()?;
            }
        }
        Ok(())
    }

    pub(super) fn clear(&self, id: &str) -> Result<()> {
        match fs::remove_file(self.root.join(format!("{id}.json"))) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        match File::open(&self.root) {
            Ok(dir) => {
                if !dir.metadata()?.is_dir() {
                    return Err(std::io::Error::from(ErrorKind::NotADirectory).into());
                }
                dir.sync_all()?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.unsaved.lock().expect("unsaved replies").remove(id);
        Ok(())
    }
}

pub(super) fn merge(row: &mut AgentThread, snapshot: &AgentThread) -> Result<()> {
    let reply = finished(snapshot)?;
    let index = row
        .turns
        .iter()
        .rposition(|t| t.id == reply.id)
        .context(UserError(
            "Could not find the earlier reply in thread history.",
        ))?;
    row.turns[index] = reply.clone();
    if index + 1 == row.turns.len() {
        row.session.clone_from(&snapshot.session);
    }
    row.updated = row.updated.max(snapshot.updated);
    Ok(())
}

fn finished(row: &AgentThread) -> Result<&TurnRecord> {
    let turn = row
        .turns
        .last()
        .context("recovery needs a completed turn")?;
    Uuid::parse_str(&turn.id).context("invalid recovered turn ID")?;
    ensure!(!turn.running(), "recovered turn is still running");
    Ok(turn)
}
