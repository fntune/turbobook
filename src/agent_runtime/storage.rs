use super::{
    AdapterConfig, AgentCall, AgentThread, RecoveredReply, TurnRecord, TurnStatus, UserError,
    event_log::{
        done_marker_path_in, events_path_in, log_finished_for_at_least, recover_turn_from_log,
        remove_if_present, turn_socket_alive, validate_private_dir, write_private_durable,
    },
    recovery::{self, ReplyRecovery, ThreadLease},
};
use crate::hosting::{AgentTransport, SshConnection, SshTransport};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum ListMode {
    Recovering,
    ReadOnly,
}

/// Zero-cost lifecycle seam for concurrency-race tests; production uses ZST `NoopHooks`.
trait StorageHooks {
    fn after_recovery_load(&mut self) -> Result<()> {
        Ok(())
    }
    fn on_event_log_error(&mut self) -> Result<()> {
        Ok(())
    }
    fn before_repair(&mut self) -> Result<()> {
        Ok(())
    }
    fn after_display_primary_check(&mut self) -> Result<()> {
        Ok(())
    }
}

struct NoopHooks;

impl StorageHooks for NoopHooks {}

#[derive(Clone)]
pub struct ThreadStore {
    pub(super) project: PathBuf,
    backend: StoreBackend,
}

#[derive(Clone)]
enum StoreBackend {
    Local(LocalThreadStore),
    Hosted(Arc<AgentTransport>),
}

