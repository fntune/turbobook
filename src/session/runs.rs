//! Execution run ledger and queue state for a notebook session.

use super::executions;
use super::experiments;
use crate::{
    protocol::{Actor, ActorKind, CellKind, OutputRange, Pause, Request, Run, RunState},
    storage::StoredCell,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::Hash,
    time::Instant,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::session) struct SqlRunSpec {
    pub(in crate::session) connection: Option<String>,
    pub(in crate::session) into: Option<String>,
}

impl SqlRunSpec {
    pub(in crate::session) fn from_cell(cell: &StoredCell) -> Option<Self> {
        (cell.kind == CellKind::Sql).then(|| Self {
            connection: cell.sql_connection(),
            into: cell.sql_into(),
        })
    }
}

pub(in crate::session) struct RunRecord {
    pub(in crate::session) run: Run,
    pub(in crate::session) actor_kind: ActorKind,
    pub(in crate::session) started_at: Option<Instant>,
    pub(in crate::session) kernel_generation: Option<u64>,
    pub(in crate::session) sql: Option<SqlRunSpec>,
}

impl RunRecord {
    pub(in crate::session) fn new(
        run: Run,
        actor_kind: ActorKind,
        sql: Option<SqlRunSpec>,
    ) -> Self {
        Self {
            run,
            actor_kind,
            started_at: None,
            kernel_generation: None,
            sql,
        }
    }

    pub(in crate::session) fn mark_started(&mut self, now: Instant, kernel_generation: u64) {
        self.run.started = true;
        self.started_at = Some(now);
        self.kernel_generation = Some(kernel_generation);
    }

    pub(in crate::session) fn mark_finished(
        &mut self,
        outcome: crate::protocol::Outcome,
    ) -> Option<u64> {
        let duration_ms = self
            .started_at
            .take()
            .map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        self.run.outcome = Some(outcome);
        self.run.duration_ms = duration_ms;
        duration_ms
    }

    pub(in crate::session) fn to_run_state(&self, outputs: OutputRange) -> RunState {
        RunState {
            id: self.run.id.clone(),
            cell: self.run.cell.clone(),
            revision: self.run.revision,
            source: self.run.source.clone(),
            actor: Actor {
                id: self.run.actor.clone(),
                kind: self.actor_kind,
            },
            started: self.run.started,
            outcome: self.run.outcome,
            outputs,
            duration_ms: self.run.duration_ms,
            kernel_generation: self.kernel_generation,
        }
    }
}

pub(in crate::session) struct BoundedMap<V> {
    order: VecDeque<String>,
    values: HashMap<String, V>,
    limit: usize,
}

impl<V> BoundedMap<V> {
    pub(in crate::session) fn new(limit: usize) -> Self {
        Self {
            order: VecDeque::new(),
            values: HashMap::new(),
            limit,
        }
    }

    pub(in crate::session) fn get(&self, key: &str) -> Option<&V> {
        self.values.get(key)
    }

    pub(in crate::session) fn contains_key(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    pub(in crate::session) fn insert(&mut self, key: String, value: V) {
        if !self.values.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        self.values.insert(key, value);
        while self.values.len() > self.limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.values.remove(&oldest);
        }
    }

    pub(in crate::session) fn retain(&mut self, mut keep: impl FnMut(&str, &V) -> bool) {
        self.values.retain(|key, value| keep(key, value));
        self.order.retain(|key| self.values.contains_key(key));
    }
}

pub(in crate::session) struct BoundedSet<T> {
    order: VecDeque<T>,
    values: HashSet<T>,
    limit: usize,
}

impl<T: Clone + Eq + Hash> BoundedSet<T> {
    pub(in crate::session) fn new(limit: usize) -> Self {
        Self {
            order: VecDeque::new(),
            values: HashSet::new(),
            limit,
        }
    }

    pub(in crate::session) fn contains(&self, value: &T) -> bool {
        self.values.contains(value)
    }

    pub(in crate::session) fn insert(&mut self, value: T) {
        if self.values.insert(value.clone()) {
            self.order.push_back(value);
        }
        while self.values.len() > self.limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.values.remove(&oldest);
        }
    }
}

pub(in crate::session) struct ExecutionQueue {
    pub(in crate::session) active: Option<String>,
    pub(in crate::session) active_execution: Option<executions::Receipt>,
    pub(in crate::session) active_experiment: Option<experiments::NotebookIdentity>,
    pub(in crate::session) order: Vec<String>,
    pub(in crate::session) pending: VecDeque<String>,
    pub(in crate::session) pause: Option<Pause>,
    pub(in crate::session) requests: BoundedMap<(Request, String)>,
    pub(in crate::session) batch_requests: BoundedMap<(Request, Vec<String>)>,
    pub(in crate::session) kept: HashMap<String, String>,
}

impl ExecutionQueue {
    pub(in crate::session) fn new(max_request_keys: usize) -> Self {
        Self {
            active: None,
            active_execution: None,
            active_experiment: None,
            order: Vec::new(),
            pending: VecDeque::new(),
            pause: None,
            requests: BoundedMap::new(max_request_keys),
            batch_requests: BoundedMap::new(max_request_keys),
            kept: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_map_evicts_oldest_entries_fifo() {
        let mut map = BoundedMap::new(3);
        map.insert("a".into(), 1);
        map.insert("b".into(), 2);
        map.insert("c".into(), 3);
        map.insert("d".into(), 4);
        assert!(map.get("a").is_none());
        assert_eq!(map.get("b"), Some(&2));
        assert_eq!(map.get("c"), Some(&3));
        assert_eq!(map.get("d"), Some(&4));
    }

    #[test]
    fn run_record_lifecycle_keeps_metadata_together() {
        let run = Run {
            id: "r1".into(),
            cell: Some("c1".into()),
            revision: Some(3),
            source: "SELECT 1".into(),
            actor: "user".into(),
            started: false,
            outcome: None,
            outputs: Vec::new(),
            duration_ms: None,
        };
        let mut record = RunRecord::new(
            run,
            ActorKind::Terminal,
            Some(SqlRunSpec {
                connection: Some("duck".into()),
                into: Some("df".into()),
            }),
        );
        assert!(!record.run.started);
        assert_eq!(record.kernel_generation, None);

        record.mark_started(Instant::now(), 7);
        assert!(record.run.started);
        assert_eq!(record.kernel_generation, Some(7));
        assert!(record.started_at.is_some());

        record.mark_finished(crate::protocol::Outcome::Succeeded);
        assert_eq!(
            record.run.outcome,
            Some(crate::protocol::Outcome::Succeeded)
        );
        assert!(record.run.duration_ms.is_some());
        assert!(record.started_at.is_none());
        assert_eq!(
            record.sql,
            Some(SqlRunSpec {
                connection: Some("duck".into()),
                into: Some("df".into()),
            })
        );
    }
}
