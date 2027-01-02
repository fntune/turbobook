use super::ThreadId;
use super::turn::LiveTurn;
use crate::agent_runtime::{AgentThread, TurnStatus};
use std::collections::{HashMap, HashSet};

pub(super) const MAX_DELETED_THREAD_IDS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ThreadFreshness {
    Newer,
    Same,
    Older,
}

impl ThreadFreshness {
    pub(crate) fn compare(candidate: &AgentThread, existing: &AgentThread) -> Self {
        match Self::compare_turns(candidate, existing) {
            Self::Same => {}
            other => return other,
        }
        if candidate.updated != existing.updated {
            return if candidate.updated > existing.updated {
                Self::Newer
            } else {
                Self::Older
            };
        }
        if existing.title_custom != candidate.title_custom {
            return if candidate.title_custom {
                Self::Newer
            } else {
                Self::Older
            };
        }
        match (candidate.turns.last(), existing.turns.last()) {
            (Some(cand_last), Some(exist_last))
                if cand_last.response.len() != exist_last.response.len() =>
            {
                if cand_last.response.len() > exist_last.response.len() {
                    Self::Newer
                } else {
                    Self::Older
                }
            }
            _ => Self::Same,
        }
    }

    pub(crate) fn compare_turns(candidate: &AgentThread, existing: &AgentThread) -> Self {
        if candidate.turns.len() != existing.turns.len() {
            return if candidate.turns.len() > existing.turns.len() {
                Self::Newer
            } else {
                Self::Older
            };
        }
        let cand_has_unseen = candidate
            .turns
            .iter()
            .any(|turn| !existing.turns.iter().any(|e| e.id == turn.id));
        let exist_has_unseen = existing
            .turns
            .iter()
            .any(|turn| !candidate.turns.iter().any(|c| c.id == turn.id));
        match (cand_has_unseen, exist_has_unseen) {
            (true, false) => return Self::Newer,
            (false, true) => return Self::Older,
            (true, true) => return Self::Same,
            (false, false) => {}
        }
        match (candidate.turns.last(), existing.turns.last()) {
            (Some(cand_last), Some(exist_last)) => {
                let cand_terminal = cand_last.status != TurnStatus::Running;
                let exist_terminal = exist_last.status != TurnStatus::Running;
                if cand_terminal != exist_terminal {
                    if cand_terminal {
                        Self::Newer
                    } else {
                        Self::Older
                    }
                } else {
                    Self::Same
                }
            }
            _ => Self::Same,
        }
    }

    pub(crate) fn has_additional_or_newer_turns(
        candidate: &AgentThread,
        existing: &AgentThread,
    ) -> bool {
        matches!(Self::compare_turns(candidate, existing), Self::Newer)
            || candidate
                .turns
                .iter()
                .any(|turn| !existing.turns.iter().any(|e| e.id == turn.id))
    }
}

#[derive(Clone, Debug)]
pub(super) struct ListRefreshToken {
    pub(super) refresh_generation: u64,
    pub(super) catalog_mutation_generation: u64,
    pub(super) observer_generations: HashMap<ThreadId, u64>,
}

/// Encapsulates the saved thread catalog, refresh/mutation generations, active operation
/// watermarks, and deletion tombstones (protecting in-flight operations past the 256-entry cap).
#[derive(Default)]
pub(crate) struct CatalogLedger {
    threads: Vec<AgentThread>,
    indices: HashMap<String, usize>,
    revision: u64,
    mutation_generation: u64,
    next_refresh_generation: u64,
    applied_refresh_generation: u64,
    next_operation_id: u64,
    active_operations: HashMap<u64, u64>,
    deleted_threads: HashMap<String, u64>,
}

impl CatalogLedger {
    pub(crate) fn threads(&self) -> &[AgentThread] {
        &self.threads
    }

    pub(super) fn indices(&self) -> &HashMap<String, usize> {
        &self.indices
    }