#[derive(Clone)]
pub(super) struct LocalThreadStore {
    pub(super) dir: PathBuf,
    pub(super) events_dir: PathBuf,
    recovery: ReplyRecovery,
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
            backend: StoreBackend::Hosted(Arc::new(transport)),
        })
    }

    pub fn is_hosted(&self) -> bool {
        matches!(self.backend, StoreBackend::Hosted(_))
    }

    pub(super) fn transport(&self) -> Option<&Arc<AgentTransport>> {
        match &self.backend {
            StoreBackend::Hosted(transport) => Some(transport),
            StoreBackend::Local(_) => None,
        }
    }

    fn local(&self) -> &LocalThreadStore {
        match &self.backend {
            StoreBackend::Local(local) => local,
            StoreBackend::Hosted(_) => panic!("local ThreadStore operation called on hosted store"),
        }
    }

    pub(super) fn local_dir(&self) -> &Path {
        &self.local().dir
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
        validate_private_dir(&dir, "The thread folder must be private.")?;
        Ok(Self {
            project,
            backend: StoreBackend::Local(LocalThreadStore {
                dir,
                events_dir,
                recovery: ReplyRecovery::new(data.join("reply-recovery").join(format!("{key:x}"))),
            }),
        })
    }

    pub fn create(&self, title: &str, agent: AdapterConfig) -> Result<AgentThread> {
        match &self.backend {
            StoreBackend::Hosted(transport) => transport.call(
                &self.project,
                AgentCall::Create {
                    title: title.into(),
                    agent,
                },
            ),
            StoreBackend::Local(local) => local.create(title, agent),
        }
    }

    pub fn list(&self) -> Result<Vec<AgentThread>> {
        match &self.backend {
            StoreBackend::Hosted(transport) => transport.call(&self.project, AgentCall::List),
            StoreBackend::Local(local) => local.list_with_mode(ListMode::Recovering),
        }
    }

    /// Read all non-deleted threads WITHOUT running crash-recovery cancellation
    /// or mutating disk state. Used by live SSH refreshes and Retry Save so
    /// completed unsaved replies (including Explore proposals) are never
    /// prematurely classified as abandoned and cancelled.
    pub fn list_readonly(&self) -> Result<Vec<AgentThread>> {
        match &self.backend {
            StoreBackend::Hosted(transport) => {
                transport.call(&self.project, AgentCall::ListReadOnly)
            }
            StoreBackend::Local(local) => local.list_with_mode(ListMode::ReadOnly),
        }
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<AgentThread> {
        match &self.backend {
            StoreBackend::Hosted(transport) => transport.call(
                &self.project,
                AgentCall::Rename {
                    thread: id.into(),
                    title: title.into(),
                },
            ),
            StoreBackend::Local(local) => local.rename(id, title),
        }
    }

    pub fn delete(&self, id: &str) -> Result<AgentThread> {
        match &self.backend {
            StoreBackend::Hosted(transport) => {
                transport.call(&self.project, AgentCall::Delete { thread: id.into() })
            }
            StoreBackend::Local(local) => local.delete(id),
        }
    }

    pub fn read_saved(&self, id: &str) -> Result<AgentThread> {
        match &self.backend {
            StoreBackend::Hosted(transport) => {
                transport.call(&self.project, AgentCall::Read { thread: id.into() })
            }
            StoreBackend::Local(local) => local.read_saved(id),
        }
    }

    pub fn has_unprotected_replies(&self) -> bool {
        match &self.backend {
            StoreBackend::Hosted(_) => false,
            StoreBackend::Local(local) => local.recovery.has_unprotected(),
        }
    }

    pub fn unprotected_replies(&self) -> Vec<String> {
        match &self.backend {
            StoreBackend::Hosted(_) => Vec::new(),
            StoreBackend::Local(local) => local.recovery.unprotected_replies(),
        }
    }

    pub fn protect_replies(&self) -> Result<()> {
        match &self.backend {
            StoreBackend::Hosted(_) => Ok(()),
            StoreBackend::Local(local) => local.protect_replies(),
        }
    }

    pub fn persist_recovered_reply(&self, reply: RecoveredReply) -> Result<AgentThread> {
        match &self.backend {
            StoreBackend::Hosted(transport) => {
                transport.call(&self.project, AgentCall::RecoverReply { reply })
            }
            StoreBackend::Local(local) => local.persist_recovered_reply(reply),
        }
    }

    pub fn is_turn_live(&self, thread_id: &str, turn: Uuid) -> Result<bool> {
        match &self.backend {
            StoreBackend::Hosted(transport) => transport.call(
                &self.project,
                AgentCall::TurnLive {
                    thread: thread_id.into(),
                    turn,
                },
            ),
            StoreBackend::Local(local) => local.is_turn_live(thread_id, turn),
        }
    }

    pub fn read_latest(&self, id: &str) -> Result<AgentThread> {
        match &self.backend {
            StoreBackend::Hosted(transport) => {
                transport.call(&self.project, AgentCall::Read { thread: id.into() })
            }
            StoreBackend::Local(local) => local.read_latest_with_hooks(id, true, &mut NoopHooks),
        }
    }

    pub(super) fn lock(&self, id: &str) -> Result<ThreadLease> {
        self.local().lock(id)
    }

    pub(super) fn read_locked(&self, id: &str) -> Result<AgentThread> {
        self.local().read_locked(id)
    }

    pub(super) fn preserve_reply(
        &self,
        row: AgentThread,
        lease: &mut Option<ThreadLease>,
    ) -> super::HistoryWarning {
        self.local().preserve_reply(row, lease)
    }

    pub(super) fn save(&self, row: &AgentThread) -> Result<()> {
        self.local().save(row)
    }
}

impl LocalThreadStore {
    fn create(&self, title: &str, agent: AdapterConfig) -> Result<AgentThread> {
        ensure!(!title.trim().is_empty(), UserError("Enter a thread name."));
        let record = AgentThread::empty(Uuid::new_v4().to_string(), title.trim(), agent);
        self.save(&record)?;
        Ok(record)
    }

