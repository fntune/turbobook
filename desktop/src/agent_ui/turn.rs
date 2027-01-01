use crate::agent_runtime::{NotebookLink, ProviderPhase, RunningTurn, TurnContext, TurnStatus};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

static NEXT_LIVE_STREAM: AtomicU64 = AtomicU64::new(1);
static NEXT_OBSERVER_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) const MAX_AUTO_RECONNECT_ATTEMPTS: u32 = 3;

#[derive(Clone)]
pub(crate) struct Permission {
    pub id: String,
    pub title: String,
    pub choices: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProviderProgress {
    pub started: SystemTime,
    pub phase: Option<ProviderPhase>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReconnectPolicy {
    AutoRetry {
        attempts: u32,
        reload_in_flight: bool,
    },
    ManualRequired,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ObserverConnection {
    Connected {
        reconnect_attempts: u32,
    },
    Reconnecting {
        attempts: u32,
    },
    Disconnected {
        reason: String,
        recovery: ReconnectPolicy,
        reload_error: Option<String>,
    },
}

pub(crate) enum HostedTurnState {
    Running {
        connection: ObserverConnection,
        permissions: Vec<Permission>,
        cancel_requested: bool,
        handle: Option<Box<RunningTurn>>,
    },
    /// Terminal in memory while awaiting save confirmation or user copy/discard.
    /// Unsaved reply state lives solely in `UnsavedReplyLedger`.
    Finished {
        status: TurnStatus,
        reload_in_flight: bool,
        reload_error: Option<String>,
    },
}

pub(crate) struct LiveTurn {
    pub id: String,
    pub stream: u64,
    pub observer_generation: u64,
    pub context: TurnContext,
    // Appends leave this revision intact until another part of the turn changes.
    pub revision: u64,
    pub prompt: String,
    pub text: String,
    pub activity: Vec<String>,
    pub provider: Option<ProviderProgress>,
    pub links: Vec<NotebookLink>,
    pub state: HostedTurnState,
}

impl LiveTurn {
    pub(crate) fn new(id: String, prompt: String, context: TurnContext) -> Self {
        Self::with_state(
            id,
            prompt,
            context,
            HostedTurnState::Running {
                connection: ObserverConnection::Connected {
                    reconnect_attempts: 0,
                },
                permissions: Vec::new(),
                cancel_requested: false,
                handle: None,
            },
        )
    }

    pub(super) fn new_reconnecting(
        id: String,
        prompt: String,
        context: TurnContext,
        attempts: u32,
        cancel_requested: bool,
    ) -> Self {
        Self::with_state(
            id,
            prompt,
            context,
            HostedTurnState::Running {
                connection: ObserverConnection::Reconnecting { attempts },
                permissions: Vec::new(),
                cancel_requested,
                handle: None,
            },
        )
    }

    pub(crate) fn with_state(
        id: String,
        prompt: String,
        context: TurnContext,
        state: HostedTurnState,
    ) -> Self {
        Self {
            id,
            stream: NEXT_LIVE_STREAM.fetch_add(1, Ordering::Relaxed),
            observer_generation: NEXT_OBSERVER_GENERATION.fetch_add(1, Ordering::Relaxed),
            context,
            revision: 0,
            prompt,
            text: String::new(),
            activity: Vec::new(),
            provider: None,
            links: Vec::new(),
            state,
        }
    }

    pub(crate) fn status(&self) -> &TurnStatus {
        match &self.state {
            HostedTurnState::Running { .. } => &TurnStatus::Running,
            HostedTurnState::Finished { status, .. } => status,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(self.state, HostedTurnState::Running { .. })
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        matches!(
            self.state,
            HostedTurnState::Running {
                connection: ObserverConnection::Disconnected { .. }
                    | ObserverConnection::Reconnecting { .. },
                ..
            }
        )
    }

    pub(crate) fn is_reconnecting(&self) -> bool {
        matches!(
            self.state,
            HostedTurnState::Running {
                connection: ObserverConnection::Reconnecting { .. },
                ..
            }
        )
    }

    pub(crate) fn disconnected_reason(&self) -> Option<&str> {
        match &self.state {
            HostedTurnState::Running {
                connection: ObserverConnection::Disconnected { reason, .. },
                ..
            } => Some(reason.as_str()),
            _ => None,
        }
    }

    pub(crate) fn needs_manual_reconnect(&self) -> bool {
        matches!(
            self.state,
            HostedTurnState::Running {
                connection: ObserverConnection::Disconnected {
                    recovery: ReconnectPolicy::ManualRequired,
                    ..
                },
                ..
            }
        )
    }

    pub(crate) fn cancel_requested(&self) -> bool {
        matches!(
            self.state,
            HostedTurnState::Running {
                cancel_requested: true,
                ..
            }
        )
    }

    pub(crate) fn permissions(&self) -> &[Permission] {
        match &self.state {
            HostedTurnState::Running { permissions, .. } => permissions.as_slice(),
            HostedTurnState::Finished { .. } => &[],
        }
    }

    pub(crate) fn reconnect_attempts(&self) -> u32 {
        match &self.state {
            HostedTurnState::Running { connection, .. } => match connection {
                ObserverConnection::Connected { reconnect_attempts } => *reconnect_attempts,
                ObserverConnection::Reconnecting { attempts } => *attempts,
                ObserverConnection::Disconnected {
                    recovery: ReconnectPolicy::AutoRetry { attempts, .. },
                    ..
                } => *attempts,
                ObserverConnection::Disconnected {
                    recovery: ReconnectPolicy::ManualRequired,
                    ..
                } => MAX_AUTO_RECONNECT_ATTEMPTS,
            },
            HostedTurnState::Finished { .. } => 0,
        }
    }

    pub(crate) fn reload_in_flight(&self) -> bool {
        match &self.state {
            HostedTurnState::Running {
                connection:
                    ObserverConnection::Disconnected {
                        recovery:
                            ReconnectPolicy::AutoRetry {
                                reload_in_flight, ..
                            },
                        ..
                    },
                ..
            } => *reload_in_flight,
            HostedTurnState::Finished {
                reload_in_flight, ..
            } => *reload_in_flight,
            _ => false,
        }
    }

    pub(super) fn set_reload_in_flight(&mut self, in_flight: bool) {
        match &mut self.state {
            HostedTurnState::Running {
                connection:
                    ObserverConnection::Disconnected {
                        recovery:
                            ReconnectPolicy::AutoRetry {
                                reload_in_flight, ..
                            },
                        ..
                    },
                ..
            } => *reload_in_flight = in_flight,
            HostedTurnState::Finished {
                reload_in_flight, ..
            } => *reload_in_flight = in_flight,
            _ => {}
        }
    }

    pub(crate) fn reload_error(&self) -> Option<&str> {
        match &self.state {
            HostedTurnState::Running {
                connection: ObserverConnection::Disconnected { reload_error, .. },
                ..
            } => reload_error.as_deref(),
            HostedTurnState::Finished { reload_error, .. } => reload_error.as_deref(),
            _ => None,
        }
    }

    pub(super) fn set_reload_error(&mut self, error: Option<String>) {
        match &mut self.state {
            HostedTurnState::Running {
                connection: ObserverConnection::Disconnected { reload_error, .. },
                ..
            } => *reload_error = error,
            HostedTurnState::Finished { reload_error, .. } => *reload_error = error,
            _ => {}
        }
    }

    pub(crate) fn live_revision(&self) -> (u64, u64) {
        (self.stream, self.revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_turn_state_scopes_reload_error_reconnect_policy_and_permissions() {
        let mut live = LiveTurn::new("turn-1".into(), "Ask".into(), TurnContext::default());
        assert!(live.is_running());
        assert!(!live.is_disconnected());
        assert_eq!(live.reconnect_attempts(), 0);
        assert!(live.reload_error().is_none());

        live.state = HostedTurnState::Running {
            connection: ObserverConnection::Disconnected {
                reason: "SSH dropped".into(),
                recovery: ReconnectPolicy::AutoRetry {
                    attempts: 2,
                    reload_in_flight: true,
                },
                reload_error: Some("Could not reload thread history.".into()),
            },
            permissions: vec![Permission {
                id: "p1".into(),
                title: "Allow?".into(),
                choices: vec![],
            }],
            cancel_requested: false,
            handle: None,
        };
        assert!(live.is_disconnected());
        assert!(!live.needs_manual_reconnect());
        assert!(live.reload_in_flight());
        assert_eq!(live.reconnect_attempts(), 2);
        assert_eq!(
            live.reload_error(),
            Some("Could not reload thread history.")
        );
        assert_eq!(live.permissions().len(), 1);

        // Replacing observer or transitioning to Connected automatically drops stale reload_error.
        let replacement = LiveTurn::new_reconnecting(
            "turn-1".into(),
            "Ask".into(),
            TurnContext::default(),
            2,
            false,
        );
        assert!(replacement.observer_generation > live.observer_generation);
        assert!(replacement.is_reconnecting());
        assert!(replacement.reload_error().is_none());

        // ManualRequired reports MAX_AUTO_RECONNECT_ATTEMPTS and Finished carries no permissions.
        live.state = HostedTurnState::Running {
            connection: ObserverConnection::Disconnected {
                reason: "dead host".into(),
                recovery: ReconnectPolicy::ManualRequired,
                reload_error: None,
            },
            permissions: vec![],
            cancel_requested: false,
            handle: None,
        };
        assert!(live.needs_manual_reconnect());
        assert_eq!(live.reconnect_attempts(), MAX_AUTO_RECONNECT_ATTEMPTS);

        let finished = LiveTurn::with_state(
            "turn-1".into(),
            "Ask".into(),
            TurnContext::default(),
            HostedTurnState::Finished {
                status: TurnStatus::Complete,
                reload_in_flight: false,
                reload_error: None,
            },
        );
        assert!(!finished.is_running());
        assert_eq!(*finished.status(), TurnStatus::Complete);
        assert!(finished.permissions().is_empty());
    }
}
