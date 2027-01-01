//! State machine for unresolved Colab remote capture cleanups.
//!
//! Tracks pending remote checkpoint deletions after timed-out/failed Colab captures across
//! worker restarts and shared branch-family sessions. Each unresolved entry carries an explicit
//! [`PersistenceState`] (`Synced` vs `Dirty`) so locally-failed writes are retried without ever
//! resurrecting shared records already completed and removed by a sibling session.

use super::{
    BoundedSet, CHECKPOINT_TIMEOUT, MAX_COMPLETED_REMOTE_CAPTURE_CLEANUPS, MAX_EXPIRED_CHECKPOINTS,
    branches, new_id,
};
use crate::{colab::KernelBackend, worker::Worker};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    time::Instant,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::session) struct UnresolvedRemoteCaptureCleanup {
    pub(in crate::session) checkpoint_id: String,
    pub(in crate::session) runtime_name: String,
    pub(in crate::session) manifest_sha256: String,
}

#[derive(Clone, Debug)]
pub(in crate::session) struct InFlightRemoteCaptureCleanup {
    pub(in crate::session) worker_generation: u64,
    pub(in crate::session) checkpoint_id: String,
    pub(in crate::session) runtime_name: String,
    pub(in crate::session) manifest_sha256: String,
    pub(in crate::session) deadline: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::session) enum PersistenceState {
    /// Loaded from or already durably persisted to shared disk.
    Synced,
    /// Local disk write failed or timed out; must be retried on flush/shutdown.
    Dirty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::session) struct TrackedCleanup {
    pub(in crate::session) entry: UnresolvedRemoteCaptureCleanup,
    pub(in crate::session) persistence: PersistenceState,
}

pub(in crate::session) struct RemoteCaptureCleanupTracker {
    entries: HashMap<String, TrackedCleanup>,
    in_flight: HashMap<String, InFlightRemoteCaptureCleanup>,
    expired: HashMap<String, InFlightRemoteCaptureCleanup>,
    completed: BoundedSet<(String, String, String)>,
    pending_removals: HashSet<(String, String, String)>,
}

impl RemoteCaptureCleanupTracker {
    pub(in crate::session) fn from_loaded(loaded: Vec<UnresolvedRemoteCaptureCleanup>) -> Self {
        let entries = loaded
            .into_iter()
            .map(|mut entry| {
                entry.runtime_name = crate::colab::normalize_runtime_name(&entry.runtime_name);
                let id = entry.checkpoint_id.clone();
                (
                    id,
                    TrackedCleanup {
                        entry,
                        persistence: PersistenceState::Synced,
                    },
                )
            })
            .collect();
        Self {
            entries,
            in_flight: HashMap::new(),
            expired: HashMap::new(),
            completed: BoundedSet::new(MAX_COMPLETED_REMOTE_CAPTURE_CLEANUPS),
            pending_removals: HashSet::new(),
        }
    }

    pub(in crate::session) fn key(
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) -> (String, String, String) {
        (
            checkpoint_id.to_owned(),
            crate::colab::normalize_runtime_name(runtime_name),
            manifest_sha256.to_owned(),
        )
    }

    pub(in crate::session) fn is_completed(
        &self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) -> bool {
        let key = Self::key(checkpoint_id, runtime_name, manifest_sha256);
        self.completed.contains(&key)
    }

    pub(in crate::session) fn has_dirty(&self) -> bool {
        self.entries
            .values()
            .any(|tracked| tracked.persistence == PersistenceState::Dirty)
    }

    pub(in crate::session) fn has_synced(&self) -> bool {
        self.entries
            .values()
            .any(|tracked| tracked.persistence == PersistenceState::Synced)
    }

    pub(in crate::session) fn has_pending_removals(&self) -> bool {
        !self.pending_removals.is_empty()
    }

    pub(in crate::session) fn has_pending_local_work(&self) -> bool {
        self.has_pending_removals() || self.has_dirty()
    }

