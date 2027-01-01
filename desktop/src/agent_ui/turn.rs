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
    // INTEGRATOR_WIRE: migrate workspace.rs:2750,2798 to insert_test_unsaved_hosted_reply and delete this #[cfg(test)] shim
    #[cfg(test)]
    #[allow(dead_code)]
    pub status: TurnStatus,
    // INTEGRATOR_WIRE: migrate workspace.rs:2750,2798 to insert_test_unsaved_hosted_reply and delete this #[cfg(test)] shim
    #[cfg(test)]
    pub unsaved: bool,
}

impl LiveTurn {
    pub(super) fn new(id: String, prompt: String, context: TurnContext) -> Self {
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

    pub(super) fn with_state(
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
            #[cfg(test)]
            status: TurnStatus::Running,
            #[cfg(test)]
            unsaved: false,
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

    #[cfg(test)]
    pub(crate) fn fixture(id: &str, prompt: &str) -> Self {
        Self::new(id.to_owned(), prompt.to_owned(), TurnContext::default())
    }

    #[cfg(test)]
    pub(crate) fn finished_fixture(id: &str, prompt: &str, status: TurnStatus) -> Self {
        Self::with_state(
            id.to_owned(),
            prompt.to_owned(),
            TurnContext::default(),
            HostedTurnState::Finished {
                status,
                reload_in_flight: false,
                reload_error: None,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn set_test_disconnected(
        &mut self,
        reason: impl Into<String>,
        manual_required: bool,
    ) {
        let attempts = self.reconnect_attempts();
        if let HostedTurnState::Running { connection, .. } = &mut self.state {
            *connection = ObserverConnection::Disconnected {
                reason: reason.into(),
                recovery: if manual_required {
                    ReconnectPolicy::ManualRequired
                } else {
                    ReconnectPolicy::AutoRetry {
                        attempts,
                        reload_in_flight: false,
                    }
                },
                reload_error: None,
            };
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_reconnecting(&mut self, attempts: u32) {
        if let HostedTurnState::Running { connection, .. } = &mut self.state {
            *connection = ObserverConnection::Reconnecting { attempts };
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_status(&mut self, status: TurnStatus) {
        match status {
            TurnStatus::Running => {
                if !self.is_running() {
                    self.state = HostedTurnState::Running {
                        connection: ObserverConnection::Connected {
                            reconnect_attempts: 0,
                        },
                        permissions: Vec::new(),
                        cancel_requested: false,
                        handle: None,
                    };
                }
            }
            terminal => {
                self.state = HostedTurnState::Finished {
                    status: terminal,
                    reload_in_flight: false,
                    reload_error: None,
                };
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_cancel_requested(&mut self, requested: bool) {
        if let HostedTurnState::Running {
            cancel_requested, ..
        } = &mut self.state
        {
            *cancel_requested = requested;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_handle(&mut self, new_handle: Option<RunningTurn>) {
        if let HostedTurnState::Running { handle, .. } = &mut self.state {
            *handle = new_handle.map(Box::new);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_manual_reconnect(&mut self) {
        if let HostedTurnState::Running {
            connection: ObserverConnection::Disconnected { recovery, .. },
            ..
        } = &mut self.state
        {
            *recovery = ReconnectPolicy::ManualRequired;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_connected_preserving_attempts(&mut self) {
        let attempts = self.reconnect_attempts();
        if let HostedTurnState::Running { connection, .. } = &mut self.state {
            *connection = ObserverConnection::Connected {
                reconnect_attempts: attempts,
            };
        }
    }

    #[cfg(test)]
    pub(crate) fn permissions_mut(&mut self) -> &mut Vec<Permission> {
        match &mut self.state {
            HostedTurnState::Running { permissions, .. } => permissions,
            HostedTurnState::Finished { .. } => {
                panic!("finished turns cannot hold permission requests")
            }
        }
    }
}