    fn list_with_mode(&self, mode: ListMode) -> Result<Vec<AgentThread>> {
        let recovered: BTreeSet<_> = match mode {
            ListMode::Recovering => self
                .recovery
                .thread_ids()
                .unwrap_or_else(|error| {
                    eprintln!("Turbobook cannot list reply recovery: {error:#}");
                    self.recovery.unprotected_ids()
                })
                .into_iter()
                .collect(),
            ListMode::ReadOnly => self
                .recovery
                .thread_ids()
                .context("list reply recovery")?
                .into_iter()
                .collect(),
        };
        let mut ids = recovered.clone();
        let mut tombstoned = BTreeSet::new();
        let mut pending_cancels = Vec::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => Some(entries),
            Err(error) if mode == ListMode::Recovering && !recovered.is_empty() => {
                eprintln!("Turbobook cannot list ordinary thread history: {error}");
                None
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(entries) = entries {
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
                    Some("cancel") if mode == ListMode::Recovering => {
                        pending_cancels.push(path);
                    }
                    _ => {}
                }
            }
        }
        for id in &tombstoned {
            ids.remove(id);
            if mode == ListMode::Recovering {
                self.resume_tombstoned_delete(id);
            }
        }
        for cancel_path in pending_cancels {
            self.retry_cancel_sidecar(&cancel_path);
        }
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            let has_recovery = recovered.contains(&id);
            match mode {
                ListMode::Recovering => match self.open_thread(&id, has_recovery, &mut NoopHooks) {
                    Ok(row) => rows.push(row),
                    Err(error) => eprintln!("Turbobook thread history {id}: {error:#}"),
                },
                ListMode::ReadOnly => {
                    match self.read_latest_with_hooks(&id, has_recovery, &mut NoopHooks) {
                        Ok(row) => rows.push(row),
                        Err(error) if is_missing(&error) => {}
                        Err(error) => {
                            return Err(error).with_context(|| format!("read thread history {id}"));
                        }
                    }
                }
            }
        }
        rows.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
        Ok(rows)
    }

    fn rename(&self, id: &str, title: &str) -> Result<AgentThread> {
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

    fn delete(&self, id: &str) -> Result<AgentThread> {
        let _lease = self.lock(id)?;
        let tombstone = self.tombstone_path(id)?;
        let row = if tombstone.try_exists()? {
            serde_json::from_slice::<AgentThread>(&fs::read(&tombstone)?)
                .context("read thread deletion tombstone")?
        } else {
            // Inspect event logs strictly BEFORE committing deletion so unreadable
            // event logs abort cleanly without cancelling completed work.
            let row = self.read_for_delete(id)?;
            // Commit an fsynced deletion tombstone (+ parent dir sync) BEFORE removing
            // recovery backups, primary history, or event logs.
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
                if let Ok(path) = events_path_in(&self.events_dir, &turn.id) {
                    remove_if_present(&path)?;
                }
                if let Ok(done) = done_marker_path_in(&self.events_dir, &turn.id) {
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
        let _lease = ThreadLease::new(lease);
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

    fn lock(&self, id: &str) -> Result<ThreadLease> {
        self.retry_unprotected(id)?;
        let lease = self.lease(id)?;
        match lease.try_lock() {
            Ok(()) => Ok(ThreadLease::new(lease)),
            Err(fs::TryLockError::WouldBlock) => {
                Err(UserError("Wait for the reply to finish in the other window.").into())
            }
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn lease(&self, id: &str) -> Result<File> {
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

    fn read_saved(&self, id: &str) -> Result<AgentThread> {
        match self.read_primary(id)? {
            PrimaryRead::Present(row) => Ok(row),
            PrimaryRead::Deleted => Err(thread_deleted_error()),
            PrimaryRead::Missing => {
                Err(std::io::Error::new(ErrorKind::NotFound, "thread history was not found").into())
            }
        }
    }

    fn open_thread(
        &self,
        id: &str,
        check_recovery: bool,
        hooks: &mut impl StorageHooks,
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
        hooks.after_recovery_load()?;
        let mut row = self.display_thread(id, copy.as_deref())?;
        let recovered_events = match self.recover_from_events(&mut row) {
            Ok(recovered) => recovered,
            Err(error) => {
                // Transient I/O read errors must retain the Running record so
                // recovery retries later without cancelling or failing the turn.
                eprintln!("Turbobook agent event recovery: {error}");
                hooks.on_event_log_error()?;
                self.ensure_not_deleted_for_display(id, copy.is_some(), hooks)?;
                return Ok(row);
            }
        };
        hooks.before_repair()?;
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
                        let _lease = ThreadLease::new(lease);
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
        self.ensure_not_deleted_for_display(id, copy.is_some(), hooks)?;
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
        hooks: &mut impl StorageHooks,
    ) -> Result<()> {
        if self.is_tombstoned(id)? {
            return Err(thread_deleted_error());
        }
        if self.primary_missing(id) {
            hooks.after_display_primary_check()?;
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

    fn available_copy(&self, id: &str) -> Result<Option<Arc<AgentThread>>> {
        self.available_copy_inner(id, true)
    }

    fn available_copy_for_mutation(&self, id: &str) -> Result<Option<Arc<AgentThread>>> {
        self.available_copy_inner(id, false)
    }

    fn available_copy_inner(
        &self,
        id: &str,
        allow_permission_denied: bool,
    ) -> Result<Option<Arc<AgentThread>>> {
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
                // Rebuild from recovery snapshot ONLY when no deletion tombstone was
                // committed and the recovery copy was not cleared by a concurrent delete.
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

    fn read_locked(&self, id: &str) -> Result<AgentThread> {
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
        let Some(recovered) = recover_turn_from_log(&self.events_dir, &turn.id)? else {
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

    fn prune_finished_events(&self, row: &AgentThread, grace: Duration) {
        if self.events_dir.as_os_str().is_empty() {
            return;
        }
        for turn in &row.turns {
            if turn.running() {
                continue;
            }
            let Ok(path) = events_path_in(&self.events_dir, &turn.id) else {
                continue;
            };
            if log_finished_for_at_least(&self.events_dir, &turn.id, grace) {
                let _ = remove_if_present(&path);
                if let Ok(done) = done_marker_path_in(&self.events_dir, &turn.id) {
                    let _ = remove_if_present(&done);
                }
            }
        }
    }

    fn preserve_reply(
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

    fn retry_unprotected(&self, id: &str) -> Result<()> {
        self.recovery.retry(id, |row| self.save(row))
    }

    fn protect_replies(&self) -> Result<()> {
        let mut result = Ok(());
        for id in self.recovery.unprotected_ids() {
            result = result.and(self.retry_unprotected(&id));
        }
        result
    }

    fn persist_recovered_reply(&self, reply: RecoveredReply) -> Result<AgentThread> {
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

    fn is_turn_live(&self, thread_id: &str, turn: Uuid) -> Result<bool> {
        Uuid::parse_str(thread_id).context("invalid local thread ID")?;
        if turn_socket_alive(turn) {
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
                    .read_latest_with_hooks(thread_id, true, &mut NoopHooks)
                    .ok()
                    .and_then(|row| row.turns.last().cloned())
                    .is_some_and(|last| last.id == turn_str && last.running()))
            }
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn read_latest_with_hooks(
        &self,
        id: &str,
        check_recovery: bool,
        hooks: &mut impl StorageHooks,
    ) -> Result<AgentThread> {
        if self.is_tombstoned(id)? {
            return Err(thread_deleted_error());
        }
        let copy = if check_recovery {
            self.recovery.get(id)?
        } else {
            None
        };
        hooks.after_recovery_load()?;
        let mut row = self.with_copy(id, copy.as_deref())?;
        if let Err(error) = self.recover_from_events_inner(&mut row, false) {
            eprintln!("Turbobook agent event recovery: {error}");
        }
        Ok(row)
    }

    fn save(&self, row: &AgentThread) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runtime::{TurnContext, TurnEvent, event_log};
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt as _;

    type HookFn<'a> = Box<dyn FnMut() -> Result<()> + 'a>;

    #[derive(Default)]
    struct TestHooks<'a> {
        after_recovery_load: Option<HookFn<'a>>,
        on_event_log_error: Option<HookFn<'a>>,
        before_repair: Option<HookFn<'a>>,
        after_display_primary_check: Option<HookFn<'a>>,
    }

    impl StorageHooks for TestHooks<'_> {
        fn after_recovery_load(&mut self) -> Result<()> {
            self.after_recovery_load.as_mut().map_or(Ok(()), |f| f())
        }
        fn on_event_log_error(&mut self) -> Result<()> {
            self.on_event_log_error.as_mut().map_or(Ok(()), |f| f())
        }
        fn before_repair(&mut self) -> Result<()> {
            self.before_repair.as_mut().map_or(Ok(()), |f| f())
        }
        fn after_display_primary_check(&mut self) -> Result<()> {
            self.after_display_primary_check
                .as_mut()
                .map_or(Ok(()), |f| f())
        }
    }

    fn test_adapter() -> AdapterConfig {
        AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        }
    }

    fn sample_turn(id: &str, response: &str, status: TurnStatus) -> TurnRecord {
        TurnRecord {
            id: id.into(),
            actor: "agent:test".into(),
            prompt: "prompt".into(),
            response: response.into(),
            inline: false,
            activity: vec![],
            links: vec![],
            context: TurnContext::default(),
            status,
            scope: None,
            pending_cancel: false,
            session: None,
            inherited: false,
            notebook_branch: None,
        }
    }

    fn seed_primary_and_recovery(
        temp: &tempfile::TempDir,
    ) -> Result<(ThreadStore, AgentThread, PathBuf, PathBuf, PathBuf)> {
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = ThreadStore::at(&project, &temp.path().join("state"))?;
        let mut row_a = store.create("Thread", test_adapter())?;
        row_a.turns.push(sample_turn(
            &Uuid::new_v4().to_string(),
            "turn A recovery",
            TurnStatus::Complete,
        ));
        store.local().recovery.write(&row_a)?;
        let mut row_b = row_a.clone();
        row_b.turns.push(sample_turn(
            &Uuid::new_v4().to_string(),
            "turn B primary",
            TurnStatus::Complete,
        ));
        row_b.updated += 1;
        store.save(&row_b)?;
        let sidecar_dir = temp
            .path()
            .join("state/reply-recovery")
            .join(store.local_dir().file_name().unwrap());
        let recovery_file = sidecar_dir.join(format!("{}.json", row_b.id));
        let primary_file = store.local_dir().join(format!("{}.json", row_b.id));
        let tombstone_file = store.local_dir().join(format!("{}.deleted", row_b.id));
        Ok((store, row_b, primary_file, recovery_file, tombstone_file))
    }

    fn restore_files(
        primary: &Path,
        primary_bytes: &[u8],
        recovery: &Path,
        recovery_bytes: &[u8],
    ) -> Result<()> {
        fs::write(primary, primary_bytes)?;
        fs::write(recovery, recovery_bytes)?;
        fs::set_permissions(recovery, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    #[test]
    fn concurrent_deletion_never_resurrects_thread_across_display_strict_and_startup() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let (store, row, primary_file, recovery_file, tombstone_file) =
            seed_primary_and_recovery(&temp)?;
        let primary_bytes = fs::read(&primary_file)?;
        let recovery_bytes = fs::read(&recovery_file)?;
        let local = store.local();

        // 1. Tombstone committed (with or without primary removed) between recovery load and
        // primary read blocks recovery fallback in both strict and display readers.
        for remove_primary in [false, true] {
            let err = local
                .read_latest_with_hooks(
                    &row.id,
                    true,
                    &mut TestHooks {
                        after_recovery_load: Some(Box::new(|| {
                            fs::write(&tombstone_file, &primary_bytes)?;
                            if remove_primary {
                                fs::remove_file(&primary_file)?;
                            }
                            Ok(())
                        })),
                        ..Default::default()
                    },
                )
                .expect_err("committed tombstone must block recovery fallback");
            assert!(is_deleted(&err));
            fs::remove_file(&tombstone_file)?;
            if remove_primary {
                fs::write(&primary_file, &primary_bytes)?;
            }
        }

        // 2. Full deletion completing between recovery load and primary read fails as deleted
        // across display, strict read_latest, and startup open_thread.
        for mode in ["display", "strict", "open"] {
            restore_files(
                &primary_file,
                &primary_bytes,
                &recovery_file,
                &recovery_bytes,
            )?;
            let err = match mode {
                "display" => {
                    let copy = local.available_copy(&row.id)?;
                    store.delete(&row.id)?;
                    local
                        .display_thread(&row.id, copy.as_deref())
                        .expect_err("display_thread must not fall back after complete deletion")
                }
                "strict" => local
                    .read_latest_with_hooks(
                        &row.id,
                        true,
                        &mut TestHooks {
                            after_recovery_load: Some(Box::new(|| {
                                store.delete(&row.id)?;
                                Ok(())
                            })),
                            ..Default::default()
                        },
                    )
                    .expect_err("read_latest must not resurrect after complete deletion"),
                _ => local
                    .open_thread(
                        &row.id,
                        true,
                        &mut TestHooks {
                            after_recovery_load: Some(Box::new(|| {
                                store.delete(&row.id)?;
                                Ok(())
                            })),
                            ..Default::default()
                        },
                    )
                    .expect_err("open_thread must not resurrect after complete deletion"),
            };
            assert!(
                is_deleted(&err),
                "mode {mode} returned non-deleted: {err:#}"
            );
            assert!(is_deleted(&err.context("outer")));
        }

        // 3. Startup open_thread when deletion lock + tombstone are held before repair().
        restore_files(
            &primary_file,
            &primary_bytes,
            &recovery_file,
            &recovery_bytes,
        )?;
        let held_lock = RefCell::new(None);
        let held_err = local
            .open_thread(
                &row.id,
                true,
                &mut TestHooks {
                    before_repair: Some(Box::new(|| {
                        *held_lock.borrow_mut() = Some(store.lock(&row.id)?);
                        fs::write(&tombstone_file, &primary_bytes)?;
                        Ok(())
                    })),
                    ..Default::default()
                },
            )
            .expect_err("open_thread must not return thread while deletion lock + tombstone held");
        assert!(is_deleted(&held_err));
        held_lock.borrow_mut().take();
        fs::remove_file(&tombstone_file)?;

        // 4. Primary-only thread (no recovery copy) deleted before repair or on event-log error.
        let mut primary_only = store.create("Primary Only", test_adapter())?;
        let turn_id = Uuid::new_v4().to_string();
        primary_only
            .turns
            .push(sample_turn(&turn_id, "done", TurnStatus::Complete));
        store.save(&primary_only)?;
        let primary_only_file = store.local_dir().join(format!("{}.json", primary_only.id));
        let primary_only_bytes = fs::read(&primary_only_file)?;

        for check_recovery in [false, true] {
            fs::write(&primary_only_file, &primary_only_bytes)?;
            let err = local
                .open_thread(
                    &primary_only.id,
                    check_recovery,
                    &mut TestHooks {
                        before_repair: Some(Box::new(|| {
                            store.delete(&primary_only.id)?;
                            Ok(())
                        })),
                        ..Default::default()
                    },
                )
                .expect_err("deleted primary-only thread must not reappear on startup");
            assert!(is_deleted(&err));
        }

        if unsafe { libc::geteuid() } != 0 {
            let mut running: AgentThread = serde_json::from_slice(&primary_only_bytes)?;
            running.turns[0].status = TurnStatus::Running;
            store.save(&running)?;
            let events_dir = temp.path().join("state/agent-events");
            crate::storage::private_dir(&events_dir)?;
            let log_path = event_log::events_path_in(&events_dir, &turn_id)?;
            write_private_durable(
                &log_path,
                &crate::client::encode(&TurnEvent::Finished(TurnStatus::Complete))?,
            )?;
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o000))?;
            let err = local
                .open_thread(
                    &primary_only.id,
                    false,
                    &mut TestHooks {
                        on_event_log_error: Some(Box::new(|| {
                            let _ =
                                fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600));
                            store.delete(&primary_only.id)?;
                            Ok(())
                        })),
                        ..Default::default()
                    },
                )
                .expect_err("early event-log error path must check deletion");
            let _ = fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600));
            assert!(is_deleted(&err));
        }

        // 5. Genuine absence of primary (no tombstone, recovery copy intact) allows fallback.
        fs::remove_file(&primary_file)?;
        fs::write(&recovery_file, &recovery_bytes)?;
        fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
        let fallback = store.read_latest(&row.id)?;
        assert_eq!(fallback.turns.len(), 1);
        assert_eq!(fallback.turns[0].response, "turn A recovery");
        Ok(())
    }

    #[test]
    fn concurrent_recovery_promotion_during_startup_does_not_hide_valid_thread() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (store, row, primary_file, recovery_file, tombstone_file) =
            seed_primary_and_recovery(&temp)?;
        let recovery_bytes = fs::read(&recovery_file)?;
        let local = store.local();
        let held_lock = RefCell::new(None);

        // 1. Recovery copy promoted to primary right between first primary-missing check and
        // recovery.is_present(): startup rechecks primary and returns the valid thread.
        fs::remove_file(&primary_file)?;
        let opened = local.open_thread(
            &row.id,
            true,
            &mut TestHooks {
                before_repair: Some(Box::new(|| {
                    *held_lock.borrow_mut() = Some(store.lock(&row.id)?);
                    Ok(())
                })),
                after_display_primary_check: Some(Box::new(|| {
                    let promoted = store.read_locked(&row.id)?;
                    assert_eq!(promoted.id, row.id);
                    assert!(primary_file.exists());
                    assert!(!recovery_file.exists());
                    held_lock.borrow_mut().take();
                    Ok(())
                })),
                ..Default::default()
            },
        )?;
        assert_eq!(opened.id, row.id);
        assert_eq!(opened.turns[0].status, TurnStatus::Complete);

        // 2. Deletion tombstone written after promotion still reports deletion.
        fs::remove_file(&primary_file)?;
        fs::write(&recovery_file, &recovery_bytes)?;
        fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
        let tomb_err = local
            .open_thread(
                &row.id,
                true,
                &mut TestHooks {
                    before_repair: Some(Box::new(|| {
                        *held_lock.borrow_mut() = Some(store.lock(&row.id)?);
                        Ok(())
                    })),
                    after_display_primary_check: Some(Box::new(|| {
                        let promoted = store.read_locked(&row.id)?;
                        fs::write(&tombstone_file, serde_json::to_vec(&promoted)?)?;
                        held_lock.borrow_mut().take();
                        Ok(())
                    })),
                    ..Default::default()
                },
            )
            .expect_err("tombstone written after promotion must still report deletion");
        assert!(is_deleted(&tomb_err));
        fs::remove_file(&tombstone_file)?;

        // 3. Concurrent deletion removing recovery while primary stays missing reports deletion.
        fs::remove_file(&primary_file)?;
        fs::write(&recovery_file, &recovery_bytes)?;
        fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
        let del_err = local
            .open_thread(
                &row.id,
                true,
                &mut TestHooks {
                    before_repair: Some(Box::new(|| {
                        *held_lock.borrow_mut() = Some(store.lock(&row.id)?);
                        Ok(())
                    })),
                    after_display_primary_check: Some(Box::new(|| {
                        held_lock.borrow_mut().take();
                        store.delete(&row.id)?;
                        Ok(())
                    })),
                    ..Default::default()
                },
            )
            .expect_err("concurrent deletion clearing recovery must report deletion");
        assert!(is_deleted(&del_err));
        Ok(())
    }
}
