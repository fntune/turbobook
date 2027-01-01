//! Worker process supervision, exclusive async operation coordination, and retiring-worker barrier.
//!
//! - [`ExclusiveOp`] makes overlapping exclusive async operations (`DriveSync`, `BackendSwitch`,
//!   `CheckpointProbe`, `CheckpointReconnect`) a compile-time impossibility.
//! - [`WorkerSupervisor`] owns the active [`Worker`], generation counters, pending/expired worker
//!   RPCs, retiring-worker exit/forwarder barrier, and worker forwarder handles in a single
//!   `HashMap<u64, JoinHandle<()>>` (eliminating the former parallel `active_worker_forwarders`
//!   `HashSet<u64>`).

use super::{AsyncResult, Fault, MAX_EXPIRED_CHECKPOINTS, Message, branches};
use crate::{
    colab::{KernelBackend, OwnedColabAllocation},
    protocol::{Actor, Reply, StdinPrompt},
    worker::{Worker, WorkerEvent},
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(in crate::session) enum ExclusiveOp {
    Idle,
    DriveSync {
        operation_id: Option<String>,
    },
    BackendSwitch {
        cancel: Arc<AtomicBool>,
        task: Option<JoinHandle<()>>,
    },
    CheckpointProbe,
    CheckpointReconnect {
        cancel: Arc<AtomicBool>,
        task: Option<JoinHandle<()>>,
    },
}

impl ExclusiveOp {
    pub(in crate::session) fn is_drive_sync(&self) -> bool {
        matches!(self, Self::DriveSync { .. })
    }

    pub(in crate::session) fn drive_sync_operation_id(&self) -> Option<&str> {
        match self {
            Self::DriveSync { operation_id } => operation_id.as_deref(),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::session) fn is_backend_switch(&self) -> bool {
        matches!(self, Self::BackendSwitch { .. })
    }

    pub(in crate::session) fn is_checkpoint_async(&self) -> bool {
        matches!(
            self,
            Self::CheckpointProbe | Self::CheckpointReconnect { .. }
        )
    }

    pub(in crate::session) fn is_worker_init(&self) -> bool {
        matches!(
            self,
            Self::BackendSwitch { .. } | Self::CheckpointReconnect { .. }
        )
    }

    pub(in crate::session) fn has_running_task(&self) -> bool {
        match self {
            Self::BackendSwitch { task, .. } | Self::CheckpointReconnect { task, .. } => {
                task.as_ref().is_some_and(|handle| !handle.is_finished())
            }
            Self::Idle | Self::DriveSync { .. } | Self::CheckpointProbe => false,
        }
    }

    pub(in crate::session) fn request_cancel(&self) {
        if let Self::BackendSwitch { cancel, .. } | Self::CheckpointReconnect { cancel, .. } = self
        {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    pub(in crate::session) fn take_task_for_join(&mut self) -> Option<JoinHandle<()>> {
        match self {
            Self::BackendSwitch { cancel, task, .. }
            | Self::CheckpointReconnect { cancel, task } => {
                cancel.store(true, Ordering::SeqCst);
                task.take()
            }
            Self::Idle | Self::DriveSync { .. } | Self::CheckpointProbe => None,
        }
    }

    pub(in crate::session) fn finish_drive_sync(&mut self) -> Option<String> {
        if matches!(self, Self::DriveSync { .. })
            && let Self::DriveSync { operation_id } = std::mem::replace(self, Self::Idle)
        {
            return operation_id;
        }
        None
    }

    pub(in crate::session) fn finish_backend_switch(&mut self) {
        if matches!(self, Self::BackendSwitch { .. }) {
            *self = Self::Idle;
        }
    }

    pub(in crate::session) fn finish_checkpoint_probe(&mut self) {
        if matches!(self, Self::CheckpointProbe) {
            *self = Self::Idle;
        }
    }

    pub(in crate::session) fn finish_checkpoint_reconnect(&mut self) -> Option<JoinHandle<()>> {
        if matches!(self, Self::CheckpointReconnect { .. })
            && let Self::CheckpointReconnect { task, .. } = std::mem::replace(self, Self::Idle)
        {
            return task;
        }
        None
    }
}

pub(in crate::session) enum WorkerRpcKind {
    Exploration {
        creation: Option<String>,
    },
    Variables,
    Complete,
    IntrospectSchema {
        connection: String,
    },
    CheckpointCapture(Box<branches::PendingCapture>),
    CheckpointDownload {
        checkpoint_id: String,
        op_id: Option<String>,
    },
    CheckpointDelete {
        checkpoint_id: String,
        op_id: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::session) struct RetiringWorkerState {
    pub(in crate::session) process_exited: bool,
    pub(in crate::session) forwarder_closed: bool,
}

pub(in crate::session) enum ExpiredCheckpointOp {
    Capture {
        checkpoint_id: String,
        backend: KernelBackend,
        runtime_name: Option<String>,
        worker_generation: u64,
        late_manifest_sha256: Option<String>,
        deadline: Instant,
    },
    Download {
        checkpoint_id: String,
        op_id: Option<String>,
        worker_generation: u64,
        deadline: Instant,
    },
    Delete {
        checkpoint_id: String,
        op_id: Option<String>,
        worker_generation: u64,
        deadline: Instant,
    },
}

impl ExpiredCheckpointOp {
    pub(in crate::session) fn worker_generation(&self) -> u64 {
        match self {
            Self::Capture {
                worker_generation, ..
            }
            | Self::Download {
                worker_generation, ..
            }
            | Self::Delete {
                worker_generation, ..
            } => *worker_generation,
        }
    }
}

pub(in crate::session) struct PreparedBackendSwitch {
    pub(in crate::session) backend: KernelBackend,
    // Field order matters: `worker` drops before `allocation` so the remote kernel disconnects
    // before any abandoned newly-allocated Colab runtime is deleted.
    pub(in crate::session) worker: Worker,
    pub(in crate::session) rx: Receiver<WorkerEvent>,
    pub(in crate::session) allocation: Option<OwnedColabAllocation>,
    pub(in crate::session) discovered_python: Option<(String, PathBuf)>,
}

pub(in crate::session) enum DeferredWorkerRpc {
    Fallthrough,
    Immediate(Box<Reply>),
    Pending {
        request_id: String,
        kind: WorkerRpcKind,
        timeout: Duration,
    },
}

pub(in crate::session) struct PendingWorkerRpc {
    pub(in crate::session) kind: WorkerRpcKind,
    pub(in crate::session) recipient: WorkerRpcRecipient,
    pub(in crate::session) deadline: Instant,
}

pub(in crate::session) enum WorkerRpcRecipient {
    Client(SyncSender<Reply>),
    Review(String),
    MarkedCapture {
        run_id: String,
        actor: Actor,
        cell: String,
    },
}

pub(in crate::session) struct WorkerSupervisor {
    pub(in crate::session) worker: Option<Worker>,
    pub(in crate::session) worker_generation: u64,
    pub(in crate::session) kernel_generation: u64,
    pub(in crate::session) kernel_pid: Option<u32>,
    pub(in crate::session) kernel_rss_bytes: Option<u64>,
    pub(in crate::session) python_version: Option<String>,
    pub(in crate::session) python_verified: bool,
    pub(in crate::session) backend: KernelBackend,
    pub(in crate::session) pending_colab_restart: bool,
    pub(in crate::session) pending_worker_rpcs: HashMap<String, PendingWorkerRpc>,
    pub(in crate::session) expired_checkpoints: HashMap<String, ExpiredCheckpointOp>,
    pub(in crate::session) retiring_workers: HashMap<u64, RetiringWorkerState>,
    pub(in crate::session) forwarder_handles: HashMap<u64, JoinHandle<()>>,
    pub(in crate::session) pending_release_runtimes: HashSet<String>,
    pub(in crate::session) background_release_tasks: Vec<JoinHandle<()>>,
    pub(in crate::session) last_colab_cleanup: Option<String>,
    pub(in crate::session) stdin_prompt: Option<StdinPrompt>,
    pub(in crate::session) stdin_prompt_sequence: u64,
    pub(in crate::session) widget_update_sequences: HashMap<(String, String), u64>,
}

impl WorkerSupervisor {
    pub(in crate::session) fn new(backend: KernelBackend) -> Self {
        Self {
            worker: None,
            worker_generation: 0,
            kernel_generation: 0,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            python_verified: false,
            backend,
            pending_colab_restart: false,
            pending_worker_rpcs: HashMap::new(),
            expired_checkpoints: HashMap::new(),
            retiring_workers: HashMap::new(),
            forwarder_handles: HashMap::new(),
            pending_release_runtimes: HashSet::new(),
            background_release_tasks: Vec::new(),
            last_colab_cleanup: None,
            stdin_prompt: None,
            stdin_prompt_sequence: 0,
            widget_update_sequences: HashMap::new(),
        }
    }

    pub(in crate::session) fn has_active_forwarder(&self, generation: u64) -> bool {
        self.forwarder_handles.contains_key(&generation)
    }

    pub(in crate::session) fn spawn_forwarder(
        &mut self,
        generation: u64,
        rx: Receiver<WorkerEvent>,
        commands: Sender<Message>,
    ) {
        let handle = thread::spawn(move || {
            for event in rx {
                if commands.send(Message::Worker(generation, event)).is_err() {
                    return;
                }
            }
            let _ = commands.send(Message::Async(Box::new(
                AsyncResult::WorkerForwarderClosed { generation },
            )));
        });
        if let Some(prev) = self.forwarder_handles.insert(generation, handle) {
            self.park_background_handle(prev);
        }
    }

    pub(in crate::session) fn park_background_handle(&mut self, handle: JoinHandle<()>) {
        self.background_release_tasks
            .retain(|task| !task.is_finished());
        self.background_release_tasks.push(handle);
    }

    pub(in crate::session) fn spawn_background_task(
        &mut self,
        task: impl FnOnce() + Send + 'static,
    ) {
        self.park_background_handle(thread::spawn(task));
    }

    pub(in crate::session) fn has_running_background_tasks(&self) -> bool {
        self.background_release_tasks
            .iter()
            .any(|handle| !handle.is_finished())
    }

    pub(in crate::session) fn join_background_tasks(&mut self) {
        for handle in std::mem::take(&mut self.background_release_tasks) {
            let _ = handle.join();
        }
    }

    pub(in crate::session) fn join_all_forwarders(&mut self) {
        for (_, handle) in std::mem::take(&mut self.forwarder_handles) {
            let _ = handle.join();
        }
    }

    pub(in crate::session) fn register_retiring_worker(
        &mut self,
        generation: u64,
        process_exited: bool,
    ) {
        let forwarder_closed = !self.has_active_forwarder(generation);
        self.retiring_workers.insert(
            generation,
            RetiringWorkerState {
                process_exited,
                forwarder_closed,
            },
        );
    }

    /// Record `OldWorkerExited` for `generation`. Returns `true` when both the worker process and
    /// its forwarder have finished (barrier open) so expired checkpoints can be reconciled.
    pub(in crate::session) fn mark_old_worker_exited(&mut self, generation: u64) -> bool {
        let ready = if let Some(state) = self.retiring_workers.get_mut(&generation) {
            state.process_exited = true;
            state.process_exited && state.forwarder_closed
        } else {
            true
        };
        if ready {
            self.retiring_workers.remove(&generation);
        }
        ready
    }

    /// Record `WorkerForwarderClosed` for `generation`. Returns `true` when both the worker
    /// process and its forwarder have finished (barrier open).
    pub(in crate::session) fn mark_forwarder_closed(&mut self, generation: u64) -> bool {
        if let Some(handle) = self.forwarder_handles.remove(&generation) {
            self.park_background_handle(handle);
        }
        let ready = if let Some(state) = self.retiring_workers.get_mut(&generation) {
            state.forwarder_closed = true;
            state.process_exited && state.forwarder_closed
        } else {
            false
        };
        if ready {
            self.retiring_workers.remove(&generation);
        }
        ready
    }

    pub(in crate::session) fn clear_live_kernel_state(&mut self) {
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
        self.widget_update_sequences.clear();
    }

    pub(in crate::session) fn next_rpc_deadline(&self) -> Option<Instant> {
        self.pending_worker_rpcs
            .values()
            .map(|pending| pending.deadline)
            .min()
    }

    pub(in crate::session) fn pending_checkpoint_rpc_count(&self) -> usize {
        self.pending_worker_rpcs
            .values()
            .filter(|rpc| {
                matches!(
                    rpc.kind,
                    WorkerRpcKind::CheckpointCapture(_)
                        | WorkerRpcKind::CheckpointDownload { .. }
                        | WorkerRpcKind::CheckpointDelete { .. }
                )
            })
            .count()
    }

    pub(in crate::session) fn has_pending_checkpoint_rpc(&self) -> bool {
        self.pending_checkpoint_rpc_count() > 0
    }

    pub(in crate::session) fn ensure_expired_checkpoint_capacity(&self) -> Result<(), Fault> {
        if self.expired_checkpoints.len() + self.pending_checkpoint_rpc_count()
            >= MAX_EXPIRED_CHECKPOINTS
        {
            return Err(Fault::conflict(
                "Too many timed-out checkpoint operations awaiting cleanup; restart the runtime or wait for cleanup to complete.",
            ));
        }
        Ok(())
    }

    pub(in crate::session) fn has_live_delete_rpc_for(&self, checkpoint_id: &str) -> bool {
        self.pending_worker_rpcs.values().any(|rpc| {
            matches!(
                &rpc.kind,
                WorkerRpcKind::CheckpointDelete { checkpoint_id: id, .. } if id == checkpoint_id
            )
        }) || self.expired_checkpoints.values().any(|op| {
            matches!(
                op,
                ExpiredCheckpointOp::Delete {
                    checkpoint_id: id,
                    worker_generation,
                    ..
                } if id == checkpoint_id && *worker_generation == self.worker_generation
            )
        })
    }

    pub(in crate::session) fn clear_expired_delete_for(&mut self, checkpoint_id: &str) {
        self.expired_checkpoints.retain(|_, op| {
            !matches!(
                op,
                ExpiredCheckpointOp::Delete { checkpoint_id: id, .. } if id == checkpoint_id
            )
        });
    }

    #[cfg(test)]
    pub(in crate::session) fn register_forwarder_for_test(&mut self, generation: u64) {
        self.forwarder_handles
            .insert(generation, thread::spawn(|| {}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_op_state_machine_enforces_single_op_and_cancel() {
        let mut op = ExclusiveOp::Idle;
        assert!(!op.is_drive_sync());
        assert!(!op.is_backend_switch());
        assert!(!op.is_checkpoint_async());
        assert!(!op.is_worker_init());

        op = ExclusiveOp::DriveSync {
            operation_id: Some("op-1".into()),
        };
        assert!(op.is_drive_sync());
        assert_eq!(op.drive_sync_operation_id(), Some("op-1"));
        assert_eq!(op.finish_drive_sync().as_deref(), Some("op-1"));
        assert!(matches!(op, ExclusiveOp::Idle));

        let cancel = Arc::new(AtomicBool::new(false));
        op = ExclusiveOp::BackendSwitch {
            cancel: cancel.clone(),
            task: None,
        };
        assert!(op.is_backend_switch());
        assert!(op.is_worker_init());
        op.request_cancel();
        assert!(cancel.load(Ordering::SeqCst));
        op.finish_backend_switch();
        assert!(matches!(op, ExclusiveOp::Idle));

        op = ExclusiveOp::CheckpointProbe;
        assert!(op.is_checkpoint_async());
        assert!(!op.is_worker_init());
        op.finish_checkpoint_probe();
        assert!(matches!(op, ExclusiveOp::Idle));

        let reconnect_cancel = Arc::new(AtomicBool::new(false));
        op = ExclusiveOp::CheckpointReconnect {
            cancel: reconnect_cancel.clone(),
            task: Some(thread::spawn(|| {})),
        };
        assert!(op.is_checkpoint_async());
        assert!(op.is_worker_init());
        let handle = op.finish_checkpoint_reconnect();
        assert!(handle.is_some());
        handle.unwrap().join().unwrap();
        assert!(matches!(op, ExclusiveOp::Idle));
    }

    #[test]
    fn retiring_worker_barrier_requires_both_exit_and_forwarder_close() {
        let mut sup = WorkerSupervisor::new(KernelBackend::Local);
        sup.register_forwarder_for_test(1);
        sup.register_retiring_worker(1, false);
        assert!(sup.has_active_forwarder(1));
        assert!(sup.retiring_workers.contains_key(&1));

        // Process exit alone cannot open the barrier while forwarder is open.
        assert!(!sup.mark_old_worker_exited(1));
        assert!(sup.retiring_workers.contains_key(&1));

        // Forwarder close completes the barrier and cleans up the entry.
        assert!(sup.mark_forwarder_closed(1));
        assert!(!sup.has_active_forwarder(1));
        assert!(!sup.retiring_workers.contains_key(&1));

        // Reverse order: forwarder closes first, then process exits.
        sup.register_forwarder_for_test(2);
        sup.register_retiring_worker(2, false);
        assert!(!sup.mark_forwarder_closed(2));
        assert!(sup.retiring_workers.contains_key(&2));
        assert!(sup.mark_old_worker_exited(2));
        assert!(!sup.retiring_workers.contains_key(&2));
        sup.join_background_tasks();
    }
}