    pub(in crate::session) fn next_deadline(&self) -> Option<Instant> {
        self.in_flight
            .values()
            .map(|cleanup| cleanup.deadline)
            .min()
    }

    pub(in crate::session) fn take_rpc(
        &mut self,
        request_id: &str,
    ) -> Option<InFlightRemoteCaptureCleanup> {
        self.in_flight
            .remove(request_id)
            .or_else(|| self.expired.remove(request_id))
    }

    pub(in crate::session) fn record(
        &mut self,
        mut entry: UnresolvedRemoteCaptureCleanup,
        branch: &mut branches::Branch,
        deadline: Option<Instant>,
    ) {
        entry.runtime_name = crate::colab::normalize_runtime_name(&entry.runtime_name);
        if self.is_completed(
            &entry.checkpoint_id,
            &entry.runtime_name,
            &entry.manifest_sha256,
        ) {
            return;
        }
        let cp_id = entry.checkpoint_id.clone();
        let persistence = match branch
            .upsert_remote_capture_cleanups_with_deadline(std::slice::from_ref(&entry), deadline)
        {
            Ok(()) => PersistenceState::Synced,
            Err(error) => {
                branch.report(format!(
                    "Could not persist unresolved remote capture cleanup record: {error:#}"
                ));
                PersistenceState::Dirty
            }
        };
        self.entries
            .insert(cp_id, TrackedCleanup { entry, persistence });
    }

    pub(in crate::session) fn retain(
        &mut self,
        mut entry: UnresolvedRemoteCaptureCleanup,
        branch: &mut branches::Branch,
        deadline: Option<Instant>,
    ) {
        entry.runtime_name = crate::colab::normalize_runtime_name(&entry.runtime_name);
        if self.is_completed(
            &entry.checkpoint_id,
            &entry.runtime_name,
            &entry.manifest_sha256,
        ) {
            return;
        }
        // If this entry was loaded from (or already persisted to) shared disk and is not dirty,
        // keep it in memory without re-writing to disk so we never resurrect a record another
        // session already completed and removed.
        if self
            .entries
            .get(&entry.checkpoint_id)
            .is_some_and(|tracked| tracked.persistence == PersistenceState::Synced)
        {
            self.entries.insert(
                entry.checkpoint_id.clone(),
                TrackedCleanup {
                    entry,
                    persistence: PersistenceState::Synced,
                },
            );
            return;
        }
        self.record(entry, branch, deadline);
    }

    pub(in crate::session) fn flush_pending_removals(
        &mut self,
        branch: &mut branches::Branch,
        deadline: Option<Instant>,
    ) {
        if self.pending_removals.is_empty() {
            return;
        }
        let removals: Vec<(String, String, String)> =
            self.pending_removals.iter().cloned().collect();
        match branch.remove_remote_capture_cleanups_with_deadline(&removals, deadline) {
            Ok(()) => {
                self.pending_removals.clear();
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::TimedOut) =>
            {
                branch.report(format!(
                    "Deferred clearing persisted remote capture cleanup records because cleanup lock was busy: {error:#}"
                ));
            }
            Err(error) => {
                branch.report(format!(
                    "Could not clear persisted remote capture cleanup records: {error:#}"
                ));
            }
        }
    }

    pub(in crate::session) fn complete(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
        branch: &mut branches::Branch,
        deadline: Option<Instant>,
    ) {
        let key = Self::key(checkpoint_id, runtime_name, manifest_sha256);
        let target_rt = key.1.clone();
        self.completed.insert(key.clone());
        self.in_flight.retain(|_, other| {
            !(other.checkpoint_id == checkpoint_id
                && other.runtime_name == target_rt
                && other.manifest_sha256 == manifest_sha256)
        });
        self.expired.retain(|_, other| {
            !(other.checkpoint_id == checkpoint_id
                && other.runtime_name == target_rt
                && other.manifest_sha256 == manifest_sha256)
        });
        let should_remove = self.entries.get(checkpoint_id).is_some_and(|tracked| {
            tracked.entry.runtime_name == target_rt
                && tracked.entry.manifest_sha256 == manifest_sha256
        });
        if should_remove {
            self.entries.remove(checkpoint_id);
        }
        self.pending_removals.insert(key);
        self.flush_pending_removals(branch, deadline);
    }

