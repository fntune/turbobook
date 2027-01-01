use super::drive_sync::DeferredDriveStatusReconcile;

pub(crate) const MAX_STATUS_PROBE_RETRIES: u8 = 3;
pub(crate) const MAX_FRESH_SUBSCRIPTION_STALE_RETRIES: u8 = 3;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum RecoveryPhase {
    #[default]
    Idle,
    /// `StreamFrame::Resumed` or manual reconnect issued a compact `Request::Status` probe.
    ProbingStatus {
        session_id: String,
        attempt: u8,
        awaiting_widgets: bool,
    },
    /// Status probe returned `target_sequence > current_event`; waiting for stream to catch up
    /// without skipping intermediate `SessionChange` frames.
    CatchingUp {
        session_id: String,
        target_sequence: u64,
        awaiting_widgets: bool,
        deferred_kernel_generation: Option<u64>,
        deferred_drive_status: Option<DeferredDriveStatusReconcile>,
    },
    /// Status probe exhausted retries or session changed; opening a fresh `cursor = None`
    /// subscription keeping the same `actor` / `Attachment`.
    OpeningFreshSubscription {
        session_id: String,
        stale_projection_retries: u8,
        awaiting_widgets: bool,
    },
    /// All automatic recovery exhausted; surfaces visible Retry action in status bar.
    Failed {
        session_id: Option<String>,
        message: String,
        awaiting_widgets: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CompletedCatchup {
    pub(crate) session_id: String,
    pub(crate) target_sequence: u64,
    pub(crate) deferred_kernel_generation: Option<u64>,
    pub(crate) deferred_drive_status: Option<DeferredDriveStatusReconcile>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ProbeFailureAction {
    Ignore,
    RetryProbe { next_attempt: u8 },
    OpenFreshSubscription,
    Fail { message: String },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ReconnectController {
    /// Bumped on every subscription stream replacement (retires old reader frames).
    subscription_generation: u64,
    /// Bumped on every resume/probe cycle (invalidates stale status probes).
    probe_generation: u64,
    phase: RecoveryPhase,
}

impl ReconnectController {
    pub(crate) fn subscription_generation(&self) -> u64 {
        self.subscription_generation
    }

    pub(crate) fn next_subscription_generation(&mut self) -> u64 {
        self.subscription_generation = self.subscription_generation.wrapping_add(1);
        self.subscription_generation
    }

    pub(crate) fn probe_generation(&self) -> u64 {
        self.probe_generation
    }

    pub(crate) fn bump_probe_generation(&mut self) -> u64 {
        self.probe_generation = self.probe_generation.wrapping_add(1);
        self.probe_generation
    }

    pub(crate) fn recovery_error(&self) -> Option<&str> {
        match &self.phase {
            RecoveryPhase::Failed { message, .. } => Some(message.as_str()),
            _ => None,
        }
    }

    pub(crate) fn awaiting_widgets(&self) -> bool {
        match &self.phase {
            RecoveryPhase::ProbingStatus {
                awaiting_widgets, ..
            }
            | RecoveryPhase::CatchingUp {
                awaiting_widgets, ..
            }
            | RecoveryPhase::OpeningFreshSubscription {
                awaiting_widgets, ..
            }
            | RecoveryPhase::Failed {
                awaiting_widgets, ..
            } => *awaiting_widgets,
            RecoveryPhase::Idle => false,
        }
    }

    pub(crate) fn is_replay_pending(&self) -> bool {
        match &self.phase {
            RecoveryPhase::CatchingUp { .. } => true,
            RecoveryPhase::ProbingStatus {
                awaiting_widgets, ..
            }
            | RecoveryPhase::OpeningFreshSubscription {
                awaiting_widgets, ..
            }
            | RecoveryPhase::Failed {
                awaiting_widgets, ..
            } => *awaiting_widgets,
            RecoveryPhase::Idle => false,
        }
    }

    pub(crate) fn session_id(&self) -> Option<&str> {
        match &self.phase {
            RecoveryPhase::ProbingStatus { session_id, .. }
            | RecoveryPhase::CatchingUp { session_id, .. }
            | RecoveryPhase::OpeningFreshSubscription { session_id, .. } => {
                Some(session_id.as_str())
            }
            RecoveryPhase::Failed { session_id, .. } => session_id.as_deref(),
            RecoveryPhase::Idle => None,
        }
    }

    pub(crate) fn deferred_drive_status(&self) -> Option<&DeferredDriveStatusReconcile> {
        match &self.phase {
            RecoveryPhase::CatchingUp {
                deferred_drive_status,
                ..
            } => deferred_drive_status.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn on_connected(&mut self) {
        self.bump_probe_generation();
        self.clear_error_preserving_replay();
    }

    pub(crate) fn on_disconnect(&mut self) {
        self.next_subscription_generation();
        self.bump_probe_generation();
        self.phase = RecoveryPhase::Idle;
    }

    pub(crate) fn clear_recovery_state(&mut self) -> Option<String> {
        let cleared_error = match &self.phase {
            RecoveryPhase::Failed { message, .. } => Some(message.clone()),
            _ => None,
        };
        match &self.phase {
            RecoveryPhase::Failed {
                session_id,
                awaiting_widgets,
                ..
            } => {
                if *awaiting_widgets && let Some(sid) = session_id.clone() {
                    self.phase = RecoveryPhase::ProbingStatus {
                        session_id: sid,
                        attempt: 0,
                        awaiting_widgets: true,
                    };
                } else {
                    self.phase = RecoveryPhase::Idle;
                }
            }
            RecoveryPhase::OpeningFreshSubscription {
                session_id,
                awaiting_widgets,
                ..
            } => {
                if *awaiting_widgets {
                    self.phase = RecoveryPhase::ProbingStatus {
                        session_id: session_id.clone(),
                        attempt: 0,
                        awaiting_widgets: true,
                    };
                } else {
                    self.phase = RecoveryPhase::Idle;
                }
            }
            RecoveryPhase::Idle
            | RecoveryPhase::ProbingStatus { .. }
            | RecoveryPhase::CatchingUp { .. } => {}
        }
        cleared_error
    }

    fn clear_error_preserving_replay(&mut self) {
        if matches!(
            self.phase,
            RecoveryPhase::Failed { .. } | RecoveryPhase::OpeningFreshSubscription { .. }
        ) {
            self.phase = RecoveryPhase::Idle;
        }
    }

    pub(crate) fn begin_resumed_replay(
        &mut self,
        session_id: String,
        awaiting_widgets: bool,
    ) -> u64 {
        let probe_generation = self.bump_probe_generation();
        if awaiting_widgets {
            self.phase = RecoveryPhase::ProbingStatus {
                session_id,
                attempt: 0,
                awaiting_widgets: true,
            };
        } else if matches!(
            self.phase,
            RecoveryPhase::Failed { .. } | RecoveryPhase::OpeningFreshSubscription { .. }
        ) {
            self.phase = RecoveryPhase::Idle;
        }
        probe_generation
    }

    pub(crate) fn begin_drive_status_probe(&mut self) -> u64 {
        let probe_generation = self.bump_probe_generation();
        if matches!(
            self.phase,
            RecoveryPhase::Failed { .. } | RecoveryPhase::OpeningFreshSubscription { .. }
        ) {
            let awaiting_widgets = self.awaiting_widgets();
            if let Some(session_id) = self.session_id().map(str::to_owned)
                && awaiting_widgets
            {
                self.phase = RecoveryPhase::ProbingStatus {
                    session_id,
                    attempt: 0,
                    awaiting_widgets: true,
                };
            } else {
                self.phase = RecoveryPhase::Idle;
            }
        }
        probe_generation
    }

    pub(crate) fn begin_manual_retry(&mut self) -> (u64, Option<String>, Option<String>) {
        let existing_session = self.session_id().map(str::to_owned);
        let cleared_error = self.clear_recovery_state();
        let probe_generation = self.bump_probe_generation();
        (probe_generation, existing_session, cleared_error)
    }

    pub(crate) fn on_kernel_widgets_reset(&mut self) {
        match &mut self.phase {
            RecoveryPhase::CatchingUp {
                awaiting_widgets,
                deferred_kernel_generation,
                deferred_drive_status,
                ..
            } => {
                if deferred_drive_status.is_some() {
                    *awaiting_widgets = false;
                    *deferred_kernel_generation = None;
                } else {
                    self.phase = RecoveryPhase::Idle;
                }
            }
            RecoveryPhase::OpeningFreshSubscription {
                awaiting_widgets, ..
            }
            | RecoveryPhase::Failed {
                awaiting_widgets, ..
            } => {
                *awaiting_widgets = false;
            }
            RecoveryPhase::ProbingStatus { .. } | RecoveryPhase::Idle => {
                self.phase = RecoveryPhase::Idle;
            }
        }
    }

    pub(crate) fn on_session_changed_status(&mut self) {
        self.phase = RecoveryPhase::Idle;
    }

    pub(crate) fn prune_deferred_drive_status(
        &mut self,
        matches_active: impl FnOnce(&DeferredDriveStatusReconcile) -> bool,
    ) {
        let stale = self
            .deferred_drive_status()
            .is_some_and(|deferred| !matches_active(deferred));
        if !stale {
            return;
        }
        let drop_phase = if let RecoveryPhase::CatchingUp {
            awaiting_widgets,
            deferred_kernel_generation,
            deferred_drive_status,
            ..
        } = &mut self.phase
        {
            *deferred_drive_status = None;
            !*awaiting_widgets && deferred_kernel_generation.is_none()
        } else {
            false
        };
        if drop_phase {
            self.phase = RecoveryPhase::Idle;
        }
    }

    pub(crate) fn has_higher_target(&self, session_id: &str, event: u64) -> bool {
        matches!(
            &self.phase,
            RecoveryPhase::CatchingUp {
                session_id: sid,
                target_sequence,
                ..
            } if sid == session_id && *target_sequence > event
        )
    }

    pub(crate) fn record_target_for_same_session(
        &mut self,
        session_id: &str,
        status_event: u64,
        clear_deferred_if_equal: bool,
    ) {
        match &mut self.phase {
            RecoveryPhase::ProbingStatus {
                session_id: sid,
                awaiting_widgets,
                ..
            } if sid == session_id => {
                let sid = sid.clone();
                let awaiting = *awaiting_widgets;
                self.phase = RecoveryPhase::CatchingUp {
                    session_id: sid,
                    target_sequence: status_event,
                    awaiting_widgets: awaiting,
                    deferred_kernel_generation: None,
                    deferred_drive_status: None,
                };
            }
            RecoveryPhase::CatchingUp {
                session_id: sid,
                target_sequence,
                deferred_drive_status,
                deferred_kernel_generation,
                ..
            } if sid == session_id => {
                let target = (*target_sequence).max(status_event);
                *target_sequence = target;
                if clear_deferred_if_equal && target == status_event {
                    *deferred_drive_status = None;
                    *deferred_kernel_generation = None;
                }
            }
            _ => {}
        }
    }

    pub(crate) fn arm_future_catchup(
        &mut self,
        session_id: String,
        status_event: u64,
        deferred_drive: Option<DeferredDriveStatusReconcile>,
        deferred_kernel_gen: Option<u64>,
    ) {
        match &mut self.phase {
            RecoveryPhase::ProbingStatus {
                session_id: sid,
                awaiting_widgets,
                ..
            } if *sid == session_id => {
                let awaiting = *awaiting_widgets;
                self.phase = RecoveryPhase::CatchingUp {
                    session_id,
                    target_sequence: status_event,
                    awaiting_widgets: awaiting,
                    deferred_kernel_generation: deferred_kernel_gen,
                    deferred_drive_status: deferred_drive,
                };
            }
            RecoveryPhase::CatchingUp {
                session_id: sid,
                target_sequence,
                deferred_drive_status,
                deferred_kernel_generation,
                ..
            } if *sid == session_id => {
                let upgrading = status_event >= *target_sequence;
                *target_sequence = (*target_sequence).max(status_event);
                if upgrading {
                    if deferred_drive.is_some() {
                        *deferred_drive_status = deferred_drive;
                    }
                    if deferred_kernel_gen.is_some() {
                        *deferred_kernel_generation = deferred_kernel_gen;
                    }
                }
            }
            _ if deferred_drive.is_some() || deferred_kernel_gen.is_some() => {
                self.phase = RecoveryPhase::CatchingUp {
                    session_id,
                    target_sequence: status_event,
                    awaiting_widgets: false,
                    deferred_kernel_generation: deferred_kernel_gen,
                    deferred_drive_status: deferred_drive,
                };
            }
            _ => {}
        }
    }

    pub(crate) fn has_catchup_target(&self) -> bool {
        matches!(self.phase, RecoveryPhase::CatchingUp { .. })
    }

    pub(crate) fn take_caught_up(
        &mut self,
        current_session: Option<&str>,
        current_event: u64,
    ) -> Option<CompletedCatchup> {
        let caught_up = match &self.phase {
            RecoveryPhase::CatchingUp {
                session_id,
                target_sequence,
                ..
            } => current_session == Some(session_id.as_str()) && current_event >= *target_sequence,
            _ => false,
        };
        if !caught_up {
            return None;
        }
        match std::mem::take(&mut self.phase) {
            RecoveryPhase::CatchingUp {
                session_id,
                target_sequence,
                deferred_kernel_generation,
                deferred_drive_status,
                ..
            } => Some(CompletedCatchup {
                session_id,
                target_sequence,
                deferred_kernel_generation,
                deferred_drive_status,
            }),
            _ => unreachable!(),
        }
    }

    /// Evaluate projection completion BEFORE bumping `probe_generation` on reconnect/new_session!
    pub(crate) fn projection_completes_idle_drive_probe(
        &self,
        session_id: &str,
        projection_sequence: u64,
        matches_active: impl FnOnce(&DeferredDriveStatusReconcile) -> bool,
    ) -> bool {
        matches!(
            &self.phase,
            RecoveryPhase::CatchingUp {
                session_id: sid,
                target_sequence,
                deferred_drive_status: Some(deferred),
                ..
            } if sid == session_id
                && projection_sequence >= *target_sequence
                && !deferred.drive_state.in_flight
                && matches_active(deferred)
        )
    }

    pub(crate) fn on_projection(
        &mut self,
        session_id: &str,
        projection_sequence: u64,
        new_session: bool,
        reconnected: bool,
        stale_reconnect_for_drive_probe: bool,
    ) -> (bool, Option<String>) {
        if new_session || (reconnected && !stale_reconnect_for_drive_probe) {
            self.bump_probe_generation();
        }
        let completed_resumed_replay = !new_session
            && match &self.phase {
                RecoveryPhase::ProbingStatus {
                    session_id: sid,
                    awaiting_widgets: true,
                    ..
                }
                | RecoveryPhase::OpeningFreshSubscription {
                    session_id: sid,
                    awaiting_widgets: true,
                    ..
                }
                | RecoveryPhase::Failed {
                    session_id: Some(sid),
                    awaiting_widgets: true,
                    ..
                } => sid == session_id,
                RecoveryPhase::CatchingUp {
                    session_id: sid,
                    target_sequence,
                    ..
                } => sid == session_id && projection_sequence >= *target_sequence,
                _ => false,
            };
        let should_drop_replay = new_session
            || match &self.phase {
                RecoveryPhase::ProbingStatus {
                    session_id: sid,
                    awaiting_widgets: true,
                    ..
                }
                | RecoveryPhase::OpeningFreshSubscription {
                    session_id: sid,
                    awaiting_widgets: true,
                    ..
                } => sid != session_id || completed_resumed_replay,
                RecoveryPhase::CatchingUp {
                    session_id: sid,
                    target_sequence,
                    ..
                } => sid != session_id || projection_sequence >= *target_sequence,
                RecoveryPhase::Failed {
                    session_id: Some(sid),
                    awaiting_widgets: true,
                    ..
                } => sid != session_id || completed_resumed_replay,
                _ => false,
            };
        let mut cleared_error = None;
        if should_drop_replay {
            if let RecoveryPhase::Failed { message, .. } = &self.phase {
                cleared_error = Some(message.clone());
            }
            self.phase = RecoveryPhase::Idle;
        }
        if (new_session
            || (reconnected && !stale_reconnect_for_drive_probe)
            || completed_resumed_replay)
            && let Some(err) = self.clear_recovery_state()
        {
            cleared_error = Some(err);
        }
        (completed_resumed_replay, cleared_error)
    }

    pub(crate) fn on_status_probe_failure(
        &mut self,
        expected_session: &str,
        probe_generation: u64,
        attempt: u8,
        still_waiting_drive: bool,
        connected: bool,
        error_detail: String,
    ) -> ProbeFailureAction {
        if probe_generation != self.probe_generation {
            return ProbeFailureAction::Ignore;
        }
        let still_waiting_replay = matches!(
            &self.phase,
            RecoveryPhase::ProbingStatus {
                session_id,
                awaiting_widgets: true,
                ..
            } if session_id == expected_session
        );
        if !still_waiting_replay && !still_waiting_drive {
            return ProbeFailureAction::Ignore;
        }
        if attempt < MAX_STATUS_PROBE_RETRIES && connected {
            let next_attempt = attempt + 1;
            if let RecoveryPhase::ProbingStatus { attempt: slot, .. } = &mut self.phase {
                *slot = next_attempt;
            }
            return ProbeFailureAction::RetryProbe { next_attempt };
        }
        if !matches!(self.phase, RecoveryPhase::OpeningFreshSubscription { .. }) {
            let awaiting_widgets = self.awaiting_widgets();
            self.phase = RecoveryPhase::OpeningFreshSubscription {
                session_id: expected_session.to_owned(),
                stale_projection_retries: 0,
                awaiting_widgets,
            };
            ProbeFailureAction::OpenFreshSubscription
        } else {
            let awaiting_widgets = self.awaiting_widgets();
            self.phase = RecoveryPhase::Failed {
                session_id: Some(expected_session.to_owned()),
                message: error_detail.clone(),
                awaiting_widgets,
            };
            ProbeFailureAction::Fail {
                message: error_detail,
            }
        }
    }

    pub(crate) fn on_fresh_subscription_obsolete(&mut self, connected: bool) -> bool {
        if !connected {
            return false;
        }
        if let RecoveryPhase::OpeningFreshSubscription {
            stale_projection_retries,
            ..
        } = &mut self.phase
            && *stale_projection_retries < MAX_FRESH_SUBSCRIPTION_STALE_RETRIES
        {
            *stale_projection_retries += 1;
            return true;
        }
        false
    }

    pub(crate) fn mark_failed(&mut self, session_id: Option<String>, message: String) {
        let awaiting_widgets = self.awaiting_widgets();
        self.phase = RecoveryPhase::Failed {
            session_id,
            message,
            awaiting_widgets,
        };
    }

    pub(crate) fn begin_fresh_subscription_for_session_change(&mut self, session_id: String) {
        self.phase = RecoveryPhase::OpeningFreshSubscription {
            session_id,
            stale_projection_retries: 0,
            awaiting_widgets: false,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_controller_transitions_through_probe_retries_fresh_sub_and_failure() {
        let mut rc = ReconnectController::default();
        let gen1 = rc.begin_resumed_replay("sess-1".into(), true);
        assert!(rc.is_replay_pending());

        // Stale probe generation is ignored.
        assert_eq!(
            rc.on_status_probe_failure(
                "sess-1",
                gen1.wrapping_sub(1),
                0,
                false,
                true,
                "err".into()
            ),
            ProbeFailureAction::Ignore
        );

        // Retries 0..3 -> RetryProbe, then OpenFreshSubscription, then Fail.
        for attempt in 0..MAX_STATUS_PROBE_RETRIES {
            assert_eq!(
                rc.on_status_probe_failure("sess-1", gen1, attempt, false, true, "err".into()),
                ProbeFailureAction::RetryProbe {
                    next_attempt: attempt + 1
                }
            );
        }
        assert_eq!(
            rc.on_status_probe_failure(
                "sess-1",
                gen1,
                MAX_STATUS_PROBE_RETRIES,
                false,
                true,
                "err".into(),
            ),
            ProbeFailureAction::OpenFreshSubscription
        );
        assert!(rc.is_replay_pending());

        // Bounded obsolete projection retries (3), then stops.
        for _ in 0..MAX_FRESH_SUBSCRIPTION_STALE_RETRIES {
            assert!(rc.on_fresh_subscription_obsolete(true));
        }
        assert!(!rc.on_fresh_subscription_obsolete(true));

        rc.mark_failed(Some("sess-1".into()), "failed".into());
        assert_eq!(rc.recovery_error(), Some("failed"));
        assert!(rc.is_replay_pending());

        let (gen2, sid, cleared) = rc.begin_manual_retry();
        assert!(gen2 > gen1);
        assert_eq!(sid.as_deref(), Some("sess-1"));
        assert_eq!(cleared.as_deref(), Some("failed"));
        assert!(rc.recovery_error().is_none());
        assert!(rc.is_replay_pending());
    }

    #[test]
    fn catching_up_preserves_higher_target_and_completes_at_sequence() {
        let mut rc = ReconnectController::default();
        let _ = rc.begin_resumed_replay("sess-1".into(), true);
        rc.arm_future_catchup("sess-1".into(), 12, None, Some(2));
        assert!(rc.has_higher_target("sess-1", 10));
        assert!(rc.take_caught_up(Some("sess-1"), 11).is_none());

        let done = rc.take_caught_up(Some("sess-1"), 12).expect("caught up");
        assert_eq!(done.target_sequence, 12);
        assert_eq!(done.deferred_kernel_generation, Some(2));
        assert!(!rc.is_replay_pending());
    }

    #[test]
    fn on_projection_completes_replay_clears_errors_and_respects_stale_drive_reconnect() {
        use crate::notebook::drive_sync::DriveSyncServerState;

        let mut rc = ReconnectController::default();
        let gen1 = rc.begin_resumed_replay("sess-1".into(), true);
        let deferred = DeferredDriveStatusReconcile {
            path: None,
            path_digest: None,
            drive_state: DriveSyncServerState::default(),
            operation_id: Some("op-1".into()),
            recovery_epoch: Some(5),
            resume_generation: gen1,
        };
        rc.arm_future_catchup("sess-1".into(), 10, Some(deferred), Some(3));
        assert!(rc.projection_completes_idle_drive_probe("sess-1", 10, |d| {
            d.operation_id.as_deref() == Some("op-1")
        }));

        // Stale reconnect projection for an active Drive probe must NOT bump probe_generation!
        let before_gen = rc.probe_generation();
        let (completed, _) = rc.on_projection("sess-1", 8, false, true, true);
        assert!(!completed);
        assert_eq!(rc.probe_generation(), before_gen);
        assert!(rc.is_replay_pending());

        // Same-session projection reaching target_sequence completes replay & clears phase.
        let (completed, _) = rc.on_projection("sess-1", 10, false, false, false);
        assert!(completed);
        assert!(!rc.is_replay_pending());

        // Failed recovery error clears cleanly on fresh reconnected projection.
        let _ = rc.begin_resumed_replay("sess-1".into(), true);
        rc.mark_failed(Some("sess-1".into()), "probe failed".into());
        let (completed, cleared_err) = rc.on_projection("sess-1", 12, false, true, false);
        assert!(completed);
        assert_eq!(cleared_err.as_deref(), Some("probe failed"));
        assert!(rc.recovery_error().is_none());
    }

    #[test]
    fn higher_target_and_deferred_drive_pruning_behave_monotonically() {
        use crate::notebook::drive_sync::DriveSyncServerState;

        let mut rc = ReconnectController::default();
        let gen1 = rc.begin_resumed_replay("sess-1".into(), true);
        let deferred = DeferredDriveStatusReconcile {
            path: None,
            path_digest: None,
            drive_state: DriveSyncServerState::default(),
            operation_id: Some("op-a".into()),
            recovery_epoch: Some(2),
            resume_generation: gen1,
        };
        rc.arm_future_catchup("sess-1".into(), 20, Some(deferred), Some(4));

        // Lower status_event must NEVER downgrade target_sequence or clobber deferred kernel gen.
        rc.arm_future_catchup("sess-1".into(), 15, None, Some(2));
        assert!(rc.has_higher_target("sess-1", 19));
        rc.record_target_for_same_session("sess-1", 15, true);
        assert!(rc.has_higher_target("sess-1", 19));

        // Kernel widget reset preserves deferred Drive status catchup while dropping widget wait.
        rc.on_kernel_widgets_reset();
        assert!(!rc.awaiting_widgets());
        assert!(rc.deferred_drive_status().is_some());

        // Pruning a stale deferred Drive status when nothing else is awaited returns to Idle.
        rc.prune_deferred_drive_status(|_| false);
        assert!(!rc.is_replay_pending());
        assert!(!rc.has_catchup_target());
    }
}
