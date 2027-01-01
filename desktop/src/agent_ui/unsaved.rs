use super::turn::LiveTurn;
use crate::agent_runtime::{AgentThread, NotebookLink, RecoveredReply, TurnRecord, TurnStatus};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub(crate) struct UnsavedEntry {
    pub text: String,
    pub activity: Vec<String>,
    pub links: Vec<NotebookLink>,
    pub status: TurnStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnsavedHostedReplyVersion {
    pub thread_id: String,
    pub turn_id: String,
    pub text: String,
    pub status: TurnStatus,
}

impl UnsavedHostedReplyVersion {
    pub(crate) fn distinct_count(versions: &[Self]) -> usize {
        let mut seen = HashSet::new();
        for version in versions {
            seen.insert((version.thread_id.as_str(), version.turn_id.as_str()));
        }
        seen.len()
    }
}

pub(super) fn saved_confirms_unsaved(
    saved: &TurnRecord,
    expected_text: &str,
    expected_status: &TurnStatus,
) -> bool {
    saved.status != TurnStatus::Running
        && saved.response == expected_text
        && if *expected_status == TurnStatus::Running {
            !expected_text.is_empty() || saved.status == TurnStatus::Complete
        } else {
            saved.status == *expected_status
        }
}

/// Single source of truth for hosted replies that have not been confirmed durable in thread history.
#[derive(Default)]
pub(crate) struct UnsavedReplyLedger {
    entries: HashMap<(String, String), UnsavedEntry>,
}

impl UnsavedReplyLedger {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn contains(&self, thread_id: &str, turn_id: &str) -> bool {
        self.entries
            .contains_key(&(thread_id.to_owned(), turn_id.to_owned()))
    }

    #[cfg(test)]
    pub(crate) fn record(&mut self, thread_id: String, turn_id: String, entry: UnsavedEntry) {
        self.entries.insert((thread_id, turn_id), entry);
    }

    pub(crate) fn record_from_live(&mut self, thread_id: &str, turn: &LiveTurn) {
        self.entries.insert(
            (thread_id.to_owned(), turn.id.clone()),
            UnsavedEntry {
                text: turn.text.clone(),
                activity: turn.activity.clone(),
                links: turn.links.clone(),
                status: turn.status().clone(),
            },
        );
    }

    pub(crate) fn sync_from_live_if_tracked(&mut self, thread_id: &str, turn: &LiveTurn) {
        if let Some(entry) = self
            .entries
            .get_mut(&(thread_id.to_owned(), turn.id.clone()))
        {
            entry.text = turn.text.clone();
            entry.activity = turn.activity.clone();
            entry.links = turn.links.clone();
            entry.status = turn.status().clone();
        }
    }

    pub(crate) fn remove_thread(&mut self, thread_id: &str) {
        self.entries.retain(|(tid, _), _| tid != thread_id);
    }

    pub(crate) fn texts(&self) -> Vec<String> {
        self.entries
            .values()
            .map(|entry| entry.text.clone())
            .collect()
    }

    pub(crate) fn versions(&self) -> Vec<UnsavedHostedReplyVersion> {
        self.entries
            .iter()
            .map(|((thread_id, turn_id), entry)| UnsavedHostedReplyVersion {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                text: entry.text.clone(),
                status: entry.status.clone(),
            })
            .collect()
    }

    pub(crate) fn terminal_records(&self) -> Vec<RecoveredReply> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.status != TurnStatus::Running)
            .map(|((thread_id, turn_id), entry)| RecoveredReply {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                response: entry.text.clone(),
                activity: entry.activity.clone(),
                links: entry.links.clone(),
                status: entry.status.clone(),
            })
            .collect()
    }

    pub(crate) fn has_non_terminal(&self) -> bool {
        self.entries
            .values()
            .any(|entry| entry.status == TurnStatus::Running)
    }

    pub(crate) fn thread_ids(&self) -> Vec<String> {
        let ids: HashSet<String> = self
            .entries
            .keys()
            .map(|(thread_id, _)| thread_id.clone())
            .collect();
        ids.into_iter().collect()
    }

    pub(crate) fn records_for_thread(
        &self,
        thread_id: &str,
        saved_thread: Option<&AgentThread>,
    ) -> (Vec<RecoveredReply>, bool) {
        let mut has_non_terminal = false;
        let turn_positions: HashMap<&str, usize> = saved_thread
            .map(|thread| {
                thread
                    .turns
                    .iter()
                    .enumerate()
                    .map(|(ix, turn)| (turn.id.as_str(), ix))
                    .collect()
            })
            .unwrap_or_default();
        let mut records: Vec<(usize, RecoveredReply)> = Vec::new();
        for ((tid, turn_id), entry) in &self.entries {
            if tid != thread_id {
                continue;
            }
            if entry.status == TurnStatus::Running {
                has_non_terminal = true;
                continue;
            }
            let order = turn_positions
                .get(turn_id.as_str())
                .copied()
                .unwrap_or(usize::MAX);
            records.push((
                order,
                RecoveredReply {
                    thread_id: thread_id.to_owned(),
                    turn_id: turn_id.clone(),
                    response: entry.text.clone(),
                    activity: entry.activity.clone(),
                    links: entry.links.clone(),
                    status: entry.status.clone(),
                },
            ));
        }
        records.sort_by(|(a_ord, a), (b_ord, b)| {
            a_ord.cmp(b_ord).then_with(|| a.turn_id.cmp(&b.turn_id))
        });
        (
            records.into_iter().map(|(_, record)| record).collect(),
            has_non_terminal,
        )
    }

    /// Remove entries confirmed saved in `thread`. Returns the confirmed `(thread_id, turn_id)` keys.
    pub(crate) fn confirm_from_thread(&mut self, thread: &AgentThread) -> Vec<(String, String)> {
        let mut confirmed = Vec::new();
        self.entries.retain(|(tid, uid), entry| {
            if tid != &thread.id {
                return true;
            }
            let saved = thread
                .turns
                .iter()
                .rev()
                .find(|turn| turn.id == *uid)
                .is_some_and(|turn| saved_confirms_unsaved(turn, &entry.text, &entry.status));
            if saved {
                confirmed.push((tid.clone(), uid.clone()));
            }
            !saved
        });
        confirmed
    }

    /// Remove entries confirmed saved in the catalog. Entries for threads missing from `catalog`
    /// (e.g. remotely deleted threads) are retained until explicitly discarded by the user.
    pub(crate) fn confirm_from_catalog(
        &mut self,
        threads: &[AgentThread],
        indices: &HashMap<String, usize>,
    ) {
        self.entries.retain(|(thread_id, turn_id), entry| {
            let Some(thread) = indices.get(thread_id).map(|&ix| &threads[ix]) else {
                return true;
            };
            !thread
                .turns
                .iter()
                .rev()
                .find(|turn| turn.id == *turn_id)
                .is_some_and(|saved| saved_confirms_unsaved(saved, &entry.text, &entry.status))
        });
    }

    /// Clear ONLY exact `(thread_id, turn_id, text, status)` versions confirmed by the user.
    /// Returns the discarded `(thread_id, turn_id)` keys.
    pub(crate) fn discard_confirmed(
        &mut self,
        confirmed: &[UnsavedHostedReplyVersion],
    ) -> Vec<(String, String)> {
        let mut discarded = Vec::new();
        self.entries.retain(|(thread_id, turn_id), entry| {
            let matched = confirmed.iter().any(|version| {
                version.thread_id == *thread_id
                    && version.turn_id == *turn_id
                    && version.text == entry.text
                    && version.status == entry.status
            });
            if matched {
                discarded.push((thread_id.clone(), turn_id.clone()));
            }
            !matched
        });
        discarded
    }
}