    pub(in crate::session) fn persist_all_for_shutdown(&mut self, branch: &mut branches::Branch) {
        self.flush_pending_removals(branch, None);
        self.persist_dirty(branch, None);
    }

    pub(in crate::session) fn persist_dirty(
        &mut self,
        branch: &mut branches::Branch,
        deadline: Option<Instant>,
    ) {
        // Persist ONLY locally created records whose earlier disk write failed (Dirty). Never
        // re-persist untouched Synced records loaded from shared disk, which another session
        // (e.g. parent/child branch) may already have completed and removed.
        if !self.has_dirty() {
            return;
        }
        let mut stale_dirty_ids = Vec::new();
        let mut entries = Vec::new();
        for (cp_id, tracked) in &self.entries {
            if tracked.persistence != PersistenceState::Dirty {
                continue;
            }
            if self.is_completed(
                &tracked.entry.checkpoint_id,
                &tracked.entry.runtime_name,
                &tracked.entry.manifest_sha256,
            ) {
                stale_dirty_ids.push(cp_id.clone());
            } else {
                entries.push(tracked.entry.clone());
            }
        }
        for cp_id in stale_dirty_ids {
            self.entries.remove(&cp_id);
        }
        if entries.is_empty() {
            return;
        }
        match branch.upsert_remote_capture_cleanups_with_deadline(&entries, deadline) {
            Ok(()) => {
                for entry in entries {
                    if let Some(tracked) = self.entries.get_mut(&entry.checkpoint_id) {
                        tracked.persistence = PersistenceState::Synced;
                    }
                }
            }
            Err(error) => {
                branch.report(format!(
                    "Could not persist unresolved remote capture cleanups: {error:#}"
                ));
            }
        }
    }

