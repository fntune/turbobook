use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use turbobook::{
    drive::{DriveSyncMeta, DriveSyncState},
    protocol::{DrivePullCompletion, Request, SessionState, Snapshot},
};

use super::FieldSnapshot;

pub(crate) fn notebook_path_digest(path: &Path) -> String {
    turbobook::storage::digest(path.as_os_str().as_encoded_bytes())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DriveSyncReconcileSource {
    /// Subscription `SessionChange` or non-reconnected `Projection` (may be an earlier queued event).
    StreamEvent,
    /// Reconnected `Projection` tagged with the monotonic epoch at which its subscription started.
    ReconnectedProjection { subscription_epoch: u64 },
    /// Authoritative `Request::Status` / `Request::Snapshot` probe sent AFTER transport failure or
    /// reconnect, or a caught-up status reconciliation.
    AuthoritativeProbe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DrivePullDiscardConfirmation {
    ConfirmedDiscard,
    ConfirmedPreserve,
    Unconfirmed,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DriveSyncServerState {
    pub(crate) in_flight: bool,
    pub(crate) operation_id: Option<String>,
    /// `(operation_id, committed, discard_drafts)` from `DrivePullCompletion`.
    pub(crate) last_pull_outcome: Option<(String, bool, bool)>,
}

impl DriveSyncServerState {
    pub(crate) fn pull_outcome_tuple(outcome: &DrivePullCompletion) -> (String, bool, bool) {
        (
            outcome.operation_id.clone(),
            outcome.committed,
            outcome.discard_drafts,
        )
    }

    pub(crate) fn from_session_state(state: &SessionState) -> Self {
        Self {
            in_flight: state.drive_sync_in_flight,
            operation_id: state.drive_sync_operation_id.clone(),
            last_pull_outcome: state
                .last_drive_pull_outcome
                .as_ref()
                .map(Self::pull_outcome_tuple),
        }
    }

    pub(crate) fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self {
            in_flight: snapshot.drive_sync_in_flight,
            operation_id: snapshot.drive_sync_operation_id.clone(),
            last_pull_outcome: snapshot
                .last_drive_pull_outcome
                .as_ref()
                .map(Self::pull_outcome_tuple),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingDrivePullConfirm {
    pub path: PathBuf,
    pub session_id: String,
    pub revision: u64,
    pub server_draft_generation: u64,
    pub local_draft_generation: u64,
    pub file_id: Option<String>,
}

pub(crate) struct DriveSyncRequestSpec<'a> {
    pub force: bool,
    pub pull: bool,
    pub discard_local: bool,
    pub confirm: Option<&'a PendingDrivePullConfirm>,
    pub fallback_path: Option<&'a Path>,
    pub fallback_session_id: Option<&'a str>,
    pub fallback_file_id: Option<&'a str>,
    pub operation_id: Option<String>,
}

pub(crate) fn planned_drive_sync_expected_file_id(
    pull: bool,
    confirm: Option<&PendingDrivePullConfirm>,
    fallback_file_id: Option<&str>,
) -> Option<String> {
    confirm
        .and_then(|c| c.file_id.clone())
        .or_else(|| pull.then(|| fallback_file_id.map(str::to_owned)).flatten())
}

pub(crate) fn build_drive_sync_request(spec: DriveSyncRequestSpec<'_>) -> Request {
    let expected_revision = spec.confirm.map(|c| c.revision);
    let expected_draft_generation = spec.confirm.map(|c| c.server_draft_generation);
    let expected_file_id =
        planned_drive_sync_expected_file_id(spec.pull, spec.confirm, spec.fallback_file_id);
    let sync = Request::DriveSync {
        force: spec.force,
        pull: spec.pull,
        discard_local: spec.discard_local,
        expected_revision,
        expected_draft_generation,
        expected_file_id,
        operation_id: spec.operation_id,
    };
    if let Some(confirm) = spec.confirm {
        Request::AtNotebook {
            path: confirm.path.clone(),
            expected_session: Some(confirm.session_id.clone()),
            request: Box::new(sync),
        }
    } else if spec.pull
        && let Some(path) = spec.fallback_path
    {
        Request::AtNotebook {
            path: path.to_path_buf(),
            expected_session: spec.fallback_session_id.map(str::to_owned),
            request: Box::new(sync),
        }
    } else {
        sync
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeferredDriveStatusReconcile {
    pub(crate) path: Option<PathBuf>,
    pub(crate) path_digest: Option<String>,
    pub(crate) drive_state: DriveSyncServerState,
    pub(crate) operation_id: Option<String>,
    pub(crate) recovery_epoch: Option<u64>,
    pub(crate) resume_generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RemoteSyncMode {
    PushOrCleanPull,
    DestructivePull {
        /// Pre-pull snapshots keyed by cell_id; only discarded on confirmed
        /// `(operation_id, committed: true, discard_drafts: true)`.
        drafts: HashMap<String, FieldSnapshot>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemoteSyncPhase {
    /// RPC reply still awaited on active connection.
    InFlight { initiated_epoch: u64 },
    /// Transport lost, disconnected, or direct reply arrived before server confirmation.
    AwaitingAuthoritativeStatus {
        recovery_epoch: u64,
        pending_probe_generation: Option<u64>,
        last_delayed_busy_probe_event: Option<u64>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RemoteDriveSync {
    pub(crate) id: u64,
    pub(crate) operation_id: String,
    pub(crate) session_id: Option<String>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) server_path: Option<PathBuf>,
    pub(crate) mode: RemoteSyncMode,
    pub(crate) phase: RemoteSyncPhase,
    pub(crate) confirmed_started_at_event: Option<u64>,
    pub(crate) observed_competing_sync: bool,
}

impl RemoteDriveSync {
    pub(crate) fn is_destructive_pull(&self) -> bool {
        matches!(self.mode, RemoteSyncMode::DestructivePull { .. })
    }

    pub(crate) fn drafts(&self) -> Option<&HashMap<String, FieldSnapshot>> {
        match &self.mode {
            RemoteSyncMode::DestructivePull { drafts } => Some(drafts),
            RemoteSyncMode::PushOrCleanPull => None,
        }
    }

    pub(crate) fn is_awaiting_status(&self) -> bool {
        matches!(
            self.phase,
            RemoteSyncPhase::AwaitingAuthoritativeStatus { .. }
        )
    }

    pub(crate) fn recovery_epoch(&self) -> Option<u64> {
        match self.phase {
            RemoteSyncPhase::AwaitingAuthoritativeStatus { recovery_epoch, .. } => {
                Some(recovery_epoch)
            }
            RemoteSyncPhase::InFlight { .. } => None,
        }
    }

    fn matches_session(&self, session_id: &str, current_session: Option<&str>) -> bool {
        if let Some(expected) = self.session_id.as_deref() {
            expected == session_id
        } else {
            current_session.is_none_or(|cur| cur == session_id)
        }
    }

    fn matches_path_digest(&self, digest: &str, is_remote: bool) -> bool {
        for candidate in [self.server_path.as_deref(), self.path.as_deref()]
            .into_iter()
            .flatten()
        {
            if notebook_path_digest(candidate) == digest {
                return true;
            }
            if !is_remote {
                if let Ok(canon) = std::fs::canonicalize(candidate)
                    && notebook_path_digest(&canon) == digest
                {
                    return true;
                }
                if let Ok(abs) = turbobook::absolute(candidate)
                    && notebook_path_digest(&abs) == digest
                {
                    return true;
                }
            }
        }
        false
    }

    fn matches_path(
        &self,
        path: Option<&Path>,
        path_digest: Option<&str>,
        is_remote: bool,
    ) -> bool {
        let same_path_by_path = |actual: &Path| {
            self.path.as_deref().is_some_and(|expected| {
                crate::workspace::same_notebook_path(Some(actual), expected)
            }) || self.server_path.as_deref().is_some_and(|expected| {
                crate::workspace::same_notebook_path(Some(actual), expected)
            })
        };
        match (path, path_digest) {
            (Some(actual), Some(digest)) => {
                same_path_by_path(actual) || self.matches_path_digest(digest, is_remote)
            }
            (Some(actual), None) => same_path_by_path(actual),
            (None, Some(digest)) => self.matches_path_digest(digest, is_remote),
            (None, None) => self.path.is_none() && self.server_path.is_none(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum DriveOp {
    #[default]
    Idle,
    /// User prompt is open awaiting confirmation; holds ABA guard snapshot.
    AwaitingPullConfirm(PendingDrivePullConfirm),
    /// Independent local "Push as New Drive Copy" background upload (survives disconnect).
    LocalPush { id: u64 },
    /// Remote RPC `Request::DriveSync` (push, clean pull, or destructive pull).
    RemoteSync(RemoteDriveSync),
}

pub(crate) struct RemoteDriveSyncStart {
    pub(crate) operation_id: String,
    pub(crate) session_id: Option<String>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) server_path: Option<PathBuf>,
    pub(crate) mode: RemoteSyncMode,
    pub(crate) initiated_epoch: u64,
}

pub(crate) struct DriveReconcileTarget<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) path: Option<&'a Path>,
    pub(crate) path_digest: Option<&'a str>,
    pub(crate) source_event: Option<u64>,
}

pub(crate) struct DriveReconcileInput<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) current_session_id: Option<&'a str>,
    pub(crate) path: Option<&'a Path>,
    pub(crate) path_digest: Option<&'a str>,
    pub(crate) source_event: Option<u64>,
    pub(crate) drive_state: &'a DriveSyncServerState,
    pub(crate) source: DriveSyncReconcileSource,
    pub(crate) is_remote: bool,
    pub(crate) connected: bool,
    pub(crate) resume_generation: u64,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct DriveReconcileEffects {
    pub(crate) prune_stale_deferred: bool,
    pub(crate) clear_confirming_message: bool,
    pub(crate) discard_drafts: Option<HashMap<String, FieldSnapshot>>,
    pub(crate) resume_draft_sync: bool,
    pub(crate) drain_pending_replacements: bool,
    pub(crate) request_status_probe: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct EarlierStatusProbeAction {
    pub(crate) safe_idle_reconcile: bool,
    pub(crate) schedule_delayed_followup: bool,
}

#[derive(Default)]
pub(crate) struct DriveSyncCoordinator {
    next_op_id: u64,
    active: DriveOp,
    server_in_flight: bool,
    last_observed_pull_outcome: Option<(String, bool, bool)>,
    last_state_event: u64,
    last_status_probe_epoch: Option<u64>,
    pending_local_meta: Option<(PathBuf, DriveSyncMeta)>,
}

impl DriveSyncCoordinator {
    fn next_id(&mut self) -> u64 {
        self.next_op_id = self.next_op_id.wrapping_add(1).max(1);
        self.next_op_id
    }

    pub(crate) fn is_in_flight(&self) -> bool {
        self.server_in_flight
            || matches!(
                self.active,
                DriveOp::LocalPush { .. } | DriveOp::RemoteSync(_)
            )
    }

    pub(crate) fn server_in_flight(&self) -> bool {
        self.server_in_flight
    }

    pub(crate) fn last_state_event(&self) -> u64 {
        self.last_state_event
    }

    pub(crate) fn last_observed_pull_outcome(&self) -> Option<&(String, bool, bool)> {
        self.last_observed_pull_outcome.as_ref()
    }

    pub(crate) fn set_pending_pull_confirm(&mut self, confirm: PendingDrivePullConfirm) {
        if matches!(self.active, DriveOp::Idle | DriveOp::AwaitingPullConfirm(_)) {
            self.active = DriveOp::AwaitingPullConfirm(confirm);
        }
    }

    pub(crate) fn clear_pending_pull_confirm_if(&mut self, expected: &PendingDrivePullConfirm) {
        if matches!(&self.active, DriveOp::AwaitingPullConfirm(cur) if cur == expected) {
            self.active = DriveOp::Idle;
        }
    }

    pub(crate) fn take_pending_pull_confirm(&mut self) -> Option<PendingDrivePullConfirm> {
        if matches!(self.active, DriveOp::AwaitingPullConfirm(_)) {
            match std::mem::take(&mut self.active) {
                DriveOp::AwaitingPullConfirm(confirm) => Some(confirm),
                _ => unreachable!(),
            }
        } else {
            None
        }
    }

    pub(crate) fn active_local_push_id(&self) -> Option<u64> {
        match self.active {
            DriveOp::LocalPush { id } => Some(id),
            _ => None,
        }
    }

    pub(crate) fn active_remote(&self) -> Option<&RemoteDriveSync> {
        match &self.active {
            DriveOp::RemoteSync(op) => Some(op),
            _ => None,
        }
    }

    fn active_remote_mut(&mut self) -> Option<&mut RemoteDriveSync> {
        match &mut self.active {
            DriveOp::RemoteSync(op) => Some(op),
            _ => None,
        }
    }

    pub(crate) fn has_destructive_pull(&self) -> bool {
        self.active_remote()
            .is_some_and(RemoteDriveSync::is_destructive_pull)
    }

    pub(crate) fn active_destructive_pull(&self) -> Option<&RemoteDriveSync> {
        self.active_remote().filter(|op| op.is_destructive_pull())
    }

    pub(crate) fn operation_id_for_sync(&self, sync_id: Option<u64>) -> Option<String> {
        self.active_remote()
            .filter(|op| Some(op.id) == sync_id)
            .map(|op| op.operation_id.clone())
    }

    pub(crate) fn is_awaiting_authoritative_status(&self) -> bool {
        self.active_remote()
            .is_some_and(RemoteDriveSync::is_awaiting_status)
    }

    pub(crate) fn is_awaiting_status_for_session(
        &self,
        session_id: &str,
        current_session: Option<&str>,
    ) -> bool {
        self.active_remote().is_some_and(|op| {
            op.is_awaiting_status() && op.matches_session(session_id, current_session)
        })
    }

    pub(crate) fn set_pending_local_meta(&mut self, path: PathBuf, meta: DriveSyncMeta) {
        self.pending_local_meta = Some((path, meta));
    }

    pub(crate) fn clear_pending_local_meta(&mut self) {
        self.pending_local_meta = None;
    }

    pub(crate) fn begin_local_push(&mut self) -> Option<u64> {
        if self.is_in_flight() {
            return None;
        }
        let id = self.next_id();
        self.active = DriveOp::LocalPush { id };
        Some(id)
    }

    pub(crate) fn clear_local_push(&mut self, push_id: Option<u64>) -> bool {
        let Some(push_id) = push_id else {
            return false;
        };
        if matches!(self.active, DriveOp::LocalPush { id } if id == push_id) {
            self.active = DriveOp::Idle;
            true
        } else {
            false
        }
    }

    pub(crate) fn begin_remote_sync(&mut self, start: RemoteDriveSyncStart) -> Option<u64> {
        if self.is_in_flight() {
            return None;
        }
        let id = self.next_id();
        self.active = DriveOp::RemoteSync(RemoteDriveSync {
            id,
            operation_id: start.operation_id,
            session_id: start.session_id,
            path: start.path,
            server_path: start.server_path,
            mode: start.mode,
            phase: RemoteSyncPhase::InFlight {
                initiated_epoch: start.initiated_epoch,
            },
            confirmed_started_at_event: None,
            observed_competing_sync: false,
        });
        Some(id)
    }

    pub(crate) fn mark_awaiting_authoritative_status(
        &mut self,
        sync_id: Option<u64>,
        recovery_epoch: u64,
    ) -> bool {
        let Some(sync_id) = sync_id else {
            return false;
        };
        if let Some(op) = self.active_remote_mut()
            && op.id == sync_id
        {
            op.phase = RemoteSyncPhase::AwaitingAuthoritativeStatus {
                recovery_epoch,
                pending_probe_generation: None,
                last_delayed_busy_probe_event: None,
            };
            true
        } else {
            false
        }
    }

    /// Clear the active remote sync if `sync_id` matches. Returns `(cleared_any, was_destructive)`.
    pub(crate) fn clear_remote_sync(&mut self, sync_id: Option<u64>) -> (bool, bool) {
        let Some(sync_id) = sync_id else {
            return (false, false);
        };
        let matches = self.active_remote().is_some_and(|op| op.id == sync_id);
        if !matches {
            return (false, false);
        }
        let was_destructive = self.has_destructive_pull();
        self.active = DriveOp::Idle;
        self.last_status_probe_epoch = None;
        (true, was_destructive)
    }

    pub(crate) fn on_disconnect(&mut self, recovery_epoch: u64) {
        self.server_in_flight = false;
        self.last_status_probe_epoch = None;
        match &mut self.active {
            DriveOp::Idle => {}
            DriveOp::AwaitingPullConfirm(_) => self.active = DriveOp::Idle,
            // Independent local upload task survives session disconnect.
            DriveOp::LocalPush { .. } => {}
            DriveOp::RemoteSync(op) => {
                if op.is_destructive_pull() {
                    op.phase = RemoteSyncPhase::AwaitingAuthoritativeStatus {
                        recovery_epoch,
                        pending_probe_generation: None,
                        last_delayed_busy_probe_event: None,
                    };
                } else {
                    self.active = DriveOp::Idle;
                }
            }
        }
    }

    pub(crate) fn on_new_session(
        &mut self,
        projection_sequence: u64,
        drive_state: &DriveSyncServerState,
    ) {
        self.last_state_event = projection_sequence;
        self.server_in_flight = drive_state.in_flight;
        self.last_observed_pull_outcome = drive_state.last_pull_outcome.clone();
        self.pending_local_meta = None;
        self.last_status_probe_epoch = None;
        if !matches!(self.active, DriveOp::LocalPush { .. }) {
            self.active = DriveOp::Idle;
        }
    }

    pub(crate) fn on_snapshot_received(
        &mut self,
        event: u64,
        switching_session: bool,
        first: bool,
        drive_state: &DriveSyncServerState,
    ) {
        if switching_session || first {
            self.last_state_event = event;
        } else {
            self.last_state_event = self.last_state_event.max(event);
        }
        if switching_session {
            self.pending_local_meta = None;
            self.last_observed_pull_outcome = drive_state.last_pull_outcome.clone();
        } else if let Some(outcome) = &drive_state.last_pull_outcome {
            self.last_observed_pull_outcome = Some(outcome.clone());
        }
        self.server_in_flight = drive_state.in_flight;
    }

    pub(crate) fn record_status_probe_epoch(&mut self, probe_epoch: u64) {
        self.last_status_probe_epoch = Some(probe_epoch);
    }

    pub(crate) fn record_pending_probe_generation(&mut self, probe_generation: u64) {
        if let Some(op) = self.active_remote_mut()
            && let RemoteSyncPhase::AwaitingAuthoritativeStatus {
                pending_probe_generation,
                ..
            } = &mut op.phase
        {
            *pending_probe_generation = Some(probe_generation);
        }
    }

    pub(crate) fn clear_completed_probe_generation(&mut self, probe_generation: u64) {
        if let Some(op) = self.active_remote_mut()
            && let RemoteSyncPhase::AwaitingAuthoritativeStatus {
                pending_probe_generation,
                ..
            } = &mut op.phase
            && *pending_probe_generation == Some(probe_generation)
        {
            *pending_probe_generation = None;
        }
    }

    pub(crate) fn deferred_status_matches_active(
        &self,
        deferred: &DeferredDriveStatusReconcile,
        resume_generation: u64,
    ) -> bool {
        if deferred.resume_generation != resume_generation {
            return false;
        }
        match &self.active {
            DriveOp::RemoteSync(op) => match op.phase {
                RemoteSyncPhase::AwaitingAuthoritativeStatus { recovery_epoch, .. } => {
                    deferred.operation_id.as_deref() == Some(op.operation_id.as_str())
                        && deferred.recovery_epoch == Some(recovery_epoch)
                }
                RemoteSyncPhase::InFlight { .. } => false,
            },
            DriveOp::Idle | DriveOp::AwaitingPullConfirm(_) | DriveOp::LocalPush { .. } => {
                deferred.operation_id.is_none() && deferred.recovery_epoch.is_none()
            }
        }
    }

    pub(crate) fn build_deferred_status(
        &self,
        path: Option<PathBuf>,
        path_digest: Option<String>,
        drive_state: DriveSyncServerState,
        probe_generation: u64,
    ) -> Option<DeferredDriveStatusReconcile> {
        let awaiting = self.active_remote().filter(|op| op.is_awaiting_status());
        let needs_reconcile = awaiting.is_some() || self.server_in_flight != drive_state.in_flight;
        if !needs_reconcile {
            return None;
        }
        Some(DeferredDriveStatusReconcile {
            path,
            path_digest,
            drive_state,
            operation_id: awaiting.map(|op| op.operation_id.clone()),
            recovery_epoch: awaiting.and_then(RemoteDriveSync::recovery_epoch),
            resume_generation: probe_generation,
        })
    }

    pub(crate) fn has_pending_recovery_newer_than(&self, subscription_epoch: u64) -> bool {
        let Some(op) = self.active_remote() else {
            return false;
        };
        let RemoteSyncPhase::AwaitingAuthoritativeStatus { recovery_epoch, .. } = op.phase else {
            return false;
        };
        subscription_epoch <= recovery_epoch
            || self
                .last_status_probe_epoch
                .is_some_and(|probe_epoch| subscription_epoch <= probe_epoch)
    }

    pub(crate) fn projection_has_confirmed_newer_event(&self, projection_sequence: u64) -> bool {
        self.active_remote()
            .and_then(|op| op.confirmed_started_at_event)
            .is_some_and(|start| projection_sequence > start)
    }

    pub(crate) fn needs_manual_reconnect_projection_probe(&self, resume_generation: u64) -> bool {
        let Some(op) = self.active_destructive_pull() else {
            return false;
        };
        let RemoteSyncPhase::AwaitingAuthoritativeStatus {
            recovery_epoch,
            pending_probe_generation,
            ..
        } = op.phase
        else {
            return false;
        };
        pending_probe_generation != Some(resume_generation)
            && self
                .last_status_probe_epoch
                .is_none_or(|e| e <= recovery_epoch)
    }

    pub(crate) fn direct_reply_confirmation(
        &self,
        operation_id: Option<&str>,
        outcome_conflict: bool,
    ) -> DrivePullDiscardConfirmation {
        if outcome_conflict {
            return DrivePullDiscardConfirmation::ConfirmedPreserve;
        }
        let Some(op_id) = operation_id else {
            return DrivePullDiscardConfirmation::Unconfirmed;
        };
        let Some((observed_op, committed, discard_drafts)) =
            self.last_observed_pull_outcome.as_ref()
        else {
            return DrivePullDiscardConfirmation::Unconfirmed;
        };
        if observed_op != op_id {
            return DrivePullDiscardConfirmation::Unconfirmed;
        }
        if *committed && *discard_drafts {
            DrivePullDiscardConfirmation::ConfirmedDiscard
        } else {
            DrivePullDiscardConfirmation::ConfirmedPreserve
        }
    }

    pub(crate) fn observe_earlier_status_probe(
        &mut self,
        status_id: &str,
        current_session: Option<&str>,
        current_event: u64,
        status_event: u64,
        drive_state: &DriveSyncServerState,
        connected: bool,
    ) -> EarlierStatusProbeAction {
        if drive_state.in_flight
            && let Some(op) = self.active_remote_mut()
            && op.matches_session(status_id, current_session)
        {
            if drive_state.operation_id.as_deref() == Some(op.operation_id.as_str()) {
                op.confirmed_started_at_event = Some(
                    op.confirmed_started_at_event
                        .map_or(status_event, |prev| prev.max(status_event)),
                );
            } else {
                op.observed_competing_sync = true;
            }
        }
        let safe_idle_reconcile = !drive_state.in_flight
            && !self.server_in_flight
            && self.active_remote().is_some_and(|op| {
                op.is_awaiting_status()
                    && op.confirmed_started_at_event.is_none()
                    && drive_state.operation_id.as_deref() != Some(op.operation_id.as_str())
            });
        let mut schedule_delayed_followup = false;
        if !self.server_in_flight
            && connected
            && let Some(op) = self.active_remote_mut()
            && op.matches_session(status_id, current_session)
            && let RemoteSyncPhase::AwaitingAuthoritativeStatus {
                last_delayed_busy_probe_event,
                ..
            } = &mut op.phase
            && *last_delayed_busy_probe_event != Some(current_event)
        {
            *last_delayed_busy_probe_event = Some(current_event);
            schedule_delayed_followup = true;
        }
        EarlierStatusProbeAction {
            safe_idle_reconcile,
            schedule_delayed_followup,
        }
    }

    pub(crate) fn observe_future_busy_status(
        &mut self,
        status_id: &str,
        current_session: Option<&str>,
        status_event: u64,
        drive_state: &DriveSyncServerState,
    ) {
        if !drive_state.in_flight {
            return;
        }
        self.server_in_flight = true;
        if let Some(op) = self.active_remote_mut()
            && op.matches_session(status_id, current_session)
        {
            // Never treat an unidentified (`operation_id: None`) in-flight op as confirmation
            // that our own sync/pull is running — treat it as competing/ambiguous.
            if drive_state.operation_id.as_deref() == Some(op.operation_id.as_str()) {
                op.confirmed_started_at_event = Some(
                    op.confirmed_started_at_event
                        .map_or(status_event, |prev| prev.max(status_event)),
                );
            } else {
                op.observed_competing_sync = true;
            }
        }
    }

    pub(crate) fn reconcile(&mut self, input: DriveReconcileInput<'_>) -> DriveReconcileEffects {
        let mut effects = DriveReconcileEffects::default();
        if let Some(ev) = input.source_event {
            if ev < self.last_state_event {
                return effects;
            }
            self.last_state_event = ev;
        }
        if let Some(outcome) = &input.drive_state.last_pull_outcome {
            self.last_observed_pull_outcome = Some(outcome.clone());
        }
        let confirmed_active_floor = self
            .active_remote()
            .and_then(|op| op.confirmed_started_at_event);
        let is_earlier_than_confirmed_active =
            !matches!(input.source, DriveSyncReconcileSource::AuthoritativeProbe)
                && input
                    .source_event
                    .zip(confirmed_active_floor)
                    .is_some_and(|(ev, floor)| ev < floor);
        if !is_earlier_than_confirmed_active || input.drive_state.in_flight {
            self.server_in_flight = input.drive_state.in_flight;
        }

        let Some(op) = self.active_remote() else {
            self.last_status_probe_epoch = None;
            return effects;
        };
        let is_destructive = op.is_destructive_pull();
        let same_session = op.matches_session(input.session_id, input.current_session_id);
        let same_target = if is_destructive {
            same_session && op.matches_path(input.path, input.path_digest, input.is_remote)
        } else {
            same_session
        };
        if !same_target {
            if is_destructive || op.is_awaiting_status() {
                self.active = DriveOp::Idle;
                self.last_status_probe_epoch = None;
                effects.prune_stale_deferred = true;
                if is_destructive {
                    effects.resume_draft_sync = true;
                    effects.drain_pending_replacements = true;
                }
            }
            return effects;
        }

        // Never treat an unidentified (`operation_id: None`) in-flight op as confirmation
        // that our own Drive sync/pull is running — require an exact matching `operation_id`.
        let op_still_active = input.drive_state.in_flight
            && input.drive_state.operation_id.as_deref() == Some(op.operation_id.as_str());
        if op_still_active {
            if let Some(ev) = input.source_event
                && let Some(op) = self.active_remote_mut()
            {
                op.confirmed_started_at_event = Some(
                    op.confirmed_started_at_event
                        .map_or(ev, |prev| prev.max(ev)),
                );
            }
            return effects;
        }
        if input.drive_state.in_flight {
            // Competing or unidentified (`None`) op observed: record across the op's entire
            // lifetime (both before and after transport failure is detected).
            if let Some(op) = self.active_remote_mut() {
                op.observed_competing_sync = true;
            }
            return effects;
        }

        let RemoteSyncPhase::AwaitingAuthoritativeStatus {
            recovery_epoch,
            pending_probe_generation,
            ..
        } = op.phase
        else {
            return effects;
        };

        let matching_completion = input
            .drive_state
            .last_pull_outcome
            .as_ref()
            .is_some_and(|(done_op, _, _)| done_op == &op.operation_id);
        let confirmed_floor_ok = input
            .source_event
            .zip(op.confirmed_started_at_event)
            .is_none_or(|(ev, floor)| ev >= floor);
        let confirmed_after_start = op
            .confirmed_started_at_event
            .zip(input.source_event)
            .is_some_and(|(start, ev)| ev > start);
        let reconnect_after_recovery = matches!(
            input.source,
            DriveSyncReconcileSource::ReconnectedProjection { subscription_epoch }
                if subscription_epoch > recovery_epoch
        );
        let probe_confirms_absent = (input.source == DriveSyncReconcileSource::AuthoritativeProbe
            || reconnect_after_recovery)
            && input.drive_state.operation_id.as_deref() != Some(op.operation_id.as_str())
            && confirmed_floor_ok;

        let may_release = if is_destructive {
            confirmed_floor_ok && (matching_completion || probe_confirms_absent)
        } else {
            matching_completion || probe_confirms_absent || confirmed_after_start
        };

        if !may_release {
            if confirmed_floor_ok
                && op.observed_competing_sync
                && input.connected
                && pending_probe_generation != Some(input.resume_generation)
            {
                effects.request_status_probe = true;
            }
            return effects;
        }

        let finished = match std::mem::take(&mut self.active) {
            DriveOp::RemoteSync(op) => op,
            _ => unreachable!(),
        };
        self.last_status_probe_epoch = None;
        effects.prune_stale_deferred = true;
        if let RemoteSyncMode::DestructivePull { drafts } = finished.mode {
            effects.clear_confirming_message = true;
            // Discard captured drafts ONLY when the server explicitly confirms our matching
            // `operation_id` committed AND `discard_drafts == true`.
            let confirmed_discard_drafts =
                input.drive_state.last_pull_outcome.as_ref().is_some_and(
                    |(op_id, committed, discard_drafts)| {
                        op_id == &finished.operation_id && *committed && *discard_drafts
                    },
                );
            if confirmed_discard_drafts {
                effects.discard_drafts = Some(drafts);
            } else {
                effects.resume_draft_sync = true;
            }
            effects.drain_pending_replacements = true;
        }
        effects
    }

    pub(crate) fn reconcile_local_meta(
        &mut self,
        state: &mut Snapshot,
        is_remote: bool,
        has_draft: bool,
        change_kind: Option<&str>,
    ) {
        if is_remote {
            self.pending_local_meta = None;
            return;
        }
        let Some((pushed_path, pushed_meta)) = &self.pending_local_meta else {
            return;
        };
        if !crate::workspace::same_notebook_path(state.path.as_deref(), pushed_path) {
            self.pending_local_meta = None;
            return;
        }
        if state
            .drive
            .as_ref()
            .is_some_and(|drive| drive.file_id == pushed_meta.file_id)
        {
            self.pending_local_meta = None;
            return;
        }
        let dirty = state.dirty() || has_draft;
        if let Some(disk_meta) = turbobook::drive::status_for_path(pushed_path, dirty) {
            if disk_meta.file_id != pushed_meta.file_id {
                self.pending_local_meta = None;
                if state
                    .drive
                    .as_ref()
                    .is_none_or(|drive| drive.file_id != disk_meta.file_id)
                {
                    state.drive = Some(disk_meta);
                }
                return;
            }
            let mut preserved = disk_meta;
            if preserved.state == DriveSyncState::Synced && dirty {
                preserved.state = DriveSyncState::Dirty;
            }
            state.drive = Some(preserved);
            return;
        }
        if matches!(change_kind, Some("drive_synced")) {
            self.pending_local_meta = None;
            return;
        }
        let mut preserved = pushed_meta.clone();
        if preserved.state == DriveSyncState::Synced && dirty {
            preserved.state = DriveSyncState::Dirty;
        }
        state.drive = Some(preserved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start_pull(coord: &mut DriveSyncCoordinator, op_id: &str, path: &Path, epoch: u64) -> u64 {
        coord
            .begin_remote_sync(RemoteDriveSyncStart {
                operation_id: op_id.into(),
                session_id: Some("sess-1".into()),
                path: Some(path.to_path_buf()),
                server_path: Some(path.to_path_buf()),
                mode: RemoteSyncMode::DestructivePull {
                    drafts: HashMap::new(),
                },
                initiated_epoch: epoch,
            })
            .expect("start destructive pull")
    }

    #[test]
    fn local_push_survives_disconnect_and_blocks_concurrent_remote_sync() {
        let mut coord = DriveSyncCoordinator::default();
        let push_id = coord.begin_local_push().expect("start local push");
        assert!(coord.is_in_flight());
        assert!(coord.begin_local_push().is_none());
        assert!(
            coord
                .begin_remote_sync(RemoteDriveSyncStart {
                    operation_id: "op-1".into(),
                    session_id: Some("sess-1".into()),
                    path: None,
                    server_path: None,
                    mode: RemoteSyncMode::PushOrCleanPull,
                    initiated_epoch: 1,
                })
                .is_none()
        );

        coord.on_disconnect(2);
        assert_eq!(coord.active_local_push_id(), Some(push_id));
        assert!(coord.clear_local_push(Some(push_id)));
        assert!(!coord.is_in_flight());
    }

    #[test]
    fn destructive_pull_rejects_unconfirmed_stream_release_and_discards_only_on_matching_commit() {
        let path = PathBuf::from("/tmp/coord-pull.tb");
        let mut coord = DriveSyncCoordinator::default();
        let id = start_pull(&mut coord, "op-pull-1", &path, 1);
        assert!(coord.mark_awaiting_authoritative_status(Some(id), 2));

        // Non-authoritative StreamEvent without matching completion must NOT release.
        let idle = DriveSyncServerState::default();
        let eff = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(5),
            drive_state: &idle,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(coord.has_destructive_pull());
        assert!(eff.discard_drafts.is_none());

        // Matching commit with discard_drafts=true releases and returns drafts to discard.
        let committed = DriveSyncServerState {
            in_flight: false,
            operation_id: None,
            last_pull_outcome: Some(("op-pull-1".into(), true, true)),
        };
        let eff2 = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(6),
            drive_state: &committed,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(!coord.has_destructive_pull());
        assert!(eff2.discard_drafts.is_some());
        assert!(eff2.drain_pending_replacements);
    }

    #[test]
    fn competing_unidentified_sync_schedules_deduplicated_followup_probe() {
        let path = PathBuf::from("/tmp/coord-competing.tb");
        let mut coord = DriveSyncCoordinator::default();
        let id = start_pull(&mut coord, "op-ours", &path, 1);

        // Unidentified (`operation_id: None`) busy state must mark competing, NOT confirm ours.
        let busy_none = DriveSyncServerState {
            in_flight: true,
            operation_id: None,
            last_pull_outcome: None,
        };
        let _ = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(10),
            drive_state: &busy_none,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        let op = coord.active_remote().unwrap();
        assert!(op.observed_competing_sync);
        assert!(op.confirmed_started_at_event.is_none());

        assert!(coord.mark_awaiting_authoritative_status(Some(id), 2));
        let idle = DriveSyncServerState::default();
        let eff = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(11),
            drive_state: &idle,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(eff.request_status_probe);

        // Recording probe gen 1 deduplicates subsequent idle events at the same generation.
        coord.record_pending_probe_generation(1);
        let eff_dup = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(12),
            drive_state: &idle,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(!eff_dup.request_status_probe);

        // Clearing completed probe gen 1 unlocks follow-up probes on later idle events.
        coord.clear_completed_probe_generation(1);
        let eff_after_clear = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(13),
            drive_state: &idle,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(eff_after_clear.request_status_probe);
    }

    #[test]
    fn canceled_conflict_and_mismatched_operation_id_preserve_drafts() {
        let path = PathBuf::from("/tmp/coord-outcomes.tb");
        let mut coord = DriveSyncCoordinator::default();
        let id = start_pull(&mut coord, "op-pull-a", &path, 1);
        assert!(coord.mark_awaiting_authoritative_status(Some(id), 2));

        // Direct reply confirmation rules: conflict preserves, mismatched/missing is unconfirmed,
        // canceled preserves, matching committed+discard confirms discard.
        assert_eq!(
            coord.direct_reply_confirmation(Some("op-pull-a"), true),
            DrivePullDiscardConfirmation::ConfirmedPreserve
        );
        assert_eq!(
            coord.direct_reply_confirmation(Some("op-pull-a"), false),
            DrivePullDiscardConfirmation::Unconfirmed
        );
        coord.last_observed_pull_outcome = Some(("op-other".into(), true, true));
        assert_eq!(
            coord.direct_reply_confirmation(Some("op-pull-a"), false),
            DrivePullDiscardConfirmation::Unconfirmed
        );
        coord.last_observed_pull_outcome = Some(("op-pull-a".into(), false, false));
        assert_eq!(
            coord.direct_reply_confirmation(Some("op-pull-a"), false),
            DrivePullDiscardConfirmation::ConfirmedPreserve
        );
        coord.last_observed_pull_outcome = Some(("op-pull-a".into(), true, false));
        assert_eq!(
            coord.direct_reply_confirmation(Some("op-pull-a"), false),
            DrivePullDiscardConfirmation::ConfirmedPreserve
        );
        coord.last_observed_pull_outcome = Some(("op-pull-a".into(), true, true));
        assert_eq!(
            coord.direct_reply_confirmation(Some("op-pull-a"), false),
            DrivePullDiscardConfirmation::ConfirmedDiscard
        );

        // Reconcile on conflict (committed=true, discard_drafts=false) releases WITHOUT discarding.
        let conflict = DriveSyncServerState {
            in_flight: false,
            operation_id: None,
            last_pull_outcome: Some(("op-pull-a".into(), true, false)),
        };
        let eff = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(8),
            drive_state: &conflict,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(!coord.has_destructive_pull());
        assert!(eff.discard_drafts.is_none());
        assert!(eff.resume_draft_sync);
        assert!(eff.drain_pending_replacements);
    }

    #[test]
    fn transport_loss_rejects_earlier_idle_events_and_deduplicates_delayed_probes() {
        let path = PathBuf::from("/tmp/coord-earlier.tb");
        let mut coord = DriveSyncCoordinator::default();
        let id = start_pull(&mut coord, "op-pull-1", &path, 1);

        // Confirm op-pull-1 running at event 10.
        let running = DriveSyncServerState {
            in_flight: true,
            operation_id: Some("op-pull-1".into()),
            last_pull_outcome: None,
        };
        let _ = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(10),
            drive_state: &running,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(coord.mark_awaiting_authoritative_status(Some(id), 2));

        // Earlier queued idle event (event 9 < 10) must NOT release or clear server_in_flight.
        let idle = DriveSyncServerState::default();
        let _ = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(9),
            drive_state: &idle,
            source: DriveSyncReconcileSource::StreamEvent,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(coord.has_destructive_pull());
        assert!(coord.server_in_flight());

        // Authoritative probe at event 10 confirming op absent releases cleanly.
        let eff = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(10),
            drive_state: &idle,
            source: DriveSyncReconcileSource::AuthoritativeProbe,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(!coord.has_destructive_pull());
        assert!(eff.resume_draft_sync);

        // Unconfirmed transport-lost pull receiving earlier idle status probe schedules one
        // deduplicated delayed follow-up per current_event.
        let id2 = start_pull(&mut coord, "op-pull-2", &path, 3);
        assert!(coord.mark_awaiting_authoritative_status(Some(id2), 4));
        let first =
            coord.observe_earlier_status_probe("sess-1", Some("sess-1"), 15, 14, &idle, true);
        assert!(first.safe_idle_reconcile);
        assert!(first.schedule_delayed_followup);
        let dup = coord.observe_earlier_status_probe("sess-1", Some("sess-1"), 15, 14, &idle, true);
        assert!(!dup.schedule_delayed_followup);
    }

    #[test]
    fn queued_reconnect_projection_cannot_release_newer_pull_or_invalidate_probe() {
        let path = PathBuf::from("/tmp/coord-epoch.tb");
        let mut coord = DriveSyncCoordinator::default();
        let id = start_pull(&mut coord, "op-epoch", &path, 10);
        assert!(coord.mark_awaiting_authoritative_status(Some(id), 20));
        assert!(coord.has_pending_recovery_newer_than(19));
        assert!(coord.has_pending_recovery_newer_than(20));
        assert!(!coord.has_pending_recovery_newer_than(21));

        // Queued reconnect projection from epoch 20 (<= recovery_epoch 20) MUST NOT release.
        let idle = DriveSyncServerState::default();
        let _ = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(5),
            drive_state: &idle,
            source: DriveSyncReconcileSource::ReconnectedProjection {
                subscription_epoch: 20,
            },
            is_remote: false,
            connected: true,
            resume_generation: 3,
        });
        assert!(coord.has_destructive_pull());

        // Manual reconnect probe dedup shares pending_probe_generation with competing follow-ups.
        assert!(coord.needs_manual_reconnect_projection_probe(3));
        coord.record_pending_probe_generation(3);
        assert!(!coord.needs_manual_reconnect_projection_probe(3));
        coord.record_status_probe_epoch(25);
        assert!(coord.has_pending_recovery_newer_than(25));

        // Fresh reconnect projection with epoch 26 (> recovery_epoch) releases cleanly.
        let _ = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: Some(&path),
            path_digest: None,
            source_event: Some(6),
            drive_state: &idle,
            source: DriveSyncReconcileSource::ReconnectedProjection {
                subscription_epoch: 26,
            },
            is_remote: false,
            connected: true,
            resume_generation: 3,
        });
        assert!(!coord.has_destructive_pull());
    }

    #[test]
    fn reconcile_matches_compact_path_digest_for_local_and_remote_paths() {
        let dir = tempfile::tempdir().unwrap();
        let local_path = dir.path().join("digest-local.tb");
        std::fs::write(&local_path, "{}").unwrap();
        let canon = std::fs::canonicalize(&local_path).unwrap();
        let local_digest = notebook_path_digest(&canon);

        let mut coord = DriveSyncCoordinator::default();
        let id = start_pull(&mut coord, "op-local", &local_path, 1);
        assert!(coord.mark_awaiting_authoritative_status(Some(id), 2));

        // Matching compact digest confirms our op is running (does not drop pull as mismatched path).
        let running = DriveSyncServerState {
            in_flight: true,
            operation_id: Some("op-local".into()),
            last_pull_outcome: None,
        };
        let _ = coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: None,
            path_digest: Some(&local_digest),
            source_event: Some(10),
            drive_state: &running,
            source: DriveSyncReconcileSource::AuthoritativeProbe,
            is_remote: false,
            connected: true,
            resume_generation: 1,
        });
        assert!(coord.has_destructive_pull());
        assert_eq!(
            coord.active_remote().unwrap().confirmed_started_at_event,
            Some(10)
        );

        // Remote path matches raw digest without calling local canonicalize.
        let remote_path = PathBuf::from("/remote/nonexistent/book.tb");
        let remote_digest = notebook_path_digest(&remote_path);
        let mut remote_coord = DriveSyncCoordinator::default();
        let rid = start_pull(&mut remote_coord, "op-remote", &remote_path, 1);
        assert!(remote_coord.mark_awaiting_authoritative_status(Some(rid), 2));
        let remote_running = DriveSyncServerState {
            in_flight: true,
            operation_id: Some("op-remote".into()),
            last_pull_outcome: None,
        };
        let _ = remote_coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: None,
            path_digest: Some(&remote_digest),
            source_event: Some(4),
            drive_state: &remote_running,
            source: DriveSyncReconcileSource::AuthoritativeProbe,
            is_remote: true,
            connected: true,
            resume_generation: 1,
        });
        assert!(remote_coord.has_destructive_pull());

        // Mismatched digest releases the destructive pull and resumes draft sync.
        let wrong_digest = notebook_path_digest(Path::new("/other/notebook.tb"));
        let eff = remote_coord.reconcile(DriveReconcileInput {
            session_id: "sess-1",
            current_session_id: Some("sess-1"),
            path: None,
            path_digest: Some(&wrong_digest),
            source_event: Some(5),
            drive_state: &DriveSyncServerState::default(),
            source: DriveSyncReconcileSource::AuthoritativeProbe,
            is_remote: true,
            connected: true,
            resume_generation: 1,
        });
        assert!(!remote_coord.has_destructive_pull());
        assert!(eff.resume_draft_sync);
    }

    #[test]
    fn deferred_drive_status_from_pull_a_never_releases_pull_b() {
        let path = PathBuf::from("/tmp/coord-deferred.tb");
        let mut coord = DriveSyncCoordinator::default();
        let id_a = start_pull(&mut coord, "op-a", &path, 1);
        assert!(coord.mark_awaiting_authoritative_status(Some(id_a), 10));

        let deferred_a = coord
            .build_deferred_status(Some(path.clone()), None, DriveSyncServerState::default(), 7)
            .expect("build deferred status for pull A");
        assert!(coord.deferred_status_matches_active(&deferred_a, 7));
        assert!(!coord.deferred_status_matches_active(&deferred_a, 8));

        // Pull A completes and later disconnected Pull B starts with new operation_id & epoch.
        let (cleared, _) = coord.clear_remote_sync(Some(id_a));
        assert!(cleared);
        let id_b = start_pull(&mut coord, "op-b", &path, 11);
        assert!(coord.mark_awaiting_authoritative_status(Some(id_b), 20));
        assert!(
            !coord.deferred_status_matches_active(&deferred_a, 7),
            "deferred status from Pull A must never match Pull B"
        );
    }

    #[test]
    fn build_drive_sync_request_wraps_confirmed_and_fallback_pull_in_at_notebook() {
        let path = PathBuf::from("/tmp/confirm.tb");
        let confirm = PendingDrivePullConfirm {
            path: path.clone(),
            session_id: "sess-a".into(),
            revision: 5,
            server_draft_generation: 9,
            local_draft_generation: 2,
            file_id: Some("file-1".into()),
        };
        let req = build_drive_sync_request(DriveSyncRequestSpec {
            force: false,
            pull: true,
            discard_local: true,
            confirm: Some(&confirm),
            fallback_path: None,
            fallback_session_id: None,
            fallback_file_id: None,
            operation_id: Some("op-1".into()),
        });
        assert!(matches!(
            req,
            Request::AtNotebook {
                path: p,
                expected_session: Some(s),
                request: inner,
            } if p == path && s == "sess-a" && matches!(
                *inner,
                Request::DriveSync {
                    force: false,
                    pull: true,
                    discard_local: true,
                    expected_revision: Some(5),
                    expected_draft_generation: Some(9),
                    expected_file_id: Some(ref fid),
                    operation_id: Some(ref oid),
                } if fid == "file-1" && oid == "op-1"
            )
        ));

        // Non-pull push without confirm sends bare Request::DriveSync.
        let push = build_drive_sync_request(DriveSyncRequestSpec {
            force: false,
            pull: false,
            discard_local: false,
            confirm: None,
            fallback_path: Some(&path),
            fallback_session_id: Some("sess-a"),
            fallback_file_id: Some("file-1"),
            operation_id: Some("op-push".into()),
        });
        assert!(matches!(
            push,
            Request::DriveSync {
                pull: false,
                expected_file_id: None,
                ..
            }
        ));
    }

    #[test]
    fn reconcile_local_meta_preserves_new_copy_and_respects_disk_manifest() {
        use turbobook::drive::{DriveSyncManifest, save_manifest};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta.tb");
        std::fs::write(&path, "{}").unwrap();
        let meta_a = crate::test_fixtures::sample_drive_meta("file-a", DriveSyncState::Synced);
        let meta_b = crate::test_fixtures::sample_drive_meta("file-b", DriveSyncState::Synced);
        let meta_c = crate::test_fixtures::sample_drive_meta("file-c", DriveSyncState::Synced);

        save_manifest(
            &path,
            &DriveSyncManifest {
                file_id: "file-b".into(),
                name: "demo.ipynb".into(),
                web_view_link: meta_b.web_view_link.clone(),
                head_revision_id: None,
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: None,
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        let mut coord = DriveSyncCoordinator::default();
        coord.set_pending_local_meta(path.clone(), meta_b.clone());

        // Delayed saved event carrying stale file-a is overridden by disk manifest file-b.
        let mut snap = crate::test_fixtures::sample_snapshot(2, "x = 2");
        snap.path = Some(path.clone());
        snap.saved_revision = 2;
        snap.drive = Some(meta_a);
        coord.reconcile_local_meta(&mut snap, false, true, Some("saved"));
        assert_eq!(
            snap.drive.as_ref().map(|d| d.file_id.as_str()),
            Some("file-b")
        );
        assert_eq!(
            snap.drive.as_ref().map(|d| d.state),
            Some(DriveSyncState::Dirty)
        );

        // Matching file-b clears pending_local_meta.
        snap.drive = Some(meta_b.clone());
        coord.reconcile_local_meta(&mut snap, false, false, Some("notebook_saved"));
        assert!(coord.pending_local_meta.is_none());

        // External disk manifest update to file-c overrides pending file-b and clears it.
        coord.set_pending_local_meta(path.clone(), meta_b);
        save_manifest(
            &path,
            &DriveSyncManifest {
                file_id: "file-c".into(),
                name: "demo.ipynb".into(),
                web_view_link: meta_c.web_view_link.clone(),
                head_revision_id: None,
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: None,
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();
        snap.drive = Some(meta_c);
        coord.reconcile_local_meta(&mut snap, false, false, Some("notebook_saved"));
        assert!(coord.pending_local_meta.is_none());
        assert_eq!(
            snap.drive.as_ref().map(|d| d.file_id.as_str()),
            Some("file-c")
        );
    }
}
