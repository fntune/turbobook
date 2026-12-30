use super::{
    AdapterConfig,
    host::{self, AgentCall},
};
use super::{
    AgentThread, TurnRecord, TurnStatus, UserError,
    recovery::{self, ReplyRecovery},
};
use crate::hosting::{AgentTransport, SshConnection, SshTransport};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

// Keep finished host event logs briefly so active observers and reconnecting clients
// can read the terminal event before pruning.
const EVENT_LOG_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct ThreadStore {
    pub(super) project: PathBuf,
    pub(super) dir: PathBuf,
    pub(super) events_dir: PathBuf,
    recovery: ReplyRecovery,
    pub(super) transport: Option<Arc<AgentTransport>>,
}

pub(super) struct ThreadLease(Option<File>);

impl ThreadLease {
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

pub(super) fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

impl ThreadStore {
    pub fn open(project: &Path) -> Result<Self> {
        let state = crate::state_dir()?;
        Self::at_with_events(project, &state.join("desktop"), state.join("agent-events"))
    }

    pub fn open_remote(project: &Path, connection: &SshConnection) -> Result<Self> {
        Self::hosted(
            project,
            AgentTransport::Ssh(SshTransport::new(connection.clone())?),
        )
    }

    pub fn open_hosted(project: &Path, helper: &Path) -> Result<Self> {
        ensure!(
            helper.is_absolute(),
            "the notebook helper must be an absolute path"
        );
        Self::hosted(project, AgentTransport::Local(helper.to_owned()))
    }

    fn hosted(project: &Path, transport: AgentTransport) -> Result<Self> {
        ensure!(
            project.is_absolute(),
            "the agent project must be an absolute host path"
        );
        Ok(Self {
            project: project.to_owned(),
            dir: PathBuf::new(),
            events_dir: PathBuf::new(),
            recovery: ReplyRecovery::new(PathBuf::new()),
            transport: Some(Arc::new(transport)),
        })
    }

    pub fn is_hosted(&self) -> bool {
        self.transport.is_some()
    }

    pub fn at(project: &Path, data: &Path) -> Result<Self> {
        Self::at_with_events(project, data, data.join("agent-events"))
    }

    fn at_with_events(project: &Path, data: &Path, events_dir: PathBuf) -> Result<Self> {
        let project = project
            .canonicalize()
            .context("resolve the agent project folder")?;
        ensure!(project.is_dir(), "The project must be a folder.");
        let key = Sha256::digest(project.as_os_str().as_encoded_bytes());
        let dir = data.join("threads").join(format!("{key:x}"));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let metadata = fs::symlink_metadata(&dir)?;
        ensure!(
            metadata.is_dir() && metadata.mode() & 0o077 == 0,
            "The thread folder must be private."
        );
        Ok(Self {
            project,
            dir,
            events_dir,
            recovery: ReplyRecovery::new(data.join("reply-recovery").join(format!("{key:x}"))),
            transport: None,
        })
    }