    pub(in crate::session) fn reconcile_synced(
        &mut self,
        branch: &branches::Branch,
        op_deadline: Option<Instant>,
    ) -> bool {
        if !self.has_synced() {
            return true;
        }
        if op_deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        let Ok(on_disk) = branch.load_remote_capture_cleanups_with_deadline(op_deadline) else {
            return false;
        };
        let disk_keys: HashSet<(String, String, String)> = on_disk
            .into_iter()
            .map(|entry| {
                Self::key(
                    &entry.checkpoint_id,
                    &entry.runtime_name,
                    &entry.manifest_sha256,
                )
            })
            .collect();
        let stale: Vec<UnresolvedRemoteCaptureCleanup> = self
            .entries
            .values()
            .filter(|tracked| tracked.persistence == PersistenceState::Synced)
            .filter_map(|tracked| {
                let key = Self::key(
                    &tracked.entry.checkpoint_id,
                    &tracked.entry.runtime_name,
                    &tracked.entry.manifest_sha256,
                );
                (!disk_keys.contains(&key)).then(|| tracked.entry.clone())
            })
            .collect();
        for entry in stale {
            let key = Self::key(
                &entry.checkpoint_id,
                &entry.runtime_name,
                &entry.manifest_sha256,
            );
            let target_rt = key.1.clone();
            // Another session already completed and removed this shared cleanup record: mark its
            // exact `(checkpoint_id, runtime_name, manifest_sha256)` complete locally and drop
            // matching active/expired requests so a later failure/timeout never re-writes it.
            self.completed.insert(key);
            self.in_flight.retain(|_, other| {
                !(other.checkpoint_id == entry.checkpoint_id
                    && other.runtime_name == target_rt
                    && other.manifest_sha256 == entry.manifest_sha256)
            });
            self.expired.retain(|_, other| {
                !(other.checkpoint_id == entry.checkpoint_id
                    && other.runtime_name == target_rt
                    && other.manifest_sha256 == entry.manifest_sha256)
            });
            self.entries.remove(&entry.checkpoint_id);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::session) fn dispatch(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
        backend: &KernelBackend,
        worker: Option<&Worker>,
        worker_generation: u64,
        branch: &branches::Branch,
        op_deadline: Option<Instant>,
    ) -> bool {
        let target_rt = crate::colab::normalize_runtime_name(runtime_name);
        if self.is_completed(checkpoint_id, &target_rt, manifest_sha256) {
            return true;
        }
        if self
            .entries
            .get(checkpoint_id)
            .is_some_and(|tracked| tracked.persistence == PersistenceState::Synced)
        {
            if !self.reconcile_synced(branch, op_deadline) {
                // Could not acquire `remote_capture_cleanups.lock` before `op_deadline`: retain
                // for later retry without blocking past `op_deadline`.
                return false;
            }
            if !self.entries.contains_key(checkpoint_id) {
                return true;
            }
        }
        if op_deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        let active_rt = backend
            .runtime_name()
            .map(crate::colab::normalize_runtime_name);
        if active_rt.as_deref() != Some(target_rt.as_str()) {
            return false;
        }
        let already_in_flight = self
            .in_flight
            .values()
            .any(|c| c.worker_generation == worker_generation && c.checkpoint_id == checkpoint_id);
        if already_in_flight {
            return true;
        }
        let Some(worker) = worker else {
            return false;
        };
        let cleanup_req = new_id();
        if worker
            .start_checkpoint(
                &cleanup_req,
                &branch.data(),
                checkpoint_id,
                crate::worker::CheckpointCommand::Delete { manifest_sha256 },
            )
            .is_ok()
        {
            self.in_flight.insert(
                cleanup_req,
                InFlightRemoteCaptureCleanup {
                    worker_generation,
                    checkpoint_id: checkpoint_id.to_owned(),
                    runtime_name: target_rt,
                    manifest_sha256: manifest_sha256.to_owned(),
                    deadline: Instant::now() + CHECKPOINT_TIMEOUT,
                },
            );
            return true;
        }
        false
    }

    pub(in crate::session) fn dispatch_pending_for_runtime(
        &mut self,
        backend: &KernelBackend,
        worker: Option<&Worker>,
        worker_generation: u64,
        branch: &branches::Branch,
        op_deadline: Option<Instant>,
    ) {
        if !self.reconcile_synced(branch, op_deadline) {
            return;
        }
        let Some(active_rt) = backend
            .runtime_name()
            .map(crate::colab::normalize_runtime_name)
        else {
            return;
        };
        let matching: Vec<(String, String, String)> = self
            .entries
            .values()
            .filter(|tracked| tracked.entry.runtime_name == active_rt)
            .map(|tracked| {
                (
                    tracked.entry.checkpoint_id.clone(),
                    tracked.entry.runtime_name.clone(),
                    tracked.entry.manifest_sha256.clone(),
                )
            })
            .collect();
        for (cp_id, runtime_name, manifest_sha256) in matching {
            if op_deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            let _ = self.dispatch(
                &cp_id,
                &runtime_name,
                &manifest_sha256,
                backend,
                worker,
                worker_generation,
                branch,
                op_deadline,
            );
        }
    }

    pub(in crate::session) fn finish_rpc(
        &mut self,
        cleanup: InFlightRemoteCaptureCleanup,
        generation: u64,
        result: Value,
        error: Option<String>,
        branch: &mut branches::Branch,
    ) {
        if self.is_completed(
            &cleanup.checkpoint_id,
            &cleanup.runtime_name,
            &cleanup.manifest_sha256,
        ) {
            return;
        }
        if cleanup.worker_generation != generation {
            self.retain(
                UnresolvedRemoteCaptureCleanup {
                    checkpoint_id: cleanup.checkpoint_id,
                    runtime_name: cleanup.runtime_name,
                    manifest_sha256: cleanup.manifest_sha256,
                },
                branch,
                Some(Instant::now()),
            );
            return;
        }
        let matched_id = result.get("checkpoint_id").and_then(Value::as_str)
            == Some(cleanup.checkpoint_id.as_str());
        if error.is_none() && matched_id {
            self.complete(
                &cleanup.checkpoint_id,
                &cleanup.runtime_name,
                &cleanup.manifest_sha256,
                branch,
                Some(Instant::now()),
            );
        } else {
            let reason = error
                .unwrap_or_else(|| "incomplete or mismatched checkpoint_id in delete reply".into());
            let checkpoint_id = cleanup.checkpoint_id.clone();
            let runtime_name = cleanup.runtime_name.clone();
            self.retain(
                UnresolvedRemoteCaptureCleanup {
                    checkpoint_id: cleanup.checkpoint_id,
                    runtime_name: cleanup.runtime_name,
                    manifest_sha256: cleanup.manifest_sha256,
                },
                branch,
                Some(Instant::now()),
            );
            branch.report(format!(
                "Deferred remote cleanup for timed-out checkpoint {checkpoint_id} on Colab runtime {runtime_name} failed ({reason}); retained for retry."
            ));
        }
    }

    pub(in crate::session) fn expire_in_flight(
        &mut self,
        now: Instant,
        branch: &mut branches::Branch,
    ) -> bool {
        if self.in_flight.is_empty() {
            return false;
        }
        let mut expired_any = false;
        let expired_reqs: Vec<String> = self
            .in_flight
            .iter()
            .filter(|(_, cleanup)| now >= cleanup.deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for req_id in expired_reqs {
            if let Some(cleanup) = self.in_flight.remove(&req_id)
                && !self.is_completed(
                    &cleanup.checkpoint_id,
                    &cleanup.runtime_name,
                    &cleanup.manifest_sha256,
                )
            {
                let checkpoint_id = cleanup.checkpoint_id.clone();
                let runtime_name = cleanup.runtime_name.clone();
                let manifest_sha256 = cleanup.manifest_sha256.clone();
                let cleanup_deadline = cleanup.deadline;
                if self.expired.len() < MAX_EXPIRED_CHECKPOINTS {
                    self.expired.insert(req_id, cleanup);
                }
                self.retain(
                    UnresolvedRemoteCaptureCleanup {
                        checkpoint_id: checkpoint_id.clone(),
                        runtime_name: runtime_name.clone(),
                        manifest_sha256,
                    },
                    branch,
                    Some(cleanup_deadline),
                );
                branch.report(format!(
                    "Deferred remote cleanup for timed-out checkpoint {checkpoint_id} on Colab runtime {runtime_name} timed out waiting for confirmation; retained for retry."
                ));
                expired_any = true;
            }
        }
        expired_any
    }

    pub(in crate::session) fn reconcile_exited_workers(
        &mut self,
        is_retiring: impl Fn(u64) -> bool,
        max_generation: Option<u64>,
        branch: &mut branches::Branch,
    ) {
        let exited_in_flight: Vec<String> = self
            .in_flight
            .iter()
            .filter(|(_, cleanup)| {
                !is_retiring(cleanup.worker_generation)
                    && max_generation.is_none_or(|max_gen| cleanup.worker_generation <= max_gen)
            })
            .map(|(req_id, _)| req_id.clone())
            .collect();
        for req_id in exited_in_flight {
            if let Some(cleanup) = self.in_flight.remove(&req_id)
                && !self.is_completed(
                    &cleanup.checkpoint_id,
                    &cleanup.runtime_name,
                    &cleanup.manifest_sha256,
                )
            {
                let cleanup_deadline = max_generation.map(|_| Instant::now());
                self.retain(
                    UnresolvedRemoteCaptureCleanup {
                        checkpoint_id: cleanup.checkpoint_id,
                        runtime_name: cleanup.runtime_name,
                        manifest_sha256: cleanup.manifest_sha256,
                    },
                    branch,
                    cleanup_deadline,
                );
            }
        }
        let exited_expired: Vec<String> = self
            .expired
            .iter()
            .filter(|(_, cleanup)| {
                !is_retiring(cleanup.worker_generation)
                    && max_generation.is_none_or(|max_gen| cleanup.worker_generation <= max_gen)
            })
            .map(|(req_id, _)| req_id.clone())
            .collect();
        for req_id in exited_expired {
            if let Some(cleanup) = self.expired.remove(&req_id)
                && !self.is_completed(
                    &cleanup.checkpoint_id,
                    &cleanup.runtime_name,
                    &cleanup.manifest_sha256,
                )
            {
                let cleanup_deadline = max_generation.map(|_| Instant::now());
                self.retain(
                    UnresolvedRemoteCaptureCleanup {
                        checkpoint_id: cleanup.checkpoint_id,
                        runtime_name: cleanup.runtime_name,
                        manifest_sha256: cleanup.manifest_sha256,
                    },
                    branch,
                    cleanup_deadline,
                );
            }
        }
    }

    #[cfg(test)]
    pub(in crate::session) fn unresolved_is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(in crate::session) fn unresolved_contains(&self, checkpoint_id: &str) -> bool {
        self.entries.contains_key(checkpoint_id)
    }

    #[cfg(test)]
    pub(in crate::session) fn unresolved_get(
        &self,
        checkpoint_id: &str,
    ) -> Option<&UnresolvedRemoteCaptureCleanup> {
        self.entries.get(checkpoint_id).map(|t| &t.entry)
    }

    #[cfg(test)]
    pub(in crate::session) fn unresolved_keys(&self) -> impl Iterator<Item = &String> {
        self.entries.keys()
    }

    #[cfg(test)]
    pub(in crate::session) fn insert_unresolved_for_test(
        &mut self,
        entry: UnresolvedRemoteCaptureCleanup,
        persistence: PersistenceState,
    ) {
        self.entries.insert(
            entry.checkpoint_id.clone(),
            TrackedCleanup { entry, persistence },
        );
    }

    #[cfg(test)]
    pub(in crate::session) fn is_dirty(&self, checkpoint_id: &str) -> bool {
        self.entries
            .get(checkpoint_id)
            .is_some_and(|t| t.persistence == PersistenceState::Dirty)
    }

    #[cfg(test)]
    pub(in crate::session) fn is_synced(&self, checkpoint_id: &str) -> bool {
        self.entries
            .get(checkpoint_id)
            .is_some_and(|t| t.persistence == PersistenceState::Synced)
    }

    #[cfg(test)]
    pub(in crate::session) fn in_flight_map(
        &self,
    ) -> &HashMap<String, InFlightRemoteCaptureCleanup> {
        &self.in_flight
    }

    #[cfg(test)]
    pub(in crate::session) fn in_flight_map_mut(
        &mut self,
    ) -> &mut HashMap<String, InFlightRemoteCaptureCleanup> {
        &mut self.in_flight
    }

    #[cfg(test)]
    pub(in crate::session) fn expired_map(&self) -> &HashMap<String, InFlightRemoteCaptureCleanup> {
        &self.expired
    }

    #[cfg(test)]
    pub(in crate::session) fn expired_map_mut(
        &mut self,
    ) -> &mut HashMap<String, InFlightRemoteCaptureCleanup> {
        &mut self.expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_entries_start_synced_and_normalize_runtime_name() {
        let tracker =
            RemoteCaptureCleanupTracker::from_loaded(vec![UnresolvedRemoteCaptureCleanup {
                checkpoint_id: "cp-1".into(),
                runtime_name: "rt-1".into(),
                manifest_sha256: "a".repeat(64),
            }]);
        assert!(tracker.is_synced("cp-1"));
        assert!(!tracker.is_dirty("cp-1"));
        assert!(!tracker.has_dirty());
        assert!(!tracker.has_pending_local_work());
        assert_eq!(
            tracker.unresolved_get("cp-1").unwrap().runtime_name,
            "runtimes/rt-1"
        );
    }
}