    pub(crate) fn thread(&self, id: &str) -> Option<&AgentThread> {
        self.indices.get(id).map(|&ix| &self.threads[ix])
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.indices.contains_key(id)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn bump_revision(&mut self) {
        self.revision += 1;
    }

    pub(super) fn bump_mutation_generation(&mut self) -> u64 {
        self.mutation_generation += 1;
        self.mutation_generation
    }

    pub(super) fn set_initial_threads(&mut self, threads: Vec<AgentThread>) {
        self.threads = threads;
        self.rebuild_indices();
    }

    pub(super) fn begin_list_refresh(
        &mut self,
        live: &HashMap<ThreadId, LiveTurn>,
    ) -> ListRefreshToken {
        self.next_refresh_generation += 1;
        let observer_generations = live
            .iter()
            .map(|(target, turn)| (target.clone(), turn.observer_generation))
            .collect();
        ListRefreshToken {
            refresh_generation: self.next_refresh_generation,
            catalog_mutation_generation: self.mutation_generation,
            observer_generations,
        }
    }

    pub(super) fn is_token_stale_refresh(&self, token: &ListRefreshToken) -> bool {
        token.refresh_generation < self.applied_refresh_generation
    }

    pub(super) fn is_token_stale_mutation(&self, token: &ListRefreshToken) -> bool {
        token.catalog_mutation_generation != self.mutation_generation
    }

    pub(super) fn accept_refresh_generation(&mut self, generation: u64) {
        self.applied_refresh_generation = self.applied_refresh_generation.max(generation);
    }

    pub(super) fn begin_tracked_operation(&mut self) -> (u64, u64) {
        self.next_operation_id += 1;
        let op_id = self.next_operation_id;
        let start_generation = self.mutation_generation;
        self.active_operations.insert(op_id, start_generation);
        (op_id, start_generation)
    }

    pub(super) fn finish_tracked_operation(&mut self, op_id: u64) {
        if self.active_operations.remove(&op_id).is_some() {
            self.prune_deleted_threads();
        }
    }

    pub(super) fn record_deleted(&mut self, id: String, deletion_generation: u64) {
        self.deleted_threads.insert(id, deletion_generation);
        self.prune_deleted_threads();
    }

    pub(super) fn clear_deleted_tombstone(&mut self, id: &str) {
        self.deleted_threads.remove(id);
    }

    pub(super) fn was_deleted_since(&self, id: &str, since_generation: u64) -> bool {
        self.deleted_threads
            .get(id)
            .is_some_and(|&del_gen| del_gen > since_generation)
    }

    pub(crate) fn is_deleted(&self, id: &str) -> bool {
        self.deleted_threads.contains_key(id)
    }

    pub(super) fn remove_thread(&mut self, id: &str) -> bool {
        let Some(&index) = self.indices.get(id) else {
            return false;
        };
        self.threads.remove(index);
        self.rebuild_indices();
        true
    }

    pub(super) fn replace_thread(&mut self, row: AgentThread) {
        if let Some(&index) = self.indices.get(&row.id) {
            self.threads.remove(index);
        }
        let index = self.threads.partition_point(|other| {
            other.updated > row.updated || (other.updated == row.updated && other.id < row.id)
        });
        self.threads.insert(index, row);
        self.rebuild_indices();
    }

    pub(super) fn upsert_if_newer(&mut self, row: AgentThread) {
        if let Some(&index) = self.indices.get(&row.id)
            && ThreadFreshness::compare(&row, &self.threads[index]) != ThreadFreshness::Newer
        {
            return;
        }
        self.replace_thread(row);
    }

    /// Replace the full thread list, preserving any existing thread whose live observer was
    /// created or replaced after `token` was minted, and recording deletion tombstones for
    /// threads removed remotely. Returns the IDs of removed threads.
    pub(super) fn apply_full_list(
        &mut self,
        mut threads: Vec<AgentThread>,
        token: Option<&ListRefreshToken>,
        live: &HashMap<ThreadId, LiveTurn>,
    ) -> Vec<String> {
        if let Some(tok) = token {
            let incoming_ids: HashSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
            let missing_active: Vec<AgentThread> = self
                .threads
                .iter()
                .filter(|existing| {
                    !incoming_ids.contains(existing.id.as_str())
                        && live
                            .get(&ThreadId(existing.id.clone()))
                            .is_some_and(|turn| {
                                tok.observer_generations.get(&ThreadId(existing.id.clone()))
                                    != Some(&turn.observer_generation)
                            })
                })
                .cloned()
                .collect();
            if !missing_active.is_empty() {
                threads.extend(missing_active);
                threads.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
            }
        }
        let final_ids: HashSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
        let removed_ids: Vec<String> = self
            .threads
            .iter()
            .filter(|existing| !final_ids.contains(existing.id.as_str()))
            .map(|existing| existing.id.clone())
            .collect();
        if !removed_ids.is_empty() {
            let deletion_generation = self.bump_mutation_generation();
            for id in &removed_ids {
                self.record_deleted(id.clone(), deletion_generation);
            }
        }
        self.threads = threads;
        self.rebuild_indices();
        removed_ids
    }

    fn rebuild_indices(&mut self) {
        self.indices.clear();
        for (index, thread) in self.threads.iter().enumerate() {
            self.indices.insert(thread.id.clone(), index);
        }
    }

    fn prune_deleted_threads(&mut self) {
        if self.deleted_threads.len() <= MAX_DELETED_THREAD_IDS {
            return;
        }
        let min_active_start_generation = self.active_operations.values().copied().min();
        let excess = self.deleted_threads.len() - MAX_DELETED_THREAD_IDS;
        let mut evictable: Vec<(u64, String)> = self
            .deleted_threads
            .iter()
            .filter(|(_, generation)| {
                min_active_start_generation.is_none_or(|min_start| **generation < min_start)
            })
            .map(|(id, &generation)| (generation, id.clone()))
            .collect();
        evictable.sort_unstable_by_key(|(generation, _)| *generation);
        for (_, oldest_id) in evictable.into_iter().take(excess) {
            self.deleted_threads.remove(&oldest_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runtime::TurnContext;

    fn make_row(
        id: &str,
        title: &str,
        title_custom: bool,
        updated: u128,
        turns: Vec<(&str, TurnStatus, &str)>,
    ) -> AgentThread {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": title,
            "title_custom": title_custom,
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": updated,
            "turns": turns.into_iter().map(|(tid, status, resp)| serde_json::json!({
                "id": tid,
                "actor": "agent",
                "prompt": "P",
                "response": resp,
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": status
            })).collect::<Vec<_>>()
        }))
        .unwrap()
    }

    #[test]
    fn thread_freshness_ranks_turns_terminal_status_updated_and_custom_title() {
        let running = make_row(
            "t1",
            "Auto",
            false,
            10,
            vec![("u1", TurnStatus::Running, "")],
        );
        let done = make_row(
            "t1",
            "Auto",
            false,
            10,
            vec![("u1", TurnStatus::Complete, "ok")],
        );
        let two_turns = make_row(
            "t1",
            "Auto",
            false,
            5,
            vec![
                ("u1", TurnStatus::Complete, "ok"),
                ("u2", TurnStatus::Running, ""),
            ],
        );
        let renamed = make_row(
            "t1",
            "Custom",
            true,
            10,
            vec![("u1", TurnStatus::Complete, "ok")],
        );

        assert_eq!(
            ThreadFreshness::compare(&done, &running),
            ThreadFreshness::Newer
        );
        assert_eq!(
            ThreadFreshness::compare(&running, &done),
            ThreadFreshness::Older
        );
        assert_eq!(
            ThreadFreshness::compare(&two_turns, &done),
            ThreadFreshness::Newer
        );
        assert_eq!(
            ThreadFreshness::compare(&renamed, &done),
            ThreadFreshness::Newer
        );
        assert!(ThreadFreshness::has_additional_or_newer_turns(
            &two_turns, &done
        ));
        assert!(!ThreadFreshness::has_additional_or_newer_turns(
            &done, &two_turns
        ));
    }

    #[test]
    fn deleted_tombstones_stay_pinned_past_256_cap_while_operation_is_active_then_prune() {
        let mut ledger = CatalogLedger::default();
        let (op_id, op_start_gen) = ledger.begin_tracked_operation();

        let target_del_gen = ledger.bump_mutation_generation();
        ledger.record_deleted("target-thread".into(), target_del_gen);
        for i in 0..(MAX_DELETED_THREAD_IDS + 10) {
            let del_gen = ledger.bump_mutation_generation();
            ledger.record_deleted(format!("extra-{i}"), del_gen);
        }

        assert!(ledger.deleted_threads.len() > MAX_DELETED_THREAD_IDS);
        assert!(ledger.was_deleted_since("target-thread", op_start_gen));

        ledger.finish_tracked_operation(op_id);
        assert!(ledger.deleted_threads.len() <= MAX_DELETED_THREAD_IDS);
    }

    #[test]
    fn apply_full_list_preserves_newer_live_observer_and_records_remote_deletions() {
        let mut ledger = CatalogLedger::default();
        let t1 = make_row("t1", "One", false, 1, vec![]);
        let t2 = make_row("t2", "Two", false, 2, vec![]);
        ledger.set_initial_threads(vec![t1.clone(), t2.clone()]);

        let mut live = HashMap::new();
        let token = ledger.begin_list_refresh(&live);

        // After token was minted, a fresh observer attaches to t2 while t1 is remotely deleted.
        live.insert(
            ThreadId("t2".into()),
            LiveTurn::new("u2".into(), "Ask".into(), TurnContext::default()),
        );
        let removed = ledger.apply_full_list(vec![], Some(&token), &live);
        assert_eq!(removed, vec!["t1".to_owned()]);
        assert!(ledger.is_deleted("t1"));
        assert!(ledger.contains("t2"));
        assert!(ledger.is_token_stale_mutation(&token));
    }
}
