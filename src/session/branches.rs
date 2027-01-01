//! Private branch state belongs to the server. The shared document contains only cells.
use super::*;
use crate::{
    branches::{BranchInfo, BranchRequest, BranchState, CheckpointInfo, Comparison},
    client,
    colab::KernelBackend,
    ipc,
    worker::CheckpointCommand,
};
use serde::{Deserialize, Serialize};
use std::{fs::File, os::unix::ffi::OsStrExt};

mod changes;
pub(in crate::session) mod checkpoints;
mod compare;
mod deletion;
mod queue;
pub(in crate::session) use checkpoints::{
    DeferredBranchOp, PendingCapture, PendingReconnectCheckpoint, ReconnectWorkerOutcome,
};
use compare::peer_snapshot;
pub(super) use deletion::DeletionTarget;

const DEFAULT_BUDGET: u64 = 5 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PendingOpKind {
    Downloading,
    Deleting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DeletePhase {
    Tentative,
    Unresolved,
    RemoteDeleted,
}

impl DeletePhase {
    fn from_confirmed(remote_delete_confirmed: bool) -> Self {
        if remote_delete_confirmed {
            Self::RemoteDeleted
        } else {
            Self::Unresolved
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PendingPointOpWire {
    kind: PendingOpKind,
    session: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unresolved: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    remote_deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    op_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PendingPointOpWire", into = "PendingPointOpWire")]
enum PendingPointOpState {
    Downloading {
        session: String,
        op_id: Option<String>,
    },
    Deleting {
        session: String,
        op_id: Option<String>,
        phase: DeletePhase,
    },
}

impl From<PendingPointOpState> for PendingPointOpWire {
    fn from(state: PendingPointOpState) -> Self {
        match state {
            PendingPointOpState::Downloading { session, op_id } => Self {
                kind: PendingOpKind::Downloading,
                session,
                unresolved: false,
                remote_deleted: false,
                op_id,
            },
            PendingPointOpState::Deleting {
                session,
                op_id,
                phase,
            } => Self {
                kind: PendingOpKind::Deleting,
                session,
                unresolved: matches!(phase, DeletePhase::Unresolved | DeletePhase::RemoteDeleted),
                remote_deleted: matches!(phase, DeletePhase::RemoteDeleted),
                op_id,
            },
        }
    }
}

impl From<PendingPointOpWire> for PendingPointOpState {
    fn from(wire: PendingPointOpWire) -> Self {
        match wire.kind {
            PendingOpKind::Downloading => Self::Downloading {
                session: wire.session,
                op_id: wire.op_id,
            },
            PendingOpKind::Deleting => {
                let phase = if wire.remote_deleted {
                    DeletePhase::RemoteDeleted
                } else if wire.unresolved {
                    DeletePhase::Unresolved
                } else {
                    DeletePhase::Tentative
                };
                Self::Deleting {
                    session: wire.session,
                    op_id: wire.op_id,
                    phase,
                }
            }
        }
    }
}

impl PendingPointOpState {
    fn kind(&self) -> PendingOpKind {
        match self {
            Self::Downloading { .. } => PendingOpKind::Downloading,
            Self::Deleting { .. } => PendingOpKind::Deleting,
        }
    }

    fn session(&self) -> &str {
        match self {
            Self::Downloading { session, .. } | Self::Deleting { session, .. } => session,
        }
    }

    fn op_id(&self) -> Option<&str> {
        match self {
            Self::Downloading { op_id, .. } | Self::Deleting { op_id, .. } => op_id.as_deref(),
        }
    }

    fn is_unresolved_delete(&self) -> bool {
        matches!(
            self,
            Self::Deleting {
                phase: DeletePhase::Unresolved | DeletePhase::RemoteDeleted,
                ..
            }
        )
    }

    fn is_remote_deleted(&self) -> bool {
        matches!(
            self,
            Self::Deleting {
                phase: DeletePhase::RemoteDeleted,
                ..
            }
        )
    }
}

#[derive(Clone, Debug)]
struct DeferredConfirmedDelete {
    op_id: Option<String>,
    notice: Option<String>,
}

#[derive(Clone, Debug)]
struct DeferredBranchFinish {
    run_id: String,
    compute: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActivePointOp {
    kind: PendingOpKind,
    op_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Point {
    info: CheckpointInfo,
    manifest: String,
    context_hash: String,
    parent_hash: String,
    backend: KernelBackend,
    python: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_op: Option<PendingPointOpState>,
}

fn session_socket_alive(session_root: &Path, session_id: &str) -> bool {
    ipc::is_session_alive(session_root, session_id)
}

impl Point {
    fn is_unresolved_delete(&self) -> bool {
        self.pending_op
            .as_ref()
            .is_some_and(PendingPointOpState::is_unresolved_delete)
    }

    fn is_remote_deleted(&self) -> bool {
        self.pending_op
            .as_ref()
            .is_some_and(PendingPointOpState::is_remote_deleted)
    }

    /// Monotonically advance `pending_op` to at least `target_phase` (`Tentative` -> `Unresolved`
    /// -> `RemoteDeleted`) without ever overwriting another session's/op's `session` or `op_id`
    /// or clobbering an active `Downloading` reservation. Returns `true` if `self.pending_op` changed.
    fn promote_delete_phase(
        &mut self,
        target_phase: DeletePhase,
        fallback_session: &str,
        fallback_op_id: Option<&str>,
    ) -> bool {
        match self.pending_op.as_mut() {
            Some(PendingPointOpState::Deleting { phase, .. }) => {
                if *phase < target_phase {
                    *phase = target_phase;
                    true
                } else {
                    false
                }
            }
            None => {
                self.pending_op = Some(PendingPointOpState::Deleting {
                    session: fallback_session.to_owned(),
                    op_id: fallback_op_id.map(str::to_owned),
                    phase: target_phase,
                });
                true
            }
            Some(PendingPointOpState::Downloading { .. }) => false,
        }
    }

    /// Record confirmed remote deletion without ever overwriting another session's/op's
    /// `session` or `op_id`. Returns `true` if `self.pending_op` changed.
    fn mark_remote_deleted(
        &mut self,
        fallback_session: &str,
        fallback_op_id: Option<&str>,
    ) -> bool {
        self.promote_delete_phase(DeletePhase::RemoteDeleted, fallback_session, fallback_op_id)
    }

    fn owns_pending_op(&self, kind: PendingOpKind, session_id: &str, op_id: Option<&str>) -> bool {
        self.pending_op.as_ref().is_some_and(|op| {
            op.kind() == kind && op.session() == session_id && op.op_id() == op_id
        })
    }

    fn active_pending_op(
        &self,
        session_root: &Path,
        current_session: Option<&str>,
        active_ops: &HashMap<String, ActivePointOp>,
    ) -> Option<PendingOpKind> {
        let op = self.pending_op.as_ref()?;
        if op.is_unresolved_delete() {
            return Some(PendingOpKind::Deleting);
        }
        let alive = if current_session == Some(op.session()) {
            active_ops.get(&self.info.id).is_some_and(|active| {
                active.kind == op.kind() && active.op_id.as_deref() == op.op_id()
            })
        } else {
            session_socket_alive(session_root, op.session())
        };
        alive.then_some(op.kind())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Node {
    info: BranchInfo,
    marks: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    local_copy: Option<String>,
}

impl Node {
    fn new(info: BranchInfo) -> Self {
        Self {
            info,
            marks: BTreeMap::new(),
            local_copy: None,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Family {
    nodes: Vec<Node>,
    points: Vec<Point>,
}

impl Family {
    fn node(&self, id: &str) -> Result<&Node> {
        self.nodes
            .iter()
            .find(|n| n.info.id == id)
            .context("Branch no longer exists.")
    }
    fn node_mut(&mut self, id: &str) -> Result<&mut Node> {
        self.nodes
            .iter_mut()
            .find(|n| n.info.id == id)
            .context("Branch no longer exists.")
    }
    fn point(&self, id: &str) -> Result<&Point> {
        self.points
            .iter()
            .find(|p| p.info.id == id)
            .context("Checkpoint no longer exists.")
    }
    fn inputs(&self, id: &str) -> Result<&Point> {
        let initial = self
            .node(id)?
            .info
            .checkpoint
            .as_deref()
            .context("The original notebook has no starting checkpoint.")?;
        self.points
            .iter()
            .rev()
            .find(|p| p.info.branch == id)
            .map_or_else(|| self.point(initial), Ok)
    }
    fn removable(&self, id: &str) -> Result<()> {
        ensure!(
            !self
                .nodes
                .iter()
                .any(|n| n.info.parent.as_deref() == Some(id)),
            "Remove nested branches first."
        );
        ensure!(
            !self.points.iter().any(|p| p.info.branch == id),
            "Delete the branch's checkpoints first."
        );
        Ok(())
    }

    fn child_path(&self, parent: &str, id: &str) -> Result<&Path> {
        let info = &self.node(id)?.info;
        ensure!(
            info.parent.as_deref() == Some(parent) && executions::valid_id(id),
            "Only the immediate parent can close or delete this branch."
        );
        info.path.as_deref().context("Missing private branch file.")
    }

    fn bytes(
        &self,
        session_root: &Path,
        current_session: Option<&str>,
        active_ops: &HashMap<String, ActivePointOp>,
    ) -> u64 {
        self.points
            .iter()
            .map(|p| {
                let extra_copy = p.info.downloaded
                    || p.active_pending_op(session_root, current_session, active_ops)
                        == Some(PendingOpKind::Downloading);
                p.info.size_bytes * (1 + u64::from(extra_copy))
            })
            .sum()
    }
}

struct Preview {
    token: String,
    actor: String,
    parent_version: NotebookVersion,
    child: String,
    child_version: NotebookVersion,
    cells: Vec<String>,
}

#[derive(PartialEq, Eq)]
enum NotebookVersion {
    Open {
        session: String,
        revision: u64,
        variables: u64,
    },
    Closed(String),
}

#[derive(Default)]
struct DeferredCatalogQueue {
    unresolved_deletes: HashSet<String>,
    confirmed_deletes: HashMap<String, DeferredConfirmedDelete>,
    download_clears: HashSet<(String, Option<String>)>,
    download_cleanups: HashSet<(String, Option<String>)>,
    delete_clears: HashSet<(String, Option<String>)>,
    unsent_delete_clears: Vec<(String, String)>,
    restore_status: Option<bool>,
    finish: Option<DeferredBranchFinish>,
}

impl DeferredCatalogQueue {
    fn is_empty(&self) -> bool {
        self.unresolved_deletes.is_empty() && !self.has_pending_reconciliation()
    }

    fn has_pending_reconciliation(&self) -> bool {
        !self.confirmed_deletes.is_empty()
            || !self.download_clears.is_empty()
            || !self.download_cleanups.is_empty()
            || !self.delete_clears.is_empty()
            || !self.unsent_delete_clears.is_empty()
            || self.restore_status.is_some()
            || self.finish.is_some()
    }

    fn clear_download_entries(&mut self, id: &str, op_id: Option<&str>) {
        let key = (id.to_owned(), op_id.map(str::to_owned));
        self.download_clears.remove(&key);
        self.download_cleanups.remove(&key);
    }

    fn clear_download_cleanups_for(&mut self, id: &str) {
        self.download_cleanups.retain(|(cp, _)| cp != id);
    }

    fn clear_download_clear(&mut self, id: &str, op_id: Option<&str>) {
        self.download_clears
            .remove(&(id.to_owned(), op_id.map(str::to_owned)));
    }

    fn clear_delete_rollback_entries(&mut self, id: &str, op_id: Option<&str>) {
        self.delete_clears
            .remove(&(id.to_owned(), op_id.map(str::to_owned)));
        if let Some(oid) = op_id {
            self.unsent_delete_clears
                .retain(|(cp, o)| !(cp == id && o == oid));
        }
    }

    fn defer_unsent_delete_clear(&mut self, id: &str, op_id: Option<&str>) {
        if let Some(oid) = op_id {
            self.delete_clears
                .remove(&(id.to_owned(), Some(oid.to_owned())));
            if !self
                .unsent_delete_clears
                .iter()
                .any(|(cp, o)| cp == id && o == oid)
            {
                self.unsent_delete_clears
                    .push((id.to_owned(), oid.to_owned()));
            }
        } else {
            self.delete_clears.insert((id.to_owned(), None));
        }
    }

    fn defer_delete_clear(&mut self, id: &str, op_id: Option<&str>) {
        self.delete_clears
            .insert((id.to_owned(), op_id.map(str::to_owned)));
    }
}

pub(super) struct Branch {
    dir: PathBuf,
    id: String,
    pub(super) inherited: usize,
    pub(super) backend: KernelBackend,
    pub(super) enabled: bool,
    pub(super) waiting: bool,
    pub(super) last: Option<String>,
    notice: Option<String>,
    changes: Option<changes::CatalogChange>,
    preview: Option<Preview>,
    lease: Option<File>,
    queue_cleanup_pending: bool,
    active_point_ops: HashMap<String, ActivePointOp>,
    deferred: DeferredCatalogQueue,
}

fn key(path: &Path) -> String {
    storage::digest(path.as_os_str().as_bytes())[..32].to_string()
}

fn label(backend: &KernelBackend) -> String {
    backend
        .display_label()
        .unwrap_or_else(|| "Local Python".into())
}

fn digest_inputs(cells: &[Cell], version: &NotebookVersion) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    // The same saved cells can be open in a different runtime with no live inputs.
    let runtime = match version {
        NotebookVersion::Open {
            session, variables, ..
        } => Some((session, variables)),
        NotebookVersion::Closed(_) => None,
    };
    serde_json::to_writer(&mut hash, &runtime)?;
    for cell in cells {
        serde_json::to_writer(
            &mut hash,
            &(
                &cell.id,
                cell.revision,
                cell.kind,
                &cell.source,
                &cell.sql_connection,
                &cell.sql_into,
                cell.result_revision,
                cell.exec_count,
                cell.exec_ms,
            ),
        )?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

impl Branch {
    pub(super) fn load(
        config: &Config,
        notebook: &Notebook,
        revisions: &HashMap<String, u64>,
        recovery_pending: bool,
    ) -> Result<Self> {
        #[cfg(test)]
        let root = config.root.join("branches");
        #[cfg(not(test))]
        let root = {
            let state = storage::state_dir()?;
            fs::create_dir_all(&state)?;
            state.canonicalize()?.join("branches")
        };
        let private = config
            .path
            .as_deref()
            .and_then(|path| path.strip_prefix(&root).ok());
        let (dir, id) = if let Some(relative) = private {
            let parts: Vec<_> = relative.iter().filter_map(|s| s.to_str()).collect();
            ensure!(
                parts.len() == 4
                    && parts[3] == "notebook.tb"
                    && parts[..3].iter().all(|v| executions::valid_id(v)),
                "Invalid private branch location."
            );
            (root.join(parts[0]).join(parts[1]), parts[2].to_string())
        } else {
            let id = config
                .path
                .as_deref()
                .map(key)
                .unwrap_or_else(|| config.id.clone());
            let alias: Option<PathBuf> = storage::read_optional(&root.join(format!("{id}.json")))?;
            let dir = alias.unwrap_or_else(|| root.join(key(&config.cwd)).join(&id));
            let parts = dir
                .strip_prefix(&root)
                .context("Invalid branch store.")?
                .components()
                .collect::<Vec<_>>();
            ensure!(
                parts.len() == 2
                    && parts
                        .iter()
                        .all(|part| part.as_os_str().to_str().is_some_and(executions::valid_id)),
                "Invalid branch store."
            );
            let family = dir
                .file_name()
                .and_then(|v| v.to_str())
                .context("Invalid branch family.")?
                .to_owned();
            (dir, family)
        };
        let enabled = dir.join("family.json").try_exists()?;
        let mut branch = Self {
            dir,
            id,
            inherited: 0,
            backend: KernelBackend::Local,
            enabled,
            waiting: false,
            last: None,
            notice: None,
            changes: None,
            preview: None,
            lease: None,
            queue_cleanup_pending: false,
            active_point_ops: HashMap::new(),
            deferred: DeferredCatalogQueue::default(),
        };
        if !enabled && private.is_none() {
            return Ok(branch);
        }
        let family = branch.read()?;
        let node = family.node(&branch.id)?;
        if private.is_none() && node.info.path != config.path {
            // Save As transferred the family to a different document.
            branch.id = new_id();
            branch.dir = root.join(key(&config.cwd)).join(&branch.id);
            branch.enabled = false;
            return Ok(branch);
        }
        if private.is_some() {
            ensure!(
                node.info.path == config.path && node.info.parent.is_some(),
                "This notebook does not belong to this branch."
            );
            branch.inherited = node.info.inherited;
            let original = family.point(
                node.info
                    .checkpoint
                    .as_deref()
                    .context("Missing branch origin.")?,
            )?;
            let context = branch.context(original)?;
            ensure!(
                branch.inherited == context.cells.len()
                    && notebook.cells.len() >= branch.inherited
                    && notebook.cells.starts_with(&context.cells),
                "Inherited cells changed outside Turbobook. Restore the private branch file."
            );
            let point = family.inputs(&branch.id)?;
            branch.backend = if node.local_copy.as_ref() == Some(&point.info.id) {
                ensure!(
                    point.info.downloaded,
                    "Download this checkpoint before using local Python."
                );
                KernelBackend::Local
            } else {
                point.backend.clone()
            };
            branch.notice = Some(format!(
                "Restore inputs from run {}. Later cells need another run. Files, network and GPU resources can be shared.",
                point.info.run
            ));
        }
        // A deleted cell can return through undo until the session ends, or through recovery.
        if !recovery_pending && node.marks.keys().any(|id| !revisions.contains_key(id)) {
            let _lock = branch.transaction()?;
            let mut family = branch.read()?;
            family
                .node_mut(&branch.id)?
                .marks
                .retain(|id, _| revisions.contains_key(id));
            branch.write(&family)?;
        }
        Ok(branch)
    }

    pub(super) fn child(&self) -> bool {
        self.inherited > 0
    }
    #[cfg(test)]
    pub(super) fn dir_for_test(&self) -> &Path {
        &self.dir
    }
    fn project(&self) -> &Path {
        self.dir.parent().expect("branch project")
    }
    pub(super) fn data(&self) -> PathBuf {
        self.dir.join("data")
    }
    pub(super) fn download_staging_root(
        &self,
        checkpoint_id: &str,
        op_id: &str,
    ) -> Option<PathBuf> {
        let valid_part = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        if !valid_part(checkpoint_id) || !valid_part(op_id) {
            return None;
        }
        Some(
            self.data()
                .join(format!(".downloading-{checkpoint_id}-{op_id}")),
        )
    }
    fn frozen(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.tb"))
    }
    fn context(&self, point: &Point) -> Result<Notebook> {
        let (context, hash) = storage::read_notebook(&self.frozen(&point.info.id))?;
        ensure!(
            hash == point.context_hash,
            "Checkpoint notebook checksum mismatch."
        );
        Ok(context)
    }
    fn read(&self) -> Result<Family> {
        storage::read_optional(&self.dir.join("family.json"))?
            .context("Branch history is unavailable.")
    }
    fn persist(&self, family: &Family) -> Result<()> {
        storage::write_json(&self.dir.join("family.json"), family)
    }
    fn persist_checked(
        &self,
        family: &Family,
    ) -> std::result::Result<(), storage::AtomicWriteError> {
        storage::write_json_checked(&self.dir.join("family.json"), family)
    }
    fn write(&mut self, family: &Family) -> Result<()> {
        self.persist(family)?;
        self.catalog_changed(family);
        Ok(())
    }
    fn write_checked(
        &mut self,
        family: &Family,
    ) -> std::result::Result<(), storage::AtomicWriteError> {
        self.persist_checked(family)?;
        self.catalog_changed(family);
        Ok(())
    }
    fn transaction(&self) -> Result<storage::FileLock> {
        storage::lock_guard(&self.dir.join("family.lock"))
    }
    fn transaction_with_deadline(&self, deadline: Option<Instant>) -> Result<storage::FileLock> {
        match deadline {
            Some(deadline) => {
                storage::lock_guard_with_deadline(&self.dir.join("family.lock"), deadline)
            }
            None => self.transaction(),
        }
    }
    fn budget(&self) -> Result<u64> {
        Ok(storage::read_optional(&self.project().join("budget.json"))?.unwrap_or(DEFAULT_BUDGET))
    }
    fn set_active_point_op(&mut self, id: &str, kind: PendingOpKind, op_id: Option<String>) {
        self.active_point_ops
            .insert(id.to_owned(), ActivePointOp { kind, op_id });
    }
    pub(super) fn clear_active_point_op(&mut self, id: &str) {
        self.active_point_ops.remove(id);
        self.deferred.unresolved_deletes.remove(id);
    }
    fn clear_active_point_op_if_matches(
        &mut self,
        id: &str,
        kind: PendingOpKind,
        op_id: Option<&str>,
    ) {
        let matches = self
            .active_point_ops
            .get(id)
            .is_some_and(|active| active.kind == kind && active.op_id.as_deref() == op_id);
        if matches {
            self.active_point_ops.remove(id);
            if kind == PendingOpKind::Deleting {
                self.deferred.unresolved_deletes.remove(id);
            }
        }
    }
    fn clear_active_point_op_if_not_unresolved(&mut self, id: &str) {
        if !self.deferred.unresolved_deletes.contains(id) {
            self.active_point_ops.remove(id);
        }
    }
    pub(super) fn mark_unresolved_delete(&mut self, id: &str) {
        let existing_op_id = self
            .active_point_ops
            .get(id)
            .filter(|active| active.kind == PendingOpKind::Deleting)
            .and_then(|active| active.op_id.clone());
        self.active_point_ops.insert(
            id.to_owned(),
            ActivePointOp {
                kind: PendingOpKind::Deleting,
                op_id: existing_op_id,
            },
        );
        self.deferred.unresolved_deletes.insert(id.to_owned());
    }
    pub(super) fn defer_download_clear(&mut self, id: &str, op_id: Option<&str>) {
        self.deferred
            .download_clears
            .insert((id.to_owned(), op_id.map(str::to_owned)));
    }
    pub(super) fn defer_download_cleanup(&mut self, id: &str, op_id: Option<&str>) {
        self.deferred
            .download_cleanups
            .insert((id.to_owned(), op_id.map(str::to_owned)));
    }
    pub(super) fn defer_confirmed_delete(
        &mut self,
        id: &str,
        op_id: Option<&str>,
        notice: Option<String>,
    ) {
        self.deferred.confirmed_deletes.insert(
            id.to_owned(),
            DeferredConfirmedDelete {
                op_id: op_id.map(str::to_owned),
                notice,
            },
        );
    }
    pub(super) fn clear_deferred_confirmed_delete(&mut self, id: &str) {
        self.deferred.confirmed_deletes.remove(id);
    }
    pub(super) fn has_deferred_confirmed_delete(&self, id: &str) -> bool {
        self.deferred.confirmed_deletes.contains_key(id)
    }
    pub(super) fn defer_finish(&mut self, run_id: &str, compute: String) {
        self.deferred.finish = Some(DeferredBranchFinish {
            run_id: run_id.to_owned(),
            compute,
        });
    }
    pub(super) fn clear_deferred_finish(&mut self) {
        self.deferred.finish = None;
    }
    pub(super) fn has_pending_deferred_reconciliation(&self) -> bool {
        self.enabled && self.deferred.has_pending_reconciliation()
    }
    #[cfg(test)]
    pub(in crate::session) fn has_deferred_download_clear(&self, id: &str) -> bool {
        self.deferred.download_clears.iter().any(|(cp, _)| cp == id)
    }
    #[cfg(test)]
    pub(in crate::session) fn has_deferred_download_cleanup(&self, id: &str) -> bool {
        self.deferred
            .download_cleanups
            .iter()
            .any(|(cp, _)| cp == id)
    }
    #[cfg(test)]
    pub(in crate::session) fn has_deferred_finish(&self) -> bool {
        self.deferred.finish.is_some()
    }
    fn is_unresolved_delete(&self, id: &str) -> bool {
        self.deferred.unresolved_deletes.contains(id)
    }
    fn remote_capture_cleanups_path(&self) -> PathBuf {
        self.dir.join("remote_capture_cleanups.json")
    }
    fn remote_capture_cleanups_lock_path(&self) -> PathBuf {
        self.dir.join("remote_capture_cleanups.lock")
    }
    pub(super) fn load_remote_capture_cleanups(
        &self,
    ) -> Result<Vec<UnresolvedRemoteCaptureCleanup>> {
        self.load_remote_capture_cleanups_with_deadline(None)
    }
    pub(super) fn load_remote_capture_cleanups_with_deadline(
        &self,
        deadline: Option<Instant>,
    ) -> Result<Vec<UnresolvedRemoteCaptureCleanup>> {
        let path = self.remote_capture_cleanups_path();
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        let lock_path = self.remote_capture_cleanups_lock_path();
        let _lock = match deadline {
            Some(d) => storage::lock_guard_with_deadline(&lock_path, d)?,
            None => storage::lock_guard(&lock_path)?,
        };
        let mut entries: Vec<UnresolvedRemoteCaptureCleanup> =
            storage::read_optional(&path)?.unwrap_or_default();
        for entry in &mut entries {
            entry.runtime_name = crate::colab::normalize_runtime_name(&entry.runtime_name);
        }
        Ok(entries)
    }
    #[cfg(test)]
    pub(super) fn upsert_remote_capture_cleanups(
        &self,
        entries: &[UnresolvedRemoteCaptureCleanup],
    ) -> Result<()> {
        self.upsert_remote_capture_cleanups_with_deadline(entries, None)
    }
    pub(super) fn upsert_remote_capture_cleanups_with_deadline(
        &self,
        entries: &[UnresolvedRemoteCaptureCleanup],
        deadline: Option<Instant>,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        if let Some(root) = self.project().parent() {
            if let Some(state) = root.parent() {
                fs::create_dir_all(state)?;
            }
            storage::private_dir(root)?;
        }
        storage::private_dir(self.project())?;
        storage::private_dir(&self.dir)?;
        let path = self.remote_capture_cleanups_path();
        let lock_path = self.remote_capture_cleanups_lock_path();
        let _lock = match deadline {
            Some(d) => storage::lock_guard_with_deadline(&lock_path, d)?,
            None => storage::lock_guard(&lock_path)?,
        };
        let mut stored: Vec<UnresolvedRemoteCaptureCleanup> =
            storage::read_optional(&path)?.unwrap_or_default();
        for entry in entries {
            let normalized = UnresolvedRemoteCaptureCleanup {
                checkpoint_id: entry.checkpoint_id.clone(),
                runtime_name: crate::colab::normalize_runtime_name(&entry.runtime_name),
                manifest_sha256: entry.manifest_sha256.clone(),
            };
            if let Some(existing) = stored
                .iter_mut()
                .find(|item| item.checkpoint_id == normalized.checkpoint_id)
            {
                *existing = normalized;
            } else {
                stored.push(normalized);
            }
        }
        storage::write_json(&path, &stored)
    }
    #[cfg(test)]
    pub(super) fn remove_remote_capture_cleanup(
        &self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) -> Result<()> {
        self.remove_remote_capture_cleanups_with_deadline(
            &[(
                checkpoint_id.to_owned(),
                runtime_name.to_owned(),
                manifest_sha256.to_owned(),
            )],
            None,
        )
    }
    pub(super) fn remove_remote_capture_cleanups_with_deadline(
        &self,
        removals: &[(String, String, String)],
        deadline: Option<Instant>,
    ) -> Result<()> {
        if removals.is_empty() {
            return Ok(());
        }
        let path = self.remote_capture_cleanups_path();
        let lock_path = self.remote_capture_cleanups_lock_path();
        let _lock = match deadline {
            Some(d) => storage::lock_guard_with_deadline(&lock_path, d)?,
            None => storage::lock_guard(&lock_path)?,
        };
        if !path.try_exists()? {
            return Ok(());
        }
        let normalized_removals: HashSet<(String, String, String)> = removals
            .iter()
            .map(|(cp, rt, sha)| {
                (
                    cp.clone(),
                    crate::colab::normalize_runtime_name(rt),
                    sha.clone(),
                )
            })
            .collect();
        let mut stored: Vec<UnresolvedRemoteCaptureCleanup> =
            storage::read_optional(&path)?.unwrap_or_default();
        let before = stored.len();
        stored.retain(|item| {
            let key = (
                item.checkpoint_id.clone(),
                crate::colab::normalize_runtime_name(&item.runtime_name),
                item.manifest_sha256.clone(),
            );
            !normalized_removals.contains(&key)
        });
        if stored.len() == before {
            return Ok(());
        }
        if stored.is_empty() {
            storage::remove(&path)
        } else {
            storage::write_json(&path, &stored)
        }
    }
    /// Persist any queued unresolved deletes, deferred confirmed deletes, deferred download
    /// pending-op clears/cleanups, deferred run finish metadata, or deferred child availability
    /// updates to `family.json` as soon as catalog access succeeds.
    pub(super) fn reconcile_deferred_ops(
        &mut self,
        session_id: &str,
        deadline: Option<Instant>,
    ) -> Result<()> {
        if !self.enabled || self.deferred.is_empty() {
            return Ok(());
        }
        let _lock = match self.transaction_with_deadline(deadline) {
            Ok(lock) => lock,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::TimedOut) =>
            {
                return Err(error);
            }
            Err(_) => return Ok(()),
        };
        let Ok(mut family) = self.read() else {
            return Ok(());
        };
        let mut changed = false;
        let mut removed_ids = Vec::new();
        let mut completed_confirmed_deletes = Vec::new();
        let mut handed_off_confirmed_deletes = Vec::new();
        let mut applied_notice: Option<String> = None;

        // 1. Reconcile deferred confirmed remote deletions idempotently under `family.lock`
        //    without ever stripping or overwriting another session's/op's reservation!
        let confirmed_entries: Vec<(String, DeferredConfirmedDelete)> = self
            .deferred
            .confirmed_deletes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (id, deferred) in confirmed_entries {
            let Some(idx) = family.points.iter().position(|p| p.info.id == id) else {
                completed_confirmed_deletes.push(id.clone());
                removed_ids.push(id);
                continue;
            };
            if family.points[idx].info.branch != self.id {
                completed_confirmed_deletes.push(id);
                continue;
            }
            let owned_by_other_delete = family.points[idx].pending_op.as_ref().is_some_and(|op| {
                op.kind() == PendingOpKind::Deleting
                    && (op.session() != session_id || op.op_id() != deferred.op_id.as_deref())
            });
            let owned_by_other_kind = family.points[idx]
                .pending_op
                .as_ref()
                .is_some_and(|op| op.kind() != PendingOpKind::Deleting);
            if owned_by_other_delete {
                if family.points[idx].mark_remote_deleted(session_id, deferred.op_id.as_deref()) {
                    changed = true;
                }
                handed_off_confirmed_deletes.push((id, deferred.op_id));
                continue;
            }
            if owned_by_other_kind {
                completed_confirmed_deletes.push(id);
                continue;
            }
            if family.points[idx].info.pinned
                || family
                    .nodes
                    .iter()
                    .any(|n| n.info.checkpoint.as_deref() == Some(id.as_str()))
            {
                if family.points[idx].mark_remote_deleted(session_id, deferred.op_id.as_deref()) {
                    changed = true;
                }
                completed_confirmed_deletes.push(id);
                continue;
            }
            let data_dir = self.data().join(&id);
            let data_removed = match fs::remove_dir_all(&data_dir) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::NotFound => true,
                Err(_) => false,
            };
            let frozen_removed = data_removed && storage::remove(&self.frozen(&id)).is_ok();
            if data_removed && frozen_removed {
                family.points.remove(idx);
                changed = true;
                if let Some(notice) = deferred.notice {
                    applied_notice = Some(notice);
                }
                completed_confirmed_deletes.push(id.clone());
                removed_ids.push(id);
            } else {
                if family.points[idx].mark_remote_deleted(session_id, deferred.op_id.as_deref()) {
                    changed = true;
                }
                if !data_dir.exists() && family.points[idx].info.downloaded {
                    family.points[idx].info.downloaded = false;
                    changed = true;
                }
                completed_confirmed_deletes.push(id);
            }
        }

        for id in &self.deferred.unresolved_deletes {
            if removed_ids.contains(id)
                || handed_off_confirmed_deletes.iter().any(|(cp, _)| cp == id)
            {
                continue;
            }
            if let Some(point) = family.points.iter_mut().find(|p| p.info.id == *id) {
                let can_promote = !point.is_unresolved_delete()
                    && point
                        .pending_op
                        .as_ref()
                        .is_none_or(|op| op.session() == session_id);
                if can_promote {
                    let existing_op_id = point
                        .pending_op
                        .as_ref()
                        .and_then(|op| op.op_id().map(str::to_owned));
                    let phase = if point.is_remote_deleted() {
                        DeletePhase::RemoteDeleted
                    } else {
                        DeletePhase::Unresolved
                    };
                    point.pending_op = Some(PendingPointOpState::Deleting {
                        session: session_id.to_owned(),
                        op_id: existing_op_id,
                        phase,
                    });
                    changed = true;
                }
            } else {
                removed_ids.push(id.clone());
            }
        }

        // 2. Clean up deferred download directories BEFORE clearing `pending_op` so ownership
        //    verification `(PendingOpKind::Downloading, session_id, op_id)` runs while our exact
        //    reservation is still present. NEVER delete another session/op's checkpoint data!
        let mut cleaned_downloads = Vec::new();
        for (id, op_id) in &self.deferred.download_cleanups {
            let mut staging_ok = true;
            if let Some(oid) = op_id.as_deref()
                && let Some(staging_root) = self.download_staging_root(id, oid)
            {
                match fs::remove_dir_all(&staging_root) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(_) => staging_ok = false,
                }
            }
            let should_remove_published = family
                .points
                .iter()
                .find(|p| p.info.id == *id)
                .is_some_and(|point| {
                    !point.info.downloaded
                        && point.owns_pending_op(
                            PendingOpKind::Downloading,
                            session_id,
                            op_id.as_deref(),
                        )
                });
            let published_ok = if should_remove_published {
                let path = self.data().join(id);
                match fs::remove_dir_all(&path) {
                    Ok(()) => true,
                    Err(e) if e.kind() == ErrorKind::NotFound => true,
                    Err(_) => false,
                }
            } else {
                true
            };
            if staging_ok && published_ok {
                cleaned_downloads.push((id.clone(), op_id.clone()));
            }
        }

        let mut cleared_downloads = Vec::new();
        for (id, op_id) in &self.deferred.download_clears {
            if let Some(point) = family.points.iter_mut().find(|p| p.info.id == *id) {
                if point.owns_pending_op(PendingOpKind::Downloading, session_id, op_id.as_deref()) {
                    point.pending_op = None;
                    if !self.data().join(id).exists() {
                        point.info.downloaded = false;
                    }
                    changed = true;
                }
                cleared_downloads.push((id.clone(), op_id.clone()));
            } else {
                cleared_downloads.push((id.clone(), op_id.clone()));
            }
        }
        let mut cleared_deletes = Vec::new();
        for (id, op_id) in &self.deferred.delete_clears {
            if self.deferred.unresolved_deletes.contains(id) {
                cleared_deletes.push((id.clone(), op_id.clone()));
                continue;
            }
            if let Some(point) = family.points.iter_mut().find(|p| p.info.id == *id) {
                if point.owns_pending_op(PendingOpKind::Deleting, session_id, op_id.as_deref())
                    && !point.is_unresolved_delete()
                {
                    point.pending_op = None;
                    changed = true;
                }
                cleared_deletes.push((id.clone(), op_id.clone()));
            } else {
                cleared_deletes.push((id.clone(), op_id.clone()));
            }
        }
        let mut cleared_unsent_deletes = Vec::new();
        for (id, op_id) in &self.deferred.unsent_delete_clears {
            if self.deferred.unresolved_deletes.contains(id) {
                cleared_unsent_deletes.push((id.clone(), op_id.clone()));
                continue;
            }
            if let Some(point) = family.points.iter_mut().find(|p| p.info.id == *id) {
                if point.owns_pending_op(PendingOpKind::Deleting, session_id, Some(op_id.as_str()))
                {
                    point.pending_op = None;
                    changed = true;
                }
                cleared_unsent_deletes.push((id.clone(), op_id.clone()));
            } else {
                cleared_unsent_deletes.push((id.clone(), op_id.clone()));
            }
        }
        let mut applied_restore_status = false;
        if let Some(available) = self.deferred.restore_status {
            if self.child() {
                if let Ok(node) = family.node_mut(&self.id) {
                    if node.info.available != available {
                        node.info.available = available;
                        changed = true;
                    }
                    applied_restore_status = true;
                }
            } else {
                applied_restore_status = true;
            }
        }
        let mut applied_finish = false;
        if let Some(ref deferred_finish) = self.deferred.finish
            && let Ok(node) = family.node_mut(&self.id)
        {
            node.info.last_run = Some(deferred_finish.run_id.clone());
            node.info.compute = deferred_finish.compute.clone();
            changed = true;
            applied_finish = true;
        }
        if !changed || self.write(&family).is_ok() {
            if let Some(notice) = applied_notice {
                self.notice = Some(notice);
            }
            for id in completed_confirmed_deletes {
                self.deferred.confirmed_deletes.remove(&id);
            }
            for (id, op_id) in handed_off_confirmed_deletes {
                self.deferred.confirmed_deletes.remove(&id);
                self.clear_active_point_op_if_matches(
                    &id,
                    PendingOpKind::Deleting,
                    op_id.as_deref(),
                );
                self.deferred.unresolved_deletes.remove(&id);
            }
            for id in removed_ids {
                self.clear_active_point_op(&id);
            }
            for entry in cleared_downloads {
                self.deferred.download_clears.remove(&entry);
            }
            for entry in cleared_deletes {
                let id = entry.0.clone();
                self.deferred.delete_clears.remove(&entry);
                self.clear_active_point_op_if_not_unresolved(&id);
            }
            for (id, op_id) in cleared_unsent_deletes {
                self.deferred
                    .unsent_delete_clears
                    .retain(|(cp, oid)| !(cp == &id && oid == &op_id));
                self.clear_active_point_op_if_not_unresolved(&id);
            }
            for entry in cleaned_downloads {
                self.deferred.download_cleanups.remove(&entry);
            }
            if applied_restore_status {
                self.deferred.restore_status = None;
            }
            if applied_finish {
                self.deferred.finish = None;
            }
        }
        Ok(())
    }
    pub(super) fn restore_inputs_spec(&self) -> Result<Option<(PathBuf, String, String)>> {
        if !self.child() {
            return Ok(None);
        }
        let family = self.read()?;
        let point = family.inputs(&self.id)?;
        Ok(Some((
            self.data(),
            point.info.id.clone(),
            point.manifest.clone(),
        )))
    }
    fn usage(
        &self,
        session_root: &Path,
        current_session: Option<&str>,
        current: Option<&Family>,
    ) -> Result<u64> {
        let mut bytes = 0;
        for entry in fs::read_dir(self.project())? {
            let path = entry?.path();
            if !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(executions::valid_id)
            {
                continue;
            }
            if path == self.dir
                && let Some(family) = current
            {
                bytes += family.bytes(session_root, current_session, &self.active_point_ops);
            } else if let Some(family) =
                storage::read_optional::<Family>(&path.join("family.json"))?
            {
                bytes += family.bytes(session_root, current_session, &self.active_point_ops);
            }
        }
        Ok(bytes)
    }
    pub(super) fn moved(&mut self, path: &Path) -> Result<()> {
        if !self.enabled || self.child() {
            return Ok(());
        }
        let _lock = self.transaction()?;
        let mut family = self.read()?;
        let node = family.node_mut(&self.id)?;
        node.info.path = Some(path.to_owned());
        node.info.name = path
            .file_name()
            .context("Missing notebook name.")?
            .to_string_lossy()
            .into_owned();
        let root = self.project().parent().expect("branch root");
        storage::write_json(&root.join(format!("{}.json", key(path))), &self.dir)?;
        self.write(&family)
    }
    pub(super) fn private_path(&self, path: &Path) -> bool {
        path.starts_with(self.project().parent().expect("branch root"))
    }

    pub(super) fn restore_status_with_deadline(
        &mut self,
        available: bool,
        deadline: Option<Instant>,
    ) -> Result<()> {
        if self.child() {
            let _lock = match self.transaction_with_deadline(deadline) {
                Ok(lock) => lock,
                Err(error) => {
                    self.deferred.restore_status = Some(available);
                    return Err(error);
                }
            };
            let mut family = match self.read() {
                Ok(family) => family,
                Err(error) => {
                    self.deferred.restore_status = Some(available);
                    return Err(error);
                }
            };
            let info = &mut family.node_mut(&self.id)?.info;
            if info.available != available {
                info.available = available;
                if let Err(error) = self.write(&family) {
                    self.deferred.restore_status = Some(available);
                    return Err(error);
                }
            }
            self.deferred.restore_status = None;
        }
        Ok(())
    }

    pub(super) fn restore_with_deadline(
        &self,
        worker: &Worker,
        deadline: Option<Instant>,
    ) -> Result<()> {
        if !self.child() {
            return Ok(());
        }
        let family = self.read()?;
        let point = family.inputs(&self.id)?;
        let command = CheckpointCommand::Restore {
            manifest_sha256: &point.manifest,
        };
        let result = match deadline {
            Some(d) => worker.checkpoint_with_deadline(&self.data(), &point.info.id, command, d),
            None => worker.checkpoint(&self.data(), &point.info.id, command),
        };
        result.context("Could not restore saved inputs. Check the runtime, packages and available storage. No cells were replayed.")?;
        Ok(())
    }
    pub(super) fn report(&mut self, error: impl std::fmt::Display) {
        self.notice = Some(format!("{error:#}"));
    }
}

fn original(config: &Config, id: &str, backend: &KernelBackend) -> BranchInfo {
    BranchInfo {
        id: id.into(),
        name: config
            .path
            .as_deref()
            .and_then(Path::file_name)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into()),
        path: config.path.clone(),
        parent: None,
        checkpoint: None,
        inherited: 0,
        session: Some(config.id.clone()),
        available: true,
        last_run: None,
        compute: label(backend),
    }
}

impl Session {
    pub(super) fn init_family(&mut self) -> Result<()> {
        self.init_family_with_deadline(None)
            .map_err(|fault| anyhow::anyhow!("{}", fault.message))
    }

    pub(super) fn init_family_with_deadline(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(), Fault> {
        if self.branch.enabled {
            return Ok(());
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Fault {
                cause: Some(ErrorCause::Disconnected),
                code: "unavailable",
                message: "checkpoint capture timed out before initializing branch family".into(),
            });
        }
        let dir = &self.branch.dir;
        let root = self.branch.project().parent().expect("branch root");
        fs::create_dir_all(root.parent().expect("state directory")).map_err(anyhow::Error::from)?;
        for folder in [root, self.branch.project(), dir, &self.branch.data()] {
            storage::private_dir(folder)?;
        }
        let _lock = self
            .branch
            .transaction_with_deadline(deadline)
            .map_err(|err| {
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::TimedOut)
                {
                    Fault {
                        cause: Some(ErrorCause::Disconnected),
                        code: "unavailable",
                        message: "checkpoint capture timed out while waiting for catalog lock"
                            .into(),
                    }
                } else {
                    Fault::from(err)
                }
            })?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Fault {
                cause: Some(ErrorCause::Disconnected),
                code: "unavailable",
                message: "checkpoint capture timed out before initializing branch family".into(),
            });
        }
        if dir
            .join("family.json")
            .try_exists()
            .map_err(anyhow::Error::from)?
        {
            return Err(Fault::from(anyhow::anyhow!(
                "Another session created this branch family. Reopen the notebook."
            )));
        }
        let mut family = Family::default();
        family.nodes.push(Node::new(original(
            &self.config,
            &self.branch.id,
            &self.supervisor.backend,
        )));
        if let Some(path) = &self.config.path {
            storage::write_json(&root.join(format!("{}.json", key(path))), &self.branch.dir)?;
        }
        // Callers publish the catalog change once their checkpoint, mark, or budget commits.
        self.branch.persist(&family)?;
        self.branch.enabled = true;
        Ok(())
    }

    pub(in crate::session) fn branch_state(&self, managed: bool) -> Result<BranchState> {
        let mut state = BranchState {
            current: self.branch.id.clone(),
            notice: self.branch.notice.clone(),
            budget_bytes: DEFAULT_BUDGET,
            ..BranchState::default()
        };
        let family = self
            .branch
            .enabled
            .then(|| self.branch.read())
            .transpose()?;
        if !managed && self.branch.project().try_exists()? {
            state.budget_bytes = self.branch.budget()?;
            state.used_bytes =
                self.branch
                    .usage(&self.config.root, Some(&self.config.id), family.as_ref())?;
        }
        if let Some(family) = family {
            let marks = &family.node(&self.branch.id)?.marks;
            // Keep deleted cells' marks private while structural undo can restore them.
            if !marks.is_empty() {
                state.marks = self
                    .editable_code()
                    .filter_map(|cell| marks.get_key_value(&cell.id))
                    .map(|(id, names)| (id.clone(), names.clone()))
                    .collect();
            }
            let queue = self.branch.queue()?;
            state.running = queue.first().map(|t| t.branch.clone());
            state.queue = queue.into_iter().skip(1).map(|t| t.branch).collect();
            for node in &family.nodes {
                let mut info = node.info.clone();
                if managed && info.id != self.branch.id {
                    continue;
                }
                if info.id == self.branch.id {
                    info.session = Some(self.config.id.clone());
                    info.compute = label(&self.supervisor.backend);
                } else if let Some(path) = &info.path {
                    info.session = storage::read_optional::<String>(&client::binding(
                        &self.config.root,
                        path,
                    ))?
                    .filter(|id| session_socket_alive(&self.config.root, id));
                }
                if info.parent.is_some() {
                    info.available &= self.available(family.inputs(&info.id)?);
                }
                state.branches.push(info);
            }
            state.checkpoints = family
                .points
                .into_iter()
                .filter(|p| !managed || p.info.branch == self.branch.id)
                .map(|p| {
                    let available = self.available(&p);
                    CheckpointInfo {
                        available,
                        ..p.info
                    }
                })
                .collect();
        } else {
            state.branches.push(original(
                &self.config,
                &self.branch.id,
                &self.supervisor.backend,
            ));
        }
        if managed {
            state.running = state.running.filter(|id| id == &self.branch.id);
            state.queue.clear();
            state.notice = None;
            for info in &mut state.branches {
                info.path = None;
                info.session = None;
                info.parent = None;
            }
        }
        Ok(state)
    }

    fn available(&self, point: &Point) -> bool {
        if self.branch.is_unresolved_delete(&point.info.id)
            || point.active_pending_op(
                &self.config.root,
                Some(&self.config.id),
                &self.branch.active_point_ops,
            ) == Some(PendingOpKind::Deleting)
        {
            return false;
        }
        self.branch.frozen(&point.info.id).is_file()
            && (point.backend.is_colab()
                || self
                    .branch
                    .data()
                    .join(&point.info.id)
                    .join("manifest.json")
                    .is_file())
    }

    pub(super) fn require_direct_child(&self, id: &str) -> Result<(), Fault> {
        if self.branch.read()?.node(id)?.info.parent.as_ref() != Some(&self.branch.id) {
            return Err(Fault::conflict("Select a direct child of this notebook."));
        }
        Ok(())
    }

    pub(super) fn branch_action(&mut self, action: BranchRequest, actor: &str) -> Response {
        use BranchRequest::*;
        let _ = self.branch.reconcile_deferred_ops(&self.config.id, None);
        let managed = actor.starts_with("agent:");
        if matches!(action, ListCheckpoints | ListBranches) {
            return Ok(Reply::Branch(Box::new(self.branch_state(managed)?)));
        }
        if managed {
            return Err(Fault::conflict(
                "Branch operations require a user decision.",
            ));
        }
        if self.recovery.pending.is_some() {
            return Err(Fault::conflict("Resolve notebook recovery first."));
        }
        self.require_not_reopen_required()?;
        let mut opened = None;
        let mut comparison = None;
        let mut kept = Vec::new();
        match action {
            ListCheckpoints | ListBranches => unreachable!(),
            CreateCheckpoint { .. } | DownloadCheckpoint { .. } | DeleteCheckpoint { .. } => {
                return Err(Fault::invalid(
                    "checkpoint operation requires async session dispatch",
                ));
            }
            MarkCheckpoint { cell, names } => {
                self.idle()?;
                if !self.editable_code().any(|c| c.id == cell) {
                    return Err(Fault::invalid("Select an editable Python or SQL cell."));
                }
                if !names.is_empty() {
                    reviews::check_names(&names)?;
                }
                self.init_family()?;
                let _lock = self.branch.transaction()?;
                let mut family = self.branch.read()?;
                let marks = &mut family.node_mut(&self.branch.id)?.marks;
                if names.is_empty() {
                    marks.remove(&cell);
                } else {
                    marks.insert(cell, names);
                }
                self.branch.write(&family)?;
            }
            SetBudget { bytes } => {
                self.init_family()?;
                let _lock = storage::lock_guard(&self.branch.project().join("budget.lock"))?;
                if bytes == 0
                    || bytes
                        < self
                            .branch
                            .usage(&self.config.root, Some(&self.config.id), None)?
                {
                    return Err(Fault::invalid(
                        "The storage limit must cover the existing checkpoints.",
                    ));
                }
                storage::write_json(&self.branch.project().join("budget.json"), &bytes)?;
                self.branch.catalog_changed(&self.branch.read()?);
            }
            PinCheckpoint { checkpoint, pinned } => {
                let _lock = self.branch.transaction()?;
                let mut family = self.branch.read()?;
                let point = family
                    .points
                    .iter_mut()
                    .find(|p| p.info.id == checkpoint && p.info.branch == self.branch.id)
                    .ok_or_else(|| {
                        Fault::missing("Open the notebook that owns this checkpoint.")
                    })?;
                if self.branch.is_unresolved_delete(&checkpoint)
                    || point.active_pending_op(
                        &self.config.root,
                        Some(&self.config.id),
                        &self.branch.active_point_ops,
                    ) == Some(PendingOpKind::Deleting)
                {
                    return Err(Fault::conflict("This checkpoint is being deleted."));
                }
                point.info.pinned = pinned;
                self.branch.write(&family)?;
            }
            PruneCheckpoint { checkpoint } => self.prune_point(&checkpoint)?,
            CreateBranch { checkpoint, name } => {
                let id = self.fork(&checkpoint, name)?;
                opened = Some(self.open_child(&id)?);
            }
            OpenBranch { branch } => opened = Some(self.open_child(&branch)?),
            CompareBranches { branch } => comparison = Some(self.compare(&branch, None, actor)?),
            PreviewKeep { branch, cells } => {
                comparison = Some(self.compare(&branch, Some(cells), actor)?)
            }
            KeepCells { token } => kept = self.keep_reviewed(&token, actor)?,
            RestoreDownloaded { branch } => {
                {
                    let _registry = ipc::registry_lock(&self.config.root)?;
                    let _lock = self.branch.transaction()?;
                    let mut family = self.branch.read()?;
                    let node = family.node(&branch)?;
                    let point = family.inputs(&branch)?;
                    if node.info.parent.as_ref() != Some(&self.branch.id) || !point.info.downloaded
                    {
                        return Err(Fault::conflict(
                            "Choose a direct child with downloaded inputs.",
                        ));
                    }
                    if ipc::lookup_live_session_id(
                        &self.config.root,
                        node.info.path.as_ref().context("Missing branch path.")?,
                    )?
                    .is_some()
                    {
                        return Err(Fault::conflict(
                            "Close the branch before restoring locally.",
                        ));
                    }
                    let checkpoint = point.info.id.clone();
                    let node = family.node_mut(&branch)?;
                    node.local_copy = Some(checkpoint);
                    node.info.compute = label(&KernelBackend::Local);
                    self.branch.write(&family)?;
                }
                opened = Some(self.open_child(&branch)?);
            }
            CloseBranch { branch } => self.close_child(&branch)?,
            DeleteBranch { branch, confirm } => {
                if !confirm {
                    return Err(Fault::conflict("Confirm branch deletion first."));
                }
                return self.delete_child(&branch, self.deletion_target(&branch)?);
            }
        }
        let mut state = self.branch_state(false)?;
        state.opened = opened;
        state.comparison = comparison;
        state.kept = kept;
        Ok(Reply::Branch(Box::new(state)))
    }

    pub(super) fn editable_code(&self) -> impl Iterator<Item = &StoredCell> {
        self.notebook
            .cells
            .iter()
            .skip(self.branch.inherited)
            .filter(|cell| cell.kind.is_executable())
    }

    pub(in crate::session) fn idle(&self) -> Result<(), Fault> {
        if self.queue.active.is_some()
            || !self.queue.pending.is_empty()
            || self.queue.pause.is_some()
            || self.has_checkpoint_in_flight()
            || !matches!(self.exclusive_op, ExclusiveOp::Idle)
        {
            return Err(Fault::conflict("Wait for execution to finish first."));
        }
        Ok(())
    }

    fn source_views(&self) -> Vec<Cell> {
        self.notebook
            .cells
            .iter()
            .map(|c| {
                let result = self.results.get(&c.id).copied();
                c.source_view(
                    self.revisions[&c.id],
                    result,
                    result.is_none() && (!c.outputs.is_empty() || c.result_revision().is_some()),
                )
            })
            .collect()
    }
}

impl Session {
    fn fork(&mut self, checkpoint: &str, name: String) -> Result<String> {
        let _ = self.branch.reconcile_deferred_ops(&self.config.id, None);
        let name = name.trim();
        ensure!(
            !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
            "Use a branch name of 1 to 128 bytes."
        );
        let _lock = self.branch.transaction()?;
        let mut family = self.branch.read()?;
        let point = family.point(checkpoint)?;
        ensure!(
            point.info.branch == self.branch.id,
            "Open the notebook that owns this checkpoint first."
        );
        ensure!(
            self.available(point),
            "The checkpoint is unavailable. Restore the saved data first."
        );
        let mut notebook = self.branch.context(point)?;
        let inherited = notebook.cells.len();
        let id = new_id();
        notebook.metadata.insert(
            storage::EXECUTION_HISTORY_KEY.into(),
            Value::String(id.clone()),
        );
        notebook.cells.push(StoredCell::new(String::new()));
        let folder = self.branch.dir.join(&id);
        storage::private_dir(&folder)?;
        let path = folder.join("notebook.tb");
        let info = BranchInfo {
            id: id.clone(),
            name: name.into(),
            parent: Some(self.branch.id.clone()),
            checkpoint: Some(checkpoint.into()),
            inherited,
            path: Some(path.clone()),
            session: None,
            available: true,
            last_run: None,
            compute: label(&point.backend),
        };
        family.nodes.push(Node::new(info));
        if let Err(error) =
            storage::write_notebook(&path, &mut notebook).and_then(|_| self.branch.write(&family))
        {
            fs::remove_dir_all(folder).context("Clean up unpublished branch")?;
            return Err(error);
        }
        Ok(id)
    }

    fn open_child(&mut self, id: &str) -> Result<BranchInfo> {
        let family = self.branch.read()?;
        let mut info = family.node(id)?.info.clone();
        ensure!(info.id != self.branch.id, "This notebook is already open.");
        let path = info
            .path
            .as_deref()
            .context("The original notebook is untitled.")?;
        let python = if info.parent.is_some() {
            Some(family.inputs(id)?.python.as_path())
        } else {
            None
        };
        let client = client::Client::open(Some(path), Lifetime::Headless, python)?;
        self.branch.catalog_changed(&family);
        info.session = Some(client.id().into());
        client.call(Request::Ping)?.checked()?;
        if info.parent.is_some() {
            // Keep the notebook readable if compute disappeared. Every execution retries restore.
            info.available = client
                .call(Request::Variables)
                .and_then(Reply::checked)
                .is_ok();
        }
        Ok(info)
    }

    fn close_child(&mut self, id: &str) -> Result<()> {
        let family = self.branch.read()?;
        let path = family.child_path(&self.branch.id, id)?;
        if let Some(client) = client::Client::for_notebook(path)? {
            let Reply::Snapshot(snapshot) = peer_snapshot(&client, false)? else {
                anyhow::bail!("Unexpected branch reply.")
            };
            ensure!(
                snapshot.active.is_none()
                    && snapshot.pending.is_empty()
                    && snapshot.drafts.is_empty()
                    && snapshot.recovered_drafts.is_empty()
                    && !snapshot.recovery_available,
                "Finish the run and save or discard drafts first."
            );
            if snapshot.dirty() {
                client
                    .call(Request::Save {
                        revision: snapshot.revision,
                        path: None,
                        overwrite: false,
                        strip_outputs: false,
                    })?
                    .checked()?;
            }
            client.call(Request::Stop { force: false })?.checked()?;
            self.branch.catalog_changed(&family);
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn guard_inherited(&self, request: &Request) -> Result<(), Fault> {
        if !self.branch.child() {
            return Ok(());
        }
        let inherited = |id: &str| {
            self.notebook.cells[..self.branch.inherited]
                .iter()
                .any(|cell| cell.id == id)
        };
        let denied = match request {
            Request::Add {
                index: Some(index), ..
            } => *index < self.branch.inherited,
            Request::SplitCell { id, .. }
            | Request::MergeCells { id, .. }
            | Request::SetSqlMeta { id, .. }
            | Request::SetCellCollapsed { id, .. }
            | Request::ClearOutputs { cell: Some(id) }
            | Request::Draft {
                draft: Some(Draft { cell: Some(id), .. }),
            } => inherited(id),
            Request::ClearOutputs { cell: None } => {
                return Err(Fault::conflict(
                    "Clear outputs on an editable cell in this branch.",
                ));
            }
            Request::Save {
                path,
                strip_outputs,
                ..
            } => *strip_outputs || (path.is_some() && path != &self.config.path),
            Request::SwitchBackend { .. }
            | Request::RestartKernel { python: Some(_) }
            | Request::DriveSync { .. } => {
                return Err(Fault::conflict(
                    "This branch uses the compute and inputs from its checkpoint.",
                ));
            }
            _ => false,
        };
        if denied {
            return Err(Fault::conflict(
                "Inherited cells and the private notebook path are read-only.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pending_point_op_state_round_trips_wire_compatible_family_json() {
        let cases = [
            (
                PendingPointOpState::Downloading {
                    session: "sess-a".into(),
                    op_id: None,
                },
                json!({
                    "kind": "downloading",
                    "session": "sess-a",
                }),
            ),
            (
                PendingPointOpState::Downloading {
                    session: "sess-a".into(),
                    op_id: Some("op-1".into()),
                },
                json!({
                    "kind": "downloading",
                    "session": "sess-a",
                    "op_id": "op-1",
                }),
            ),
            (
                PendingPointOpState::Deleting {
                    session: "sess-b".into(),
                    op_id: Some("op-2".into()),
                    phase: DeletePhase::Tentative,
                },
                json!({
                    "kind": "deleting",
                    "session": "sess-b",
                    "op_id": "op-2",
                }),
            ),
            (
                PendingPointOpState::Deleting {
                    session: "sess-b".into(),
                    op_id: Some("op-3".into()),
                    phase: DeletePhase::Unresolved,
                },
                json!({
                    "kind": "deleting",
                    "session": "sess-b",
                    "unresolved": true,
                    "op_id": "op-3",
                }),
            ),
            (
                PendingPointOpState::Deleting {
                    session: "sess-b".into(),
                    op_id: Some("op-4".into()),
                    phase: DeletePhase::RemoteDeleted,
                },
                json!({
                    "kind": "deleting",
                    "session": "sess-b",
                    "unresolved": true,
                    "remote_deleted": true,
                    "op_id": "op-4",
                }),
            ),
        ];

        for (state, expected_json) in cases {
            let encoded = serde_json::to_value(&state).expect("serialize PendingPointOpState");
            assert_eq!(encoded, expected_json);
            let decoded: PendingPointOpState =
                serde_json::from_value(encoded).expect("deserialize PendingPointOpState");
            assert_eq!(decoded, state);
        }

        // Legacy/degenerate wire combinations normalize cleanly into valid typed states.
        let legacy_remote_deleted: PendingPointOpState = serde_json::from_value(json!({
            "kind": "deleting",
            "session": "sess-legacy",
            "unresolved": false,
            "remote_deleted": true,
            "op_id": "op-legacy",
        }))
        .expect("deserialize legacy remote_deleted");
        assert_eq!(
            legacy_remote_deleted,
            PendingPointOpState::Deleting {
                session: "sess-legacy".into(),
                op_id: Some("op-legacy".into()),
                phase: DeletePhase::RemoteDeleted,
            }
        );
        assert!(legacy_remote_deleted.is_unresolved_delete());
        assert!(legacy_remote_deleted.is_remote_deleted());

        let legacy_downloading: PendingPointOpState = serde_json::from_value(json!({
            "kind": "downloading",
            "session": "sess-dl",
            "unresolved": true,
            "remote_deleted": true,
        }))
        .expect("deserialize legacy downloading");
        assert_eq!(
            legacy_downloading,
            PendingPointOpState::Downloading {
                session: "sess-dl".into(),
                op_id: None,
            }
        );
        assert!(!legacy_downloading.is_unresolved_delete());
        assert!(!legacy_downloading.is_remote_deleted());
    }
}