    pub fn create(&self, title: &str, agent: AdapterConfig) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(
                &self.project,
                AgentCall::Create {
                    title: title.into(),
                    agent,
                },
            );
        }
        ensure!(!title.trim().is_empty(), UserError("Enter a thread name."));
        let record = AgentThread::empty(Uuid::new_v4().to_string(), title.trim(), agent);
        self.save(&record)?;
        Ok(record)
    }

    pub fn list(&self) -> Result<Vec<AgentThread>> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::List);
        }
        let recovered: BTreeSet<_> = self
            .recovery
            .thread_ids()
            .unwrap_or_else(|error| {
                eprintln!("Turbobook cannot list reply recovery: {error:#}");
                self.recovery.unprotected_ids()
            })
            .into_iter()
            .collect();
        let mut ids = recovered.clone();
        match fs::read_dir(&self.dir) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "json")
                        && let Some(id) = path.file_stem().and_then(|s| s.to_str())
                    {
                        ids.insert(id.to_owned());
                    }
                }
            }
            Err(error) if !recovered.is_empty() => {
                eprintln!("Turbobook cannot list ordinary thread history: {error}");
            }
            Err(error) => return Err(error.into()),
        }
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            match self.open_thread(&id, recovered.contains(&id)) {
                Ok(row) => rows.push(row),
                Err(error) => eprintln!("Turbobook thread history {id}: {error:#}"),
            }
        }
        rows.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
        Ok(rows)
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(
                &self.project,
                AgentCall::Rename {
                    thread: id.into(),
                    title: title.into(),
                },
            );
        }
        let title = title.trim();
        ensure!(!title.is_empty(), UserError("Enter a thread name."));
        ensure!(
            title.chars().count() <= 120 && !title.chars().any(char::is_control),
            UserError("Enter one line with up to 120 characters.")
        );
        let _lease = self.lock(id)?;
        let mut row = self.read_locked(id)?;
        row.title = title.into();
        row.title_custom = true;
        self.save(&row)?;
        Ok(row)
    }

    pub fn delete(&self, id: &str) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::Delete { thread: id.into() });
        }
        let _lease = self.lock(id)?;
        let row = self
            .read_locked(id)
            .or_else(|_| self.read_latest(id))
            .or_else(|_| self.read_saved(id))?;
        // A leftover recovery copy must never recreate an explicitly deleted thread.
        self.recovery.clear(id)?;
        for turn in &row.turns {
            if let Ok(path) = host::events_path_in(&self.events_dir, &turn.id) {
                remove_if_present(&path)?;
            }
        }
        // Keep the lock file so each process continues to use the same lock.
        fs::remove_file(self.dir.join(format!("{id}.json")))?;
        File::open(&self.dir)?.sync_all()?;
        Ok(row)
    }

    pub(super) fn lock(&self, id: &str) -> Result<ThreadLease> {
        self.retry_unprotected(id)?;
        let lease = self.lease(id)?;
        match lease.try_lock() {
            Ok(()) => Ok(ThreadLease(Some(lease))),
            Err(fs::TryLockError::WouldBlock) => {
                Err(UserError("Wait for the reply to finish in the other window.").into())
            }
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub(super) fn lease(&self, id: &str) -> Result<File> {
        Uuid::parse_str(id).context("invalid local thread ID")?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir.join(format!("{id}.lock")))?;
        Ok(file)
    }

    pub fn read_saved(&self, id: &str) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::Read { thread: id.into() });
        }
        Uuid::parse_str(id).context("invalid local thread ID")?;
        let row: AgentThread =
            serde_json::from_slice(&fs::read(self.dir.join(format!("{id}.json")))?)?;
        ensure!(row.id == id, "thread filename does not match the record");
        Ok(row)
    }

    #[cfg(test)]
    pub fn read(&self, id: &str) -> Result<AgentThread> {
        self.open_thread(id, true)
    }

    fn open_thread(&self, id: &str, check_recovery: bool) -> Result<AgentThread> {
        let copy = if check_recovery {
            self.available_copy(id)?
        } else {
            None
        };
        let mut row = self.display_thread(id, copy.as_deref())?;
        let recovered_events = self.recover_from_events(&mut row);
        if copy.is_some() || recovered_events || row.turns.last().is_some_and(TurnRecord::running) {
            let repair = || -> Result<Option<AgentThread>> {
                let lease = self.lease(id)?;
                match lease.try_lock() {
                    Ok(()) => {
                        let _lease = ThreadLease(Some(lease));
                        Ok(Some(self.read_locked(id)?))
                    }
                    Err(fs::TryLockError::WouldBlock) => Ok(None),
                    Err(fs::TryLockError::Error(error)) => Err(error.into()),
                }
            };
            match repair() {
                Ok(Some(latest)) => return Ok(latest),
                Ok(None) => {}
                // The recovered text stays readable even while ordinary history is read-only.
                Err(error) if (copy.is_some() || recovered_events) && !is_missing(&error) => {
                    eprintln!("Turbobook reply recovery: {error:#}")
                }
                Err(error) => return Err(error),
            }
        } else {
            self.prune_finished_events(&row, EVENT_LOG_GRACE);
        }
        Ok(row)
    }

    fn available_copy(&self, id: &str) -> Result<Option<std::sync::Arc<AgentThread>>> {
        match self.recovery.get(id) {
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::PermissionDenied)
                    && self
                        .read_saved(id)?
                        .turns
                        .last()
                        .is_none_or(|turn| !turn.running()) =>
            {
                // A turn is durably marked running before the agent receives its prompt.
                // A terminal ordinary record stays usable if the recovery volume is inaccessible.
                eprintln!("Turbobook cannot inspect reply recovery for {id}: {error:#}");
                Ok(None)
            }
            result => result,
        }
    }

    fn with_copy(&self, id: &str, copy: Option<&AgentThread>) -> Result<AgentThread> {
        match self.read_saved(id) {
            Ok(mut row) => {
                if let Some(copy) = copy {
                    recovery::merge(&mut row, copy)?;
                }
                Ok(row)
            }
            Err(error) => match copy {
                // A missing ordinary file can be rebuilt from the complete snapshot.
                Some(copy)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
                {
                    Ok(copy.clone())
                }
                _ => Err(error),
            },
        }
    }

    fn display_thread(&self, id: &str, copy: Option<&AgentThread>) -> Result<AgentThread> {
        match (self.with_copy(id, copy), copy) {
            (Err(error), Some(copy)) => {
                eprintln!("Turbobook showing recovered thread {id}: {error:#}");
                Ok(copy.clone())
            }
            (result, _) => result,
        }
    }

    pub(super) fn read_locked(&self, id: &str) -> Result<AgentThread> {
        let copy = self.available_copy(id)?;
        let mut row = self.with_copy(id, copy.as_deref())?;
        if copy.is_some() {
            self.save(&row).context(UserError(
                "Could not update thread history. The previous reply is still available.",
            ))?;
            if let Err(error) = self.recovery.clear(id) {
                // The primary save is durable. Reapplying this same turn is idempotent.
                eprintln!("Turbobook could not remove an applied recovery copy: {error:#}");
            }
        }
        if self.recover_from_events(&mut row) {
            self.save(&row).context(UserError(
                "Could not update thread history. The previous reply is still available.",
            ))?;
            return Ok(row);
        }
        if let Some(turn) = row.turns.last_mut().filter(|turn| turn.running()) {
            if let Some(scope) = &turn.scope {
                super::disable_scope(scope)?;
                if let Err(error) = turn.collect_receipts(&mut 0, super::ReceiptStage::Final) {
                    eprintln!("Turbobook agent action history: {error:#}");
                }
                turn.scope = None;
            }
            if turn.context.policy.is_some()
                && let Some(session) = turn.context.session.as_deref()
                && let Ok(client) = crate::client::Client::connect(None, Some(session))
            {
                let command = crate::protocol::Request::EndAgentTurn {
                    turn: turn.id.clone(),
                    cancel: true,
                };
                if let Err(error) = client
                    .call_as(command, &turn.actor)
                    .and_then(crate::protocol::Reply::checked)
                {
                    eprintln!("Could not finish abandoned notebook agent turn: {error:#}");
                }
            }
            turn.status = TurnStatus::Failed(
                "The app closed before the agent finished. The prompt was not resent.".into(),
            );
            self.save(&row)?;
        }
        Ok(row)
    }

    fn recover_from_events(&self, row: &mut AgentThread) -> bool {
        let Some(turn) = row.turns.last_mut().filter(|turn| turn.running()) else {
            return false;
        };
        let recovered = match host::recover_turn_from_log(&self.events_dir, &turn.id) {
            Ok(Some(recovered)) => recovered,
            Ok(None) => return false,
            Err(error) => {
                eprintln!("Turbobook agent event recovery: {error:#}");
                return false;
            }
        };
        turn.response = recovered.response;
        turn.activity = recovered.activity;
        for link in recovered.links {
            if !turn.links.contains(&link) {
                turn.links.push(link);
            }
        }
        if let Some(scope) = turn.scope.take() {
            let _ = super::disable_scope(&scope);
        }
        turn.status = recovered.status;
        true
    }

    pub(super) fn prune_finished_events(&self, row: &AgentThread, grace: Duration) {
        if self.events_dir.as_os_str().is_empty() {
            return;
        }
        let last_index = row.turns.len().saturating_sub(1);
        for (index, turn) in row.turns.iter().enumerate() {
            if turn.running() {
                continue;
            }
            let Ok(path) = host::events_path_in(&self.events_dir, &turn.id) else {
                continue;
            };
            let should_remove = if index < last_index {
                true
            } else {
                fs::symlink_metadata(&path)
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age >= grace)
            };
            if should_remove {
                let _ = remove_if_present(&path);
            }
        }
    }

    pub(super) fn preserve_reply(
        &self,
        row: AgentThread,
        lease: &mut Option<ThreadLease>,
    ) -> super::HistoryWarning {
        if let Err(error) = self.recovery.write(&row) {
            eprintln!("Turbobook agent reply recovery: {error:#}");
            self.recovery
                .keep_in_memory(row, lease.take().expect("turn owns history lease"));
            super::HistoryWarning::SaveReply
        } else {
            super::HistoryWarning::RecoveredReply
        }
    }

    pub fn has_unprotected_replies(&self) -> bool {
        if self.transport.is_some() {
            return false;
        }
        self.recovery.has_unprotected()
    }

    pub fn unprotected_replies(&self) -> Vec<String> {
        if self.transport.is_some() {
            return Vec::new();
        }
        self.recovery.unprotected_replies()
    }

    fn retry_unprotected(&self, id: &str) -> Result<()> {
        self.recovery.retry(id, |row| self.save(row))
    }

    pub fn protect_replies(&self) -> Result<()> {
        if self.transport.is_some() {
            return Ok(());
        }
        let mut result = Ok(());
        for id in self.recovery.unprotected_ids() {
            result = result.and(self.retry_unprotected(&id));
        }
        result
    }

    pub fn read_latest(&self, id: &str) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::Read { thread: id.into() });
        }
        let mut row = self.display_thread(id, self.available_copy(id)?.as_deref())?;
        let _ = self.recover_from_events(&mut row);
        Ok(row)
    }

    pub(super) fn save(&self, row: &AgentThread) -> Result<()> {
        crate::write_atomic(
            &self.dir.join(format!("{}.json", row.id)),
            &serde_json::to_vec(row)?,
        )?;
        self.prune_finished_events(row, EVENT_LOG_GRACE);
        Ok(())
    }
}

fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == ErrorKind::NotFound)
}

pub(super) fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}
