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
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write as _},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

// Keep finished host event logs briefly so active observers and reconnecting clients
// can read the terminal event before pruning.
const EVENT_LOG_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PendingCancelRecord {
    turn_id: String,
    actor: String,
    session: String,
}

#[derive(Debug)]
struct EventLogReadError(std::io::Error);

impl std::fmt::Display for EventLogReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "read agent event log: {}", self.0)
    }
}

impl std::error::Error for EventLogReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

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
            metadata.is_dir()
                && metadata.mode() & 0o077 == 0
                && metadata.uid() == unsafe { libc::geteuid() },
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
        let mut tombstoned = BTreeSet::new();
        let mut pending_cancels = Vec::new();
        match fs::read_dir(&self.dir) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    match path.extension().and_then(|ext| ext.to_str()) {
                        Some("json") => {
                            if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                                ids.insert(id.to_owned());
                            }
                        }
                        Some("deleted") => {
                            if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                                tombstoned.insert(id.to_owned());
                            }
                        }
                        Some("cancel") => {
                            pending_cancels.push(path);
                        }
                        _ => {}
                    }
                }
            }
            Err(error) if !recovered.is_empty() => {
                eprintln!("Turbobook cannot list ordinary thread history: {error}");
            }
            Err(error) => return Err(error.into()),
        }
        for id in &tombstoned {
            ids.remove(id);
            self.resume_tombstoned_delete(id);
        }
        for cancel_path in pending_cancels {
            self.retry_cancel_sidecar(&cancel_path);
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
        let tombstone = self.tombstone_path(id)?;
        let row = if tombstone.try_exists()? {
            serde_json::from_slice::<AgentThread>(&fs::read(&tombstone)?)
                .context("read thread deletion tombstone")?
        } else {
            // Inspect event logs strictly BEFORE committing deletion or cancelling
            // any session turn: unreadable event logs must abort cleanly rather than
            // falling back to a stale Running record and cancelling completed work.
            let row = self.read_for_delete(id)?;
            // Commit a durable, fsynced deletion tombstone (+ parent dir sync) BEFORE
            // deleting recovery backups, primary history, or event logs. If writing
            // the tombstone fails, all original files and recovery copies stay intact.
            write_private_durable(&tombstone, &serde_json::to_vec(&row)?)?;
            row
        };
        self.finish_tombstoned_delete_locked(id, &row, &tombstone)?;
        Ok(row)
    }

    fn tombstone_path(&self, id: &str) -> Result<PathBuf> {
        Uuid::parse_str(id).context("invalid local thread ID")?;
        Ok(self.dir.join(format!("{id}.deleted")))
    }

    fn is_tombstoned(&self, id: &str) -> Result<bool> {
        Ok(self.tombstone_path(id)?.try_exists()?)
    }

    fn read_for_delete(&self, id: &str) -> Result<AgentThread> {
        let copy = self.available_copy(id)?;
        let mut row = self.display_thread(id, copy.as_deref())?;
        self.recover_from_events(&mut row).map_err(|error| {
            anyhow::Error::new(EventLogReadError(error)).context(UserError(
                "Could not read the agent event log. Try again before deleting this thread.",
            ))
        })?;
        Ok(row)
    }

    fn finish_tombstoned_delete_locked(
        &self,
        id: &str,
        row: &AgentThread,
        tombstone: &Path,
    ) -> Result<()> {
        // A leftover recovery copy must never recreate a committed deletion.
        self.recovery.clear(id)?;
        let primary = self.dir.join(format!("{id}.json"));
        remove_if_present(&primary)?;
        // Keep the lock file so each process continues to use the same lock.
        File::open(&self.dir)?.sync_all()?;
        for turn in &row.turns {
            if !turn.running() && !turn.pending_cancel {
                continue;
            }
            if turn.running()
                && let Some(scope) = &turn.scope
                && let Err(error) = super::disable_scope(scope)
            {
                eprintln!("Turbobook agent scope cleanup: {error:#}");
            }
            if let Err(error) = cancel_abandoned_session_turn(turn) {
                eprintln!("Could not finish abandoned notebook agent turn: {error:#}");
                self.record_cancel_sidecar(turn);
            }
        }
        if !self.events_dir.as_os_str().is_empty() {
            for turn in &row.turns {
                if let Ok(path) = host::events_path_in(&self.events_dir, &turn.id) {
                    remove_if_present(&path)?;
                }
                if let Ok(done) = host::done_marker_path_in(&self.events_dir, &turn.id) {
                    remove_if_present(&done)?;
                }
            }
        }
        remove_if_present(tombstone)?;
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    fn resume_tombstoned_delete(&self, id: &str) {
        let Ok(tombstone) = self.tombstone_path(id) else {
            return;
        };
        let Ok(lease) = self.lease(id) else {
            return;
        };
        if lease.try_lock().is_err() {
            return;
        }
        let _lease = ThreadLease(Some(lease));
        if let Err(error) = self.resume_tombstoned_delete_locked(id, &tombstone) {
            eprintln!("Turbobook resuming deleted thread cleanup {id}: {error:#}");
        }
    }

    fn resume_tombstoned_delete_locked(&self, id: &str, tombstone: &Path) -> Result<()> {
        let bytes = match fs::read(tombstone) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let row: AgentThread =
            serde_json::from_slice(&bytes).context("read thread deletion tombstone")?;
        self.finish_tombstoned_delete_locked(id, &row, tombstone)
    }

    fn record_cancel_sidecar(&self, turn: &TurnRecord) {
        if turn.context.policy.is_none() {
            return;
        }
        let Some(session) = turn.context.session.as_deref() else {
            return;
        };
        let Ok(turn_uuid) = Uuid::parse_str(&turn.id) else {
            return;
        };
        let record = PendingCancelRecord {
            turn_id: turn.id.clone(),
            actor: turn.actor.clone(),
            session: session.to_owned(),
        };
        let path = self.dir.join(format!("{turn_uuid}.cancel"));
        if let Ok(bytes) = serde_json::to_vec(&record)
            && let Err(error) = write_private_durable(&path, &bytes)
        {
            eprintln!("Turbobook pending cancellation marker: {error:#}");
        }
    }

    fn retry_cancel_sidecar(&self, path: &Path) {
        let Ok(bytes) = fs::read(path) else {
            return;
        };
        let Ok(record) = serde_json::from_slice::<PendingCancelRecord>(&bytes) else {
            return;
        };
        match cancel_session_turn(&record.session, &record.turn_id, &record.actor) {
            Ok(()) => {
                if let Err(error) =
                    remove_if_present(path).and_then(|()| Ok(File::open(&self.dir)?.sync_all()?))
                {
                    eprintln!("Turbobook clearing pending cancellation marker: {error:#}");
                }
            }
            Err(error) => {
                eprintln!("Could not retry abandoned notebook agent cancellation: {error:#}");
            }
        }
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
        if self.is_tombstoned(id)? {
            return Err(std::io::Error::new(ErrorKind::NotFound, "thread was deleted").into());
        }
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
        if self.is_tombstoned(id)? {
            self.resume_tombstoned_delete(id);
            return Err(std::io::Error::new(ErrorKind::NotFound, "thread was deleted").into());
        }
        let copy = if check_recovery {
            self.available_copy(id)?
        } else {
            None
        };
        let mut row = self.display_thread(id, copy.as_deref())?;
        let recovered_events = match self.recover_from_events(&mut row) {
            Ok(recovered) => recovered,
            Err(error) => {
                // Transient I/O read errors must retain the Running record so
                // recovery retries later without cancelling or failing the turn.
                eprintln!("Turbobook agent event recovery: {error}");
                return Ok(row);
            }
        };
        let has_pending_cancel = row.turns.iter().any(|turn| turn.pending_cancel);
        if copy.is_some()
            || recovered_events
            || has_pending_cancel
            || row.turns.last().is_some_and(TurnRecord::running)
        {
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
                Err(error) if error.chain().any(|cause| cause.is::<EventLogReadError>()) => {
                    eprintln!("Turbobook agent event recovery: {error:#}");
                }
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
        let tombstone = self.tombstone_path(id)?;
        if tombstone.try_exists()? {
            if let Err(error) = self.resume_tombstoned_delete_locked(id, &tombstone) {
                eprintln!("Turbobook resuming deleted thread cleanup {id}: {error:#}");
            }
            return Err(std::io::Error::new(ErrorKind::NotFound, "thread was deleted").into());
        }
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
        let mut pending_cancel_cleared = false;
        for turn in &mut row.turns {
            if !turn.running() && turn.pending_cancel {
                match cancel_abandoned_session_turn(turn) {
                    Ok(()) => {
                        turn.pending_cancel = false;
                        pending_cancel_cleared = true;
                    }
                    Err(error) => {
                        eprintln!(
                            "Could not retry abandoned notebook agent cancellation: {error:#}"
                        );
                    }
                }
            }
        }
        if pending_cancel_cleared {
            self.save(&row).context(UserError(
                "Could not update thread history. The previous reply is still available.",
            ))?;
        }
        match self.recover_from_events(&mut row) {
            Ok(true) => {
                self.save(&row).context(UserError(
                    "Could not update thread history. The previous reply is still available.",
                ))?;
                return Ok(row);
            }
            Ok(false) => {}
            Err(error) => {
                // Keep the Running record untouched on transient I/O errors so
                // recovery can retry once the event log is readable again.
                return Err(anyhow::Error::new(EventLogReadError(error)).context(UserError(
                    "Could not read the agent event log. Try again before changing this thread.",
                )));
            }
        }
        if let Some(turn) = row.turns.last_mut().filter(|turn| turn.running()) {
            let mut scope_error = None;
            if let Some(scope) = &turn.scope {
                match super::disable_scope(scope) {
                    Ok(()) => {
                        if let Err(error) =
                            turn.collect_receipts(&mut 0, super::ReceiptStage::Final)
                        {
                            eprintln!("Turbobook agent action history: {error:#}");
                        }
                        turn.scope = None;
                    }
                    Err(error) => {
                        scope_error = Some(error);
                    }
                }
            }
            let cancel_error = match cancel_abandoned_session_turn(turn) {
                Ok(()) => None,
                Err(error) => {
                    eprintln!("Could not finish abandoned notebook agent turn: {error:#}");
                    Some(error)
                }
            };
            if let Some(scope_err) = scope_error {
                if let Some(cancel_err) = cancel_error {
                    anyhow::bail!(
                        "Could not remove agent scope ({scope_err:#}); also could not cancel abandoned session turn ({cancel_err:#})"
                    );
                }
                return Err(scope_err);
            }
            turn.pending_cancel = cancel_error.is_some();
            turn.status = TurnStatus::Failed(
                "The app closed before the agent finished. The prompt was not resent.".into(),
            );
            self.save(&row)?;
        }
        Ok(row)
    }

    fn recover_from_events(&self, row: &mut AgentThread) -> std::io::Result<bool> {
        let Some(turn) = row.turns.last_mut().filter(|turn| turn.running()) else {
            return Ok(false);
        };
        let Some(recovered) = host::recover_turn_from_log(&self.events_dir, &turn.id)? else {
            return Ok(false);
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
        Ok(true)
    }

    pub(super) fn prune_finished_events(&self, row: &AgentThread, grace: Duration) {
        if self.events_dir.as_os_str().is_empty() {
            return;
        }
        for turn in &row.turns {
            if turn.running() {
                continue;
            }
            let Ok(path) = host::events_path_in(&self.events_dir, &turn.id) else {
                continue;
            };
            if host::log_finished_for_at_least(&self.events_dir, &turn.id, grace) {
                let _ = remove_if_present(&path);
                if let Ok(done) = host::done_marker_path_in(&self.events_dir, &turn.id) {
                    let _ = remove_if_present(&done);
                }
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
        if self.is_tombstoned(id)? {
            return Err(std::io::Error::new(ErrorKind::NotFound, "thread was deleted").into());
        }
        let mut row = self.display_thread(id, self.available_copy(id)?.as_deref())?;
        if let Err(error) = self.recover_from_events(&mut row) {
            eprintln!("Turbobook agent event recovery: {error}");
        }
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

fn write_private_durable(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("path needs a parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("commit {}", path.display()))?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn cancel_abandoned_session_turn(turn: &TurnRecord) -> Result<()> {
    if turn.context.policy.is_none() {
        return Ok(());
    }
    let Some(session) = turn.context.session.as_deref() else {
        return Ok(());
    };
    cancel_session_turn(session, &turn.id, &turn.actor)
}

fn cancel_session_turn(session: &str, turn_id: &str, actor: &str) -> Result<()> {
    let client = crate::client::Client::connect(None, Some(session))?;
    let command = crate::protocol::Request::EndAgentTurn {
        turn: turn_id.to_owned(),
        cancel: true,
    };
    client
        .call_as(command, actor)
        .and_then(crate::protocol::Reply::checked)?;
    Ok(())
}
