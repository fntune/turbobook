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
        // Persist only locally created Dirty records; Synced records loaded from shared disk
        // may already have been completed and removed by a sibling session.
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ipc::Config, protocol::Lifetime, storage};
    use std::path::PathBuf;
    use std::time::Duration;

    fn test_branch(dir: &std::path::Path) -> branches::Branch {
        let nb_path = dir.join("cleanup.tb");
        let mut nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 1".into())],
            ..storage::Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut nb).unwrap();
        let config = Config {
            id: "0123456789abcdef0123456789abcdef".into(),
            root: dir.to_path_buf(),
            path: Some(nb_path),
            lifetime: Lifetime::Headless,
            explicit_python: None,
            python: PathBuf::new(),
            cwd: dir.to_path_buf(),
            state_dir: Some(dir.to_path_buf()),
            connections_path: None,
            schema_cache_dir: None,
        };
        let revisions = HashMap::from([(nb.cells[0].id.clone(), 1)]);
        let branch = branches::Branch::load(&config, &nb, &revisions, false).unwrap();
        let family_dir = branch.data().parent().unwrap().to_path_buf();
        let project_dir = family_dir.parent().unwrap();
        let branches_dir = project_dir.parent().unwrap();
        storage::private_dir(branches_dir).unwrap();
        storage::private_dir(project_dir).unwrap();
        storage::private_dir(&family_dir).unwrap();
        branch
    }

    fn colab_backend(rt: &str) -> KernelBackend {
        KernelBackend::Colab {
            runtime_name: rt.into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-1".into()),
        }
    }

    #[test]
    fn loaded_entries_start_synced_and_normalize_runtime_name() {
        let tracker =
            RemoteCaptureCleanupTracker::from_loaded(vec![UnresolvedRemoteCaptureCleanup {
                checkpoint_id: "cp-1".into(),
                runtime_name: "rt-1".into(),
                manifest_sha256: "a".repeat(64),
            }]);
        assert_eq!(
            tracker.entries["cp-1"].persistence,
            PersistenceState::Synced
        );
        assert!(!tracker.has_dirty());
        assert!(!tracker.has_pending_local_work());
        assert_eq!(tracker.entries["cp-1"].entry.runtime_name, "runtimes/rt-1");
    }

    #[test]
    fn retains_on_error_malformed_timeout_and_disconnect_until_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let mut branch = test_branch(dir.path());
        let cp = "73333333333333333333333333333333";
        let rt = "runtimes/cleanup-confirm-a";
        let sha = "3".repeat(64);
        let mut tracker = RemoteCaptureCleanupTracker::from_loaded(Vec::new());

        tracker.record(
            UnresolvedRemoteCaptureCleanup {
                checkpoint_id: cp.into(),
                runtime_name: rt.into(),
                manifest_sha256: sha.clone(),
            },
            &mut branch,
            None,
        );
        assert!(tracker.entries.contains_key(cp));

        let make_inflight = |generation: u64, deadline: Instant| InFlightRemoteCaptureCleanup {
            worker_generation: generation,
            checkpoint_id: cp.into(),
            runtime_name: rt.into(),
            manifest_sha256: sha.clone(),
            deadline,
        };

        // 1. Worker error retains record.
        tracker.finish_rpc(
            make_inflight(1, Instant::now() + CHECKPOINT_TIMEOUT),
            1,
            serde_json::json!({}),
            Some("transient 503".into()),
            &mut branch,
        );
        assert!(tracker.entries.contains_key(cp));

        // 2. Incomplete or mismatched checkpoint_id receipts retain record.
        for malformed in [
            serde_json::json!({}),
            serde_json::json!({"checkpoint_id": null}),
            serde_json::json!({"checkpoint_id": 12345}),
            serde_json::json!({"checkpoint_id": "wrong-cp"}),
        ] {
            tracker.finish_rpc(
                make_inflight(1, Instant::now() + CHECKPOINT_TIMEOUT),
                1,
                malformed,
                None,
                &mut branch,
            );
            assert!(tracker.entries.contains_key(cp));
        }

        // 3. Timeout moves in_flight -> expired and retains unresolved entry.
        let past = Instant::now() - Duration::from_secs(1);
        tracker
            .in_flight
            .insert("req-timeout".into(), make_inflight(1, past));
        assert!(tracker.expire_in_flight(Instant::now(), &mut branch));
        assert!(tracker.in_flight.is_empty());
        assert!(tracker.expired.contains_key("req-timeout"));
        assert!(tracker.entries.contains_key(cp));

        // 4. Worker exit reconciles both in_flight and expired without dropping entry.
        tracker.in_flight.insert(
            "req-disconnect".into(),
            make_inflight(1, Instant::now() + CHECKPOINT_TIMEOUT),
        );
        tracker.reconcile_exited_workers(|_| false, Some(1), &mut branch);
        assert!(tracker.in_flight.is_empty());
        assert!(tracker.expired.is_empty());
        assert!(tracker.entries.contains_key(cp));

        // 5. Matching confirmed receipt removes entry and disk sidecar.
        tracker.finish_rpc(
            make_inflight(2, Instant::now() + CHECKPOINT_TIMEOUT),
            2,
            serde_json::json!({"checkpoint_id": cp}),
            None,
            &mut branch,
        );
        assert!(tracker.entries.is_empty());
        assert!(tracker.is_completed(cp, rt, &sha));
        assert!(branch.load_remote_capture_cleanups().unwrap().is_empty());
    }

    #[test]
    fn completion_and_disappeared_shared_record_prevent_older_generation_resurrection() {
        let dir = tempfile::tempdir().unwrap();
        let mut branch = test_branch(dir.path());
        let cp = "86666666666666666666666666666666";
        let rt = "runtimes/gen-race-rt";
        let sha = "d".repeat(64);
        let entry = UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp.into(),
            runtime_name: rt.into(),
            manifest_sha256: sha.clone(),
        };

        let mut tracker = RemoteCaptureCleanupTracker::from_loaded(Vec::new());
        tracker.record(entry.clone(), &mut branch, None);
        let gen1 = InFlightRemoteCaptureCleanup {
            worker_generation: 1,
            checkpoint_id: cp.into(),
            runtime_name: rt.into(),
            manifest_sha256: sha.clone(),
            deadline: Instant::now() + CHECKPOINT_TIMEOUT,
        };
        tracker.in_flight.insert("req-gen1".into(), gen1.clone());
        tracker.in_flight.insert(
            "req-gen2".into(),
            InFlightRemoteCaptureCleanup {
                worker_generation: 2,
                ..gen1.clone()
            },
        );

        // Gen 2 completes -> retires gen 1's in-flight request and marks tuple completed.
        let req2 = tracker.take_rpc("req-gen2").unwrap();
        tracker.finish_rpc(
            req2,
            2,
            serde_json::json!({"checkpoint_id": cp}),
            None,
            &mut branch,
        );
        assert!(tracker.entries.is_empty());
        assert!(tracker.in_flight.is_empty());

        // Delayed gen 1 error, timeout, or worker exit cannot resurrect the completed tuple.
        tracker.finish_rpc(
            gen1.clone(),
            1,
            Value::Null,
            Some("stale error".into()),
            &mut branch,
        );
        tracker.in_flight.insert(
            "stale-timeout".into(),
            InFlightRemoteCaptureCleanup {
                deadline: Instant::now() - Duration::from_secs(1),
                ..gen1.clone()
            },
        );
        let _ = tracker.expire_in_flight(Instant::now(), &mut branch);
        tracker.in_flight.insert("stale-retire".into(), gen1);
        tracker.reconcile_exited_workers(|_| false, Some(1), &mut branch);
        assert!(tracker.entries.is_empty());
        assert!(branch.load_remote_capture_cleanups().unwrap().is_empty());

        // Sibling session removing a shared Synced record marks it completed on reconcile
        // so subsequent retain/failure/shutdown never rewrites it to shared disk.
        let cp_shared = "f3333333333333333333333333333333";
        let shared_entry = UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_shared.into(),
            runtime_name: rt.into(),
            manifest_sha256: sha.clone(),
        };
        let mut child = RemoteCaptureCleanupTracker::from_loaded(Vec::new());
        child.record(shared_entry.clone(), &mut branch, None);
        assert_eq!(
            child.entries[cp_shared].persistence,
            PersistenceState::Synced
        );
        let shared_inflight = InFlightRemoteCaptureCleanup {
            worker_generation: 1,
            checkpoint_id: cp_shared.into(),
            runtime_name: rt.into(),
            manifest_sha256: sha.clone(),
            deadline: Instant::now() + CHECKPOINT_TIMEOUT,
        };
        child
            .in_flight
            .insert("child-active".into(), shared_inflight.clone());
        child
            .expired
            .insert("child-expired".into(), shared_inflight.clone());

        branch
            .remove_remote_capture_cleanups_with_deadline(
                &[(cp_shared.into(), rt.into(), sha.clone())],
                None,
            )
            .unwrap();
        assert!(child.reconcile_synced(&branch, None));
        assert!(child.is_completed(cp_shared, rt, &sha));
        assert!(child.in_flight.is_empty());
        assert!(child.expired.is_empty());
        assert!(!child.entries.contains_key(cp_shared));

        child.retain(shared_entry, &mut branch, None);
        child.finish_rpc(
            shared_inflight,
            1,
            Value::Null,
            Some("timeout".into()),
            &mut branch,
        );
        child.persist_all_for_shutdown(&mut branch);
        assert!(branch.load_remote_capture_cleanups().unwrap().is_empty());
    }

    #[test]
    fn retiring_worker_cleanups_and_lock_contention_never_block_and_flush_after_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let mut branch = test_branch(dir.path());
        let rt = "runtimes/cleanup-lock-rt";
        let sha = "a".repeat(64);
        let mut tracker = RemoteCaptureCleanupTracker::from_loaded(Vec::new());

        // Retiring worker confirms both active and expired RPCs cleanly.
        let cp_active = "f1111111111111111111111111111111";
        let cp_expired = "f2222222222222222222222222222222";
        for cp in [cp_active, cp_expired] {
            tracker.record(
                UnresolvedRemoteCaptureCleanup {
                    checkpoint_id: cp.into(),
                    runtime_name: rt.into(),
                    manifest_sha256: sha.clone(),
                },
                &mut branch,
                None,
            );
        }
        tracker.in_flight.insert(
            "req-active".into(),
            InFlightRemoteCaptureCleanup {
                worker_generation: 1,
                checkpoint_id: cp_active.into(),
                runtime_name: rt.into(),
                manifest_sha256: sha.clone(),
                deadline: Instant::now() + CHECKPOINT_TIMEOUT,
            },
        );
        tracker.expired.insert(
            "req-expired".into(),
            InFlightRemoteCaptureCleanup {
                worker_generation: 1,
                checkpoint_id: cp_expired.into(),
                runtime_name: rt.into(),
                manifest_sha256: sha.clone(),
                deadline: Instant::now() - Duration::from_secs(1),
            },
        );
        for (req_id, cp) in [("req-active", cp_active), ("req-expired", cp_expired)] {
            let rpc = tracker.take_rpc(req_id).unwrap();
            tracker.finish_rpc(
                rpc,
                1,
                serde_json::json!({"checkpoint_id": cp}),
                None,
                &mut branch,
            );
        }
        assert!(tracker.entries.is_empty());
        assert!(tracker.in_flight.is_empty());
        assert!(tracker.expired.is_empty());

        // Under held `remote_capture_cleanups.lock`, error/mismatch/gen-mismatch receipts and
        // dispatch respect immediate deadlines, mark entries Dirty, and flush after unlock.
        let lock_path = branch
            .data()
            .parent()
            .unwrap()
            .join("remote_capture_cleanups.lock");
        // Pre-seed one Synced record on disk before holding the lock so dispatch exercises
        // lock-contended `reconcile_synced` with an existing cleanups file.
        let cp_synced = "c3000000000000000000000000000004";
        tracker.record(
            UnresolvedRemoteCaptureCleanup {
                checkpoint_id: cp_synced.into(),
                runtime_name: rt.into(),
                manifest_sha256: sha.clone(),
            },
            &mut branch,
            None,
        );
        assert_eq!(
            tracker.entries[cp_synced].persistence,
            PersistenceState::Synced
        );

        let held = storage::lock_guard(&lock_path).unwrap();

        let cp_err = "c3000000000000000000000000000001";
        let cp_mismatch = "c3000000000000000000000000000002";
        let cp_gen = "c3000000000000000000000000000003";
        let far = Instant::now() + CHECKPOINT_TIMEOUT;

        let started = Instant::now();
        tracker.finish_rpc(
            InFlightRemoteCaptureCleanup {
                worker_generation: 3,
                checkpoint_id: cp_err.into(),
                runtime_name: rt.into(),
                manifest_sha256: sha.clone(),
                deadline: far,
            },
            3,
            Value::Null,
            Some("remote 503".into()),
            &mut branch,
        );
        tracker.finish_rpc(
            InFlightRemoteCaptureCleanup {
                worker_generation: 3,
                checkpoint_id: cp_mismatch.into(),
                runtime_name: rt.into(),
                manifest_sha256: sha.clone(),
                deadline: far,
            },
            3,
            serde_json::json!({"checkpoint_id": "wrong-id"}),
            None,
            &mut branch,
        );
        tracker.finish_rpc(
            InFlightRemoteCaptureCleanup {
                worker_generation: 2,
                checkpoint_id: cp_gen.into(),
                runtime_name: rt.into(),
                manifest_sha256: sha.clone(),
                deadline: far,
            },
            3,
            serde_json::json!({"checkpoint_id": cp_gen}),
            None,
            &mut branch,
        );
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "unsuccessful receipts blocked on held lock: {:?}",
            started.elapsed()
        );
        for cp in [cp_err, cp_mismatch, cp_gen] {
            assert_eq!(tracker.entries[cp].persistence, PersistenceState::Dirty);
        }

        // Dispatch against a Synced record respects op_deadline under held lock.
        let t_disp = Instant::now();
        assert!(!tracker.dispatch(
            cp_synced,
            rt,
            &sha,
            &colab_backend(rt),
            None,
            3,
            &branch,
            Some(Instant::now() + Duration::from_millis(50)),
        ));
        assert!(t_disp.elapsed() < Duration::from_millis(400));

        drop(held);
        tracker.persist_all_for_shutdown(&mut branch);
        assert!(!tracker.has_dirty());
        assert_eq!(branch.load_remote_capture_cleanups().unwrap().len(), 4);
    }
}
