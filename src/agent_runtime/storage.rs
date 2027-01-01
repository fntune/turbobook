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

#[derive(Debug)]
struct ThreadDeletedError;

impl std::fmt::Display for ThreadDeletedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("thread was deleted")
    }
}

impl std::error::Error for ThreadDeletedError {}

fn thread_deleted_error() -> anyhow::Error {
    std::io::Error::new(ErrorKind::NotFound, ThreadDeletedError).into()
}

fn error_is_deleted(err: &(dyn std::error::Error + 'static)) -> bool {
    if err.is::<ThreadDeletedError>() {
        return true;
    }
    if let Some(io_err) = err.downcast_ref::<std::io::Error>()
        && let Some(inner) = io_err.get_ref()
        && error_is_deleted(inner)
    {
        return true;
    }
    err.source().is_some_and(error_is_deleted)
}

pub(super) fn is_deleted(error: &anyhow::Error) -> bool {
    error.chain().any(error_is_deleted)
}

enum PrimaryRead {
    Present(AgentThread),
    Missing,
    Deleted,
}

enum MergedThread {
    Present(AgentThread),
    Deleted,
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

    /// Read all non-deleted threads WITHOUT running crash-recovery cancellation
    /// or mutating disk state. Used by live SSH refreshes and Retry Save so
    /// completed unsaved replies (including Explore proposals) are never
    /// prematurely classified as abandoned and cancelled.
    pub fn list_readonly(&self) -> Result<Vec<AgentThread>> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::ListReadOnly);
        }
        let recovered: BTreeSet<_> = self
            .recovery
            .thread_ids()
            .context("list reply recovery")?
            .into_iter()
            .collect();
        let mut ids = recovered.clone();
        let mut tombstoned = BTreeSet::new();
        for entry in fs::read_dir(&self.dir)? {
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
                _ => {}
            }
        }
        for id in &tombstoned {
            ids.remove(id);
        }
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            match self.read_latest_with_recovery(&id, recovered.contains(&id)) {
                Ok(row) => rows.push(row),
                Err(error) if is_missing(&error) => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("read thread history {id}"));
                }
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
        let mut row = self.read_locked_without_cancel(id)?;
        row.title = title.into();
        row.title_custom = true;
        self.save(&row)?;
        Ok(row)
    }

    pub fn delete(&self, id: &str) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::Delete { thread: id.into() });
        }
        self.delete_with_tombstone_sync(id, |dir| dir.sync_all())
    }

    #[cfg(test)]
    pub(super) fn delete_with_tombstone_dir_sync(
        &self,
        id: &str,
        sync_dir: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<AgentThread> {
        self.delete_with_tombstone_sync(id, sync_dir)
    }

    fn delete_with_tombstone_sync(
        &self,
        id: &str,
        sync_dir: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<AgentThread> {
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
            // or syncing the tombstone fails, roll back `.deleted` so original files
            // and recovery copies stay intact.
            write_private_durable_with_sync(&tombstone, &serde_json::to_vec(&row)?, sync_dir)?;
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
        let copy = self.recovery.get(id)?;
        let mut row = self.with_copy(id, copy.as_deref())?;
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
        let mut first_cancel_sidecar_error = None;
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
            match cancel_abandoned_session_turn(turn) {
                CancelOutcome::Done => {}
                CancelOutcome::Retry(error) => {
                    eprintln!("Could not finish abandoned notebook agent turn: {error:#}");
                    if let Err(sidecar_error) = self.record_cancel_sidecar(turn) {
                        eprintln!("Turbobook pending cancellation marker: {sidecar_error:#}");
                        first_cancel_sidecar_error.get_or_insert(sidecar_error);
                    }
                }
            }
        }
        if let Some(error) = first_cancel_sidecar_error {
            // Retain the `.deleted` tombstone until either the session confirms
            // cancellation or the `.cancel` sidecar is durably written.
            return Err(error);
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

    fn record_cancel_sidecar(&self, turn: &TurnRecord) -> Result<()> {
        if turn.context.policy.is_none() {
            return Ok(());
        }
        let Some(session) = turn.context.session.as_deref() else {
            return Ok(());
        };
        let turn_uuid = Uuid::parse_str(&turn.id).context("invalid agent turn ID")?;
        let record = PendingCancelRecord {
            turn_id: turn.id.clone(),
            actor: turn.actor.clone(),
            session: session.to_owned(),
        };
        let path = self.dir.join(format!("{turn_uuid}.cancel"));
        let bytes = serde_json::to_vec(&record)?;
        write_private_durable(&path, &bytes)
    }

    fn retry_cancel_sidecar(&self, path: &Path) {
        let Ok(bytes) = fs::read(path) else {
            return;
        };
        let Ok(record) = serde_json::from_slice::<PendingCancelRecord>(&bytes) else {
            return;
        };
        match cancel_session_turn(&record.session, &record.turn_id, &record.actor) {
            CancelOutcome::Done => {
                if let Err(error) =
                    remove_if_present(path).and_then(|()| Ok(File::open(&self.dir)?.sync_all()?))
                {
                    eprintln!("Turbobook clearing pending cancellation marker: {error:#}");
                }
            }
            CancelOutcome::Retry(error) => {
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

    fn read_primary(&self, id: &str) -> Result<PrimaryRead> {
        if self.is_tombstoned(id)? {
            return Ok(PrimaryRead::Deleted);
        }
        let bytes = match fs::read(self.dir.join(format!("{id}.json"))) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if self.is_tombstoned(id)? {
                    return Ok(PrimaryRead::Deleted);
                }
                return Ok(PrimaryRead::Missing);
            }
            Err(error) => return Err(error.into()),
        };
        let row: AgentThread = serde_json::from_slice(&bytes)?;
        ensure!(row.id == id, "thread filename does not match the record");
        Ok(PrimaryRead::Present(row))
    }

    pub fn read_saved(&self, id: &str) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::Read { thread: id.into() });
        }
        match self.read_primary(id)? {
            PrimaryRead::Present(row) => Ok(row),
            PrimaryRead::Deleted => Err(thread_deleted_error()),
            PrimaryRead::Missing => {
                Err(std::io::Error::new(ErrorKind::NotFound, "thread history was not found").into())
            }
        }
    }

    #[cfg(test)]
    pub fn read(&self, id: &str) -> Result<AgentThread> {
        self.open_thread(id, true)
    }

    fn open_thread(&self, id: &str, check_recovery: bool) -> Result<AgentThread> {
        self.open_thread_with_hooks(
            id,
            check_recovery,
            || Ok(()),
            || Ok(()),
            || Ok(()),
            || Ok(()),
        )
    }

    fn open_thread_with_hooks(
        &self,
        id: &str,
        check_recovery: bool,
        after_recovery_load: impl FnOnce() -> Result<()>,
        on_event_log_error: impl FnOnce() -> Result<()>,
        before_repair: impl FnOnce() -> Result<()>,
        after_display_primary_check: impl FnOnce() -> Result<()>,
    ) -> Result<AgentThread> {
        if self.is_tombstoned(id)? {
            self.resume_tombstoned_delete(id);
            return Err(thread_deleted_error());
        }
        let copy = if check_recovery {
            self.available_copy(id)?
        } else {
            None
        };
        after_recovery_load()?;
        let mut row = self.display_thread(id, copy.as_deref())?;
        let recovered_events = match self.recover_from_events(&mut row) {
            Ok(recovered) => recovered,
            Err(error) => {
                // Transient I/O read errors must retain the Running record so
                // recovery retries later without cancelling or failing the turn.
                eprintln!("Turbobook agent event recovery: {error}");
                on_event_log_error()?;
                self.ensure_not_deleted_for_display(
                    id,
                    copy.is_some(),
                    after_display_primary_check,
                )?;
                return Ok(row);
            }
        };
        before_repair()?;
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
                Err(error) if is_deleted(&error) => return Err(error),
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
        self.ensure_not_deleted_for_display(id, copy.is_some(), after_display_primary_check)?;
        Ok(row)
    }

    fn primary_missing(&self, id: &str) -> bool {
        match fs::symlink_metadata(self.dir.join(format!("{id}.json"))) {
            Ok(_) => false,
            Err(error) if error.kind() == ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    fn ensure_not_deleted_for_display(
        &self,
        id: &str,
        had_copy: bool,
        after_first_primary_check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.is_tombstoned(id)? {
            return Err(thread_deleted_error());
        }
        if self.primary_missing(id) {
            after_first_primary_check()?;
            if !had_copy {
                return Err(thread_deleted_error());
            }
            // Another process holding the repair lock may have promoted the recovery copy
            // to primary and cleared the recovery copy right after our first primary check.
            // Always recheck primary existence before concluding deletion.
            if matches!(self.recovery.is_present(id), Ok(false)) && self.primary_missing(id) {
                return Err(thread_deleted_error());
            }
        }
        if self.is_tombstoned(id)? {
            return Err(thread_deleted_error());
        }
        Ok(())
    }

    fn available_copy(&self, id: &str) -> Result<Option<std::sync::Arc<AgentThread>>> {
        self.available_copy_inner(id, true)
    }

    fn available_copy_for_mutation(&self, id: &str) -> Result<Option<std::sync::Arc<AgentThread>>> {
        self.available_copy_inner(id, false)
    }

    fn available_copy_inner(
        &self,
        id: &str,
        allow_permission_denied: bool,
    ) -> Result<Option<std::sync::Arc<AgentThread>>> {
        match self.recovery.get(id) {
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    e.kind() == ErrorKind::NotADirectory
                        || (allow_permission_denied && e.kind() == ErrorKind::PermissionDenied)
                }) =>
            {
                match self.read_primary(id) {
                    Ok(PrimaryRead::Present(row))
                        if row.turns.last().is_none_or(|turn| !turn.running()) =>
                    {
                        // A turn is durably marked running before the agent receives its prompt.
                        // A terminal ordinary record stays usable if the recovery volume is inaccessible.
                        eprintln!("Turbobook cannot inspect reply recovery for {id}: {error:#}");
                        Ok(None)
                    }
                    Ok(PrimaryRead::Deleted) => Err(thread_deleted_error()),
                    _ => Err(error),
                }
            }
            result => result,
        }
    }

    fn read_merged_with_copy(&self, id: &str, copy: Option<&AgentThread>) -> Result<MergedThread> {
        match self.read_primary(id)? {
            PrimaryRead::Present(mut row) => {
                if let Some(copy) = copy {
                    recovery::merge(&mut row, copy)?;
                }
                Ok(MergedThread::Present(row))
            }
            PrimaryRead::Deleted => Ok(MergedThread::Deleted),
            PrimaryRead::Missing => match copy {
                // A missing ordinary file can be rebuilt from the complete snapshot ONLY
                // when no deletion tombstone was committed and the recovery copy was not
                // cleared by a concurrent deletion.
                Some(copy) => {
                    if self.is_tombstoned(id)? {
                        return Ok(MergedThread::Deleted);
                    }
                    if !self.recovery.is_present(id)? {
                        return match self.read_primary(id)? {
                            PrimaryRead::Present(row) => Ok(MergedThread::Present(row)),
                            PrimaryRead::Deleted | PrimaryRead::Missing => {
                                Ok(MergedThread::Deleted)
                            }
                        };
                    }
                    if self.is_tombstoned(id)? {
                        return Ok(MergedThread::Deleted);
                    }
                    Ok(MergedThread::Present(copy.clone()))
                }
                None => Err(std::io::Error::new(
                    ErrorKind::NotFound,
                    "thread history was not found",
                )
                .into()),
            },
        }
    }

    fn with_copy(&self, id: &str, copy: Option<&AgentThread>) -> Result<AgentThread> {
        match self.read_merged_with_copy(id, copy)? {
            MergedThread::Present(row) => Ok(row),
            MergedThread::Deleted => Err(thread_deleted_error()),
        }
    }

    fn display_thread(&self, id: &str, copy: Option<&AgentThread>) -> Result<AgentThread> {
        match (self.read_merged_with_copy(id, copy), copy) {
            (Ok(MergedThread::Present(row)), _) => Ok(row),
            (Ok(MergedThread::Deleted), _) => Err(thread_deleted_error()),
            (Err(error), _) if is_deleted(&error) => Err(error),
            (Err(error), Some(copy)) => {
                if self.is_tombstoned(id)? {
                    return Err(thread_deleted_error());
                }
                if matches!(self.recovery.is_present(id), Ok(false)) {
                    return match self.read_primary(id)? {
                        PrimaryRead::Present(row) => Ok(row),
                        PrimaryRead::Deleted | PrimaryRead::Missing => Err(thread_deleted_error()),
                    };
                }
                if self.is_tombstoned(id)? {
                    return Err(thread_deleted_error());
                }
                eprintln!("Turbobook showing recovered thread {id}: {error:#}");
                Ok(copy.clone())
            }
            (Err(error), None) => Err(error),
        }
    }

    pub(super) fn read_locked(&self, id: &str) -> Result<AgentThread> {
        self.read_locked_inner(id, true)
    }

    fn read_locked_without_cancel(&self, id: &str) -> Result<AgentThread> {
        self.read_locked_inner(id, false)
    }

    fn read_locked_inner(&self, id: &str, cancel_abandoned: bool) -> Result<AgentThread> {
        let tombstone = self.tombstone_path(id)?;
        if tombstone.try_exists()? {
            if let Err(error) = self.resume_tombstoned_delete_locked(id, &tombstone) {
                eprintln!("Turbobook resuming deleted thread cleanup {id}: {error:#}");
            }
            return Err(thread_deleted_error());
        }
        let copy = self.available_copy_for_mutation(id)?;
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
                    CancelOutcome::Done => {
                        turn.pending_cancel = false;
                        pending_cancel_cleared = true;
                    }
                    CancelOutcome::Retry(error) => {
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
        if cancel_abandoned && let Some(turn) = row.turns.last_mut().filter(|turn| turn.running()) {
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
                CancelOutcome::Done => None,
                CancelOutcome::Retry(error) => {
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
        self.recover_from_events_inner(row, true)
    }

    fn recover_from_events_inner(
        &self,
        row: &mut AgentThread,
        close_scope: bool,
    ) -> std::io::Result<bool> {
        let Some(turn) = row.turns.last_mut().filter(|turn| turn.running()) else {
            return Ok(false);
        };
        self.recover_turn_from_events(turn, close_scope)
    }

    fn recover_turn_from_events(
        &self,
        turn: &mut TurnRecord,
        close_scope: bool,
    ) -> std::io::Result<bool> {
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
        if close_scope && let Some(scope) = turn.scope.take() {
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

    pub fn persist_recovered_reply(&self, reply: super::RecoveredReply) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::RecoverReply { reply });
        }
        Uuid::parse_str(&reply.thread_id).context("invalid local thread ID")?;
        Uuid::parse_str(&reply.turn_id).context("invalid agent turn ID")?;
        ensure!(
            reply.status != TurnStatus::Running,
            UserError("Recovered reply must have a terminal status.")
        );
        let _lease = self.lock(&reply.thread_id)?;
        let tombstone = self.tombstone_path(&reply.thread_id)?;
        if tombstone.try_exists()? {
            if let Err(error) = self.resume_tombstoned_delete_locked(&reply.thread_id, &tombstone) {
                eprintln!(
                    "Turbobook resuming deleted thread cleanup {}: {error:#}",
                    reply.thread_id
                );
            }
            return Err(thread_deleted_error());
        }
        let copy = self.recovery.get(&reply.thread_id)?;
        let mut row = self.with_copy(&reply.thread_id, copy.as_deref())?;
        // Propagate event-log read errors strictly so a temporarily unreadable completed
        // event log is NEVER overwritten with a conflicting recovered reply.
        let mut recovered_from_events = self.recover_from_events(&mut row).map_err(|error| {
            anyhow::Error::new(EventLogReadError(error)).context(UserError(
                "Could not read the agent event log. Try again before saving this reply.",
            ))
        })?;
        let turn_index = row
            .turns
            .iter()
            .rposition(|t| t.id == reply.turn_id)
            .context(UserError(
                "Could not find the matching turn in thread history.",
            ))?;
        if row.turns[turn_index].running() && turn_index + 1 != row.turns.len() {
            recovered_from_events |= self
                .recover_turn_from_events(&mut row.turns[turn_index], true)
                .map_err(|error| {
                    anyhow::Error::new(EventLogReadError(error)).context(UserError(
                        "Could not read the agent event log. Try again before saving this reply.",
                    ))
                })?;
        }
        if recovered_from_events {
            row.updated = row.updated.max(now());
            self.save_or_recover(&row, copy.is_some())?;
        }
        let had_unpersisted_copy = copy.is_some() && !recovered_from_events;
        let turn = &mut row.turns[turn_index];
        if turn.running() {
            turn.response = reply.response;
            if !reply.activity.is_empty() {
                turn.activity = reply.activity;
            }
            for link in reply.links {
                if !turn.links.contains(&link) {
                    turn.links.push(link);
                }
            }
            if let Some(scope) = turn.scope.take() {
                let _ = super::disable_scope(&scope);
            }
            turn.status = reply.status;
            row.updated = now();
            self.save_or_recover(&row, copy.is_some())?;
            return Ok(row);
        }
        ensure!(
            turn.status == reply.status && turn.response == reply.response,
            UserError("The turn already finished with a different result.")
        );
        if had_unpersisted_copy {
            self.save_or_recover(&row, true)?;
        }
        Ok(row)
    }

    fn save_or_recover(&self, row: &AgentThread, had_copy: bool) -> Result<()> {
        match self.save(row) {
            Ok(()) => {
                if had_copy && let Err(error) = self.recovery.clear(&row.id) {
                    eprintln!("Turbobook could not remove an applied recovery copy: {error:#}");
                }
                Ok(())
            }
            Err(primary_error) => {
                if let Err(recovery_error) = self.recovery.write(row) {
                    eprintln!("Turbobook agent reply recovery: {recovery_error:#}");
                    return Err(primary_error);
                }
                Ok(())
            }
        }
    }

    pub fn is_turn_live(&self, thread_id: &str, turn: Uuid) -> Result<bool> {
        if let Some(transport) = &self.transport {
            return transport.call(
                &self.project,
                AgentCall::TurnLive {
                    thread: thread_id.into(),
                    turn,
                },
            );
        }
        Uuid::parse_str(thread_id).context("invalid local thread ID")?;
        if host::turn_socket_alive(turn) {
            return Ok(true);
        }
        let lease = self.lease(thread_id)?;
        match lease.try_lock() {
            Ok(()) => {
                let _ = lease.unlock();
                Ok(false)
            }
            Err(fs::TryLockError::WouldBlock) => {
                let turn_str = turn.to_string();
                Ok(self
                    .read_latest(thread_id)
                    .ok()
                    .and_then(|row| row.turns.last().cloned())
                    .is_some_and(|last| last.id == turn_str && last.running()))
            }
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub fn read_latest(&self, id: &str) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::Read { thread: id.into() });
        }
        self.read_latest_with_recovery(id, true)
    }

    fn read_latest_with_recovery(&self, id: &str, check_recovery: bool) -> Result<AgentThread> {
        self.read_latest_with_recovery_hook(id, check_recovery, || Ok(()))
    }

    #[cfg(test)]
    pub(super) fn read_latest_with_hook(
        &self,
        id: &str,
        after_recovery_load: impl FnOnce() -> Result<()>,
    ) -> Result<AgentThread> {
        self.read_latest_with_recovery_hook(id, true, after_recovery_load)
    }

    #[cfg(test)]
    pub(super) fn read_with_hook(
        &self,
        id: &str,
        after_recovery_load: impl FnOnce() -> Result<()>,
    ) -> Result<AgentThread> {
        if self.is_tombstoned(id)? {
            self.resume_tombstoned_delete(id);
            return Err(thread_deleted_error());
        }
        let copy = self.available_copy(id)?;
        after_recovery_load()?;
        self.display_thread(id, copy.as_deref())
    }

    #[cfg(test)]
    pub(super) fn open_thread_with_test_hooks(
        &self,
        id: &str,
        after_recovery_load: impl FnOnce() -> Result<()>,
        before_repair: impl FnOnce() -> Result<()>,
    ) -> Result<AgentThread> {
        self.open_thread_with_hooks(
            id,
            true,
            after_recovery_load,
            || Ok(()),
            before_repair,
            || Ok(()),
        )
    }

    #[cfg(test)]
    pub(super) fn open_thread_with_all_test_hooks(
        &self,
        id: &str,
        check_recovery: bool,
        after_recovery_load: impl FnOnce() -> Result<()>,
        on_event_log_error: impl FnOnce() -> Result<()>,
        before_repair: impl FnOnce() -> Result<()>,
    ) -> Result<AgentThread> {
        self.open_thread_with_hooks(
            id,
            check_recovery,
            after_recovery_load,
            on_event_log_error,
            before_repair,
            || Ok(()),
        )
    }

    #[cfg(test)]
    pub(super) fn open_thread_with_display_check_hook(
        &self,
        id: &str,
        before_repair: impl FnOnce() -> Result<()>,
        after_display_primary_check: impl FnOnce() -> Result<()>,
    ) -> Result<AgentThread> {
        self.open_thread_with_hooks(
            id,
            true,
            || Ok(()),
            || Ok(()),
            before_repair,
            after_display_primary_check,
        )
    }

    fn read_latest_with_recovery_hook(
        &self,
        id: &str,
        check_recovery: bool,
        after_recovery_load: impl FnOnce() -> Result<()>,
    ) -> Result<AgentThread> {
        if self.is_tombstoned(id)? {
            return Err(thread_deleted_error());
        }
        let copy = if check_recovery {
            self.recovery.get(id)?
        } else {
            None
        };
        after_recovery_load()?;
        let mut row = self.with_copy(id, copy.as_deref())?;
        if let Err(error) = self.recover_from_events_inner(&mut row, false) {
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
    write_private_durable_with_sync(path, bytes, |dir| dir.sync_all())
}

fn write_private_durable_with_sync(
    path: &Path,
    bytes: &[u8],
    sync_parent: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<()> {
    let parent = path.parent().context("path needs a parent")?;
    // Open the parent directory handle BEFORE publishing the target path so
    // directory-open errors fail before any marker exists on disk.
    let parent_dir = File::open(parent)?;
    let existed = path.try_exists()?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("commit {}", path.display()))?;
    if let Err(sync_error) = sync_parent(&parent_dir) {
        if !existed {
            if let Err(rollback_error) = remove_if_present(path) {
                eprintln!(
                    "Turbobook could not roll back un-synced {}: {rollback_error:#}",
                    path.display()
                );
            } else {
                let _ = parent_dir.sync_all();
            }
        }
        return Err(sync_error)
            .with_context(|| format!("sync parent directory after committing {}", path.display()));
    }
    Ok(())
}

enum CancelOutcome {
    Done,
    Retry(anyhow::Error),
}

fn is_valid_session_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn session_permanently_absent(session: &str) -> bool {
    if !is_valid_session_id(session) {
        return true;
    }
    let Ok(root) = crate::client::root() else {
        return false;
    };
    let socket = crate::client::session_socket(&root, session);
    matches!(
        std::os::unix::net::UnixStream::connect(&socket),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            )
    )
}

fn cancel_abandoned_session_turn(turn: &TurnRecord) -> CancelOutcome {
    if turn.context.policy.is_none() {
        return CancelOutcome::Done;
    }
    let Some(session) = turn.context.session.as_deref() else {
        return CancelOutcome::Done;
    };
    cancel_session_turn(session, &turn.id, &turn.actor)
}

fn cancel_session_turn(session: &str, turn_id: &str, actor: &str) -> CancelOutcome {
    let client = match crate::client::Client::connect(None, Some(session)) {
        Ok(client) => client,
        Err(error) => {
            if session_permanently_absent(session) {
                return CancelOutcome::Done;
            }
            return CancelOutcome::Retry(error);
        }
    };
    let command = crate::protocol::Request::EndAgentTurn {
        turn: turn_id.to_owned(),
        cancel: true,
    };
    match client
        .call_as(command, actor)
        .and_then(crate::protocol::Reply::checked)
    {
        Ok(_) => CancelOutcome::Done,
        Err(error) => CancelOutcome::Retry(error),
    }
}
