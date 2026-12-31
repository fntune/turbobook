//! Project-wide agent state shared by notebook windows.
use crate::{
    agent_runtime::{
        AgentRuntime, AgentThread, Attachment, ConversationFork, NotebookLink, ProviderPhase,
        RunningTurn, ThreadStore, TurnContext, TurnEvent, TurnStatus, user_error,
    },
    preferences::AdapterConfig,
};
use anyhow::{Context as _, Result, bail};
use gpui_kit::{AppContext as _, Context, Entity, EventEmitter, Global, WeakEntity, WindowId};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

static NEXT_LIVE_STREAM: AtomicU64 = AtomicU64::new(1);
static NEXT_OBSERVER_GENERATION: AtomicU64 = AtomicU64::new(1);
const MAX_AUTO_RECONNECT_ATTEMPTS: u32 = 3;
const MAX_DELETED_THREAD_IDS: usize = 256;
const AUTO_RECONNECT_RETRY_DELAY: Duration = Duration::from_millis(500);
const REFRESH_REMOTE_ERROR: &str = "Could not refresh the SSH agent's threads.";
const PERSIST_BEFORE_FOLLOWUP_ERROR: &str = "Could not save the previous reply before sending your message. Retry saving or copy the reply first.";

enum StartError {
    PersistPreviousReply(anyhow::Error),
    StartTurn(anyhow::Error),
}

struct StartOutcome {
    persisted: Vec<AgentThread>,
    result: std::result::Result<RunningTurn, StartError>,
}

fn has_additional_or_newer_turns(candidate: &AgentThread, existing: &AgentThread) -> bool {
    if candidate.turns.len() > existing.turns.len() {
        return true;
    }
    if candidate
        .turns
        .iter()
        .any(|turn| !existing.turns.iter().any(|e| e.id == turn.id))
    {
        return true;
    }
    candidate.turns.len() == existing.turns.len()
        && existing
            .turns
            .last()
            .is_some_and(|e| e.status == TurnStatus::Running)
        && candidate
            .turns
            .last()
            .is_some_and(|c| c.status != TurnStatus::Running)
}

fn is_newer_thread_record(candidate: &AgentThread, existing: &AgentThread) -> bool {
    if candidate.updated != existing.updated {
        return candidate.updated > existing.updated;
    }
    if candidate.turns.len() != existing.turns.len() {
        return candidate.turns.len() > existing.turns.len();
    }
    if existing.title_custom && !candidate.title_custom {
        return false;
    }
    match (candidate.turns.last(), existing.turns.last()) {
        (Some(cand_last), Some(exist_last)) => {
            let cand_terminal = cand_last.status != TurnStatus::Running;
            let exist_terminal = exist_last.status != TurnStatus::Running;
            if cand_terminal != exist_terminal {
                return cand_terminal;
            }
            if cand_last.response.len() != exist_last.response.len() {
                return cand_last.response.len() > exist_last.response.len();
            }
            false
        }
        _ => false,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ListRefreshToken {
    refresh_generation: u64,
    catalog_mutation_generation: u64,
    observer_generations: HashMap<ThreadId, u64>,
}

use turbobook::hosting::SshConnection;

fn program_name(executable: &str) -> &'static str {
    match executable {
        "agy" => "Antigravity",
        "claude" | "claude-code-acp" => "Claude Code",
        "fx" => "fx",
        "grok" => "Grok Build",
        "codex" | "codex-acp" => "Codex",
        "gemini" | "gemini-cli" => "Gemini CLI",
        "opencode" => "OpenCode",
        "cursor-agent" => "Cursor Agent",
        "kiro-cli" => "Kiro",
        _ => "Agent",
    }
}

pub(crate) fn actor_name(id: &str) -> &'static str {
    let Some(actor) = id.strip_prefix("agent:") else {
        return "CLI";
    };
    actor
        .split_once('@')
        .map_or("Agent", |(_, executable)| program_name(executable))
}

pub(crate) fn configured_agent_name(config: &AdapterConfig) -> &'static str {
    config
        .executable
        .file_name()
        .and_then(|name| name.to_str())
        .map_or("Agent", program_name)
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct ThreadId(pub String);

pub(crate) enum ThreadChange {
    Rename(String),
    Delete,
}

pub(crate) enum ProjectEvent {
    Ready,
    Catalog,
    SourceChanged,
    Deleted {
        target: ThreadId,
        origin: Option<TurnContext>,
    },
    Created {
        id: String,
        window: WindowId,
    },
    InlineSubmitted {
        id: String,
        error: Option<String>,
    },
    ReplySubmitted {
        target: ThreadId,
        submission: String,
        prompt: String,
        error: Option<String>,
    },
    ReplyAppended(ThreadId),
    Turn {
        target: ThreadId,
        summary_changed: bool,
    },
}

impl EventEmitter<ProjectEvent> for Project {}

#[derive(Clone)]
pub(crate) struct Permission {
    pub id: String,
    pub title: String,
    pub choices: Vec<(String, String)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionState {
    Connected,
    Disconnected(String),
    Reconnecting,
}

pub(crate) struct LiveTurn {
    pub id: Option<String>,
    pub stream: u64,
    pub observer_generation: u64,
    pub context: TurnContext,
    // Appends leave this revision intact until another part of the turn changes.
    pub revision: u64,
    pub prompt: String,
    pub text: String,
    pub activity: Vec<String>,
    pub provider_phase: Option<ProviderPhase>,
    pub provider_started: Option<SystemTime>,
    pub links: Vec<NotebookLink>,
    pub permissions: Vec<Permission>,
    pub status: TurnStatus,
    pub unsaved: bool,
    pub connection_state: ConnectionState,
    pub manual_reconnect: bool,
    handle: Option<RunningTurn>,
    pub cancel_requested: bool,
}

impl LiveTurn {
    fn new(id: String, prompt: String, context: TurnContext) -> Self {
        Self {
            id: Some(id),
            stream: NEXT_LIVE_STREAM.fetch_add(1, Ordering::Relaxed),
            observer_generation: NEXT_OBSERVER_GENERATION.fetch_add(1, Ordering::Relaxed),
            context,
            revision: 0,
            prompt,
            text: String::new(),
            activity: vec![],
            provider_phase: None,
            provider_started: None,
            links: vec![],
            permissions: vec![],
            status: TurnStatus::Running,
            unsaved: false,
            connection_state: ConnectionState::Connected,
            manual_reconnect: false,
            handle: None,
            cancel_requested: false,
        }
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        !matches!(self.connection_state, ConnectionState::Connected)
    }

    pub(crate) fn live_revision(&self) -> (u64, u64) {
        (self.stream, self.revision)
    }

    #[cfg(test)]
    pub(crate) fn fixture(id: &str, prompt: &str) -> Self {
        Self::new(id.to_owned(), prompt.to_owned(), TurnContext::default())
    }
}

#[derive(Default)]
struct Projects(HashMap<(PathBuf, Option<SshConnection>), WeakEntity<Project>>);
impl Global for Projects {}

#[derive(Debug)]
pub(crate) struct DraftSource {
    pub capture: Attachment,
    pub cells: usize,
}

#[derive(Clone, Debug)]
struct UnsavedReply {
    text: String,
    activity: Vec<String>,
    links: Vec<NotebookLink>,
    status: TurnStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnsavedHostedReplyVersion {
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub text: String,
    pub status: TurnStatus,
}

impl UnsavedHostedReplyVersion {
    pub(crate) fn distinct_count(versions: &[Self]) -> usize {
        let mut seen = HashSet::new();
        for version in versions {
            seen.insert((
                version.thread_id.as_str(),
                version.turn_id.as_deref().unwrap_or(""),
            ));
        }
        seen.len()
    }
}

fn saved_confirms_unsaved(
    saved: &crate::agent_runtime::TurnRecord,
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

#[derive(Default)]
pub(crate) struct Project {
    pub root: PathBuf,
    remote: Option<SshConnection>,
    remote_fx: Option<PathBuf>,
    pub available_agents: Vec<AdapterConfig>,
    refreshing_remote: bool,
    refreshing_catalog: bool,
    pending_followup_refresh: bool,
    windows: HashSet<WindowId>,
    store: Option<ThreadStore>,
    runtime: Option<Arc<AgentRuntime>>,
    pub threads: Vec<AgentThread>,
    thread_indices: HashMap<String, usize>,
    pub catalog_revision: u64,
    pub attachments: HashMap<String, Vec<DraftSource>>,
    pub live: HashMap<ThreadId, LiveTurn>,
    unsaved_replies: HashMap<(String, String), UnsavedReply>,
    reconnect_attempts: HashMap<(String, String), u32>,
    next_refresh_generation: u64,
    applied_refresh_generation: u64,
    catalog_mutation_generation: u64,
    next_operation_id: u64,
    active_operation_generations: HashMap<u64, u64>,
    deleted_thread_ids: HashMap<String, u64>,
    pub error: Option<String>,
    reload_error: Option<(String, u64, String)>,
    pub creating: bool,
    pending_reads: HashSet<(String, String, u64)>,
    pending_changes: std::collections::HashSet<ThreadId>,
}

fn helper() -> Result<PathBuf> {
    let app = std::env::current_exe()?;
    let directory = app.parent().context("Locate the desktop executable")?;
    if directory.ends_with("Contents/MacOS") {
        return Ok(directory.parent().unwrap().join("Helpers/turbobook"));
    }
    let candidate = option_env!("CARGO_MANIFEST_DIR")
        .map(Path::new)
        .and_then(Path::parent)
        .map(|root| root.join("target/debug/turbobook"));
    std::env::var_os("TURBOBOOK_CLI")
        .map(PathBuf::from)
        .or(candidate.filter(|p| p.is_file()))
        .or_else(|| {
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|p| p.join("turbobook"))
                    .find(|p| p.is_file())
            })
        })
        .context("Install the Turbobook CLI or set TURBOBOOK_CLI")?
        .canonicalize()
        .context("Locate the Turbobook CLI")
}

impl Project {
    pub fn attach_window(&mut self, id: WindowId) {
        self.windows.insert(id);
    }

    pub fn detach_window(&mut self, id: WindowId) {
        self.windows.remove(&id);
    }

    pub fn has_other_window(&self, id: WindowId, cx: &gpui_kit::App) -> bool {
        cx.windows().iter().any(|window| {
            let peer = window.window_id();
            peer != id && self.windows.contains(&peer)
        })
    }

    pub fn has_running_turn(&self) -> bool {
        self.live
            .values()
            .any(|turn| turn.status == TurnStatus::Running)
    }

    pub fn unprotected_store(&self) -> Option<ThreadStore> {
        self.store
            .as_ref()
            .filter(|store| store.has_unprotected_replies())
            .cloned()
    }

    pub fn store_clone(&self) -> Option<ThreadStore> {
        self.store.clone()
    }

    pub fn has_unsaved_hosted_replies(&self) -> bool {
        !self.unsaved_replies.is_empty() || self.live.values().any(|turn| turn.unsaved)
    }

    pub fn unsaved_hosted_replies(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut replies = Vec::new();
        for (target, turn) in &self.live {
            if turn.unsaved {
                let key = (target.0.clone(), turn.id.clone().unwrap_or_default());
                if seen.insert(key) {
                    replies.push(turn.text.clone());
                }
            }
        }
        for ((thread_id, turn_id), reply) in &self.unsaved_replies {
            if seen.insert((thread_id.clone(), turn_id.clone())) {
                replies.push(reply.text.clone());
            }
        }
        replies
    }

    pub fn unsaved_hosted_reply_versions(&self) -> Vec<UnsavedHostedReplyVersion> {
        let mut versions = Vec::new();
        for (target, turn) in &self.live {
            if turn.unsaved {
                let version = UnsavedHostedReplyVersion {
                    thread_id: target.0.clone(),
                    turn_id: turn.id.clone(),
                    text: turn.text.clone(),
                    status: turn.status.clone(),
                };
                if !versions.contains(&version) {
                    versions.push(version);
                }
            }
        }
        for ((thread_id, turn_id), reply) in &self.unsaved_replies {
            let version = UnsavedHostedReplyVersion {
                thread_id: thread_id.clone(),
                turn_id: Some(turn_id.clone()),
                text: reply.text.clone(),
                status: reply.status.clone(),
            };
            if !versions.contains(&version) {
                versions.push(version);
            }
        }
        versions
    }

    pub fn discard_confirmed_unsaved_replies(
        &mut self,
        confirmed: &[UnsavedHostedReplyVersion],
        cx: &mut Context<Self>,
    ) -> bool {
        if confirmed.is_empty() {
            return false;
        }
        let mut changed = false;
        let before_unsaved = self.unsaved_replies.len();
        self.unsaved_replies.retain(|(thread_id, turn_id), reply| {
            !confirmed.iter().any(|version| {
                version.thread_id == *thread_id
                    && version.turn_id.as_deref() == Some(turn_id.as_str())
                    && version.text == reply.text
                    && version.status == reply.status
            })
        });
        if self.unsaved_replies.len() != before_unsaved {
            changed = true;
        }

        let mut remove_live = Vec::new();
        for (target, live) in &mut self.live {
            if !live.unsaved {
                continue;
            }
            let matches_confirmed = confirmed.iter().any(|version| {
                version.thread_id == target.0
                    && version.turn_id == live.id
                    && version.text == live.text
                    && version.status == live.status
            });
            if !matches_confirmed {
                continue;
            }
            changed = true;
            if live.status != TurnStatus::Running || !self.thread_indices.contains_key(&target.0) {
                remove_live.push((target.clone(), live.id.clone(), live.observer_generation));
            } else {
                live.unsaved = false;
            }
        }
        for (target, turn_id, observer_generation) in remove_live {
            self.live.remove(&target);
            if let Some(turn_id) = turn_id {
                self.pending_reads.remove(&(
                    target.0.clone(),
                    turn_id.clone(),
                    observer_generation,
                ));
                self.reconnect_attempts.remove(&(target.0.clone(), turn_id));
            }
            self.clear_reload_error_if_owned(&target.0, observer_generation);
        }

        if changed {
            self.clear_save_warning_if_saved();
            self.catalog_revision += 1;
            cx.emit(ProjectEvent::Catalog);
        }
        changed
    }

    pub fn unsaved_hosted_reply_records(&self) -> Vec<crate::agent_runtime::RecoveredReply> {
        let mut by_key: HashMap<(String, String), UnsavedReply> = self.unsaved_replies.clone();
        for (target, turn) in &self.live {
            if turn.unsaved
                && let Some(turn_id) = turn.id.clone()
            {
                by_key.insert(
                    (target.0.clone(), turn_id),
                    UnsavedReply {
                        text: turn.text.clone(),
                        activity: turn.activity.clone(),
                        links: turn.links.clone(),
                        status: turn.status.clone(),
                    },
                );
            }
        }
        by_key
            .into_iter()
            .filter(|(_, reply)| reply.status != TurnStatus::Running)
            .map(
                |((thread_id, turn_id), reply)| crate::agent_runtime::RecoveredReply {
                    thread_id,
                    turn_id,
                    response: reply.text,
                    activity: reply.activity,
                    links: reply.links,
                    status: reply.status,
                },
            )
            .collect()
    }

    pub fn has_non_terminal_unsaved_replies(&self) -> bool {
        self.unsaved_replies
            .values()
            .any(|reply| reply.status == TurnStatus::Running)
            || self
                .live
                .values()
                .any(|turn| turn.unsaved && turn.status == TurnStatus::Running)
    }

    pub fn unsaved_hosted_thread_ids(&self) -> Vec<String> {
        let mut ids: HashSet<String> = self
            .unsaved_replies
            .keys()
            .map(|(thread_id, _)| thread_id.clone())
            .collect();
        for (target, turn) in &self.live {
            if turn.unsaved {
                ids.insert(target.0.clone());
            }
        }
        ids.into_iter().collect()
    }

    fn unsaved_reply_records_for(
        &self,
        thread_id: &str,
    ) -> (Vec<crate::agent_runtime::RecoveredReply>, bool) {
        let mut by_turn: HashMap<String, UnsavedReply> = self
            .unsaved_replies
            .iter()
            .filter(|((tid, _), _)| tid == thread_id)
            .map(|((_, turn_id), reply)| (turn_id.clone(), reply.clone()))
            .collect();
        if let Some(live) = self.live.get(&ThreadId(thread_id.to_owned()))
            && live.unsaved
            && let Some(turn_id) = live.id.clone()
        {
            by_turn.insert(
                turn_id,
                UnsavedReply {
                    text: live.text.clone(),
                    activity: live.activity.clone(),
                    links: live.links.clone(),
                    status: live.status.clone(),
                },
            );
        }
        let has_non_terminal = by_turn
            .values()
            .any(|reply| reply.status == TurnStatus::Running);
        let turn_positions: HashMap<&str, usize> = self
            .thread(thread_id)
            .map(|thread| {
                thread
                    .turns
                    .iter()
                    .enumerate()
                    .map(|(ix, turn)| (turn.id.as_str(), ix))
                    .collect()
            })
            .unwrap_or_default();
        let mut records: Vec<(usize, crate::agent_runtime::RecoveredReply)> = by_turn
            .into_iter()
            .filter(|(_, reply)| reply.status != TurnStatus::Running)
            .map(|(turn_id, reply)| {
                let order = turn_positions
                    .get(turn_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (
                    order,
                    crate::agent_runtime::RecoveredReply {
                        thread_id: thread_id.to_owned(),
                        turn_id,
                        response: reply.text,
                        activity: reply.activity,
                        links: reply.links,
                        status: reply.status,
                    },
                )
            })
            .collect();
        records.sort_by(|(a_ord, a), (b_ord, b)| {
            a_ord.cmp(b_ord).then_with(|| a.turn_id.cmp(&b.turn_id))
        });
        (
            records.into_iter().map(|(_, record)| record).collect(),
            has_non_terminal,
        )
    }

    fn set_error(&mut self, error: String) {
        self.error = Some(error);
        self.reload_error = None;
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.reload_error = None;
    }

    fn set_reload_error(&mut self, thread_id: String, observer_generation: u64, error: String) {
        if self.error.is_none() {
            self.error = Some(error.clone());
            self.reload_error = Some((thread_id, observer_generation, error));
        }
    }

    fn clear_reload_error_if_owned(&mut self, thread_id: &str, observer_generation: u64) {
        if let Some((owner_thread, owner_gen, owner_message)) = &self.reload_error
            && owner_thread == thread_id
            && *owner_gen == observer_generation
        {
            if self.error.as_deref() == Some(owner_message.as_str()) {
                self.error = None;
            }
            self.reload_error = None;
        }
    }

    fn clear_save_warning_if_saved(&mut self) {
        if !self.has_unsaved_hosted_replies()
            && self.error.as_deref().is_some_and(|message| {
                message == crate::agent_runtime::HistoryWarning::SaveReply.message()
                    || message == PERSIST_BEFORE_FOLLOWUP_ERROR
            })
        {
            self.clear_error();
        }
    }

    fn retain_unsaved(&mut self, target: &ThreadId) {
        if let Some(live) = self.live.get(target)
            && live.unsaved
            && let Some(turn_id) = live.id.clone()
        {
            self.unsaved_replies.insert(
                (target.0.clone(), turn_id),
                UnsavedReply {
                    text: live.text.clone(),
                    activity: live.activity.clone(),
                    links: live.links.clone(),
                    status: live.status.clone(),
                },
            );
        }
    }

    pub fn begin_list_refresh(&mut self) -> ListRefreshToken {
        self.next_refresh_generation += 1;
        let observer_generations = self
            .live
            .iter()
            .map(|(target, live)| (target.clone(), live.observer_generation))
            .collect();
        ListRefreshToken {
            refresh_generation: self.next_refresh_generation,
            catalog_mutation_generation: self.catalog_mutation_generation,
            observer_generations,
        }
    }

    #[cfg(test)]
    pub fn reconcile_saved_threads(&mut self, threads: Vec<AgentThread>, cx: &mut Context<Self>) {
        self.next_refresh_generation += 1;
        self.applied_refresh_generation = self.next_refresh_generation;
        self.reconcile_saved_threads_inner(threads, None, cx);
    }

    pub(crate) fn begin_tracked_operation(&mut self) -> (u64, u64) {
        self.next_operation_id += 1;
        let op_id = self.next_operation_id;
        let start_generation = self.catalog_mutation_generation;
        self.active_operation_generations
            .insert(op_id, start_generation);
        (op_id, start_generation)
    }

    pub(crate) fn finish_tracked_operation(&mut self, op_id: u64) {
        if self.active_operation_generations.remove(&op_id).is_some() {
            self.prune_deleted_thread_ids();
        }
    }

    fn prune_deleted_thread_ids(&mut self) {
        if self.deleted_thread_ids.len() <= MAX_DELETED_THREAD_IDS {
            return;
        }
        let min_active_start_generation = self.active_operation_generations.values().copied().min();
        let excess = self.deleted_thread_ids.len() - MAX_DELETED_THREAD_IDS;
        let mut evictable: Vec<(u64, String)> = self
            .deleted_thread_ids
            .iter()
            .filter(|(_, generation)| {
                min_active_start_generation.is_none_or(|min_start| **generation < min_start)
            })
            .map(|(id, &generation)| (generation, id.clone()))
            .collect();
        evictable.sort_unstable_by_key(|(generation, _)| *generation);
        for (_, oldest_id) in evictable.into_iter().take(excess) {
            self.deleted_thread_ids.remove(&oldest_id);
        }
    }

    fn record_deleted_thread(&mut self, id: String, deletion_generation: u64) {
        self.deleted_thread_ids.insert(id, deletion_generation);
        self.prune_deleted_thread_ids();
    }

    fn was_deleted_since(&self, id: &str, since_generation: u64) -> bool {
        self.deleted_thread_ids
            .get(id)
            .is_some_and(|&del_gen| del_gen > since_generation)
    }

    pub fn is_thread_deleted(&self, id: &str) -> bool {
        self.deleted_thread_ids.contains_key(id)
    }

    fn has_pending_read(&self, thread_id: &str, turn_id: &str, observer_generation: u64) -> bool {
        self.pending_reads.iter().any(|(tid, turn, obs_gen)| {
            tid == thread_id && turn == turn_id && *obs_gen == observer_generation
        })
    }

    fn has_pending_read_for_thread(&self, thread_id: &str) -> bool {
        self.pending_reads
            .iter()
            .any(|(tid, _, _)| tid == thread_id)
    }

    fn clear_pending_reads_for_thread(&mut self, thread_id: &str) {
        self.pending_reads.retain(|(tid, _, _)| tid != thread_id);
    }

    pub fn reconcile_saved_threads_with_token(
        &mut self,
        threads: Vec<AgentThread>,
        token: &ListRefreshToken,
        cx: &mut Context<Self>,
    ) -> bool {
        self.reconcile_saved_threads_with_token_inner(threads, token, false, cx)
    }

    fn reconcile_saved_threads_with_token_inner(
        &mut self,
        threads: Vec<AgentThread>,
        token: &ListRefreshToken,
        confirmed_unsaved: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if token.refresh_generation < self.applied_refresh_generation {
            if confirmed_unsaved {
                self.refresh_catalog_readonly(cx);
            }
            return false;
        }
        if token.catalog_mutation_generation != self.catalog_mutation_generation {
            self.refresh_catalog_readonly(cx);
            return false;
        }
        self.applied_refresh_generation = token.refresh_generation;
        self.reconcile_saved_threads_inner(threads, Some(token), cx);
        true
    }

    fn reconcile_saved_threads_inner(
        &mut self,
        mut threads: Vec<AgentThread>,
        token: Option<&ListRefreshToken>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tok) = token {
            let incoming_ids: HashSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
            let missing_active: Vec<AgentThread> = self
                .threads
                .iter()
                .filter(|existing| {
                    !incoming_ids.contains(existing.id.as_str())
                        && self
                            .live
                            .get(&ThreadId(existing.id.clone()))
                            .is_some_and(|live| {
                                tok.observer_generations.get(&ThreadId(existing.id.clone()))
                                    != Some(&live.observer_generation)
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
            self.catalog_mutation_generation += 1;
            let deletion_generation = self.catalog_mutation_generation;
            for id in removed_ids {
                let target = ThreadId(id.clone());
                self.retain_unsaved(&target);
                self.live.remove(&target);
                self.clear_pending_reads_for_thread(&id);
                self.reconnect_attempts
                    .retain(|(thread_id, _), _| thread_id != &id);
                self.record_deleted_thread(id, deletion_generation);
            }
        }
        self.threads = threads;
        self.index_threads();
        let threads = &self.threads;
        let indices = &self.thread_indices;
        let pending_reads = &self.pending_reads;
        self.unsaved_replies
            .retain(|(thread_id, turn_id), unsaved| {
                let Some(thread) = indices.get(thread_id).map(|&ix| &threads[ix]) else {
                    return true;
                };
                let matching_saved = thread.turns.iter().rev().find(|turn| turn.id == *turn_id);
                !matching_saved.is_some_and(|saved| {
                    saved_confirms_unsaved(saved, &unsaved.text, &unsaved.status)
                })
            });
        self.live.retain(|target, live| {
            // Never remove an observer created or replaced after this full-list request started.
            if token.is_some_and(|tok| {
                tok.observer_generations.get(target) != Some(&live.observer_generation)
            }) {
                return true;
            }
            if live.unsaved {
                let Some(thread) = indices.get(&target.0).map(|&ix| &threads[ix]) else {
                    return true;
                };
                let matching_saved = live
                    .id
                    .as_deref()
                    .and_then(|id| thread.turns.iter().rev().find(|turn| turn.id == id));
                return !matching_saved
                    .is_some_and(|saved| saved_confirms_unsaved(saved, &live.text, &live.status));
            }
            if live.is_disconnected() {
                let has_pending_read = live.id.as_deref().is_some_and(|turn_id| {
                    pending_reads.iter().any(|(tid, pending_turn, obs_gen)| {
                        tid == &target.0
                            && pending_turn == turn_id
                            && *obs_gen == live.observer_generation
                    })
                });
                let Some(thread) = indices.get(&target.0).map(|&ix| &threads[ix]) else {
                    return false;
                };
                let matching_saved = live
                    .id
                    .as_deref()
                    .and_then(|id| thread.turns.iter().rev().find(|turn| turn.id == id));
                if matching_saved.is_some_and(|saved| saved.status != TurnStatus::Running) {
                    return false;
                }
                if has_pending_read {
                    return true;
                }
                return matching_saved.is_some_and(|saved| saved.status == TurnStatus::Running);
            }
            if live.status == TurnStatus::Running {
                return true;
            }
            let Some(thread) = indices.get(&target.0).map(|&ix| &threads[ix]) else {
                return false;
            };
            let matching_saved = live
                .id
                .as_deref()
                .and_then(|id| thread.turns.iter().rev().find(|turn| turn.id == id));
            !matching_saved.is_some_and(|saved| saved.status != TurnStatus::Running)
        });
        let live_map = &self.live;
        self.pending_reads.retain(|(thread_id, turn_id, obs_gen)| {
            live_map
                .get(&ThreadId(thread_id.clone()))
                .is_some_and(|live| {
                    live.id.as_deref() == Some(turn_id.as_str())
                        && live.observer_generation == *obs_gen
                })
        });
        let live_map = &self.live;
        self.reconnect_attempts.retain(|(thread_id, turn_id), _| {
            if live_map
                .get(&ThreadId(thread_id.clone()))
                .is_some_and(|live| live.id.as_deref() == Some(turn_id.as_str()))
            {
                return true;
            }
            indices.get(thread_id).is_some_and(|&ix| {
                threads[ix]
                    .turns
                    .iter()
                    .rev()
                    .find(|turn| turn.id == *turn_id)
                    .is_some_and(|saved| saved.status == TurnStatus::Running)
            })
        });
        self.clear_save_warning_if_saved();
        if let Some((owner_thread, owner_gen, _)) = self.reload_error.clone()
            && !self
                .live
                .get(&ThreadId(owner_thread.clone()))
                .is_some_and(|live| live.observer_generation == owner_gen)
        {
            self.clear_reload_error_if_owned(&owner_thread, owner_gen);
        }
        self.rejoin_host_turns(cx);
        self.catalog_revision += 1;
        cx.emit(ProjectEvent::Catalog);
    }

    fn confirm_recovered_replies(&mut self, recovered: &[AgentThread]) -> bool {
        let mut changed = false;
        for row in recovered {
            let thread_id = &row.id;
            let before_unsaved = self.unsaved_replies.len();
            self.unsaved_replies.retain(|(tid, uid), unsaved| {
                if tid != thread_id {
                    return true;
                }
                !row.turns
                    .iter()
                    .rev()
                    .find(|turn| turn.id == *uid)
                    .is_some_and(|saved| {
                        saved_confirms_unsaved(saved, &unsaved.text, &unsaved.status)
                    })
            });
            if self.unsaved_replies.len() != before_unsaved {
                changed = true;
            }
            let target = ThreadId(thread_id.clone());
            let remove_live = self.live.get(&target).is_some_and(|live| {
                live.unsaved
                    && live
                        .id
                        .as_deref()
                        .and_then(|id| row.turns.iter().rev().find(|turn| turn.id == id))
                        .is_some_and(|saved| {
                            saved_confirms_unsaved(saved, &live.text, &live.status)
                        })
            });
            if remove_live {
                self.live.remove(&target);
                changed = true;
            }
        }
        let had_error = self.error.is_some();
        self.clear_save_warning_if_saved();
        if had_error != self.error.is_some() {
            changed = true;
        }
        changed
    }

    fn reconcile_persisted_threads(
        &mut self,
        mut recovered: Vec<AgentThread>,
        replace_rows: bool,
        only_if_newer: bool,
        deleted_since: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(generation) = deleted_since {
            recovered.retain(|row| !self.was_deleted_since(&row.id, generation));
        }
        if !recovered.is_empty() {
            self.confirm_recovered_replies(&recovered);
            if replace_rows {
                for row in recovered {
                    if only_if_newer {
                        self.upsert_created_thread(row);
                    } else {
                        self.replace_thread(row);
                    }
                }
            }
        }
        self.catalog_revision += 1;
        cx.emit(ProjectEvent::Catalog);
    }

    pub fn reconcile_recovered_threads_with_token(
        &mut self,
        mut recovered: Vec<AgentThread>,
        token: &ListRefreshToken,
        cx: &mut Context<Self>,
    ) -> bool {
        recovered.retain(|row| !self.was_deleted_since(&row.id, token.catalog_mutation_generation));
        let confirmed = if recovered.is_empty() {
            false
        } else {
            self.confirm_recovered_replies(&recovered)
        };
        if token.refresh_generation < self.applied_refresh_generation {
            if confirmed {
                self.refresh_catalog_readonly(cx);
                self.catalog_revision += 1;
                cx.emit(ProjectEvent::Catalog);
            }
            return false;
        }
        if token.catalog_mutation_generation != self.catalog_mutation_generation {
            self.refresh_catalog_readonly(cx);
            if confirmed {
                self.catalog_revision += 1;
                cx.emit(ProjectEvent::Catalog);
            }
            return false;
        }
        for row in recovered {
            self.replace_thread(row);
        }
        self.applied_refresh_generation = self
            .applied_refresh_generation
            .max(token.refresh_generation);
        self.catalog_mutation_generation += 1;
        self.catalog_revision += 1;
        cx.emit(ProjectEvent::Catalog);
        true
    }

    pub fn reconcile_refresh_with_token(
        &mut self,
        mut recovered: Vec<AgentThread>,
        threads: Vec<AgentThread>,
        token: &ListRefreshToken,
        cx: &mut Context<Self>,
    ) -> bool {
        let confirmed = if recovered.is_empty() {
            false
        } else {
            let returned_ids: HashSet<&str> = threads.iter().map(|row| row.id.as_str()).collect();
            recovered.retain(|row| {
                returned_ids.contains(row.id.as_str())
                    && !self.was_deleted_since(&row.id, token.catalog_mutation_generation)
            });
            if recovered.is_empty() {
                false
            } else {
                self.confirm_recovered_replies(&recovered)
            }
        };
        let applied = self.reconcile_saved_threads_with_token_inner(threads, token, confirmed, cx);
        if !applied && confirmed {
            self.catalog_revision += 1;
            cx.emit(ProjectEvent::Catalog);
        }
        applied
    }

    fn refresh_catalog_readonly(&mut self, cx: &mut Context<Self>) {
        if self.is_remote() {
            if self.refreshing_remote {
                if self.store.is_some() {
                    self.pending_followup_refresh = true;
                }
                return;
            }
            self.refresh_remote(cx);
            return;
        }
        if self.refreshing_catalog {
            if self.store.is_some() {
                self.pending_followup_refresh = true;
            }
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        self.refreshing_catalog = true;
        let token = self.begin_list_refresh();
        let job = cx.background_spawn(async move { store.list_readonly() });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |this, cx| {
                this.refreshing_catalog = false;
                let followup = std::mem::take(&mut this.pending_followup_refresh);
                if let Ok(threads) = result {
                    this.reconcile_saved_threads_with_token(threads, &token, cx);
                }
                if followup && !this.refreshing_catalog {
                    this.refresh_catalog_readonly(cx);
                }
            });
        })
        .detach();
    }

    pub fn open(root: PathBuf, cx: &mut gpui_kit::App) -> Entity<Self> {
        Self::open_location(root, None, cx)
    }

    pub fn open_remote(
        root: PathBuf,
        connection: SshConnection,
        cx: &mut gpui_kit::App,
    ) -> Entity<Self> {
        Self::open_location(root, Some(connection), cx)
    }

    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    pub fn use_remote_fx(connection: &SshConnection, executable: &Path, cx: &mut gpui_kit::App) {
        let Some(projects) = cx.try_global::<Projects>() else {
            return;
        };
        let targets: Vec<_> = projects
            .0
            .iter()
            .filter_map(|((_, host), project)| {
                (host.as_ref() == Some(connection))
                    .then(|| project.upgrade())
                    .flatten()
            })
            .collect();
        for project in targets {
            project.update(cx, |project, cx| {
                if project.remote_fx.as_deref() != Some(executable) {
                    project.remote_fx = Some(executable.to_owned());
                    cx.emit(ProjectEvent::Catalog);
                }
            });
        }
    }

    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    pub fn is_hosted(&self) -> bool {
        self.store.as_ref().is_some_and(ThreadStore::is_hosted)
    }

    pub fn remote_fx(&self) -> Option<&Path> {
        self.remote_fx.as_deref()
    }

    fn open_location(
        root: PathBuf,
        remote: Option<SshConnection>,
        cx: &mut gpui_kit::App,
    ) -> Entity<Self> {
        let key = (root.clone(), remote.clone());
        if let Some(p) = cx
            .try_global::<Projects>()
            .and_then(|all| all.0.get(&key))
            .and_then(WeakEntity::upgrade)
        {
            return p;
        }
        let project = cx.new(|cx| {
            let root_copy = root.clone();
            let location = remote.clone();
            let load = cx.background_spawn(async move {
                let (store, executable, fx, agents) = if let Some(connection) = location {
                    let status = connection.test()?;
                    let store = ThreadStore::open_remote(&root_copy, &connection)?;
                    (store, connection.executable, status.fx, status.agents)
                } else {
                    let executable = helper()?;
                    let store = ThreadStore::open_hosted(&root_copy, &executable)?;
                    (
                        store,
                        executable,
                        None,
                        turbobook::agent_runtime::CliAgent::installed(),
                    )
                };
                let threads = store.list()?;
                let runtime = Arc::new(AgentRuntime::new(store.clone(), executable));
                anyhow::Ok((store, threads, runtime, fx, agents))
            });
            cx.spawn(async move |weak, cx| {
                let result = load.await;
                let _ = weak.update(cx, |p: &mut Self, cx| {
                    match result {
                        Ok((store, threads, runtime, fx, agents)) => {
                            p.store = Some(store);
                            p.threads = threads;
                            p.remote_fx = fx;
                            p.available_agents = agents;
                            p.index_threads();
                            p.runtime = Some(runtime);
                            p.rejoin_host_turns(cx);
                        }
                        Err(e) => p.set_error(user_error(
                            &e,
                            "Could not open the project’s thread history.",
                        )),
                    }
                    p.catalog_revision += 1;
                    cx.emit(ProjectEvent::Ready);
                });
            })
            .detach();
            Self {
                root,
                remote,
                ..Self::default()
            }
        });
        if cx.try_global::<Projects>().is_none() {
            cx.set_global(Projects::default());
        }
        cx.global_mut::<Projects>()
            .0
            .retain(|_, p| p.upgrade().is_some());
        cx.global_mut::<Projects>()
            .0
            .insert(key, project.downgrade());
        project
    }

    pub fn refresh_remote(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self
            .store
            .clone()
            .filter(|_| self.is_remote() && !self.refreshing_remote)
        else {
            return;
        };
        self.refreshing_remote = true;
        let token = self.begin_list_refresh();
        let (op_id, _) = self.begin_tracked_operation();
        let records = self.unsaved_hosted_reply_records();
        let job = cx.background_spawn(async move {
            let mut persisted = Vec::new();
            for record in records {
                match store.persist_recovered_reply(record) {
                    Ok(row) => persisted.push(row),
                    Err(error) => {
                        eprintln!(
                            "Turbobook could not persist the hosted agent reply during SSH refresh: {error:#}"
                        );
                    }
                }
            }
            // Never run cancelling crash recovery during SSH refresh; completed
            // unsaved replies (including Explore proposals) may still be retained
            // in memory or arrive while the refresh is in flight.
            let list_result = store.list_readonly();
            (persisted, list_result)
        });
        cx.spawn(async move |weak, cx| {
            let (persisted, result) = job.await;
            let _ = weak.update(cx, |this, cx| {
                this.refreshing_remote = false;
                let followup = std::mem::take(&mut this.pending_followup_refresh);
                match result {
                    Ok(threads) => {
                        if this.error.as_deref() == Some(REFRESH_REMOTE_ERROR) {
                            this.clear_error();
                        }
                        this.reconcile_refresh_with_token(persisted, threads, &token, cx);
                    }
                    Err(error) => {
                        if !persisted.is_empty() {
                            this.reconcile_recovered_threads_with_token(persisted, &token, cx);
                        }
                        this.set_error(user_error(&error, REFRESH_REMOTE_ERROR));
                        cx.emit(ProjectEvent::Catalog);
                    }
                }
                this.finish_tracked_operation(op_id);
                if followup && !this.refreshing_remote {
                    this.refresh_remote(cx);
                }
            });
        })
        .detach();
    }

    fn rejoin_host_turns(&mut self, cx: &mut Context<Self>) {
        if self.runtime.is_none() {
            return;
        }
        let running: Vec<_> = self
            .threads
            .iter()
            .filter_map(|thread| {
                let last = thread
                    .turns
                    .last()
                    .filter(|last| last.status == TurnStatus::Running)?;
                let turn = uuid::Uuid::parse_str(&last.id).ok()?;
                let target = ThreadId(thread.id.clone());
                let key = (thread.id.clone(), last.id.clone());
                let exhausted = self.reconnect_attempts.get(&key).copied().unwrap_or(0)
                    >= MAX_AUTO_RECONNECT_ATTEMPTS;
                let has_pending_read = self.live.get(&target).is_some_and(|live| {
                    live.id.as_deref() == Some(last.id.as_str())
                        && self.has_pending_read(&thread.id, &last.id, live.observer_generation)
                });
                (!exhausted
                    && !self.unsaved_replies.contains_key(&key)
                    && !has_pending_read
                    && !self.live.get(&target).is_some_and(|live| {
                        (live.status == TurnStatus::Running
                            && (live.manual_reconnect
                                || matches!(
                                    live.connection_state,
                                    ConnectionState::Connected | ConnectionState::Reconnecting
                                )))
                            || live.unsaved
                    }))
                .then(|| (target, turn, last.prompt.clone(), last.context.clone()))
            })
            .collect();
        for (target, turn, prompt, context) in running {
            self.reattach_observer(&target, turn, prompt, context, true, cx);
        }
    }

    fn reattach_observer(
        &mut self,
        target: &ThreadId,
        turn: uuid::Uuid,
        prompt: String,
        context: TurnContext,
        automatic: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(runtime) = self.runtime.clone() else {
            return;
        };
        self.retain_unsaved(target);
        let turn_str = turn.to_string();
        if automatic {
            *self
                .reconnect_attempts
                .entry((target.0.clone(), turn_str.clone()))
                .or_insert(0) += 1;
        }
        let prev_obs_gen = self.live.get(target).map(|live| live.observer_generation);
        let prev_cancel = self
            .live
            .get(target)
            .filter(|live| live.id.as_deref() == Some(turn_str.as_str()))
            .is_some_and(|live| live.cancel_requested);
        if let Some(prev_obs_gen) = prev_obs_gen {
            self.clear_reload_error_if_owned(&target.0, prev_obs_gen);
        }
        let mut live = LiveTurn::new(turn_str, prompt, context);
        live.connection_state = ConnectionState::Reconnecting;
        live.manual_reconnect = false;
        live.cancel_requested = prev_cancel;
        let observer_generation = live.observer_generation;
        // Supersede any delayed history reconciliation from an earlier observer instance.
        self.clear_pending_reads_for_thread(&target.0);
        self.live.insert(target.clone(), live);
        let job = cx.background_spawn(async move {
            StartOutcome {
                persisted: Vec::new(),
                result: runtime.rejoin(turn).map_err(StartError::StartTurn),
            }
        });
        let start_generation = self.catalog_mutation_generation;
        self.watch_turn(
            target.clone(),
            turn,
            observer_generation,
            None,
            start_generation,
            false,
            false,
            true,
            String::new(),
            Vec::new(),
            None,
            job,
            cx,
        );
    }

    pub fn reconnect(&mut self, target: &ThreadId, cx: &mut Context<Self>) {
        let Some((turn_uuid, turn_str, prev_obs_gen, prompt, context)) =
            self.live.get(target).and_then(|live| {
                if live.status != TurnStatus::Running || !live.is_disconnected() || live.unsaved {
                    return None;
                }
                let turn_str = live.id.clone()?;
                let turn_uuid = uuid::Uuid::parse_str(&turn_str).ok()?;
                Some((
                    turn_uuid,
                    turn_str,
                    live.observer_generation,
                    live.prompt.clone(),
                    live.context.clone(),
                ))
            })
        else {
            return;
        };
        self.clear_reload_error_if_owned(&target.0, prev_obs_gen);
        // A manual Reconnect performs one explicit attempt without restarting an automatic retry loop.
        self.reconnect_attempts
            .insert((target.0.clone(), turn_str), MAX_AUTO_RECONNECT_ATTEMPTS);
        self.reattach_observer(target, turn_uuid, prompt, context, false, cx);
        self.turn_changed(target, true, cx);
    }

    #[cfg(test)]
    pub(crate) fn with_threads(root: PathBuf, threads: Vec<AgentThread>) -> Self {
        let mut project = Self {
            root,
            threads,
            ..Self::default()
        };
        project.index_threads();
        project
    }

    #[cfg(test)]
    pub(crate) fn with_store(root: PathBuf, store: ThreadStore) -> Self {
        let mut project = Self::with_threads(root, store.list().expect("test thread history"));
        project.store = Some(store);
        project
    }

    #[cfg(test)]
    pub(crate) fn set_test_store(&mut self, store: ThreadStore) {
        self.store = Some(store);
    }

    #[cfg(test)]
    pub(crate) fn set_test_runtime(&mut self, runtime: Arc<AgentRuntime>) {
        self.runtime = Some(runtime);
    }

    #[cfg(test)]
    pub(crate) fn set_test_remote(&mut self, remote: SshConnection) {
        self.remote = Some(remote);
    }

    #[cfg(test)]
    pub(crate) fn apply_test_rename(&mut self, id: &str, title: &str, cx: &mut Context<Self>) {
        if let Some(&ix) = self.thread_indices.get(id) {
            self.threads[ix].title = title.to_owned();
            self.threads[ix].title_custom = true;
            self.catalog_mutation_generation += 1;
            self.catalog_revision += 1;
            cx.emit(ProjectEvent::Catalog);
        }
    }

    #[cfg(test)]
    pub(crate) fn apply_test_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        let target = ThreadId(id.to_owned());
        if let Some(&ix) = self.thread_indices.get(id) {
            self.threads.remove(ix);
            self.index_threads();
        }
        self.live.remove(&target);
        self.clear_pending_reads_for_thread(&target.0);
        self.unsaved_replies.retain(|(tid, _), _| tid != id);
        self.clear_save_warning_if_saved();
        self.catalog_mutation_generation += 1;
        let deletion_generation = self.catalog_mutation_generation;
        self.record_deleted_thread(id.to_owned(), deletion_generation);
        self.catalog_revision += 1;
        cx.emit(ProjectEvent::Catalog);
    }

    #[cfg(test)]
    pub(crate) fn watch_rejoined_test_turn(
        &mut self,
        target: &ThreadId,
        turn: uuid::Uuid,
        prompt: String,
        context: TurnContext,
        running: RunningTurn,
        cx: &mut Context<Self>,
    ) {
        let live = LiveTurn::new(turn.to_string(), prompt, context);
        let observer_generation = live.observer_generation;
        let start_generation = self.catalog_mutation_generation;
        self.live.insert(target.clone(), live);
        self.watch_turn(
            target.clone(),
            turn,
            observer_generation,
            None,
            start_generation,
            false,
            false,
            true,
            String::new(),
            Vec::new(),
            None,
            gpui_kit::Task::ready(StartOutcome {
                persisted: Vec::new(),
                result: Ok(running),
            }),
            cx,
        );
    }

    fn index_threads(&mut self) {
        self.thread_indices.clear();
        for (index, thread) in self.threads.iter().enumerate() {
            self.thread_indices.insert(thread.id.clone(), index);
        }
    }

    pub fn thread(&self, id: &str) -> Option<&AgentThread> {
        self.thread_indices.get(id).map(|ix| &self.threads[*ix])
    }

    pub fn turn_changed(
        &mut self,
        target: &ThreadId,
        summary_changed: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(turn) = self.live.get_mut(target) {
            turn.revision += 1;
        }
        if summary_changed {
            self.catalog_revision += 1;
        }
        cx.emit(ProjectEvent::Turn {
            target: target.clone(),
            summary_changed,
        });
    }

    pub fn busy(&self, target: &ThreadId) -> bool {
        self.live
            .get(target)
            .is_some_and(|t| t.status == TurnStatus::Running)
            || self.has_pending_read_for_thread(&target.0)
            || self.pending_changes.contains(target)
    }

    pub fn ready(&self) -> bool {
        self.runtime.is_some()
    }

    pub fn create(&mut self, config: AdapterConfig, window: WindowId, cx: &mut Context<Self>) {
        self.create_thread(window, move |store| store.create("New thread", config), cx);
    }

    pub fn fork(&mut self, request: ConversationFork, window: WindowId, cx: &mut Context<Self>) {
        self.create_thread(window, move |store| store.fork(request), cx);
    }

    fn create_thread(
        &mut self,
        window: WindowId,
        create: impl FnOnce(ThreadStore) -> Result<AgentThread> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            self.set_error("Wait for the project history to open.".into());
            cx.emit(ProjectEvent::Catalog);
            return;
        };
        if self.creating {
            return;
        }
        self.creating = true;
        let (op_id, start_generation) = self.begin_tracked_operation();
        let job = cx.background_spawn(async move { create(store) });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |p, cx| {
                p.creating = false;
                match result {
                    Ok(row) => {
                        let id = row.id.clone();
                        let deleted = p.was_deleted_since(&id, start_generation);
                        p.finish_tracked_operation(op_id);
                        if deleted {
                            p.catalog_revision += 1;
                            cx.emit(ProjectEvent::Catalog);
                            return;
                        }
                        p.deleted_thread_ids.remove(&id);
                        p.upsert_created_thread(row);
                        p.catalog_mutation_generation += 1;
                        p.catalog_revision += 1;
                        cx.emit(ProjectEvent::Created { id, window });
                    }
                    Err(e) => {
                        p.finish_tracked_operation(op_id);
                        p.set_error(user_error(&e, "Could not create the thread."));
                        cx.emit(ProjectEvent::Catalog);
                    }
                }
            });
        })
        .detach();
        cx.emit(ProjectEvent::Catalog);
    }

    pub fn change_thread(
        &mut self,
        target: ThreadId,
        change: ThreadChange,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        if self.busy(&target) || self.thread(&target.0).is_none() {
            self.set_error("Wait for the current reply to finish, then try again.".into());
            cx.emit(ProjectEvent::Catalog);
            return;
        }
        self.clear_error();
        self.pending_changes.insert(target.clone());
        let id = target.0.clone();
        let deleting = matches!(change, ThreadChange::Delete);
        let rename_op = (!deleting).then(|| self.begin_tracked_operation());
        let runtime = self.runtime.clone();
        let recovered_for_thread: Vec<_> = if !deleting {
            self.unsaved_hosted_reply_records()
                .into_iter()
                .filter(|record| record.thread_id == id)
                .collect()
        } else {
            Vec::new()
        };
        let job = cx.background_spawn(async move {
            match change {
                ThreadChange::Rename(title) => {
                    for record in recovered_for_thread {
                        if let Err(error) = store.persist_recovered_reply(record) {
                            eprintln!(
                                "Turbobook could not persist the hosted agent reply before rename: {error:#}"
                            );
                        }
                    }
                    store.rename(&id, &title)
                }
                ThreadChange::Delete => match runtime {
                    Some(runtime) => runtime.delete(&id),
                    None => store.delete(&id),
                },
            }
        });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |p, cx| {
                p.pending_changes.remove(&target);
                match result {
                    Ok(row) if deleting => {
                        if let Some(index) = p.thread_indices.get(&target.0) {
                            p.threads.remove(*index);
                        }
                        p.attachments.remove(&target.0);
                        p.live.remove(&target);
                        p.clear_pending_reads_for_thread(&target.0);
                        p.unsaved_replies
                            .retain(|(thread_id, _), _| thread_id != &target.0);
                        p.reconnect_attempts
                            .retain(|(thread_id, _), _| thread_id != &target.0);
                        p.clear_save_warning_if_saved();
                        p.index_threads();
                        p.catalog_mutation_generation += 1;
                        let deletion_generation = p.catalog_mutation_generation;
                        p.record_deleted_thread(target.0.clone(), deletion_generation);
                        p.catalog_revision += 1;
                        cx.emit(ProjectEvent::Deleted {
                            target,
                            origin: row.origin().cloned(),
                        });
                    }
                    Ok(row) => {
                        if let Some((op_id, start_generation)) = rename_op {
                            let deleted = p.was_deleted_since(&target.0, start_generation)
                                || p.was_deleted_since(&row.id, start_generation);
                            p.finish_tracked_operation(op_id);
                            if deleted {
                                p.catalog_revision += 1;
                                cx.emit(ProjectEvent::Catalog);
                                return;
                            }
                            p.catalog_mutation_generation += 1;
                            p.reconcile_persisted_threads(
                                vec![row],
                                true,
                                false,
                                Some(start_generation),
                                cx,
                            );
                        } else {
                            p.catalog_mutation_generation += 1;
                            p.reconcile_persisted_threads(vec![row], true, false, None, cx);
                        }
                    }
                    Err(error) => {
                        if let Some((op_id, _)) = rename_op {
                            p.finish_tracked_operation(op_id);
                        }
                        p.set_error(user_error(
                            &error,
                            if deleting {
                                "Could not delete the thread."
                            } else {
                                "Could not rename the thread."
                            },
                        ));
                        cx.emit(ProjectEvent::Catalog);
                    }
                }
            });
        })
        .detach();
        cx.emit(ProjectEvent::Catalog);
    }

    fn replace_thread(&mut self, row: AgentThread) {
        if let Some(index) = self.thread_indices.get(&row.id) {
            self.threads.remove(*index);
        }
        let index = self.threads.partition_point(|other| {
            other.updated > row.updated || (other.updated == row.updated && other.id < row.id)
        });
        self.threads.insert(index, row);
        self.index_threads();
    }

    fn upsert_created_thread(&mut self, row: AgentThread) {
        if let Some(&index) = self.thread_indices.get(&row.id)
            && !is_newer_thread_record(&row, &self.threads[index])
        {
            return;
        }
        self.replace_thread(row);
    }

    pub fn start(
        &mut self,
        thread: Option<String>,
        config: AdapterConfig,
        prompt: String,
        context: TurnContext,
        fresh: bool,
        cx: &mut Context<Self>,
    ) -> Result<String> {
        let runtime = self
            .runtime
            .clone()
            .context("The project agent is unavailable. Check Settings and the project folder.")?;
        let turn_id = uuid::Uuid::new_v4();
        let inline = thread.is_none();
        let id = thread.clone().unwrap_or_else(|| turn_id.to_string());
        let target = ThreadId(id.clone());
        if self.busy(&target) {
            bail!("Wait for the current reply to finish.");
        }
        let submitted_prompt = prompt.clone();
        let submitted_attachments: Vec<(String, Option<String>)> = if !inline && !fresh {
            context
                .attachments
                .iter()
                .map(|attachment| (attachment.uri.clone(), attachment.session.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let submission = turn_id.to_string();
        self.retain_unsaved(&target);
        let (recovered_for_thread, has_non_terminal_unsaved) = if thread.is_some() {
            self.unsaved_reply_records_for(&id)
        } else {
            (Vec::new(), false)
        };
        if has_non_terminal_unsaved {
            bail!(
                "Could not confirm the previous reply in thread history yet. Retry saving before sending another message."
            );
        }
        let previous_unsaved_live =
            if thread.is_some() && self.live.get(&target).is_some_and(|live| live.unsaved) {
                self.live.remove(&target)
            } else {
                None
            };
        let store_for_recovery = if !recovered_for_thread.is_empty() {
            Some(
                self.store
                    .clone()
                    .unwrap_or_else(|| runtime.store().clone()),
            )
        } else {
            None
        };
        let live = LiveTurn::new(submission.clone(), prompt.clone(), context.clone());
        let observer_generation = live.observer_generation;
        let (op_id, start_generation) = self.begin_tracked_operation();
        self.clear_pending_reads_for_thread(&target.0);
        self.live.insert(target.clone(), live);
        let job = cx.background_spawn(async move {
            let mut persisted = Vec::new();
            if let Some(store) = store_for_recovery {
                for record in recovered_for_thread {
                    match store.persist_recovered_reply(record) {
                        Ok(row) => persisted.push(row),
                        Err(error) => {
                            return StartOutcome {
                                persisted,
                                result: Err(StartError::PersistPreviousReply(error)),
                            };
                        }
                    }
                }
            }
            let result = runtime
                .start(turn_id, config, thread, prompt, context, fresh)
                .map_err(StartError::StartTurn);
            StartOutcome { persisted, result }
        });
        self.clear_error();
        self.turn_changed(&target, true, cx);
        self.watch_turn(
            target,
            turn_id,
            observer_generation,
            Some(op_id),
            start_generation,
            inline,
            fresh,
            false,
            submitted_prompt,
            submitted_attachments,
            previous_unsaved_live,
            job,
            cx,
        );
        Ok(submission)
    }

    #[allow(clippy::too_many_arguments)]
    fn watch_turn(
        &self,
        target: ThreadId,
        turn_id: uuid::Uuid,
        observer_generation: u64,
        op_id: Option<u64>,
        start_generation: u64,
        inline: bool,
        fresh: bool,
        rejoin: bool,
        submitted_prompt: String,
        submitted_attachments: Vec<(String, Option<String>)>,
        previous_unsaved_live: Option<LiveTurn>,
        job: gpui_kit::Task<StartOutcome>,
        cx: &mut Context<Self>,
    ) {
        let owner = cx.entity();
        let submission = turn_id.to_string();
        cx.spawn(async move |weak, cx| {
            let _owner = owner;
            let mut op_id = op_id;
            let outcome = job.await;
            let persisted = outcome.persisted;
            let mut running = match outcome.result {
                Ok(handle) => {
                    if !persisted.is_empty() {
                        let _ = weak.update(cx, |p, cx| {
                            p.catalog_mutation_generation += 1;
                            p.reconcile_persisted_threads(
                                persisted,
                                true,
                                true,
                                Some(start_generation),
                                cx,
                            );
                        });
                    }
                    handle
                }
                Err(error) => {
                    let _ = weak.update(cx, |p, cx| {
                        if !persisted.is_empty() {
                            p.catalog_mutation_generation += 1;
                            p.reconcile_persisted_threads(
                                persisted,
                                true,
                                true,
                                Some(start_generation),
                                cx,
                            );
                        }
                        if let Some(op_id) = op_id.take() {
                            p.finish_tracked_operation(op_id);
                        }
                        let matches_current = p.live.get(&target).is_some_and(|t| {
                            t.id.as_deref() == Some(submission.as_str())
                                && t.observer_generation == observer_generation
                        });
                        let restore_unsaved_live = |p: &mut Self, previous: Option<LiveTurn>| {
                            if let Some(prev) = previous
                                && prev.id.as_deref().is_some_and(|prev_id| {
                                    p.unsaved_replies
                                        .contains_key(&(target.0.clone(), prev_id.to_owned()))
                                })
                            {
                                p.live.insert(target.clone(), prev);
                            } else {
                                p.live.remove(&target);
                            }
                        };
                        match error {
                            StartError::PersistPreviousReply(e) => {
                                let message = user_error(&e, PERSIST_BEFORE_FOLLOWUP_ERROR);
                                if matches_current {
                                    restore_unsaved_live(p, previous_unsaved_live);
                                }
                                p.set_error(message.clone());
                                if !fresh {
                                    cx.emit(ProjectEvent::ReplySubmitted {
                                        target: target.clone(),
                                        submission: submission.clone(),
                                        prompt: submitted_prompt,
                                        error: Some(message),
                                    });
                                }
                                p.turn_changed(&target, true, cx);
                            }
                            StartError::StartTurn(e) => {
                                let message =
                                    user_error(&e, "Could not send the message. Try again.");
                                if rejoin {
                                    let exhausted = p
                                        .reconnect_attempts
                                        .get(&(target.0.clone(), submission.clone()))
                                        .copied()
                                        .unwrap_or(0)
                                        >= MAX_AUTO_RECONNECT_ATTEMPTS;
                                    let can_retry =
                                        !exhausted && p.store.is_some() && p.runtime.is_some();
                                    if matches_current
                                        && let Some(t) = p.live.get_mut(&target)
                                        && t.status == TurnStatus::Running
                                    {
                                        // Keep active remote turn Running and controllable on rejoin error;
                                        // reset queued cancel_requested if we never delivered a Stop command.
                                        // Schedule bounded automatic retries while budget remains, and require
                                        // manual Reconnect as soon as retries are exhausted or unavailable.
                                        t.connection_state = ConnectionState::Disconnected(message);
                                        t.cancel_requested = false;
                                        if !can_retry {
                                            t.manual_reconnect = true;
                                        }
                                        p.turn_changed(&target, true, cx);
                                        if can_retry {
                                            p.schedule_reconnect_retry(
                                                target.clone(),
                                                submission.clone(),
                                                observer_generation,
                                                cx,
                                            );
                                        }
                                    }
                                } else if inline {
                                    if matches_current {
                                        p.live.remove(&target);
                                    }
                                    cx.emit(ProjectEvent::InlineSubmitted {
                                        id: submission.clone(),
                                        error: Some(message),
                                    });
                                    p.turn_changed(&target, true, cx);
                                } else if !fresh {
                                    if matches_current {
                                        restore_unsaved_live(p, previous_unsaved_live);
                                    }
                                    cx.emit(ProjectEvent::ReplySubmitted {
                                        target: target.clone(),
                                        submission: submission.clone(),
                                        prompt: submitted_prompt,
                                        error: Some(message),
                                    });
                                    p.turn_changed(&target, true, cx);
                                } else if matches_current {
                                    p.finish(
                                        &target,
                                        observer_generation,
                                        TurnStatus::Failed(message),
                                        cx,
                                    );
                                }
                            }
                        }
                    });
                    return;
                }
            };
            let events = running.events.clone();
            let mut discarded_deleted = false;
            let _ = weak.update(cx, |p, cx| {
                if let Some(row) = running.created_thread.take() {
                    let id = row.id.clone();
                    let deleted = p.was_deleted_since(&id, start_generation);
                    if let Some(op_id) = op_id.take() {
                        p.finish_tracked_operation(op_id);
                    }
                    if deleted {
                        if p.live.get(&target).is_some_and(|t| {
                            t.id.as_deref() == Some(submission.as_str())
                                && t.observer_generation == observer_generation
                        }) {
                            p.live.remove(&target);
                        }
                        discarded_deleted = true;
                        p.catalog_revision += 1;
                        cx.emit(ProjectEvent::Catalog);
                        return;
                    }
                    p.deleted_thread_ids.remove(&id);
                    p.upsert_created_thread(row);
                    p.catalog_mutation_generation += 1;
                    cx.emit(ProjectEvent::InlineSubmitted { id, error: None });
                    p.turn_changed(&target, true, cx);
                } else {
                    let deleted = !rejoin && p.was_deleted_since(&target.0, start_generation);
                    if let Some(op_id) = op_id.take() {
                        p.finish_tracked_operation(op_id);
                    }
                    if deleted {
                        if p.live.get(&target).is_some_and(|t| {
                            t.id.as_deref() == Some(submission.as_str())
                                && t.observer_generation == observer_generation
                        }) {
                            p.live.remove(&target);
                        }
                        discarded_deleted = true;
                        p.catalog_revision += 1;
                        cx.emit(ProjectEvent::Catalog);
                        return;
                    }
                    if !rejoin {
                        p.catalog_mutation_generation += 1;
                    }
                    if !inline && !fresh && !rejoin {
                        if !submitted_attachments.is_empty() {
                            let mut changed = false;
                            let mut empty = false;
                            if let Some(items) = p.attachments.get_mut(&target.0) {
                                let before = items.len();
                                items.retain(|item| {
                                    !submitted_attachments.iter().any(|(uri, session)| {
                                        item.capture.is_capture(uri, session.as_deref())
                                    })
                                });
                                changed = items.len() != before;
                                empty = items.is_empty();
                            }
                            if empty {
                                p.attachments.remove(&target.0);
                            }
                            if changed {
                                p.turn_changed(&target, false, cx);
                            }
                        }
                        cx.emit(ProjectEvent::ReplySubmitted {
                            target: target.clone(),
                            submission: submission.clone(),
                            prompt: submitted_prompt,
                            error: None,
                        });
                    }
                }
                let mut pending_cancel = None;
                let mut notify_rejoin = false;
                if let Some(t) = p.live.get_mut(&target).filter(|t| {
                    t.id.as_deref() == Some(submission.as_str())
                        && t.observer_generation == observer_generation
                }) {
                    t.connection_state = ConnectionState::Connected;
                    t.manual_reconnect = false;
                    if t.cancel_requested {
                        pending_cancel = Some(running.cancel_with_outcome());
                    }
                    t.handle = Some(running);
                    notify_rejoin = rejoin;
                }
                match pending_cancel {
                    Some(Ok(rx)) => {
                        let task = cx.background_spawn(async move {
                            rx.recv_blocking().unwrap_or_else(|_| {
                                Err(anyhow::anyhow!("the stop command channel closed"))
                            })
                        });
                        p.watch_cancel_outcome(target.clone(), submission.clone(), task, cx);
                    }
                    Some(Err(e)) => {
                        if let Some(t) = p.live.get_mut(&target) {
                            t.cancel_requested = false;
                        }
                        p.set_error(user_error(&e, "Could not cancel the request."));
                        p.turn_changed(&target, false, cx);
                    }
                    None => {}
                }
                if notify_rejoin {
                    p.turn_changed(&target, true, cx);
                }
            });
            if discarded_deleted {
                return;
            }
            while let Ok(first) = events.recv().await {
                let batch = std::iter::once(first)
                    .chain(std::iter::from_fn(|| events.try_recv().ok()))
                    .take(256)
                    .collect::<Vec<_>>();
                if weak
                    .update(cx, |p, cx| {
                        let Some(t) = p.live.get_mut(&target).filter(|t| {
                            t.id.as_deref() == Some(submission.as_str())
                                && t.observer_generation == observer_generation
                        }) else {
                            return true;
                        };
                        let pending = t.permissions.len();
                        let previous_len = t.text.len();
                        let mut text_only = true;
                        let mut sync_unsaved = false;
                        for event in batch {
                            text_only &= matches!(event, TurnEvent::Text(_));
                            match event {
                                TurnEvent::Text(text) => {
                                    t.text.push_str(&text);
                                    if t.unsaved {
                                        sync_unsaved = true;
                                    }
                                }
                                TurnEvent::Provider { phase, started } => {
                                    t.provider_started = Some(started);
                                    t.provider_phase = Some(phase);
                                }
                                TurnEvent::Activity(text) => {
                                    t.provider_phase = None;
                                    t.activity.push(text);
                                    if t.unsaved {
                                        sync_unsaved = true;
                                    }
                                }
                                TurnEvent::Permission {
                                    request_id,
                                    title,
                                    options,
                                } => t.permissions.push(Permission {
                                    id: request_id,
                                    title,
                                    choices: options,
                                }),
                                TurnEvent::PermissionClosed(request) => {
                                    t.permissions.retain(|permission| permission.id != request);
                                }
                                TurnEvent::ControlFailed(error) => {
                                    t.cancel_requested = false;
                                    p.error = Some(error);
                                    p.reload_error = None;
                                }
                                TurnEvent::Link(link) => {
                                    t.links.push(link);
                                    if t.unsaved {
                                        sync_unsaved = true;
                                    }
                                }
                                TurnEvent::HistoryWarning(warning) => {
                                    if matches!(
                                        warning,
                                        crate::agent_runtime::HistoryWarning::SaveReply
                                    ) {
                                        t.unsaved = true;
                                        sync_unsaved = true;
                                    }
                                    p.error = Some(warning.message().into());
                                    p.reload_error = None;
                                }
                                TurnEvent::Disconnected(reason) => {
                                    if sync_unsaved {
                                        p.retain_unsaved(&target);
                                    }
                                    p.observer_disconnected(
                                        &target,
                                        &submission,
                                        observer_generation,
                                        reason,
                                        cx,
                                    );
                                    return true;
                                }
                                TurnEvent::Finished(status) => {
                                    p.finish(&target, observer_generation, status, cx);
                                    return true;
                                }
                                TurnEvent::FinishedUnsaved { status, warning } => {
                                    if matches!(
                                        warning,
                                        crate::agent_runtime::HistoryWarning::SaveReply
                                    ) {
                                        t.unsaved = true;
                                    }
                                    p.set_error(warning.message().into());
                                    p.finish(&target, observer_generation, status, cx);
                                    return true;
                                }
                            }
                        }
                        let new_len = t.text.len();
                        let new_pending = t.permissions.len();
                        if sync_unsaved {
                            p.retain_unsaved(&target);
                        }
                        if text_only {
                            if new_len != previous_len {
                                cx.emit(ProjectEvent::ReplyAppended(target.clone()));
                            }
                        } else {
                            let summary_changed = pending != new_pending;
                            p.turn_changed(&target, summary_changed, cx);
                        }
                        false
                    })
                    .unwrap_or(true)
                {
                    return;
                }
            }
            let _ = weak.update(cx, |p, cx| {
                p.observer_disconnected(
                    &target,
                    &submission,
                    observer_generation,
                    "The agent connection closed.".into(),
                    cx,
                );
            });
        })
        .detach();
    }

    fn observer_disconnected(
        &mut self,
        target: &ThreadId,
        turn_id: &str,
        observer_generation: u64,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let Some(t) = self.live.get_mut(target).filter(|t| {
            t.id.as_deref() == Some(turn_id)
                && t.observer_generation == observer_generation
                && t.status == TurnStatus::Running
        }) else {
            return;
        };
        // Record disconnection separately from TurnStatus so an active remote turn
        // is NEVER falsely turned into Failed and Stop controls remain usable.
        t.connection_state = ConnectionState::Disconnected(reason);
        t.permissions.clear();
        self.retain_unsaved(target);
        self.reload_thread(
            target.0.clone(),
            turn_id.to_owned(),
            observer_generation,
            cx,
        );
        self.turn_changed(target, true, cx);
    }

    fn finish(
        &mut self,
        target: &ThreadId,
        observer_generation: u64,
        status: TurnStatus,
        cx: &mut Context<Self>,
    ) {
        let Some(t) = self
            .live
            .get_mut(target)
            .filter(|t| t.observer_generation == observer_generation)
        else {
            return;
        };
        t.status = status;
        t.connection_state = ConnectionState::Connected;
        t.manual_reconnect = false;
        t.handle = None;
        t.permissions.clear();
        let turn_id = t.id.clone();
        if let Some(id) = &turn_id {
            self.reconnect_attempts
                .remove(&(target.0.clone(), id.clone()));
        }
        self.retain_unsaved(target);
        if let Some(id) = turn_id {
            self.reload_thread(target.0.clone(), id, observer_generation, cx);
        }
        self.turn_changed(target, true, cx);
    }

    fn schedule_reconnect_retry(
        &self,
        target: ThreadId,
        turn_id: String,
        observer_generation: u64,
        cx: &mut Context<Self>,
    ) {
        let timer = cx.background_executor().timer(AUTO_RECONNECT_RETRY_DELAY);
        cx.spawn(async move |weak, cx| {
            timer.await;
            let _ = weak.update(cx, |p, cx| {
                if p.has_pending_read(&target.0, &turn_id, observer_generation) {
                    return;
                }
                let still_waiting = p.live.get(&target).is_some_and(|live| {
                    live.id.as_deref() == Some(turn_id.as_str())
                        && live.observer_generation == observer_generation
                        && live.status == TurnStatus::Running
                        && live.is_disconnected()
                        && !live.unsaved
                        && !live.manual_reconnect
                });
                if !still_waiting {
                    return;
                }
                if p.store.is_none() {
                    if let Some(live) = p.live.get_mut(&target) {
                        live.manual_reconnect = true;
                    }
                    p.turn_changed(&target, true, cx);
                    return;
                }
                p.reload_thread(target.0, turn_id, observer_generation, cx);
            });
        })
        .detach();
    }

    fn maybe_refresh_after_invalidated_reload(
        &mut self,
        thread_id: &str,
        observer_generation: u64,
        deleted: bool,
        result: &Result<(AgentThread, Option<Result<bool>>)>,
        cx: &mut Context<Self>,
    ) {
        if deleted {
            return;
        }
        let target = ThreadId(thread_id.to_owned());
        if self
            .live
            .get(&target)
            .is_some_and(|live| live.observer_generation != observer_generation)
        {
            return;
        }
        if let Ok((row, _)) = result
            && let Some(existing) = self.thread(thread_id)
            && has_additional_or_newer_turns(row, existing)
        {
            self.refresh_catalog_readonly(cx);
        }
    }

    fn reload_thread(
        &mut self,
        thread_id: String,
        turn_id: String,
        observer_generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let (op_id, start_generation) = self.begin_tracked_operation();
        self.clear_pending_reads_for_thread(&thread_id);
        self.pending_reads
            .insert((thread_id.clone(), turn_id.clone(), observer_generation));
        let read_id = thread_id.clone();
        let check_turn_id = turn_id.clone();
        // Reading without crash recovery keeps a failed final save from turning
        // the reply into a false interruption while its result is visible.
        // Also verify host liveness/ownership before spawning another observer.
        let job = cx.background_spawn(async move {
            let row = store.read_latest(&read_id)?;
            let still_running = row
                .turns
                .iter()
                .rev()
                .find(|t| t.id == check_turn_id)
                .is_some_and(|t| t.status == TurnStatus::Running);
            let host_live = if still_running {
                uuid::Uuid::parse_str(&check_turn_id)
                    .ok()
                    .map(|turn_uuid| store.is_turn_live(&read_id, turn_uuid))
            } else {
                None
            };
            anyhow::Ok((row, host_live))
        });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |p, cx| {
                let deleted = p.was_deleted_since(&thread_id, start_generation)
                    || result
                        .as_ref()
                        .is_ok_and(|(row, _)| p.was_deleted_since(&row.id, start_generation));
                p.finish_tracked_operation(op_id);
                let pending_key = (thread_id.clone(), turn_id.clone(), observer_generation);
                if !p.pending_reads.remove(&pending_key) {
                    p.maybe_refresh_after_invalidated_reload(
                        &thread_id,
                        observer_generation,
                        deleted,
                        &result,
                        cx,
                    );
                    return;
                }
                let target = ThreadId(thread_id.clone());
                if deleted {
                    if p.live.get(&target).is_some_and(|live| {
                        live.id.as_deref() == Some(turn_id.as_str())
                            && live.observer_generation == observer_generation
                    }) {
                        p.retain_unsaved(&target);
                        p.live.remove(&target);
                    }
                    p.reconnect_attempts
                        .remove(&(thread_id.clone(), turn_id.clone()));
                    p.clear_reload_error_if_owned(&thread_id, observer_generation);
                    p.clear_save_warning_if_saved();
                    p.turn_changed(&target, true, cx);
                    return;
                }
                // Reject stale responses if a replacement observer has already attached
                // or the live entry was already resolved/removed.
                if !p
                    .live
                    .get(&target)
                    .is_some_and(|live| live.observer_generation == observer_generation)
                {
                    p.maybe_refresh_after_invalidated_reload(
                        &thread_id,
                        observer_generation,
                        deleted,
                        &result,
                        cx,
                    );
                    return;
                }
                // Check whether an accepted list already confirmed `(thread_id, turn_id)` terminal
                // BEFORE branching on Ok vs Err so a delayed failure or stale Running snapshot
                // never leaves the thread stuck busy or retries unnecessarily.
                let accepted_terminal = p
                    .thread(&thread_id)
                    .and_then(|thread| thread.turns.iter().rev().find(|t| t.id == turn_id))
                    .filter(|saved| saved.status != TurnStatus::Running)
                    .cloned();
                let row_confirms_terminal = match &result {
                    Ok((row, _)) => row
                        .turns
                        .iter()
                        .rev()
                        .find(|t| t.id == turn_id)
                        .is_some_and(|saved| saved.status != TurnStatus::Running),
                    Err(_) => false,
                };
                if let Some(accepted) = accepted_terminal
                    && !row_confirms_terminal
                {
                    if let Some(live) = p.live.get_mut(&target).filter(|live| {
                        live.id.as_deref() == Some(turn_id.as_str())
                            && live.observer_generation == observer_generation
                    }) {
                        let needs_unsaved_preserve = (live.unsaved
                            || (!live.is_disconnected() && live.status == TurnStatus::Complete))
                            && !saved_confirms_unsaved(&accepted, &live.text, &live.status);
                        if needs_unsaved_preserve {
                            live.unsaved = true;
                            p.retain_unsaved(&target);
                        }
                        p.live.remove(&target);
                    }
                    p.reconnect_attempts
                        .remove(&(thread_id.clone(), turn_id.clone()));
                    p.clear_reload_error_if_owned(&thread_id, observer_generation);
                    p.clear_save_warning_if_saved();
                    p.rejoin_host_turns(cx);
                    p.turn_changed(&target, true, cx);
                    return;
                }
                match result {
                    Ok((row, host_live)) => {
                        p.clear_reload_error_if_owned(&thread_id, observer_generation);
                        p.unsaved_replies.retain(|(tid, uid), unsaved| {
                            if tid != &thread_id {
                                return true;
                            }
                            !row.turns
                                .iter()
                                .rev()
                                .find(|t| t.id == *uid)
                                .is_some_and(|saved| {
                                    saved_confirms_unsaved(saved, &unsaved.text, &unsaved.status)
                                })
                        });
                        let mut remove_live = false;
                        let mut mark_unsaved = false;
                        let mut clear_retries = false;
                        let mut reattach: Option<(uuid::Uuid, String, TurnContext)> = None;
                        let key = (thread_id.clone(), turn_id.clone());
                        let attempts = p.reconnect_attempts.get(&key).copied().unwrap_or(0);
                        let has_runtime = p.runtime.is_some();
                        if let Some(live) = p.live.get_mut(&target).filter(|t| {
                            t.id.as_ref() == Some(&turn_id)
                                && t.observer_generation == observer_generation
                        }) {
                            let saved = row.turns.iter().rev().find(|t| t.id == turn_id);
                            if live.unsaved {
                                if saved.is_some_and(|s| {
                                    saved_confirms_unsaved(s, &live.text, &live.status)
                                }) {
                                    remove_live = true;
                                    clear_retries = true;
                                } else {
                                    mark_unsaved = true;
                                    p.set_error(
                                        crate::agent_runtime::HistoryWarning::SaveReply
                                            .message()
                                            .into(),
                                    );
                                }
                            } else if live.is_disconnected() {
                                if let Some(saved) =
                                    saved.filter(|s| s.status == TurnStatus::Running)
                                {
                                    let confirmed_dead = matches!(host_live, Some(Ok(false)));
                                    if confirmed_dead || attempts >= MAX_AUTO_RECONNECT_ATTEMPTS {
                                        live.manual_reconnect = true;
                                        if confirmed_dead {
                                            live.connection_state = ConnectionState::Disconnected(
                                                "The host agent is no longer running. Reconnect to check its status.".into(),
                                            );
                                        } else {
                                            live.connection_state = ConnectionState::Disconnected(
                                                "Lost connection to the agent. Reconnect to check its status.".into(),
                                            );
                                        }
                                    } else if has_runtime {
                                        if let Ok(turn_uuid) = uuid::Uuid::parse_str(&turn_id) {
                                            reattach = Some((
                                                turn_uuid,
                                                saved.prompt.clone(),
                                                saved.context.clone(),
                                            ));
                                        } else {
                                            live.manual_reconnect = true;
                                            live.connection_state = ConnectionState::Disconnected(
                                                "Lost connection to the agent. Reconnect to check its status.".into(),
                                            );
                                        }
                                    }
                                } else {
                                    remove_live = true;
                                    clear_retries = true;
                                }
                            } else if let Some(saved) = saved {
                                if saved.status == live.status {
                                    remove_live = true;
                                    clear_retries = true;
                                } else {
                                    live.unsaved = true;
                                    mark_unsaved = true;
                                    p.set_error(
                                        crate::agent_runtime::HistoryWarning::SaveReply
                                            .message()
                                            .into(),
                                    );
                                }
                            }
                        }
                        if clear_retries {
                            p.reconnect_attempts.remove(&key);
                        }
                        if mark_unsaved {
                            p.retain_unsaved(&target);
                        }
                        if remove_live {
                            p.live.remove(&target);
                        }
                        p.clear_save_warning_if_saved();
                        let existing_ahead = p.thread(&thread_id).is_some_and(|existing| {
                            existing.turns.len() > row.turns.len()
                                || (existing.turns.len() == row.turns.len()
                                    && existing
                                        .turns
                                        .last()
                                        .is_some_and(|e| e.status != TurnStatus::Running)
                                    && row
                                        .turns
                                        .last()
                                        .is_some_and(|r| r.status == TurnStatus::Running))
                        });
                        if !existing_ahead {
                            p.replace_thread(row);
                            p.catalog_mutation_generation += 1;
                        }
                        if let Some((turn_uuid, prompt, context)) = reattach {
                            p.reattach_observer(&target, turn_uuid, prompt, context, true, cx);
                        } else if remove_live {
                            p.rejoin_host_turns(cx);
                        }
                    }
                    Err(e) => {
                        let mut mark_unsaved = false;
                        let mut retry_reload = false;
                        if let Some(live) = p.live.get_mut(&target).filter(|t| {
                            t.id.as_ref() == Some(&turn_id)
                                && t.observer_generation == observer_generation
                                && ((t.unsaved)
                                    || (!t.is_disconnected() && t.status == TurnStatus::Complete))
                        }) {
                            live.unsaved = true;
                            mark_unsaved = true;
                        } else if let Some(live) = p.live.get_mut(&target).filter(|t| {
                            t.id.as_ref() == Some(&turn_id)
                                && t.observer_generation == observer_generation
                                && t.status == TurnStatus::Running
                                && t.is_disconnected()
                                && !t.unsaved
                        }) {
                            let key = (thread_id.clone(), turn_id.clone());
                            let attempts = p.reconnect_attempts.get(&key).copied().unwrap_or(0);
                            if attempts < MAX_AUTO_RECONNECT_ATTEMPTS && p.store.is_some() {
                                p.reconnect_attempts.insert(key, attempts + 1);
                                retry_reload = true;
                            } else {
                                live.manual_reconnect = true;
                                live.connection_state = ConnectionState::Disconnected(
                                    "Lost connection to the agent. Reconnect to check its status."
                                        .into(),
                                );
                            }
                        }
                        if mark_unsaved {
                            p.retain_unsaved(&target);
                        }
                        let error = user_error(&e, "Could not reload thread history.");
                        p.set_reload_error(thread_id.clone(), observer_generation, error);
                        if retry_reload {
                            p.schedule_reconnect_retry(
                                target.clone(),
                                turn_id.clone(),
                                observer_generation,
                                cx,
                            );
                        }
                    }
                }
                p.turn_changed(&target, true, cx);
            });
        })
        .detach();
    }

    fn watch_cancel_outcome(
        &self,
        target: ThreadId,
        turn_id: String,
        outcome: gpui_kit::Task<Result<()>>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |weak, cx| {
            let result = outcome.await;
            if let Err(error) = result {
                let _ = weak.update(cx, |p, cx| {
                    if let Some(t) = p
                        .live
                        .get_mut(&target)
                        .filter(|t| t.id.as_deref() == Some(turn_id.as_str()))
                    {
                        t.cancel_requested = false;
                        p.set_error(user_error(
                            &error,
                            "The notebook host did not accept the stop request. Try again.",
                        ));
                        p.turn_changed(&target, false, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn cancel(&mut self, target: &ThreadId, cx: &mut Context<Self>) {
        let Some((turn_id, dispatch)) = self.live.get_mut(target).and_then(|t| {
            if t.status != TurnStatus::Running || t.cancel_requested {
                return None;
            }
            t.cancel_requested = true;
            let turn_id = t.id.clone().unwrap_or_default();
            let dispatch = t.handle.as_ref().map(|h| h.cancel_with_outcome());
            Some((turn_id, dispatch))
        }) else {
            return;
        };
        match dispatch {
            Some(Ok(rx)) => {
                let task = cx.background_spawn(async move {
                    rx.recv_blocking()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("the stop command channel closed")))
                });
                self.watch_cancel_outcome(target.clone(), turn_id, task, cx);
            }
            Some(Err(e)) => {
                if let Some(t) = self.live.get_mut(target) {
                    t.cancel_requested = false;
                }
                self.set_error(user_error(&e, "Could not cancel the request."));
            }
            None => {
                let disconnected = self.live.get(target).is_some_and(LiveTurn::is_disconnected);
                if disconnected
                    && self.is_hosted()
                    && let Some(runtime) = self.runtime.clone()
                    && let Ok(turn_uuid) = uuid::Uuid::parse_str(&turn_id)
                {
                    let task = cx.background_spawn(async move { runtime.cancel_turn(turn_uuid) });
                    self.watch_cancel_outcome(target.clone(), turn_id, task, cx);
                }
            }
        }
        self.turn_changed(target, false, cx);
    }

    pub fn answer(
        &mut self,
        target: &ThreadId,
        request: &str,
        option: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let hosted = self.is_hosted();
        if let Some(t) = self.live.get_mut(target)
            && t.permissions.iter().any(|p| p.id == request)
            && let Some(h) = &t.handle
        {
            match h.answer(request, option) {
                Ok(()) if !hosted => t.permissions.retain(|p| p.id != request),
                Ok(()) => {}
                Err(e) => {
                    self.set_error(user_error(&e, "Could not send your choice to the agent."))
                }
            }
            self.turn_changed(target, true, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use std::fs;

    #[gpui_kit::test]
    fn failed_history_save_leaves_the_completed_reply_visible(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let first = store
            .create(
                "Thread",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut record = serde_json::to_value(&first).unwrap();
        record["turns"] = serde_json::json!([{
            "id": "turn-1", "actor": "agent", "prompt": "Inspect", "response": "",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
        }]);
        fs::write(
            thread_dir.join(format!("{}.json", first.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut project = Project::with_threads(root, vec![first]);
            project.store = Some(store.clone());
            let mut reply = LiveTurn::fixture("turn-1", "Inspect");
            let observer_gen = reply.observer_generation;
            reply.text = "42".into();
            project.live.insert(target.clone(), reply);
            project.finish(&target, observer_gen, TurnStatus::Complete, cx);
            project
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let state = project.read(cx);
            assert_eq!(state.live[&target].status, TurnStatus::Complete);
            assert_eq!(state.live[&target].text, "42");
            assert_eq!(
                state.error.as_deref(),
                Some(crate::agent_runtime::HistoryWarning::SaveReply.message())
            );
        });
        assert_eq!(
            store.read_saved(&target.0).unwrap().turns[0].status,
            TurnStatus::Running
        );
    }

    #[gpui_kit::test]
    fn finishing_one_turn_refreshes_only_its_thread(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let config = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let first = store.create("First", config.clone()).unwrap();
        let other = store.create("Second", config).unwrap();
        let rows = store.list().unwrap();
        // The other thread was loaded successfully before its file became unreadable.
        // Refreshing a completed turn must still succeed.
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(thread_dir.join(format!("{}.json", other.id)), b"{").unwrap();
        let mut record = serde_json::to_value(&first).unwrap();
        record["turns"] = serde_json::json!([{
            "id": "turn-1", "actor": "agent", "prompt": "Inspect", "response": "42",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
        }]);
        fs::write(
            thread_dir.join(format!("{}.json", first.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut project = Project::with_threads(root, rows);
            project.store = Some(store);
            let live = LiveTurn::fixture("turn-1", "Inspect");
            let observer_gen = live.observer_generation;
            project.live.insert(target.clone(), live);
            project.finish(&target, observer_gen, TurnStatus::Complete, cx);
            assert!(project.busy(&target));
            project
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let project = project.read(cx);
            assert!(project.error.is_none(), "{:?}", project.error);
            assert!(!project.busy(&target));
            assert!(!project.live.contains_key(&target));
            assert_eq!(project.thread(&first.id).unwrap().turns[0].response, "42");
            assert_eq!(project.thread(&other.id).unwrap().title, "Second");
        });
    }

    #[gpui_kit::test]
    fn reconcile_saved_threads_clears_stale_ssh_failed_turn_and_preserves_unsaved_replies(
        cx: &mut TestAppContext,
    ) {
        let make_thread = |id: &str, turn_id: &str, status: &str, response: &str| -> AgentThread {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "title": id,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": turn_id,
                    "actor": "agent",
                    "prompt": "Prompt",
                    "response": response,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            }))
            .unwrap()
        };

        let stale_target = ThreadId("stale-ssh".into());
        let deleted_target = ThreadId("deleted-ssh".into());
        let unsaved_target = ThreadId("unsaved-hosted".into());

        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                "/remote".into(),
                vec![
                    make_thread("stale-ssh", "t-stale", "Running", ""),
                    make_thread("deleted-ssh", "t-del", "Running", ""),
                    make_thread("unsaved-hosted", "t-unsaved", "Running", ""),
                ],
            );
            let mut stale = LiveTurn::fixture("t-stale", "Prompt");
            stale.connection_state =
                ConnectionState::Disconnected("The agent connection closed.".into());
            p.live.insert(stale_target.clone(), stale);

            let mut deleted = LiveTurn::fixture("t-del", "Prompt");
            deleted.connection_state =
                ConnectionState::Disconnected("The agent connection closed.".into());
            p.live.insert(deleted_target.clone(), deleted);

            let mut unsaved = LiveTurn::fixture("t-unsaved", "Prompt");
            unsaved.status = TurnStatus::Complete;
            unsaved.text = "important unsaved reply".into();
            unsaved.unsaved = true;
            p.live.insert(unsaved_target.clone(), unsaved);
            p
        });

        project.update(cx, |p, cx| {
            p.reconcile_saved_threads(
                vec![
                    make_thread("stale-ssh", "t-stale", "Complete", "done on host"),
                    make_thread("unsaved-hosted", "t-unsaved", "Running", ""),
                ],
                cx,
            );
            assert!(!p.live.contains_key(&stale_target));
            assert!(!p.live.contains_key(&deleted_target));
            assert!(p.live.contains_key(&unsaved_target));
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["important unsaved reply"]);

            // Once host confirms the completed turn, unsaved entry clears cleanly.
            p.reconcile_saved_threads(
                vec![
                    make_thread("stale-ssh", "t-stale", "Complete", "done on host"),
                    make_thread(
                        "unsaved-hosted",
                        "t-unsaved",
                        "Complete",
                        "important unsaved reply",
                    ),
                ],
                cx,
            );
            assert!(!p.live.contains_key(&unsaved_target));
            assert!(!p.has_unsaved_hosted_replies());
        });
    }

    #[gpui_kit::test]
    fn ssh_observer_disconnect_never_marks_unsaved_and_allows_rejoin_and_close(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let first = store
            .create(
                "SSH Thread",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let write_turn = |status: &str, response: &str| {
            let mut record = serde_json::to_value(&first).unwrap();
            record["turns"] = serde_json::json!([{
                "id": turn_id, "actor": "agent", "prompt": "Run", "response": response,
                "activity": [], "links": [], "context": { "attachments": [] }, "status": status
            }]);
            fs::write(
                thread_dir.join(format!("{}.json", first.id)),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        };
        write_turn("Running", "");
        // Hold the thread lock while simulating a live host process so liveness
        // checks confirm the remote turn is actively owned.
        let host_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(thread_dir.join(format!("{}.lock", first.id)))
            .unwrap();
        host_lock.try_lock().unwrap();

        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.store = Some(store.clone());
            let live = LiveTurn::fixture(&turn_id, "Run");
            let observer_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(
                &target,
                &turn_id,
                observer_gen,
                "The agent event stream closed.".into(),
                cx,
            );
            p
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                !p.has_unsaved_hosted_replies(),
                "observer disconnect must never block project close"
            );
            assert!(p.unsaved_hosted_replies().is_empty());
            let live = p.live.get(&target).expect("active remote turn stays live");
            assert_eq!(
                live.status,
                TurnStatus::Running,
                "stream disconnect must NOT turn an active remote turn into Failed"
            );
            assert!(matches!(
                live.connection_state,
                ConnectionState::Disconnected(_)
            ));
            assert!(!live.unsaved);
        });

        // Reconciling while host still reports Running keeps the active remote turn Running
        // and automatically reattaches a fresh observer when runtime is configured.
        // Using a local store runtime makes `rejoin` return an error synchronously without
        // leaving any detached OS thread alive past TestAppContext teardown, AND verifies
        // that a failed reattach keeps TurnStatus::Running + ConnectionState::Disconnected
        // (never falsely turning an active remote turn into Failed!).
        let rejoin_runtime = Arc::new(AgentRuntime::new(
            store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));
        let prev_gen = project.read_with(cx, |p, _| p.live[&target].observer_generation);
        project.update(cx, |p, cx| {
            p.set_test_runtime(rejoin_runtime);
            let running_row = store.read_latest(&first.id).unwrap();
            p.reconcile_saved_threads(vec![running_row], cx);
            let live = p.live.get(&target).expect("reattached observer");
            assert_eq!(live.status, TurnStatus::Running);
            assert_eq!(live.connection_state, ConnectionState::Reconnecting);
            assert!(
                live.observer_generation > prev_gen,
                "reconcile confirming Running must automatically reattach a new observer"
            );
            assert!(!p.has_unsaved_hosted_replies());
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p.live.get(&target).expect("running turn stays live");
            assert_eq!(
                live.status,
                TurnStatus::Running,
                "failed rejoin must keep TurnStatus::Running, not turn into Failed"
            );
            assert!(matches!(
                live.connection_state,
                ConnectionState::Disconnected(_)
            ));
            assert!(!p.has_unsaved_hosted_replies());
        });

        // Also verify automatic reattach directly from reload_thread when history confirms
        // Running AND a live host still holds the thread lock: observer_disconnected kicks
        // off reload_thread, which verifies liveness and calls reattach_observer (strictly
        // advancing observer_generation while keeping TurnStatus::Running).
        let gen_before_reload = project.update(cx, |p, cx| {
            let live = LiveTurn::fixture(&turn_id, "Run");
            let observer_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, observer_gen, "SSH dropped".into(), cx);
            observer_gen
        });
        cx.run_until_parked();
        drop(host_lock);
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p
                .live
                .get(&target)
                .expect("reload confirming Running must keep turn live and reattach");
            assert!(
                live.observer_generation > gen_before_reload,
                "reload confirming Running must automatically reattach a newer observer"
            );
            assert_eq!(live.status, TurnStatus::Running);
            assert!(!p.has_unsaved_hosted_replies());
        });

        // Disconnecting when host history already shows Complete clears cleanly too.
        write_turn("Complete", "finished on host");
        project.update(cx, |p, cx| {
            p.runtime = None;
            let live = LiveTurn::fixture(&turn_id, "Run");
            let observer_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(
                &target,
                &turn_id,
                observer_gen,
                "The agent event stream closed.".into(),
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.live.contains_key(&target));
            assert!(!p.has_unsaved_hosted_replies());
            assert_eq!(
                p.thread(&first.id).unwrap().turns[0].response,
                "finished on host"
            );
        });
    }

    #[gpui_kit::test]
    fn delayed_history_response_from_earlier_observer_never_removes_replacement_observer(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let first = store
            .create(
                "Race Thread",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let mut record = serde_json::to_value(&first).unwrap();
        record["turns"] = serde_json::json!([{
            "id": turn_id, "actor": "agent", "prompt": "Run", "response": "done",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
        }]);
        fs::write(
            thread_dir.join(format!("{}.json", first.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();

        let target = ThreadId(first.id.clone());
        let mut replacement_gen = 0;
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.store = Some(store.clone());

            // Observer 1 disconnects and kicks off async reload_thread(observer_gen_1).
            let obs1 = LiveTurn::fixture(&turn_id, "Run");
            let gen1 = obs1.observer_generation;
            p.live.insert(target.clone(), obs1);
            p.observer_disconnected(&target, &turn_id, gen1, "SSH dropped".into(), cx);
            assert!(p.has_pending_read(&first.id, &turn_id, gen1));

            // Before obs1's async history check completes, a replacement observer (obs2)
            // attaches for the SAME turn_id with a strictly newer observer_generation!
            let obs2 = LiveTurn::fixture(&turn_id, "Run");
            replacement_gen = obs2.observer_generation;
            assert!(replacement_gen > gen1);
            p.live.insert(target.clone(), obs2);
            p
        });

        // Let obs1's delayed history response complete (even though disk says Complete!).
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p
                .live
                .get(&target)
                .expect("delayed response from obs1 must NOT remove replacement observer obs2");
            assert_eq!(live.observer_generation, replacement_gen);
            assert_eq!(live.status, TurnStatus::Running);
            assert_eq!(live.connection_state, ConnectionState::Connected);
        });
    }

    #[gpui_kit::test]
    fn followup_send_preserves_unsaved_hosted_replies_for_copy_and_retry(cx: &mut TestAppContext) {
        let make_thread = |turn_id: &str, status: &str, response: &str| -> AgentThread {
            serde_json::from_value(serde_json::json!({
                "id": "t-followup",
                "title": "Followup",
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": turn_id,
                    "actor": "agent",
                    "prompt": "First",
                    "response": response,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            }))
            .unwrap()
        };

        let target = ThreadId("t-followup".into());
        let project = cx.new(|_| {
            let mut p =
                Project::with_threads("/proj".into(), vec![make_thread("turn-1", "Running", "")]);
            let mut unsaved = LiveTurn::fixture("turn-1", "First");
            unsaved.status = TurnStatus::Complete;
            unsaved.text = "critical unsaved reply".into();
            unsaved.unsaved = true;
            p.live.insert(target.clone(), unsaved);
            p
        });

        // Simulate sending a follow-up turn (which overwrites live[target] and even fails to start).
        project.update(cx, |p, _| {
            p.retain_unsaved(&target);
            p.live
                .insert(target.clone(), LiveTurn::fixture("turn-2", "Second"));
            // Follow-up fails to start and removes live[target].
            p.live.remove(&target);
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["critical unsaved reply"]);
        });

        // Reconciling once turn-1 is durably saved clears the retained entry.
        project.update(cx, |p, cx| {
            p.reconcile_saved_threads(
                vec![make_thread("turn-1", "Complete", "critical unsaved reply")],
                cx,
            );
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.unsaved_hosted_replies().is_empty());
        });
    }

    #[gpui_kit::test]
    fn disconnect_between_save_reply_warning_and_finished_preserves_reply_across_reload(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let first = store
            .create(
                "SaveReply Disconnect",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let write_turn = |status: serde_json::Value, response: &str| {
            let mut record = serde_json::to_value(&first).unwrap();
            record["turns"] = serde_json::json!([{
                "id": turn_id, "actor": "agent", "prompt": "Summarize", "response": response,
                "activity": [], "links": [], "context": { "attachments": [] }, "status": status
            }]);
            fs::write(
                thread_dir.join(format!("{}.json", first.id)),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        };
        write_turn(serde_json::json!("Running"), "");

        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.store = Some(store.clone());

            // Simulate receiving Text + HistoryWarning::SaveReply while status is STILL Running,
            // immediately retaining in unsaved_replies, followed by disconnect BEFORE Finished.
            let mut live = LiveTurn::fixture(&turn_id, "Summarize");
            let obs_gen = live.observer_generation;
            live.text = "unsaved reply before disconnect".into();
            live.unsaved = true;
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.live.insert(target.clone(), live);
            p.retain_unsaved(&target);
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["unsaved reply before disconnect"]
            );

            p.observer_disconnected(&target, &turn_id, obs_gen, "SSH dropped".into(), cx);
            p
        });

        // Reload sees Running on disk: MUST preserve live AND unsaved_replies!
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.live.contains_key(&target));
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["unsaved reply before disconnect"]
            );
        });

        // Crash recovery writing a terminal Failed status with different/empty text MUST NOT
        // clear the retained reply!
        write_turn(
            serde_json::json!({"Failed": "The app closed before the agent finished."}),
            "",
        );
        project.update(cx, |p, cx| {
            let row = store.read_latest(&first.id).unwrap();
            p.reconcile_saved_threads(vec![row], cx);
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["unsaved reply before disconnect"]
            );
        });

        // Only once persisted history contains the EXACT same reply text AND a terminal status
        // does the unsaved entry and SaveReply warning clear.
        write_turn(
            serde_json::json!("Complete"),
            "unsaved reply before disconnect",
        );
        project.update(cx, |p, cx| {
            let row = store.read_latest(&first.id).unwrap();
            p.reconcile_saved_threads(vec![row], cx);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.unsaved_hosted_replies().is_empty());
            assert!(p.error.is_none());
        });
    }

    #[gpui_kit::test]
    fn stop_recovers_from_failed_command_after_observer_disconnect(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let cancel_count_file = root.join("cancel_count.txt");
        let helper = root.join("fake-stop-helper");
        let turn_uuid = uuid::Uuid::new_v4();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let thread_json = serde_json::json!({
            "id": thread_id,
            "title": "Stop test",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": turn_uuid.to_string(),
                "actor": "agent",
                "prompt": "Run",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Running"
            }]
        });
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
if "Observe" in agent_req:
    sys.stdout.write(json.dumps({{"error": {{"message": "observer stream gone"}}}}) + "\n")
elif "Read" in agent_req:
    sys.stdout.write(json.dumps({{"ok": {{"value": {thread_json}}}}}) + "\n")
elif "TurnLive" in agent_req:
    sys.stdout.write(json.dumps({{"ok": {{"value": False}}}}) + "\n")
elif "Control" in agent_req:
    counter = Path({counter:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    if n == 0:
        sys.stdout.write(json.dumps({{"error": {{"message": "temporary cancel failure"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                thread_json = thread_json,
                counter = cancel_count_file.display().to_string()
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let thread: AgentThread = serde_json::from_value(thread_json).unwrap();
        let target = ThreadId(thread.id.clone());

        // Attach a real hosted RunningTurn and wait for its observer stream to emit
        // Disconnected and exit (so watch_turn is no longer reading events).
        let running = runtime.rejoin(turn_uuid).unwrap();
        let ev = running.events.recv_blocking().unwrap();
        assert!(matches!(ev, TurnEvent::Disconnected(_)));
        running.events.close();

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![thread]);
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            let mut live = LiveTurn::fixture(&turn_uuid.to_string(), "Run");
            let obs_gen = live.observer_generation;
            live.handle = Some(running);
            p.live.insert(target.clone(), live);
            p.observer_disconnected(
                &target,
                &turn_uuid.to_string(),
                obs_gen,
                "observer stream gone".into(),
                cx,
            );
            p
        });
        cx.run_until_parked();

        // Case 1 (disconnected with handle): first Stop fails on host -> cancel_requested resets!
        project.update(cx, |p, cx| {
            assert!(matches!(
                p.live[&target].connection_state,
                ConnectionState::Disconnected(_)
            ));
            p.cancel(&target, cx);
            assert!(p.live[&target].cancel_requested);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                !p.live[&target].cancel_requested,
                "failed Stop after observer disconnect must reset cancel_requested"
            );
            assert!(p.error.is_some());
        });
        assert_eq!(fs::read_to_string(&cancel_count_file).unwrap().trim(), "1");

        // Retry Stop now succeeds via the command's own outcome channel!
        project.update(cx, |p, cx| {
            p.cancel(&target, cx);
            assert!(p.live[&target].cancel_requested);
        });
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&cancel_count_file).unwrap().trim(), "2");
        assert!(project.read_with(cx, |p, _| p.live[&target].cancel_requested));

        // Case 2 (disconnected with handle == None, e.g. after failed rejoin): Stop uses
        // direct hosted runtime.cancel_turn, resets cancel_requested on failure, and retries!
        fs::write(&cancel_count_file, "0").unwrap();
        project.update(cx, |p, cx| {
            let live = p.live.get_mut(&target).unwrap();
            live.handle = None;
            live.cancel_requested = false;
            p.error = None;
            p.cancel(&target, cx);
            assert!(p.live[&target].cancel_requested);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                !p.live[&target].cancel_requested,
                "failed direct hosted Stop must reset cancel_requested"
            );
            assert!(p.error.is_some());
        });
        assert_eq!(fs::read_to_string(&cancel_count_file).unwrap().trim(), "1");

        project.update(cx, |p, cx| {
            p.cancel(&target, cx);
            assert!(p.live[&target].cancel_requested);
        });
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&cancel_count_file).unwrap().trim(), "2");
        assert!(project.read_with(cx, |p, _| p.live[&target].cancel_requested));
    }

    #[gpui_kit::test]
    fn dead_host_and_exhausted_retries_switch_to_manual_reconnect_without_looping(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let first = store
            .create(
                "Dead Host",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let mut record = serde_json::to_value(&first).unwrap();
        record["turns"] = serde_json::json!([{
            "id": turn_id, "actor": "agent", "prompt": "Run", "response": "",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
        }]);
        fs::write(
            thread_dir.join(format!("{}.json", first.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();

        let target = ThreadId(first.id.clone());
        let runtime = Arc::new(AgentRuntime::new(
            store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));

        // Part A: Dead host (no socket, no thread lock held). Reload verifies host liveness
        // -> switches directly to manual Reconnect WITHOUT spawning another observer!
        let initial_gen = std::cell::Cell::new(0u64);
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.set_test_store(store.clone());
            p.set_test_runtime(runtime.clone());
            let live = LiveTurn::fixture(&turn_id, "Run");
            let obs_gen = live.observer_generation;
            initial_gen.set(obs_gen);
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, obs_gen, "host died".into(), cx);
            p
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p.live.get(&target).expect("dead host turn remains visible");
            assert_eq!(
                live.observer_generation,
                initial_gen.get(),
                "dead host must NOT spawn a replacement observer"
            );
            assert!(
                live.manual_reconnect,
                "dead host must switch directly to manual Reconnect"
            );
        });

        // Part B: Live host (lock held) whose observers keep disconnecting repeatedly.
        // Cumulative counter per (thread_id, turn_id) MUST NOT reset across reloads and MUST
        // stop auto-reattaching after MAX_AUTO_RECONNECT_ATTEMPTS, switching to manual Reconnect.
        let host_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(thread_dir.join(format!("{}.lock", first.id)))
            .unwrap();
        host_lock.try_lock().unwrap();

        let key = (first.id.clone(), turn_id.clone());
        let mut last_gen = 0u64;
        for attempt in 1..=MAX_AUTO_RECONNECT_ATTEMPTS {
            let before_gen = project.update(cx, |p, cx| {
                let live = LiveTurn::fixture(&turn_id, "Run");
                let obs_gen = live.observer_generation;
                p.live.insert(target.clone(), live);
                p.observer_disconnected(&target, &turn_id, obs_gen, "flaky SSH".into(), cx);
                obs_gen
            });
            cx.run_until_parked();
            cx.update(|cx| {
                let p = project.read(cx);
                let live = p.live.get(&target).unwrap();
                assert!(
                    live.observer_generation > before_gen,
                    "attempt {attempt} within budget should auto-reattach"
                );
                assert_eq!(p.reconnect_attempts.get(&key).copied(), Some(attempt));
                last_gen = live.observer_generation;
            });
        }

        // Next disconnect after budget exhausted MUST NOT spawn another observer and MUST switch to manual Reconnect.
        let exhausted_gen = project.update(cx, |p, cx| {
            let live = LiveTurn::fixture(&turn_id, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, obs_gen, "flaky SSH again".into(), cx);
            obs_gen
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p.live.get(&target).unwrap();
            assert_eq!(
                live.observer_generation, exhausted_gen,
                "exhausted retry budget must NOT spawn another automatic observer"
            );
            assert!(live.manual_reconnect);
        });

        // Full reconcile while budget is exhausted MUST ALSO NOT restart automatic reconnection.
        project.update(cx, |p, cx| {
            let row = store.read_latest(&first.id).unwrap();
            p.reconcile_saved_threads(vec![row], cx);
            assert_eq!(p.live[&target].observer_generation, exhausted_gen);
            assert!(p.live[&target].manual_reconnect);

            // Explicit manual Reconnect spawns a fresh observer once.
            p.reconnect(&target, cx);
            assert!(p.live[&target].observer_generation > exhausted_gen);
            assert_eq!(
                p.live[&target].connection_state,
                ConnectionState::Reconnecting
            );
        });
        cx.run_until_parked();
        drop(host_lock);
    }

    #[gpui_kit::test]
    fn stale_full_thread_list_response_preserves_replacement_observer(cx: &mut TestAppContext) {
        let make_thread = |id: &str, turn_id: &str, status: &str, response: &str| -> AgentThread {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "title": id,
                "agent": { "executable": "codex", "arguments": [] },
                "updated": 1,
                "turns": [{
                    "id": turn_id,
                    "actor": "agent",
                    "prompt": "Prompt",
                    "response": response,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            }))
            .unwrap()
        };

        let target = ThreadId("t-race".into());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                "/remote".into(),
                vec![make_thread("t-race", "turn-1", "Running", "")],
            );
            let mut obs1 = LiveTurn::fixture("turn-1", "Prompt");
            obs1.connection_state = ConnectionState::Disconnected("SSH dropped".into());
            p.live.insert(target.clone(), obs1);
            p
        });

        project.update(cx, |p, cx| {
            // 1. Full remote thread-list starts -> captures observer_generations (obs1) and refresh_gen 1.
            let stale_token = p.begin_list_refresh();

            // 2. While the full list is in flight, obs1 is replaced by obs2 (in Reconnecting state,
            // where `is_disconnected()` is true!) AND a brand-new thread/observer starts.
            let mut obs2 = LiveTurn::fixture("turn-1", "Prompt");
            obs2.connection_state = ConnectionState::Reconnecting;
            let obs2_gen = obs2.observer_generation;
            p.live.insert(target.clone(), obs2);

            let new_target = ThreadId("t-new".into());
            p.threads
                .push(make_thread("t-new", "turn-new", "Running", ""));
            p.index_threads();
            let mut new_obs = LiveTurn::fixture("turn-new", "Prompt");
            new_obs.connection_state = ConnectionState::Reconnecting;
            let new_obs_gen = new_obs.observer_generation;
            p.live.insert(new_target.clone(), new_obs);

            // 3. Stale full-list response arrives (showing old Complete for t-race and missing t-new):
            // MUST preserve BOTH replacement obs2 AND new_obs!
            p.reconcile_saved_threads_with_token(
                vec![make_thread("t-race", "turn-1", "Complete", "old")],
                &stale_token,
                cx,
            );
            assert_eq!(
                p.live.get(&target).map(|l| l.observer_generation),
                Some(obs2_gen),
                "stale full list must NOT remove replacement observer obs2"
            );
            assert_eq!(
                p.live.get(&new_target).map(|l| l.observer_generation),
                Some(new_obs_gen),
                "stale full list must NOT remove observer created after list started"
            );
            assert!(p.thread("t-new").is_some());

            // 4. Out-of-order refresh generations: an older refresh token arriving after a newer
            // refresh was applied is ignored completely.
            let older_token = p.begin_list_refresh();
            let newer_token = p.begin_list_refresh();
            p.reconcile_saved_threads_with_token(
                vec![make_thread("t-race", "turn-1", "Complete", "fresh")],
                &newer_token,
                cx,
            );
            assert_eq!(p.thread("t-race").unwrap().turns[0].response, "fresh");
            p.reconcile_saved_threads_with_token(
                vec![make_thread("t-race", "turn-1", "Running", "")],
                &older_token,
                cx,
            );
            assert_eq!(
                p.thread("t-race").unwrap().turns[0].response,
                "fresh",
                "older full-list response must not overwrite newer applied refresh"
            );
        });
    }

    #[gpui_kit::test]
    fn ssh_refresh_before_retry_save_persists_unsaved_reply_and_never_calls_cancelling_list(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log_file = root.join("calls.jsonl");
        let mode_file = root.join("mode.txt");
        fs::write(&mode_file, "readonly").unwrap();

        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let running_json = serde_json::json!({
            "id": thread_id,
            "title": "Explore SSH",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Explore",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Running"
            }]
        });
        let saved_json = serde_json::json!({
            "id": thread_id,
            "title": "Explore SSH",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 2,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Explore",
                "response": "Explore proposal ready.",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Complete"
            }]
        });

        let helper = root.join("fake-ssh-refresh-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
with Path({log:?}).open("a") as f:
    f.write(op + "\n")

mode = Path({mode:?}).read_text().strip()
if op == "RecoverReply":
    if mode == "readonly":
        sys.stdout.write(json.dumps({{"error": {{"message": "storage still read-only"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": {saved}}}}}) + "\n")
elif op == "ListReadOnly":
    row = {running} if mode == "readonly" else {saved}
    sys.stdout.write(json.dumps({{"ok": {{"value": [row]}}}}) + "\n")
elif op == "List":
    sys.stdout.write(json.dumps({{"error": {{"message": "cancelling List must NEVER be called during SSH refresh"}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                log = log_file.display().to_string(),
                mode = mode_file.display().to_string(),
                running = running_json,
                saved = saved_json,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target = ThreadId(thread_id.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![serde_json::from_value(running_json.clone()).unwrap()],
            );
            p.set_test_store(store);
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: helper.clone(),
            });
            let mut live = LiveTurn::fixture(&turn_id, "Explore");
            live.status = TurnStatus::Complete;
            live.text = "Explore proposal ready.".into();
            live.unsaved = true;
            p.error = Some(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.live.insert(target.clone(), live);
            p.retain_unsaved(&target);
            p
        });

        // 1. SSH reconnects while storage is STILL read-only: RecoverReply fails, ListReadOnly
        // runs (NEVER cancelling List!), and unsaved reply stays protected.
        project.update(cx, |p, cx| p.refresh_remote(cx));
        cx.run_until_parked();
        let calls_readonly: Vec<String> = fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(calls_readonly, vec!["RecoverReply", "ListReadOnly"]);
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["Explore proposal ready."]);
        });

        // 2. Storage restored and SSH reconnects BEFORE user clicks Retry Save:
        // refresh_remote persists the Explore reply via RecoverReply and uses ListReadOnly
        // (NEVER List), clearing the unsaved state & SaveReply warning cleanly!
        fs::write(&mode_file, "writable").unwrap();
        fs::write(&log_file, "").unwrap();
        project.update(cx, |p, cx| p.refresh_remote(cx));
        cx.run_until_parked();
        let calls_writable: Vec<String> = fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(calls_writable, vec!["RecoverReply", "ListReadOnly"]);
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[0].status,
                TurnStatus::Complete
            );
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[0].response,
                "Explore proposal ready."
            );
        });
    }

    #[gpui_kit::test]
    fn atomic_finished_unsaved_records_terminal_status_on_immediate_disconnect_for_retry_save(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_uuid = uuid::Uuid::new_v4();
        let turn_id = turn_uuid.to_string();
        let running_json = serde_json::json!({
            "id": thread_id,
            "title": "Atomic Unsaved",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Analyze",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Running"
            }]
        });

        let helper = root.join("fake-atomic-unsaved-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 0, "data": {{"Text": "atomic unsaved reply"}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 1, "data": {{"FinishedUnsaved": {{"status": "Complete", "warning": "SaveReply"}}}}}}) + "\n")
    sys.stdout.flush()
    # Immediately close the stream right after the single atomic frame.
    sys.exit(0)
elif op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": {running}}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                running = running_json,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let running_thread: AgentThread = serde_json::from_value(running_json).unwrap();
        let target = ThreadId(thread_id.clone());

        // Let the real hosted observer subprocess deliver [Text, FinishedUnsaved] and exit
        // before handing the RunningTurn to GPUI's deterministic single-thread test scheduler.
        let running = runtime.rejoin(turn_uuid).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while running.events.len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for hosted observer to deliver atomic FinishedUnsaved"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![running_thread]);
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            p.watch_rejoined_test_turn(
                &target,
                turn_uuid,
                "Analyze".into(),
                TurnContext::default(),
                running,
                cx,
            );
            p
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.has_unsaved_hosted_replies());
            assert!(
                !p.has_non_terminal_unsaved_replies(),
                "atomic FinishedUnsaved must record authoritative terminal status, not Running"
            );
            let records = p.unsaved_hosted_reply_records();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].thread_id, thread_id);
            assert_eq!(records[0].turn_id, turn_id);
            assert_eq!(records[0].response, "atomic unsaved reply");
            assert_eq!(records[0].status, TurnStatus::Complete);
            assert_eq!(
                p.error.as_deref(),
                Some(crate::agent_runtime::HistoryWarning::SaveReply.message())
            );
        });
    }

    #[gpui_kit::test]
    fn failed_history_read_and_observer_startup_retry_then_enable_manual_reconnect(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        // Part A: Single transient history-read failure retries automatically and recovers
        // cleanly when the next history read succeeds; persistent failures exhaust
        // MAX_AUTO_RECONNECT_ATTEMPTS and switch to manual_reconnect = true.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let read_count_file = root.join("read_count.txt");
        let mode_file = root.join("read_mode.txt");
        fs::write(&mode_file, "fail_once").unwrap();

        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let completed_json = serde_json::json!({
            "id": thread_id,
            "title": "Flaky Read",
            "agent": { "executable": "codex", "arguments": [] },
            "updated": 2,
            "turns": [{
                "id": turn_id,
                "actor": "agent",
                "prompt": "Run",
                "response": "finished while disconnected",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Complete"
            }]
        });

        let helper = root.join("fake-flaky-read-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "Read":
    counter = Path({counter:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    mode = Path({mode:?}).read_text().strip()
    if mode == "always_fail" or (mode == "fail_once" and n == 0):
        sys.stdout.write(json.dumps({{"error": {{"message": "temporary SSH read failure"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": {completed}}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                counter = read_count_file.display().to_string(),
                mode = mode_file.display().to_string(),
                completed = completed_json,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let target = ThreadId(thread_id.clone());

        // Sub-case A1: First history read fails once -> schedules retry -> advancing clock retries
        // and recovers the completed reply cleanly instead of stalling!
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            p.set_test_store(store.clone());
            p.set_test_runtime(runtime.clone());
            let live = LiveTurn::fixture(&turn_id, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, obs_gen, "SSH dropped".into(), cx);
            p
        });
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&read_count_file).unwrap().trim(), "1");
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p.live.get(&target).expect("waiting for scheduled retry");
            assert!(!live.manual_reconnect, "attempt 1 should auto-retry");
        });
        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&read_count_file).unwrap().trim(), "2");
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                !p.live.contains_key(&target),
                "retried history read seeing Complete must clear live turn"
            );
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[0].response,
                "finished while disconnected"
            );
        });

        // Sub-case A2: Persistent history read failures exhaust MAX_AUTO_RECONNECT_ATTEMPTS
        // and enable manual_reconnect = true!
        let turn_id_a2 = uuid::Uuid::new_v4().to_string();
        fs::write(&mode_file, "always_fail").unwrap();
        fs::write(&read_count_file, "0").unwrap();
        project.update(cx, |p, cx| {
            let live = LiveTurn::fixture(&turn_id_a2, "Run 2");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id_a2, obs_gen, "SSH dropped".into(), cx);
        });
        cx.run_until_parked();
        for expected_attempt in 1..=MAX_AUTO_RECONNECT_ATTEMPTS {
            cx.update(|cx| {
                let p = project.read(cx);
                assert!(!p.live[&target].manual_reconnect);
                assert_eq!(
                    p.reconnect_attempts
                        .get(&(thread_id.clone(), turn_id_a2.clone()))
                        .copied(),
                    Some(expected_attempt)
                );
            });
            cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
            cx.run_until_parked();
        }
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p
                .live
                .get(&target)
                .expect("disconnected turn stays controllable");
            assert!(
                live.manual_reconnect,
                "exhausted history-read retries must enable manual Reconnect"
            );
        });

        // Part B: Replacement observer startup failure (`runtime.rejoin` failing before attempt 3)
        // retries up to MAX_AUTO_RECONNECT_ATTEMPTS and enables manual_reconnect = true once exhausted!
        let local_dir = tempfile::tempdir().unwrap();
        let local_root = local_dir.path().canonicalize().unwrap();
        let local_store = ThreadStore::at(&local_root, &local_root.join("state")).unwrap();
        let created = local_store
            .create(
                "Rejoin Startup Failure",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir = fs::read_dir(local_root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let rejoin_turn_id = uuid::Uuid::new_v4().to_string();
        let mut record = serde_json::to_value(&created).unwrap();
        record["turns"] = serde_json::json!([{
            "id": rejoin_turn_id, "actor": "agent", "prompt": "Run", "response": "",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
        }]);
        fs::write(
            thread_dir.join(format!("{}.json", created.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        // Hold thread lock so is_turn_live returns Ok(true) and triggers reattach_observer,
        // while local_store has transport == None so runtime.rejoin() fails on startup!
        let host_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(thread_dir.join(format!("{}.lock", created.id)))
            .unwrap();
        host_lock.try_lock().unwrap();

        let local_runtime = Arc::new(AgentRuntime::new(
            local_store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));
        let rejoin_target = ThreadId(created.id.clone());
        let rejoin_project = cx.new(|cx| {
            let mut p = Project::with_threads(local_root.clone(), vec![created.clone()]);
            p.set_test_store(local_store);
            p.set_test_runtime(local_runtime);
            let live = LiveTurn::fixture(&rejoin_turn_id, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(rejoin_target.clone(), live);
            p.observer_disconnected(
                &rejoin_target,
                &rejoin_turn_id,
                obs_gen,
                "SSH dropped".into(),
                cx,
            );
            p
        });

        // Attempt 1 starts and fails on observer startup -> schedules retry (manual_reconnect false).
        cx.run_until_parked();
        let key = (created.id.clone(), rejoin_turn_id.clone());
        cx.update(|cx| {
            let p = rejoin_project.read(cx);
            assert_eq!(p.reconnect_attempts.get(&key).copied(), Some(1));
            assert!(!p.live[&rejoin_target].manual_reconnect);
        });

        // Advancing clock drives attempt 2 and attempt 3 automatically; when attempt 3 fails
        // on observer startup, manual_reconnect becomes true immediately!
        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        cx.update(|cx| {
            let p = rejoin_project.read(cx);
            assert_eq!(p.reconnect_attempts.get(&key).copied(), Some(2));
            assert!(!p.live[&rejoin_target].manual_reconnect);
        });

        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        cx.update(|cx| {
            let p = rejoin_project.read(cx);
            assert_eq!(p.reconnect_attempts.get(&key).copied(), Some(3));
            assert!(
                p.live[&rejoin_target].manual_reconnect,
                "observer startup failure exhausting budget must enable manual Reconnect"
            );
        });
        drop(host_lock);
    }

    #[gpui_kit::test]
    fn older_ssh_refresh_preserves_newly_created_and_forked_threads_and_triggers_fresh_refresh(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let original = store.create("Original", adapter.clone()).unwrap();
        // Give Original a completed turn so we can fork it via Project::fork.
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut orig_val = serde_json::to_value(&original).unwrap();
        orig_val["turns"] = serde_json::json!([{
            "id": "turn-done", "actor": "agent", "prompt": "Hi", "response": "Hello",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
        }]);
        fs::write(
            thread_dir.join(format!("{}.json", original.id)),
            serde_json::to_vec(&orig_val).unwrap(),
        )
        .unwrap();
        let original = store.read_latest(&original.id).unwrap();

        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(300.)),
            |_, _| gpui_kit::Empty,
        );
        let window_id = window.window_id();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![original.clone()]);
            p.set_test_store(store.clone());
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: PathBuf::from("/usr/bin/false"),
            });
            p
        });

        // 1. Capture an SSH list-refresh token BEFORE creating and forking new threads.
        let stale_token = project.update(cx, |p, _| p.begin_list_refresh());

        // 2. Create a new thread AND fork the original thread (neither has an active observer!).
        project.update(cx, |p, cx| {
            p.create(adapter.clone(), window_id, cx);
        });
        cx.run_until_parked();
        let created_id = project.read_with(cx, |p, _| {
            p.threads
                .iter()
                .find(|t| t.id != original.id)
                .expect("created thread present")
                .id
                .clone()
        });

        project.update(cx, |p, cx| {
            p.fork(
                ConversationFork {
                    thread: original.id.clone(),
                    through_turn: "turn-done".into(),
                    branch: "trial-branch".into(),
                    agent: adapter.clone(),
                    confirm_provider_change: true,
                },
                window_id,
                cx,
            );
        });
        cx.run_until_parked();
        let forked_id = project.read_with(cx, |p, _| {
            p.threads
                .iter()
                .find(|t| t.id != original.id && t.id != created_id)
                .expect("forked thread present")
                .id
                .clone()
        });
        assert!(project.read_with(cx, |p, _| p.live.is_empty()));

        // 3. Stale SSH list (missing both newly created & forked threads) arrives:
        // MUST reject the stale list, preserve BOTH threads, AND trigger a fresh refresh_remote!
        project.update(cx, |p, cx| {
            let applied =
                p.reconcile_saved_threads_with_token(vec![original.clone()], &stale_token, cx);
            assert!(!applied, "stale refresh after create/fork must be rejected");
            assert!(
                p.thread(&created_id).is_some(),
                "created thread must be preserved"
            );
            assert!(
                p.thread(&forked_id).is_some(),
                "forked thread must be preserved"
            );
            assert!(
                p.refreshing_remote,
                "rejecting a stale remote refresh must automatically trigger a fresh refresh"
            );
        });

        // 4. Fresh refresh completes from store and keeps all 3 threads cleanly!
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.refreshing_remote);
            assert!(p.thread(&original.id).is_some());
            assert!(p.thread(&created_id).is_some());
            assert!(p.thread(&forked_id).is_some());
        });

        // 5. Rename and delete also advance catalog_mutation_generation so a stale list
        // cannot revert a rename or resurrect a deleted thread.
        let before_rename = project.update(cx, |p, _| p.begin_list_refresh());
        project.update(cx, |p, cx| {
            p.change_thread(
                ThreadId(created_id.clone()),
                ThreadChange::Rename("Renamed Thread".into()),
                cx,
            );
        });
        cx.run_until_parked();
        project.update(cx, |p, cx| {
            let applied =
                p.reconcile_saved_threads_with_token(vec![original.clone()], &before_rename, cx);
            assert!(!applied, "stale refresh after rename must be rejected");
            assert_eq!(p.thread(&created_id).unwrap().title, "Renamed Thread");
        });
        cx.run_until_parked();

        let before_delete = project.update(cx, |p, _| p.begin_list_refresh());
        project.update(cx, |p, cx| {
            p.change_thread(ThreadId(forked_id.clone()), ThreadChange::Delete, cx);
        });
        cx.run_until_parked();
        project.update(cx, |p, cx| {
            let stale_with_deleted = vec![
                original.clone(),
                serde_json::from_value(serde_json::json!({
                    "id": forked_id,
                    "title": "Branch conversation",
                    "agent": { "executable": "/usr/bin/false", "arguments": [] },
                    "updated": 1,
                    "turns": []
                }))
                .unwrap(),
            ];
            let applied =
                p.reconcile_saved_threads_with_token(stale_with_deleted, &before_delete, cx);
            assert!(!applied, "stale refresh after delete must be rejected");
            assert!(
                p.thread(&forked_id).is_none(),
                "stale refresh must not resurrect deleted thread"
            );
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn followup_send_persists_unsaved_reply_before_starting_next_turn_and_blocks_on_failure(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        // Real AgentRuntime::start_local runs the ACP adapter on a real OS worker thread.
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();

        // Real ACP fixture adapter so AgentRuntime::start executes start_local -> read_locked!
        let adapter_script = root.join("acp-echo-fixture");
        fs::write(
            &adapter_script,
            r#"#!/usr/bin/env python3
import json, sys, uuid

session = ""
for line in sys.stdin:
    packet = json.loads(line)
    method = packet.get("method")
    params = packet.get("params", {})
    seq = packet.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": seq,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False},
                "authMethods": [],
                "agentInfo": {"name": "echo", "version": "1.0.0"},
            },
        }) + "\n")
        sys.stdout.flush()
    elif method in ("session/new", "session/load", "session/resume"):
        session = params.get("sessionId", str(uuid.uuid4()))
        res = {"sessionId": session} if method == "session/new" else {}
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": seq, "result": res}) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        text = params["prompt"][-1]["text"]
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"reply:{text}"},
                },
            },
        }) + "\n")
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": seq,
            "result": {"stopReason": "end_turn"},
        }) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter_script, fs::Permissions::from_mode(0o700)).unwrap();

        let adapter = AdapterConfig {
            cli: None,
            executable: adapter_script.clone(),
            arguments: vec![],
        };
        let created = store.create("Ask Followup", adapter.clone()).unwrap();
        let thread_dir = fs::read_dir(state.join("threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn1_id = uuid::Uuid::new_v4().to_string();
        let mut record = serde_json::to_value(&created).unwrap();
        record["turns"] = serde_json::json!([{
            "id": turn1_id,
            "actor": "agent",
            "prompt": "First question",
            "response": "",
            "activity": [],
            "links": [],
            "context": { "attachments": [] },
            "status": "Running"
        }]);
        let thread_file = thread_dir.join(format!("{}.json", created.id));
        fs::write(&thread_file, serde_json::to_vec(&record).unwrap()).unwrap();
        let running_thread = store.read_latest(&created.id).unwrap();

        let runtime = Arc::new(AgentRuntime::new(store.clone(), adapter_script));
        let target = ThreadId(created.id.clone());

        type SubmissionLog = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;
        let submissions: SubmissionLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let submissions_log = submissions.clone();

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![running_thread]);
            p.set_test_store(store.clone());
            p.set_test_runtime(runtime);
            let mut unsaved = LiveTurn::fixture(&turn1_id, "First question");
            unsaved.status = TurnStatus::Complete;
            unsaved.text = "Turn 1 unsaved answer".into();
            unsaved.unsaved = true;
            p.set_error(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p.live.insert(target.clone(), unsaved);
            p.retain_unsaved(&target);
            cx.subscribe(&cx.entity(), move |_, _, event: &ProjectEvent, _| {
                if let ProjectEvent::ReplySubmitted { prompt, error, .. } = event {
                    submissions_log
                        .lock()
                        .unwrap()
                        .push((prompt.clone(), error.clone()));
                }
            })
            .detach();
            p
        });

        // 1. While storage (primary + recovery) is still unwritable, sending a follow-up MUST
        // fail cleanly without starting a new turn, preserving draft, Turn 1's unsaved reply,
        // and the Running record on disk (never running crash recovery!).
        let recovery_dir = state.join("reply-recovery");
        fs::create_dir_all(&recovery_dir).unwrap();
        fs::set_permissions(&thread_dir, fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&recovery_dir, fs::Permissions::from_mode(0o500)).unwrap();
        // Also ensure lock file already exists so lock() succeeds and save/recovery fail.
        if unsafe { libc::geteuid() } != 0 {
            project.update(cx, |p, cx| {
                p.start(
                    Some(created.id.clone()),
                    adapter.clone(),
                    "Follow-up while broken".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            });
            cx.run_until_parked();
            fs::set_permissions(&thread_dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&recovery_dir, fs::Permissions::from_mode(0o700)).unwrap();

            let recorded = submissions.lock().unwrap().clone();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, "Follow-up while broken");
            assert!(
                recorded[0].1.is_some(),
                "failed persistence must block follow-up with an actionable error so draft is preserved"
            );
            cx.update(|cx| {
                let p = project.read(cx);
                assert!(p.has_unsaved_hosted_replies());
                assert_eq!(p.unsaved_hosted_replies(), vec!["Turn 1 unsaved answer"]);
                let live = p
                    .live
                    .get(&target)
                    .expect("unsaved Turn 1 reply must stay visible after blocked follow-up");
                assert_eq!(live.text, "Turn 1 unsaved answer");
                assert_eq!(live.status, TurnStatus::Complete);
                assert!(live.unsaved);
                assert!(p.error.is_some());
            });
            let on_disk = store.read_saved(&created.id).unwrap();
            assert_eq!(on_disk.turns.len(), 1);
            assert_eq!(
                on_disk.turns[0].status,
                TurnStatus::Running,
                "blocked follow-up must NOT mark Turn 1 Failed via crash recovery"
            );
            submissions.lock().unwrap().clear();
        } else {
            fs::set_permissions(&thread_dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&recovery_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }

        // 2. Storage restored: user sends follow-up BEFORE Retry Save.
        // Project::start persists Turn 1 via persist_recovered_reply FIRST, then starts Turn 2
        // via AgentRuntime::start (which calls read_locked on Turn 1 without marking it Failed!).
        project.update(cx, |p, cx| {
            p.start(
                Some(created.id.clone()),
                adapter.clone(),
                "Second question".into(),
                TurnContext::default(),
                false,
                cx,
            )
            .unwrap();
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let done = project.read_with(cx, |p, _| {
                !p.busy(&target)
                    && p.thread(&created.id).is_some_and(|t| {
                        t.turns.len() == 2 && t.turns[1].status == TurnStatus::Complete
                    })
            });
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for follow-up turn to finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let recorded = submissions.lock().unwrap().clone();
        assert_eq!(recorded, vec![("Second question".into(), None)]);
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none(), "{:?}", p.error);
            let thread = p.thread(&created.id).unwrap();
            assert_eq!(thread.turns.len(), 2);
            assert_eq!(thread.turns[0].id, turn1_id);
            assert_eq!(thread.turns[0].status, TurnStatus::Complete);
            assert_eq!(thread.turns[0].response, "Turn 1 unsaved answer");
            assert_eq!(thread.turns[1].prompt, "Second question");
            assert_eq!(thread.turns[1].status, TurnStatus::Complete);
            assert_eq!(thread.turns[1].response, "reply:Second question");
        });

        let persisted = store.read_latest(&created.id).unwrap();
        assert_eq!(persisted.turns.len(), 2);
        assert_eq!(persisted.turns[0].status, TurnStatus::Complete);
        assert_eq!(persisted.turns[0].response, "Turn 1 unsaved answer");
        assert_eq!(persisted.turns[1].status, TurnStatus::Complete);
        assert_eq!(persisted.turns[1].response, "reply:Second question");
    }

    #[gpui_kit::test]
    fn hosted_followup_calls_recover_reply_strictly_before_start_and_skips_start_on_failure(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        // Real hosted AgentRuntime::start spawns host-agent-events on a real OS thread.
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log_file = root.join("calls.jsonl");
        let mode_file = root.join("mode.txt");
        fs::write(&mode_file, "fail").unwrap();

        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn1_id = uuid::Uuid::new_v4().to_string();
        let running_json = serde_json::json!({
            "id": thread_id,
            "title": "Hosted Followup",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": turn1_id,
                "actor": "agent",
                "prompt": "Ask 1",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Running"
            }]
        });
        let saved_turn1_json = serde_json::json!({
            "id": thread_id,
            "title": "Hosted Followup",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 2,
            "turns": [{
                "id": turn1_id,
                "actor": "agent",
                "prompt": "Ask 1",
                "response": "Ask 1 unsaved reply",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Complete"
            }]
        });

        let helper = root.join("fake-hosted-followup-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
with Path({log:?}).open("a") as f:
    f.write(op + "\n")
mode = Path({mode:?}).read_text().strip()
if op == "RecoverReply":
    if mode == "fail":
        sys.stdout.write(json.dumps({{"error": {{"message": "storage unavailable"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": {saved1}}}}}) + "\n")
elif op == "Start":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
elif op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "data": {{"Text": "Ask 2 reply"}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 1, "data": {{"Finished": "Complete"}}}}) + "\n")
elif op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": {saved1}}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                log = log_file.display().to_string(),
                mode = mode_file.display().to_string(),
                saved1 = saved_turn1_json,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let target = ThreadId(thread_id.clone());
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };

        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![serde_json::from_value(running_json).unwrap()],
            );
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            let mut unsaved = LiveTurn::fixture(&turn1_id, "Ask 1");
            unsaved.status = TurnStatus::Complete;
            unsaved.text = "Ask 1 unsaved reply".into();
            unsaved.unsaved = true;
            p.live.insert(target.clone(), unsaved);
            p.retain_unsaved(&target);
            p
        });

        // When RecoverReply fails, Start MUST NOT be invoked.
        project.update(cx, |p, cx| {
            p.start(
                Some(thread_id.clone()),
                adapter.clone(),
                "Ask 2".into(),
                TurnContext::default(),
                false,
                cx,
            )
            .unwrap();
        });
        cx.run_until_parked();
        let failed_ops: Vec<String> = fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(failed_ops, vec!["RecoverReply"]);
        assert!(project.read_with(cx, |p, _| p.has_unsaved_hosted_replies()));

        // Once RecoverReply succeeds, RecoverReply runs strictly BEFORE Start!
        fs::write(&mode_file, "ok").unwrap();
        fs::write(&log_file, "").unwrap();
        project.update(cx, |p, cx| {
            p.start(
                Some(thread_id.clone()),
                adapter,
                "Ask 2".into(),
                TurnContext::default(),
                false,
                cx,
            )
            .unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let finished = project.read_with(cx, |p, _| !p.busy(&target));
            if finished {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for hosted follow-up turn to finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let ok_ops: Vec<String> = fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            ok_ops.len() >= 2 && ok_ops[0] == "RecoverReply" && ok_ops[1] == "Start",
            "expected RecoverReply strictly before Start, got {ok_ops:?}"
        );
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.has_unsaved_hosted_replies());
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[0].status,
                TurnStatus::Complete
            );
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[0].response,
                "Ask 1 unsaved reply"
            );
        });
    }

    #[gpui_kit::test]
    fn older_recovery_response_never_restores_deleted_or_renamed_thread(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let thread_a = store.create("Thread A", adapter.clone()).unwrap();
        let thread_b = store.create("Old Title B", adapter.clone()).unwrap();
        let thread_c = store.create("Thread C", adapter).unwrap();

        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        let turn_c = uuid::Uuid::new_v4().to_string();
        let write_turn = |thread: &AgentThread, turn_id: &str, status: &str, response: &str| {
            let mut val = serde_json::to_value(thread).unwrap();
            val["turns"] = serde_json::json!([{
                "id": turn_id, "actor": "agent", "prompt": "Ask", "response": response,
                "activity": [], "links": [], "context": { "attachments": [] }, "status": status
            }]);
            fs::write(
                thread_dir.join(format!("{}.json", thread.id)),
                serde_json::to_vec(&val).unwrap(),
            )
            .unwrap();
        };
        write_turn(&thread_a, &turn_a, "Running", "");
        write_turn(&thread_b, &turn_b, "Running", "");
        write_turn(&thread_c, &turn_c, "Running", "");

        let initial_a = store.read_latest(&thread_a.id).unwrap();
        let initial_b = store.read_latest(&thread_b.id).unwrap();
        let initial_c = store.read_latest(&thread_c.id).unwrap();

        let mut stale_recovered_a = initial_a.clone();
        stale_recovered_a.turns[0].status = TurnStatus::Complete;
        stale_recovered_a.turns[0].response = "Recovered A".into();

        let mut stale_recovered_b = initial_b.clone();
        stale_recovered_b.turns[0].status = TurnStatus::Complete;
        stale_recovered_b.turns[0].response = "Recovered B".into();

        let mut stale_recovered_c = initial_c.clone();
        stale_recovered_c.turns[0].status = TurnStatus::Complete;
        stale_recovered_c.turns[0].response = "Recovered C".into();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![initial_a.clone(), initial_b.clone(), initial_c.clone()],
            );
            p.set_test_store(store.clone());
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: PathBuf::from("/usr/bin/false"),
            });
            for (tid, uid, text) in [
                (&thread_a.id, &turn_a, "Recovered A"),
                (&thread_b.id, &turn_b, "Recovered B"),
                (&thread_c.id, &turn_c, "Recovered C"),
            ] {
                let target = ThreadId(tid.clone());
                let mut live = LiveTurn::fixture(uid, "Ask");
                live.status = TurnStatus::Complete;
                live.text = text.into();
                live.unsaved = true;
                p.live.insert(target.clone(), live);
                p.retain_unsaved(&target);
            }
            p.set_error(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p
        });

        // 1. Capture refresh token BEFORE user deletes Thread A and renames Thread B.
        let stale_token = project.update(cx, |p, _| p.begin_list_refresh());

        // Simulate recovery writes completing on host for C before rename/delete happen.
        write_turn(&thread_c, &turn_c, "Complete", "Recovered C");

        // User deletes Thread A and renames Thread B while that earlier refresh is in flight.
        project.update(cx, |p, cx| {
            p.change_thread(ThreadId(thread_a.id.clone()), ThreadChange::Delete, cx);
        });
        cx.run_until_parked();
        project.update(cx, |p, cx| {
            p.change_thread(
                ThreadId(thread_b.id.clone()),
                ThreadChange::Rename("New Title B".into()),
                cx,
            );
        });
        cx.run_until_parked();

        // 2. Stale recovery callback arrives (e.g. recovery succeeded while delayed list failed):
        // MUST NOT resurrect deleted Thread A or revert Thread B's title to "Old Title B",
        // MUST still confirm Reply C persistence (clearing unsaved_replies & SaveReply warning),
        // AND MUST trigger a fresh list refresh!
        project.update(cx, |p, cx| {
            let applied = p.reconcile_recovered_threads_with_token(
                vec![stale_recovered_a, stale_recovered_b, stale_recovered_c],
                &stale_token,
                cx,
            );
            assert!(!applied, "stale recovery response must not overwrite rows");
            assert!(
                p.thread(&thread_a.id).is_none(),
                "stale recovery must NOT resurrect deleted Thread A"
            );
            assert_eq!(
                p.thread(&thread_b.id).unwrap().title,
                "New Title B",
                "stale recovery must NOT revert Thread B's renamed title"
            );
            assert!(
                !p.has_unsaved_hosted_replies(),
                "unsaved reply cleanup must still confirm persistence independently of row replacement"
            );
            assert!(p.error.is_none());
            assert!(
                p.refreshing_remote,
                "stale recovery response must trigger a fresh list refresh"
            );
        });

        // 3. Triggered fresh refresh finishes and keeps deletion, rename, AND saved Reply C.
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.refreshing_remote);
            assert!(p.thread(&thread_a.id).is_none());
            assert_eq!(p.thread(&thread_b.id).unwrap().title, "New Title B");
            assert_eq!(
                p.thread(&thread_c.id).unwrap().turns[0].response,
                "Recovered C"
            );
            assert_eq!(
                p.thread(&thread_c.id).unwrap().turns[0].status,
                TurnStatus::Complete
            );
        });
    }

    #[gpui_kit::test]
    fn independent_history_reload_bumps_mutation_generation_against_older_ssh_list(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let created = store.create("Reload Race", adapter).unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn1_id = uuid::Uuid::new_v4().to_string();
        let turn2_id = uuid::Uuid::new_v4().to_string();

        let mut v1 = serde_json::to_value(&created).unwrap();
        v1["updated"] = serde_json::json!(1);
        v1["turns"] = serde_json::json!([{
            "id": turn1_id, "actor": "agent", "prompt": "One", "response": "First reply",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
        }]);
        fs::write(
            thread_dir.join(format!("{}.json", created.id)),
            serde_json::to_vec(&v1).unwrap(),
        )
        .unwrap();
        let older_snapshot = store.read_latest(&created.id).unwrap();

        let target = ThreadId(created.id.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![older_snapshot.clone()]);
            p.set_test_store(store.clone());
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: PathBuf::from("/usr/bin/false"),
            });
            p
        });

        // 1. Start SSH refresh (captured BEFORE follow-up turn completes).
        let older_list_token = project.update(cx, |p, _| p.begin_list_refresh());

        // 2. Follow-up completes on host and independent reload_thread commits Turn 2.
        let mut v2 = v1.clone();
        v2["updated"] = serde_json::json!(2);
        v2["turns"] = serde_json::json!([
            {
                "id": turn1_id, "actor": "agent", "prompt": "One", "response": "First reply",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            },
            {
                "id": turn2_id, "actor": "agent", "prompt": "Two", "response": "Second reply",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            }
        ]);
        fs::write(
            thread_dir.join(format!("{}.json", created.id)),
            serde_json::to_vec(&v2).unwrap(),
        )
        .unwrap();

        project.update(cx, |p, cx| {
            let live = LiveTurn::fixture(&turn2_id, "Two");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.finish(&target, obs_gen, TurnStatus::Complete, cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.live.is_empty());
            assert_eq!(p.thread(&created.id).unwrap().turns.len(), 2);
            assert_eq!(
                p.thread(&created.id).unwrap().turns[1].response,
                "Second reply"
            );
        });

        // 3. Delayed older SSH list arrives with ONLY Turn 1: MUST be rejected and trigger a
        // fresh refresh instead of erasing Turn 2!
        project.update(cx, |p, cx| {
            let applied =
                p.reconcile_saved_threads_with_token(vec![older_snapshot], &older_list_token, cx);
            assert!(
                !applied,
                "older SSH list started before independent history reload must be rejected"
            );
            assert_eq!(p.thread(&created.id).unwrap().turns.len(), 2);
            assert_eq!(
                p.thread(&created.id).unwrap().turns[1].response,
                "Second reply"
            );
            assert!(p.refreshing_remote);
        });

        // 4. Fresh refresh completes from store and keeps both turns.
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.refreshing_remote);
            assert_eq!(p.thread(&created.id).unwrap().turns.len(), 2);
            assert_eq!(
                p.thread(&created.id).unwrap().turns[1].response,
                "Second reply"
            );
        });
    }

    #[gpui_kit::test]
    fn concurrent_ssh_refresh_and_create_fork_inline_acks_merge_without_duplicates(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        // Hosted inline start spawns host-agent-events on a real OS thread.
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        let created_id = uuid::Uuid::new_v4().to_string();
        let forked_id = uuid::Uuid::new_v4().to_string();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let helper = root.join("fake-create-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))

if op == "Create":
    row = {{
        "id": {created_id:?},
        "title": "New thread",
        "agent": {{"executable": "/usr/bin/false", "arguments": []}},
        "turns": [],
        "session": None,
        "updated": 100,
    }}
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Fork":
    row = {{
        "id": {forked_id:?},
        "title": "Forked thread",
        "agent": {{"executable": "/usr/bin/false", "arguments": []}},
        "turns": [],
        "session": None,
        "updated": 100,
    }}
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Start":
    turn = agent_req["Start"]["turn"]
    row = {{
        "id": turn,
        "title": "Inline question",
        "agent": {{"executable": "/usr/bin/false", "arguments": []}},
        "turns": [{{
            "id": turn,
            "actor": "agent",
            "prompt": "Inline question",
            "response": "",
            "activity": [],
            "links": [],
            "context": {{"attachments": []}},
            "inline": True,
            "status": "Running",
            "session": None,
        }}],
        "session": None,
        "updated": 100,
    }}
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "data": {{"Finished": "Complete"}}}}) + "\n")
elif op == "Read":
    tid = agent_req["Read"]["thread"]
    row = {{
        "id": tid,
        "title": "Inline question",
        "agent": {{"executable": "/usr/bin/false", "arguments": []}},
        "turns": [{{
            "id": tid,
            "actor": "agent",
            "prompt": "Inline question",
            "response": "Inline answer from host",
            "activity": [],
            "links": [],
            "context": {{"attachments": []}},
            "inline": True,
            "status": "Complete",
            "session": None,
        }}],
        "session": None,
        "updated": 200,
    }}
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                created_id = created_id,
                forked_id = forked_id,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(300.)),
            |_, _| gpui_kit::Empty,
        );
        let window_id = window.window_id();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            p
        });

        // 1. Concurrent SSH refresh + Create ack: refresh arrives with newer renamed thread
        // BEFORE the queued create ack commits.
        let refreshed_created: AgentThread = serde_json::from_value(serde_json::json!({
            "id": created_id,
            "title": "Renamed via refresh",
            "title_custom": true,
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "turns": [],
            "session": null,
            "updated": 150
        }))
        .unwrap();
        project.update(cx, |p, cx| {
            p.create(adapter.clone(), window_id, cx);
            p.reconcile_saved_threads(vec![refreshed_created.clone()], cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(
                p.threads.iter().filter(|t| t.id == created_id).count(),
                1,
                "delayed create ack must NOT create duplicate thread entry"
            );
            assert_eq!(
                p.thread(&created_id).unwrap().title,
                "Renamed via refresh",
                "delayed create ack must preserve newer existing record"
            );
        });

        // 2. Concurrent SSH refresh + Fork ack: refresh arrives with newer forked thread
        // BEFORE the queued fork ack commits.
        let refreshed_forked: AgentThread = serde_json::from_value(serde_json::json!({
            "id": forked_id,
            "title": "Newer forked title",
            "title_custom": true,
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "turns": [],
            "session": null,
            "updated": 160
        }))
        .unwrap();
        project.update(cx, |p, cx| {
            p.fork(
                ConversationFork {
                    thread: created_id.clone(),
                    through_turn: "turn-1".into(),
                    branch: "exp".into(),
                    agent: adapter.clone(),
                    confirm_provider_change: true,
                },
                window_id,
                cx,
            );
            p.reconcile_saved_threads(
                vec![refreshed_created.clone(), refreshed_forked.clone()],
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(
                p.threads.iter().filter(|t| t.id == forked_id).count(),
                1,
                "delayed fork ack must NOT create duplicate thread entry"
            );
            assert_eq!(p.thread(&forked_id).unwrap().title, "Newer forked title");
        });

        // 3. Concurrent SSH refresh + Inline creation ack: refresh arrives with already-saved
        // completed turn BEFORE the queued Start ack commits running.created_thread!
        let inline_id = project.update(cx, |p, cx| {
            let id = p
                .start(
                    None,
                    adapter,
                    "Inline question".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            let refreshed_inline: AgentThread = serde_json::from_value(serde_json::json!({
                "id": id,
                "title": "Inline question",
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "turns": [{
                    "id": id,
                    "actor": "agent",
                    "prompt": "Inline question",
                    "response": "Inline answer from host",
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "inline": true,
                    "status": "Complete",
                    "session": null
                }],
                "session": null,
                "updated": 200
            }))
            .unwrap();
            p.reconcile_saved_threads(
                vec![
                    refreshed_created.clone(),
                    refreshed_forked.clone(),
                    refreshed_inline,
                ],
                cx,
            );
            id
        });
        let inline_target = ThreadId(inline_id.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if project.read_with(cx, |p, _| !p.busy(&inline_target)) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for inline turn to finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(
                p.threads.iter().filter(|t| t.id == inline_id).count(),
                1,
                "delayed inline creation ack must NOT create duplicate thread entry"
            );
            assert_eq!(
                p.thread(&inline_id).unwrap().turns[0].response,
                "Inline answer from host",
                "delayed inline creation ack must preserve newer existing record"
            );
            assert_eq!(p.threads.len(), 3);
        });
    }

    #[gpui_kit::test]
    fn unreadable_thread_during_ssh_refresh_preserves_disconnected_observer_and_retry(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let thread = store.create("Flaky Disk Thread", adapter).unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let thread_file = thread_dir.join(format!("{}.json", thread.id));

        let mut running_val = serde_json::to_value(&thread).unwrap();
        running_val["turns"] = serde_json::json!([{
            "id": turn_id, "actor": "agent", "prompt": "Long run", "response": "",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
        }]);
        fs::write(&thread_file, serde_json::to_vec(&running_val).unwrap()).unwrap();
        let initial_thread = store.read_latest(&thread.id).unwrap();

        // Make thread history temporarily unreadable before observer disconnects.
        fs::write(&thread_file, b"{").unwrap();

        let target = ThreadId(thread.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![initial_thread]);
            p.set_test_store(store.clone());
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: PathBuf::from("/usr/bin/false"),
            });
            let live = LiveTurn::fixture(&turn_id, "Long run");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, obs_gen, "SSH dropped".into(), cx);
            p
        });

        // Initial history read fails -> schedules 500 ms reconnect retry.
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p.live.get(&target).expect("observer waiting for retry");
            assert!(!live.manual_reconnect);
        });

        // While history file is STILL unreadable, SSH refresh runs list_readonly.
        // list_readonly MUST fail instead of omitting the thread, preserving observer & retry!
        project.update(cx, |p, cx| p.refresh_remote(cx));
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&thread.id).is_some(),
                "transient read failure must NOT remove thread as deleted"
            );
            let live = p
                .live
                .get(&target)
                .expect("transient read failure must NOT drop disconnected observer");
            assert!(
                !live.manual_reconnect,
                "transient read failure must NOT cancel automatic reconnect retry"
            );
        });

        // Restore valid completed history on disk and advance clock to fire the 500 ms retry!
        let mut completed_val = running_val;
        completed_val["turns"][0]["status"] = serde_json::json!("Complete");
        completed_val["turns"][0]["response"] =
            serde_json::json!("Recovered after temporary read error");
        fs::write(&thread_file, serde_json::to_vec(&completed_val).unwrap()).unwrap();

        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                !p.live.contains_key(&target),
                "scheduled 500ms retry must still run and recover the completed reply"
            );
            assert_eq!(
                p.thread(&thread.id).unwrap().turns[0].response,
                "Recovered after temporary read error"
            );
        });
    }

    #[gpui_kit::test]
    fn reload_error_clears_on_matching_auto_recovery_and_preserves_unrelated_errors(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let thread_a = store.create("Thread A", adapter.clone()).unwrap();
        let thread_b = store.create("Thread B", adapter).unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        let file_a = thread_dir.join(format!("{}.json", thread_a.id));
        let file_b = thread_dir.join(format!("{}.json", thread_b.id));

        let completed_json = |thread: &AgentThread, turn_id: &str, response: &str| {
            let mut val = serde_json::to_value(thread).unwrap();
            val["turns"] = serde_json::json!([{
                "id": turn_id, "actor": "agent", "prompt": "Run", "response": response,
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            }]);
            serde_json::to_vec(&val).unwrap()
        };

        let target_a = ThreadId(thread_a.id.clone());
        let target_b = ThreadId(thread_b.id.clone());
        let project = cx.new(|_| {
            let mut p =
                Project::with_threads(root.clone(), vec![thread_a.clone(), thread_b.clone()]);
            p.set_test_store(store.clone());
            p
        });

        // Case 1: Thread A reload fails -> sets "Could not reload thread history." ->
        // Thread B reload succeeds (must NOT clear A's reload error!) ->
        // Thread A auto-retry succeeds -> clears its own reload error!
        fs::write(&file_a, b"{").unwrap();
        fs::write(&file_b, completed_json(&thread_b, &turn_b, "B done")).unwrap();
        project.update(cx, |p, cx| {
            let live_a = LiveTurn::fixture(&turn_a, "Run");
            let gen_a = live_a.observer_generation;
            p.live.insert(target_a.clone(), live_a);
            p.observer_disconnected(&target_a, &turn_a, gen_a, "SSH dropped".into(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.error.clone()),
            Some("Could not reload thread history.".into())
        );

        // Unrelated Thread B reload succeeding MUST NOT clear Thread A's reload error.
        project.update(cx, |p, cx| {
            let live_b = LiveTurn::fixture(&turn_b, "Run");
            let gen_b = live_b.observer_generation;
            p.live.insert(target_b.clone(), live_b);
            p.observer_disconnected(&target_b, &turn_b, gen_b, "SSH dropped".into(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.error.clone()),
            Some("Could not reload thread history.".into()),
            "Thread B reload success must NOT clear reload error owned by Thread A"
        );

        // Restore Thread A and advance clock so Thread A's matching reload succeeds -> error clears!
        fs::write(&file_a, completed_json(&thread_a, &turn_a, "A recovered")).unwrap();
        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.error.is_none(),
                "matching auto-recovery must clear stale reload error, got {:?}",
                p.error
            );
            assert_eq!(
                p.thread(&thread_a.id).unwrap().turns[0].response,
                "A recovered"
            );
        });

        // Case 2: Reload error is superseded by an unrelated error before auto-recovery ->
        // matching auto-recovery MUST preserve the unrelated error!
        let turn_a_2 = uuid::Uuid::new_v4().to_string();
        fs::write(&file_a, b"{").unwrap();
        project.update(cx, |p, cx| {
            let live_a = LiveTurn::fixture(&turn_a_2, "Run 2");
            let gen_a = live_a.observer_generation;
            p.live.insert(target_a.clone(), live_a);
            p.observer_disconnected(&target_a, &turn_a_2, gen_a, "SSH dropped".into(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.error.clone()),
            Some("Could not reload thread history.".into())
        );
        project.update(cx, |p, _| {
            p.set_error("Could not delete the thread.".into());
        });
        fs::write(
            &file_a,
            completed_json(&thread_a, &turn_a_2, "A recovered 2"),
        )
        .unwrap();
        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.error.clone()),
            Some("Could not delete the thread.".into()),
            "unrelated error must NOT be cleared when Thread A's reload recovers"
        );
    }

    #[gpui_kit::test]
    fn followup_aborts_when_persist_recovered_reply_detects_conflicting_turn_after_event_recovery(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let events_dir = state.join("agent-events");
        fs::create_dir_all(&events_dir).unwrap();
        fs::set_permissions(&events_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let store = ThreadStore::at(&root, &state).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let created = store.create("Conflict Followup", adapter.clone()).unwrap();
        let thread_dir = fs::read_dir(state.join("threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        // Disk has Turn A marked interrupted by another client + Turn B running with a
        // completed event log.
        let mut record = serde_json::to_value(&created).unwrap();
        record["turns"] = serde_json::json!([
            {
                "id": turn_a,
                "actor": "agent",
                "prompt": "First",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": { "Failed": "interrupted by peer" }
            },
            {
                "id": turn_b,
                "actor": "agent",
                "prompt": "Second",
                "response": "",
                "activity": [],
                "links": [],
                "context": { "attachments": [] },
                "status": "Running"
            }
        ]);
        fs::write(
            thread_dir.join(format!("{}.json", created.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let log_path = events_dir.join(format!("{turn_b}.jsonl"));
        let mut log_bytes = Vec::new();
        log_bytes.extend_from_slice(
            format!(
                "{}\n",
                serde_json::to_string(&TurnEvent::Text("Peer reply B".into())).unwrap()
            )
            .as_bytes(),
        );
        log_bytes.extend_from_slice(
            format!(
                "{}\n",
                serde_json::to_string(&TurnEvent::Finished(TurnStatus::Complete)).unwrap()
            )
            .as_bytes(),
        );
        fs::write(&log_path, &log_bytes).unwrap();
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600)).unwrap();

        let runtime = Arc::new(AgentRuntime::new(
            store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));
        let target = ThreadId(created.id.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![created.clone()]);
            p.set_test_store(store.clone());
            p.set_test_runtime(runtime);
            let mut live_a = LiveTurn::fixture(&turn_a, "First");
            live_a.status = TurnStatus::Complete;
            live_a.text = "Retained unsaved reply A".into();
            live_a.unsaved = true;
            p.live.insert(target.clone(), live_a);
            p.retain_unsaved(&target);
            p
        });

        project.update(cx, |p, cx| {
            p.start(
                Some(created.id.clone()),
                adapter,
                "Follow-up C".into(),
                TurnContext::default(),
                false,
                cx,
            )
            .unwrap();
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(
                p.error.as_deref(),
                Some("The turn already finished with a different result."),
                "conflicting turn A must abort follow-up instead of starting next turn"
            );
            assert!(
                p.has_unsaved_hosted_replies(),
                "retained reply A must stay preserved after save failure"
            );
            assert_eq!(
                p.live.get(&target).and_then(|l| l.id.as_deref()),
                Some(turn_a.as_str()),
                "previous unsaved live turn A must be restored on save failure"
            );
        });
        let saved = store.read_saved(&created.id).unwrap();
        assert_eq!(
            saved.turns.len(),
            2,
            "next turn C must NOT be started when persist_recovered_reply rejects A"
        );
        assert_eq!(saved.turns[1].status, TurnStatus::Complete);
        assert_eq!(saved.turns[1].response, "Peer reply B");
    }

    #[gpui_kit::test]
    fn rejected_refresh_confirming_unsaved_reply_schedules_fresh_read_and_queues_followup(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        // Part A: SSH recovery overlaps with close-guard fallback read -> close-guard applies
        // older running record first (bumping applied_refresh_generation) -> original SSH recovery
        // completes, confirms unsaved reply, sees token.refresh_generation < applied, rejects the
        // row, AND schedules a fresh read that loads the recovered Complete reply!
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let thread_a = store.create("Overlap A", adapter).unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_a = uuid::Uuid::new_v4().to_string();

        let write_turn = |status: &str, response: &str, updated: u128| {
            let mut val = serde_json::to_value(&thread_a).unwrap();
            val["updated"] = serde_json::json!(updated);
            val["turns"] = serde_json::json!([{
                "id": turn_a, "actor": "agent", "prompt": "Ask", "response": response,
                "activity": [], "links": [], "context": { "attachments": [] }, "status": status
            }]);
            fs::write(
                thread_dir.join(format!("{}.json", thread_a.id)),
                serde_json::to_vec(&val).unwrap(),
            )
            .unwrap();
            store.read_latest(&thread_a.id).unwrap()
        };
        let older_running_a = write_turn("Running", "", 1);
        let recovered_a = write_turn("Complete", "Recovered A", 2);

        let target_a = ThreadId(thread_a.id.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![older_running_a.clone()]);
            p.set_test_store(store.clone());
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: PathBuf::from("/usr/bin/false"),
            });
            let mut live = LiveTurn::fixture(&turn_a, "Ask");
            live.status = TurnStatus::Complete;
            live.text = "Recovered A".into();
            live.unsaved = true;
            p.live.insert(target_a.clone(), live);
            p.retain_unsaved(&target_a);
            p.set_error(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p
        });

        let ssh_token = project.update(cx, |p, _| p.begin_list_refresh());
        let close_guard_token = project.update(cx, |p, _| p.begin_list_refresh());

        // Close-guard fallback read applies older running record first -> bumps applied refresh gen.
        project.update(cx, |p, cx| {
            let applied = p.reconcile_recovered_threads_with_token(
                vec![older_running_a.clone()],
                &close_guard_token,
                cx,
            );
            assert!(applied);
            assert_eq!(
                p.thread(&thread_a.id).unwrap().turns[0].status,
                TurnStatus::Running
            );
            assert!(p.has_unsaved_hosted_replies());
        });

        // Original SSH recovery completes with older refresh_generation, confirms unsaved reply,
        // rejects stale row, and MUST schedule a fresh remote refresh!
        project.update(cx, |p, cx| {
            let applied = p.reconcile_refresh_with_token(
                vec![recovered_a.clone()],
                vec![recovered_a.clone()],
                &ssh_token,
                cx,
            );
            assert!(!applied);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
            assert!(
                p.refreshing_remote,
                "rejected refresh confirming an unsaved reply must schedule a fresh read"
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.refreshing_remote);
            assert_eq!(
                p.thread(&thread_a.id).unwrap().turns[0].status,
                TurnStatus::Complete
            );
            assert_eq!(
                p.thread(&thread_a.id).unwrap().turns[0].response,
                "Recovered A"
            );
        });

        // Part B: When a refresh is ALREADY active at the moment a rejected recovery confirms an
        // unsaved reply, pending_followup_refresh MUST queue exactly one additional refresh that
        // runs immediately after the active refresh finishes!
        let dir_b = tempfile::tempdir().unwrap();
        let root_b = dir_b.path().canonicalize().unwrap();
        let list_count_file = root_b.join("list_count.txt");
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        let running_b_json = serde_json::json!({
            "id": thread_b,
            "title": "Followup B",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 1,
            "turns": [{
                "id": turn_b, "actor": "agent", "prompt": "Ask B", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
            }]
        });
        let saved_b_json = serde_json::json!({
            "id": thread_b,
            "title": "Followup B",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 2,
            "turns": [{
                "id": turn_b, "actor": "agent", "prompt": "Ask B", "response": "Recovered B",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            }]
        });
        let helper_b = root_b.join("fake-followup-refresh-helper");
        fs::write(
            &helper_b,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "ListReadOnly":
    counter = Path({count:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    row = json.loads({running:?}) if n == 0 else json.loads({saved:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": [row]}}}}) + "\n")
elif op == "RecoverReply":
    sys.stdout.write(json.dumps({{"error": {{"message": "busy"}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                count = list_count_file.display().to_string(),
                running = running_b_json.to_string(),
                saved = saved_b_json.to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper_b, fs::Permissions::from_mode(0o700)).unwrap();

        let store_b = ThreadStore::open_hosted(&root_b, &helper_b).unwrap();
        let running_b: AgentThread = serde_json::from_value(running_b_json).unwrap();
        let saved_b: AgentThread = serde_json::from_value(saved_b_json).unwrap();
        let target_b = ThreadId(thread_b.clone());
        let project_b = cx.new(|_| {
            let mut p = Project::with_threads(root_b.clone(), vec![running_b.clone()]);
            p.set_test_store(store_b);
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: PathBuf::from("/usr/bin/false"),
            });
            let mut live = LiveTurn::fixture(&turn_b, "Ask B");
            live.status = TurnStatus::Complete;
            live.text = "Recovered B".into();
            live.unsaved = true;
            p.live.insert(target_b.clone(), live);
            p.retain_unsaved(&target_b);
            p
        });

        project_b.update(cx, |p, cx| {
            let older_token = p.begin_list_refresh();
            let newer_token = p.begin_list_refresh();
            // Newer fallback read bumps applied_refresh_generation.
            assert!(p.reconcile_recovered_threads_with_token(
                vec![running_b.clone()],
                &newer_token,
                cx,
            ));
            // Start an active refresh_remote (returns stale Running on its 1st ListReadOnly).
            p.refresh_remote(cx);
            assert!(p.refreshing_remote);
            // While that refresh is active, older recovery confirms Reply B and is rejected ->
            // MUST set pending_followup_refresh so one additional refresh runs right after!
            let applied =
                p.reconcile_recovered_threads_with_token(vec![saved_b.clone()], &older_token, cx);
            assert!(!applied);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.pending_followup_refresh);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project_b.read(cx);
            assert!(!p.refreshing_remote);
            assert!(!p.pending_followup_refresh);
            assert_eq!(
                p.thread(&thread_b).unwrap().turns[0].status,
                TurnStatus::Complete
            );
            assert_eq!(
                p.thread(&thread_b).unwrap().turns[0].response,
                "Recovered B"
            );
        });
        assert_eq!(
            fs::read_to_string(&list_count_file).unwrap().trim(),
            "2",
            "exactly one followup refresh must run after the active refresh completes"
        );
    }

    #[gpui_kit::test]
    fn older_ssh_list_preserves_followup_observer_after_host_acceptance_and_pending_reload(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        // Hosted Start spawns host-agent-events on an OS thread.
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let accepted_turn_file = root.join("accepted_turn.txt");
        let list_count_file = root.join("list_count.txt");
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };

        let turn_a_json = serde_json::json!({
            "id": turn_a,
            "actor": "agent",
            "prompt": "First",
            "response": "First reply",
            "activity": [],
            "links": [],
            "context": { "attachments": [] },
            "status": "Complete"
        });
        let old_thread_json = serde_json::json!({
            "id": thread_id,
            "title": "Followup Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 1,
            "turns": [turn_a_json]
        });

        let helper = root.join("fake-followup-accept-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
turn_file = Path({turn_file:?})
turn_a = json.loads({turn_a:?})

def row_with_b(status, resp):
    tid_b = turn_file.read_text().strip()
    return {{
        "id": {thread_id:?},
        "title": "Followup Thread",
        "agent": {{"executable": "/usr/bin/false", "arguments": []}},
        "updated": 2,
        "turns": [
            turn_a,
            {{
                "id": tid_b,
                "actor": "agent",
                "prompt": "Follow-up B",
                "response": resp,
                "activity": [],
                "links": [],
                "context": {{"attachments": []}},
                "status": status,
            }},
        ],
    }}

if op == "Start":
    turn_b = agent_req["Start"]["turn"]
    turn_file.write_text(turn_b)
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
elif op == "Observe":
    sys.stdout.write(json.dumps({{"error": {{"message": "SSH dropped right after accept"}}}}) + "\n")
elif op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": row_with_b("Complete", "Recovered B from reload")}}}}) + "\n")
elif op == "ListReadOnly":
    counter = Path({list_count:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    sys.stdout.write(json.dumps({{"ok": {{"value": [row_with_b("Complete", "Recovered B from reload")]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                turn_file = accepted_turn_file.display().to_string(),
                list_count = list_count_file.display().to_string(),
                thread_id = thread_id,
                turn_a = turn_a_json.to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let old_thread: AgentThread = serde_json::from_value(old_thread_json).unwrap();
        let target = ThreadId(thread_id.clone());

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![old_thread.clone()]);
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            p.set_test_remote(SshConnection {
                destination: "user@remote".into(),
                executable: PathBuf::from("/usr/bin/false"),
            });
            p
        });

        // Part A: Submit follow-up B, capture an SSH list token BEFORE host accepts B (so the
        // token has the SAME observer_generation for B), wait for host acceptance to bump
        // catalog_mutation_generation, then deliver the stale SSH list omitting B!
        let (turn_b_id, older_list_token, mutation_before) = project.update(cx, |p, cx| {
            let gen_before = p.catalog_mutation_generation;
            let turn_b = p
                .start(
                    Some(thread_id.clone()),
                    adapter,
                    "Follow-up B".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            let token = p.begin_list_refresh();
            (turn_b, token, gen_before)
        });

        // Wait for host acceptance (Start -> catalog_mutation_generation advances) and reload completion.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if project.read_with(cx, |p, _| {
                p.catalog_mutation_generation > mutation_before && !p.busy(&target)
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for follow-up host acceptance and reload"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Stale SSH list captured before host acceptance MUST be rejected and trigger a fresh read!
        project.update(cx, |p, cx| {
            assert!(
                p.catalog_mutation_generation > mutation_before,
                "host acceptance of a follow-up turn must bump catalog_mutation_generation"
            );
            let applied = p.reconcile_saved_threads_with_token(
                vec![old_thread.clone()],
                &older_list_token,
                cx,
            );
            assert!(
                !applied,
                "older SSH list captured before follow-up host acceptance must be rejected"
            );
            assert!(p.refreshing_remote);
            assert_eq!(p.thread(&thread_id).unwrap().turns.len(), 2);
            assert_eq!(p.thread(&thread_id).unwrap().turns[1].id, turn_b_id);
        });
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.thread(&thread_id).unwrap().turns[1]
                .response
                .clone()),
            "Recovered B from reload"
        );

        // Part B: Even if a stale list omitting B reaches reconcile_saved_threads_inner while a
        // disconnected observer has an active pending reload_thread, the observer MUST be kept so
        // reload_thread can finish and recover Turn B!
        let dir2 = tempfile::tempdir().unwrap();
        let root2 = dir2.path().canonicalize().unwrap();
        let store2 = ThreadStore::at(&root2, &root2.join("state")).unwrap();
        let created2 = store2
            .create(
                "Pending Reload Thread",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir2 = fs::read_dir(root2.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_a2 = uuid::Uuid::new_v4().to_string();
        let turn_b2 = uuid::Uuid::new_v4().to_string();
        let mut stale_val = serde_json::to_value(&created2).unwrap();
        stale_val["turns"] = serde_json::json!([{
            "id": turn_a2, "actor": "agent", "prompt": "A", "response": "Reply A",
            "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
        }]);
        let stale_row: AgentThread = serde_json::from_value(stale_val.clone()).unwrap();
        let mut fresh_val = stale_val;
        fresh_val["updated"] = serde_json::json!(2);
        fresh_val["turns"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": turn_b2, "actor": "agent", "prompt": "B", "response": "Reply B recovered",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            }));
        fs::write(
            thread_dir2.join(format!("{}.json", created2.id)),
            serde_json::to_vec(&fresh_val).unwrap(),
        )
        .unwrap();

        let target2 = ThreadId(created2.id.clone());
        let project2 = cx.new(|cx| {
            let mut p = Project::with_threads(root2.clone(), vec![stale_row.clone()]);
            p.set_test_store(store2);
            let live = LiveTurn::fixture(&turn_b2, "B");
            let obs_gen = live.observer_generation;
            p.live.insert(target2.clone(), live);
            p.observer_disconnected(&target2, &turn_b2, obs_gen, "SSH dropped".into(), cx);
            assert!(p.has_pending_read(&created2.id, &turn_b2, obs_gen));
            // Deliver a stale list omitting Turn B BEFORE reload_thread completes!
            p.reconcile_saved_threads(vec![stale_row], cx);
            assert!(
                p.live.contains_key(&target2),
                "stale list must NOT remove a disconnected observer with a pending reload_thread"
            );
            p
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project2.read(cx);
            assert!(!p.live.contains_key(&target2));
            assert_eq!(p.thread(&created2.id).unwrap().turns.len(), 2);
            assert_eq!(
                p.thread(&created2.id).unwrap().turns[1].response,
                "Reply B recovered"
            );
        });
    }

    #[gpui_kit::test]
    fn delayed_create_fork_and_inline_acks_do_not_restore_or_select_deleted_threads(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt as _;
        use std::rc::Rc;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let created_id = uuid::Uuid::new_v4().to_string();
        let forked_id = uuid::Uuid::new_v4().to_string();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let helper = root.join("fake-deleted-create-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))

def make_row(tid, title, turns):
    return {{
        "id": tid,
        "title": title,
        "agent": {{"executable": "/usr/bin/false", "arguments": []}},
        "turns": turns,
        "session": None,
        "updated": 100,
    }}

if op == "Create":
    row = make_row({created_id:?}, "Created then deleted", [])
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Fork":
    row = make_row({forked_id:?}, "Forked then deleted", [])
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Delete":
    tid = agent_req["Delete"]["thread"]
    row = make_row(tid, "Deleted", [])
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Start":
    turn = agent_req["Start"]["turn"]
    row = make_row(turn, "Inline then deleted", [{{
        "id": turn,
        "actor": "agent",
        "prompt": "Inline then deleted",
        "response": "",
        "activity": [],
        "links": [],
        "context": {{"attachments": []}},
        "inline": True,
        "status": "Running",
        "session": None,
    }}])
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "data": {{"Finished": "Complete"}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                created_id = created_id,
                forked_id = forked_id,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(300.)),
            |_, _| gpui_kit::Empty,
        );
        let window_id = window.window_id();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            p
        });

        let created_events: Rc<RefCell<Vec<String>>> = Rc::default();
        let inline_events: Rc<RefCell<Vec<String>>> = Rc::default();
        let created_events_sub = created_events.clone();
        let inline_events_sub = inline_events.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&project, move |_, event, _| match event {
                ProjectEvent::Created { id, .. } => {
                    created_events_sub.borrow_mut().push(id.clone())
                }
                ProjectEvent::InlineSubmitted { id, error: None } => {
                    inline_events_sub.borrow_mut().push(id.clone());
                }
                _ => {}
            })
        });

        let make_refreshed = |id: &str, title: &str| -> AgentThread {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "title": title,
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "turns": [],
                "session": null,
                "updated": 100
            }))
            .unwrap()
        };

        // 0. Real change_thread(Delete) completion records the deleted thread ID with its
        // deletion generation so earlier in-flight creations are rejected while later ones are not.
        let real_deleted_id = uuid::Uuid::new_v4().to_string();
        let gen_before_real_delete = project.update(cx, |p, cx| {
            let gen_before = p.catalog_mutation_generation;
            p.reconcile_saved_threads(vec![make_refreshed(&real_deleted_id, "Real delete")], cx);
            p.change_thread(ThreadId(real_deleted_id.clone()), ThreadChange::Delete, cx);
            gen_before
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&real_deleted_id).is_none());
            assert!(
                p.was_deleted_since(&real_deleted_id, gen_before_real_delete),
                "real change_thread(Delete) must record deleted thread ID with deletion generation"
            );
            assert!(
                !p.was_deleted_since(&real_deleted_id, p.catalog_mutation_generation),
                "was_deleted_since must only reject creations started strictly before the deletion"
            );
        });

        // 1. Create starts -> SSH refresh adds thread -> deletion completes BEFORE delayed create
        // ack arrives -> ack MUST NOT re-insert the thread or emit ProjectEvent::Created!
        project.update(cx, |p, cx| {
            p.create(adapter.clone(), window_id, cx);
            p.reconcile_saved_threads(
                vec![make_refreshed(&created_id, "Created then deleted")],
                cx,
            );
            p.apply_test_delete(&created_id, cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&created_id).is_none(),
                "delayed create ack must NOT resurrect a deleted thread"
            );
            assert!(!p.creating);
        });
        assert!(
            created_events.borrow().is_empty(),
            "delayed create ack for deleted thread must suppress Created selection event"
        );

        // 2. Fork starts -> SSH refresh adds thread -> deletion completes BEFORE delayed fork ack
        // arrives -> ack MUST NOT re-insert the thread or emit ProjectEvent::Created!
        project.update(cx, |p, cx| {
            p.fork(
                ConversationFork {
                    thread: created_id.clone(),
                    through_turn: "turn-1".into(),
                    branch: "exp".into(),
                    agent: adapter.clone(),
                    confirm_provider_change: true,
                },
                window_id,
                cx,
            );
            p.reconcile_saved_threads(vec![make_refreshed(&forked_id, "Forked then deleted")], cx);
            p.apply_test_delete(&forked_id, cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&forked_id).is_none(),
                "delayed fork ack must NOT resurrect a deleted thread"
            );
            assert!(!p.creating);
        });
        assert!(
            created_events.borrow().is_empty(),
            "delayed fork ack for deleted thread must suppress Created selection event"
        );

        // 3. Inline create starts -> SSH refresh adds thread -> deletion completes BEFORE delayed
        // Start ack arrives -> ack MUST NOT re-insert the thread, keep live, or emit InlineSubmitted!
        let inline_id = project.update(cx, |p, cx| {
            let id = p
                .start(
                    None,
                    adapter,
                    "Inline then deleted".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            p.reconcile_saved_threads(vec![make_refreshed(&id, "Inline then deleted")], cx);
            p.apply_test_delete(&id, cx);
            id
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&inline_id).is_none(),
                "delayed inline creation ack must NOT resurrect a deleted thread"
            );
            assert!(
                !p.live.contains_key(&ThreadId(inline_id.clone())),
                "delayed inline creation ack for deleted thread must not keep a live observer"
            );
        });
        assert!(
            inline_events.borrow().is_empty(),
            "delayed inline creation ack for deleted thread must suppress InlineSubmitted event"
        );
    }

    #[gpui_kit::test]
    fn automatic_observer_replacement_clears_owned_reload_error_and_preserves_unrelated_errors(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ThreadStore::at(&root, &root.join("state")).unwrap();
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let thread_a = store.create("Auto Reattach A", adapter.clone()).unwrap();
        let thread_b = store.create("Other Thread B", adapter).unwrap();
        let thread_dir = fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        let file_a = thread_dir.join(format!("{}.json", thread_a.id));
        let file_b = thread_dir.join(format!("{}.json", thread_b.id));

        let running_json = |thread: &AgentThread, turn_id: &str| {
            let mut val = serde_json::to_value(thread).unwrap();
            val["turns"] = serde_json::json!([{
                "id": turn_id, "actor": "agent", "prompt": "Run", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
            }]);
            serde_json::to_vec(&val).unwrap()
        };

        let target_a = ThreadId(thread_a.id.clone());
        let target_b = ThreadId(thread_b.id.clone());
        let runtime = Arc::new(AgentRuntime::new(
            store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));
        let project = cx.new(|_| {
            let mut p =
                Project::with_threads(root.clone(), vec![thread_a.clone(), thread_b.clone()]);
            p.set_test_store(store.clone());
            p.set_test_runtime(runtime);
            p
        });

        // Case 1: Observer old_gen disconnects and its reload_thread fails -> sets reload_error
        // owned by (thread_a, old_gen). Subsequent reconcile automatically replaces old_gen via
        // rejoin_host_turns -> reattach_observer: MUST clear old_gen's reload_error!
        fs::write(&file_a, b"{").unwrap();
        let old_gen = project.update(cx, |p, cx| {
            let live = LiveTurn::fixture(&turn_a, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(target_a.clone(), live);
            p.observer_disconnected(&target_a, &turn_a, obs_gen, "SSH dropped".into(), cx);
            obs_gen
        });
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.error.clone()),
            Some("Could not reload thread history.".into())
        );

        fs::write(&file_a, running_json(&thread_a, &turn_a)).unwrap();
        let running_a = store.read_latest(&thread_a.id).unwrap();
        project.update(cx, |p, cx| {
            p.reconcile_saved_threads(vec![running_a.clone(), thread_b.clone()], cx);
            assert!(
                p.live[&target_a].observer_generation > old_gen,
                "reconcile must automatically replace disconnected observer"
            );
            assert!(
                p.error.is_none(),
                "automatic observer replacement must clear previous observer's reload_error, got {:?}",
                p.error
            );
        });
        cx.run_until_parked();

        // Case 2: Unrelated error (or another thread's reload_error) MUST stay visible when
        // Thread A's disconnected observer is automatically replaced!
        fs::write(&file_a, b"{").unwrap();
        fs::write(&file_b, b"{").unwrap();
        let old_gen_2 = project.update(cx, |p, cx| {
            p.reconnect_attempts.clear();
            let live_b = LiveTurn::fixture(&turn_b, "Run B");
            let gen_b = live_b.observer_generation;
            p.live.insert(target_b.clone(), live_b);
            p.observer_disconnected(&target_b, &turn_b, gen_b, "SSH dropped".into(), cx);

            let live_a = LiveTurn::fixture(&turn_a, "Run A");
            let gen_a = live_a.observer_generation;
            p.live.insert(target_a.clone(), live_a);
            p.observer_disconnected(&target_a, &turn_a, gen_a, "SSH dropped".into(), cx);
            gen_a
        });
        cx.run_until_parked();
        // Thread B set reload_error first, so Thread B owns it.
        assert_eq!(
            project.read_with(cx, |p, _| p.error.clone()),
            Some("Could not reload thread history.".into())
        );

        fs::write(&file_a, running_json(&thread_a, &turn_a)).unwrap();
        fs::write(&file_b, running_json(&thread_b, &turn_b)).unwrap();
        let running_a2 = store.read_latest(&thread_a.id).unwrap();
        let running_b2 = store.read_latest(&thread_b.id).unwrap();
        project.update(cx, |p, cx| {
            // Keep Thread B on manual_reconnect so Thread B's observer stays disconnected while
            // Thread A's observer is automatically replaced.
            p.live.get_mut(&target_b).unwrap().manual_reconnect = true;
            p.reconcile_saved_threads(vec![running_a2.clone(), running_b2], cx);
            assert!(p.live[&target_a].observer_generation > old_gen_2);
            assert_eq!(
                p.error.as_deref(),
                Some("Could not reload thread history."),
                "replacing Thread A's observer must preserve reload_error owned by Thread B"
            );
        });
        cx.run_until_parked();

        // Also check a non-reload unrelated error is preserved when Thread A replaces its observer.
        fs::write(&file_a, b"{").unwrap();
        let old_gen_3 = project.update(cx, |p, cx| {
            p.clear_error();
            p.reconnect_attempts.clear();
            p.live.remove(&target_b);
            let live_a = LiveTurn::fixture(&turn_a, "Run A");
            let gen_a = live_a.observer_generation;
            p.live.insert(target_a.clone(), live_a);
            p.observer_disconnected(&target_a, &turn_a, gen_a, "SSH dropped".into(), cx);
            gen_a
        });
        cx.run_until_parked();
        project.update(cx, |p, _| {
            p.set_error("Could not rename the thread.".into());
        });
        fs::write(&file_a, running_json(&thread_a, &turn_a)).unwrap();
        let running_a3 = store.read_latest(&thread_a.id).unwrap();
        project.update(cx, |p, cx| {
            p.reconcile_saved_threads(vec![running_a3, thread_b], cx);
            assert!(p.live[&target_a].observer_generation > old_gen_3);
            assert_eq!(
                p.error.as_deref(),
                Some("Could not rename the thread."),
                "replacing Thread A's observer must preserve unrelated error messages"
            );
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn accepted_list_confirming_finished_turn_invalidates_pending_reload_and_prevents_revert(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_a_id = uuid::Uuid::new_v4().to_string();
        let turn_b_id = uuid::Uuid::new_v4().to_string();
        let call_log = root.join("calls.log");

        let running_b_json = serde_json::json!({
            "id": thread_id,
            "title": "Race Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 10,
            "turns": [
                {
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                },
                {
                    "id": turn_b_id, "actor": "agent", "prompt": "B", "response": "",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
                }
            ]
        });
        let completed_b_json = serde_json::json!({
            "id": thread_id,
            "title": "Race Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 20,
            "turns": [
                {
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                },
                {
                    "id": turn_b_id, "actor": "agent", "prompt": "B", "response": "Completed B reply",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                }
            ]
        });
        let omitted_b_json = serde_json::json!({
            "id": thread_id,
            "title": "Race Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 5,
            "turns": [
                {
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                }
            ]
        });

        let helper = root.join("fake-delayed-liveness-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
with open({call_log:?}, "a") as f:
    f.write(op + "\n")
if op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({running:?})}}}}) + "\n")
elif op == "TurnLive":
    sys.stdout.write(json.dumps({{"ok": {{"value": False}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                call_log = call_log.display().to_string(),
                running = running_b_json.to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let running_b: AgentThread = serde_json::from_value(running_b_json).unwrap();
        let completed_b: AgentThread = serde_json::from_value(completed_b_json).unwrap();
        let omitted_b: AgentThread = serde_json::from_value(omitted_b_json).unwrap();
        let target = ThreadId(thread_id.clone());

        let (project, obs_gen) = {
            let mut obs_gen = 0;
            let project = cx.new(|cx| {
                let mut p = Project::with_threads(root.clone(), vec![running_b.clone()]);
                p.set_test_store(store);
                let live = LiveTurn::fixture(&turn_b_id, "B");
                obs_gen = live.observer_generation;
                p.live.insert(target.clone(), live);
                p.observer_disconnected(&target, &turn_b_id, obs_gen, "SSH dropped".into(), cx);
                assert!(p.has_pending_read(&thread_id, &turn_b_id, obs_gen));
                p
            });
            (project, obs_gen)
        };

        // First verify preservation: an accepted list omitting Turn B OR still reporting Turn B
        // Running MUST preserve BOTH the disconnected observer and its pending read!
        project.update(cx, |p, cx| {
            let tok_omitted = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(
                vec![omitted_b.clone()],
                &tok_omitted,
                cx,
            ));
            assert!(p.live.contains_key(&target));
            assert!(p.has_pending_read(&thread_id, &turn_b_id, obs_gen));

            let tok_running = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(
                vec![running_b.clone()],
                &tok_running,
                cx,
            ));
            assert!(p.live.contains_key(&target));
            assert!(p.has_pending_read(&thread_id, &turn_b_id, obs_gen));
        });

        // Now Turn B finishes on host and an accepted SSH list delivers completed B BEFORE
        // the pending reload_thread (Read=Running B + TurnLive=false) finishes:
        // MUST drop the observer AND invalidate the pending read immediately!
        project.update(cx, |p, cx| {
            let tok_complete = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(
                vec![completed_b.clone()],
                &tok_complete,
                cx,
            ));
            assert!(
                !p.live.contains_key(&target),
                "accepted list confirming Turn B finished must drop disconnected observer"
            );
            assert!(
                !p.has_pending_read(&thread_id, &turn_b_id, obs_gen),
                "accepted list confirming Turn B finished must invalidate matching pending_reads"
            );
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[1].status,
                TurnStatus::Complete
            );
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[1].response,
                "Completed B reply"
            );
        });

        // Now let the delayed reload_thread (Read=Running B, TurnLive=false) execute and deliver
        // its stale response: MUST NOT revert completed B back to Running!
        cx.run_until_parked();
        let calls = fs::read_to_string(&call_log).unwrap();
        assert!(calls.contains("Read"), "expected Read call, got: {calls}");
        assert!(
            calls.contains("TurnLive"),
            "expected TurnLive call, got: {calls}"
        );
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                !p.live.contains_key(&target),
                "delayed liveness=false callback must not recreate disconnected observer"
            );
            assert!(!p.has_pending_read_for_thread(&thread_id));
            let saved = p.thread(&thread_id).unwrap();
            assert_eq!(saved.turns[1].status, TurnStatus::Complete);
            assert_eq!(saved.turns[1].response, "Completed B reply");
        });

        // Case 2: Even if an accepted list had an older observer_generation token (so live was
        // preserved while self.threads already recorded completed B), the delayed reload_thread
        // returning (Running B, TurnLive=false) STILL must not revert completed B!
        project.update(cx, |p, cx| {
            let stale_obs_token = p.begin_list_refresh();
            let live2 = LiveTurn::fixture(&turn_b_id, "B");
            let obs_gen2 = live2.observer_generation;
            p.live.insert(target.clone(), live2);
            p.observer_disconnected(&target, &turn_b_id, obs_gen2, "SSH dropped".into(), cx);
            assert!(p.reconcile_saved_threads_with_token(
                vec![completed_b.clone()],
                &stale_obs_token,
                cx,
            ));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.live.contains_key(&target));
            let saved = p.thread(&thread_id).unwrap();
            assert_eq!(saved.turns[1].status, TurnStatus::Complete);
            assert_eq!(saved.turns[1].response, "Completed B reply");
        });
    }

    #[gpui_kit::test]
    fn pending_read_for_completed_turn_a_does_not_block_automatic_attachment_to_running_turn_b(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_a_id = uuid::Uuid::new_v4().to_string();
        let turn_b_id = uuid::Uuid::new_v4().to_string();
        let call_log = root.join("calls.log");
        let observed_log = root.join("observed_turns.log");
        let stop_observe = root.join("stop_observe");

        let only_a_complete_json = serde_json::json!({
            "id": thread_id,
            "title": "Follow-up Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 10,
            "turns": [
                {
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                }
            ]
        });
        let a_complete_b_running_json = serde_json::json!({
            "id": thread_id,
            "title": "Follow-up Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 20,
            "turns": [
                {
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                },
                {
                    "id": turn_b_id, "actor": "agent", "prompt": "B", "response": "",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
                }
            ]
        });

        let helper = root.join("fake-turn-a-b-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
with open({call_log:?}, "a") as f:
    f.write(op + "\n")
if op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({only_a:?})}}}}) + "\n")
    sys.stdout.flush()
elif op == "Observe":
    turn = agent_req["Observe"]["turn"]
    with open({observed:?}, "a") as f:
        f.write(turn + "\n")
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 1, "data": {{"Text": "Streaming B"}}}}) + "\n")
    sys.stdout.flush()
    from pathlib import Path
    deadline = time.time() + 10
    while not Path({stop_observe:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
    sys.stdout.flush()
"#,
                call_log = call_log.display().to_string(),
                only_a = only_a_complete_json.to_string(),
                observed = observed_log.display().to_string(),
                stop_observe = stop_observe.display().to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let only_a: AgentThread = serde_json::from_value(only_a_complete_json).unwrap();
        let a_complete_b_running: AgentThread =
            serde_json::from_value(a_complete_b_running_json).unwrap();
        let target = ThreadId(thread_id.clone());

        let (project, obs_a_gen) = {
            let mut obs_a_gen = 0;
            let project = cx.new(|cx| {
                let mut p = Project::with_threads(root.clone(), vec![only_a.clone()]);
                p.set_test_store(store);
                p.set_test_runtime(runtime);
                let live_a = LiveTurn::fixture(&turn_a_id, "A");
                obs_a_gen = live_a.observer_generation;
                p.live.insert(target.clone(), live_a);
                // Finish Turn A, launching its delayed reload_thread (still pending!).
                p.finish(&target, obs_a_gen, TurnStatus::Complete, cx);
                assert!(p.has_pending_read(&thread_id, &turn_a_id, obs_a_gen));
                p
            });
            (project, obs_a_gen)
        };

        // Accepted SSH list delivers completed Turn A AND running Turn B in ONE list
        // BEFORE Turn A's reload_thread finishes!
        // MUST prune Turn A's obsolete pending read BEFORE rejoin_host_turns and attach to B!
        let obs_b_gen = project.update(cx, |p, cx| {
            let tok = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(
                vec![a_complete_b_running.clone()],
                &tok,
                cx,
            ));
            assert!(
                !p.has_pending_read(&thread_id, &turn_a_id, obs_a_gen),
                "obsolete pending read for completed Turn A must be pruned before rejoin_host_turns"
            );
            let live_b = p
                .live
                .get(&target)
                .expect("rejoin_host_turns must automatically attach to running Turn B");
            assert_eq!(live_b.id.as_deref(), Some(turn_b_id.as_str()));
            assert_eq!(live_b.status, TurnStatus::Running);
            assert!(live_b.observer_generation > obs_a_gen);
            live_b.observer_generation
        });

        // Now let BOTH Turn A's delayed Read and Turn B's Observe run:
        // Turn A's delayed callback must be ignored, while Turn B attaches and streams!
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if observed_log.exists()
                && project.read_with(cx, |p, _| {
                    p.live
                        .get(&target)
                        .is_some_and(|l| l.text.contains("Streaming B"))
                })
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Turn B automatic attachment and streamed text"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(fs::read_to_string(&observed_log).unwrap().trim(), turn_b_id);
        let calls = fs::read_to_string(&call_log).unwrap();
        assert!(calls.contains("Read"), "expected delayed Read for Turn A");
        assert!(
            calls.contains("Observe"),
            "expected automatic Observe for Turn B"
        );
        cx.update(|cx| {
            let p = project.read(cx);
            let live_b = p
                .live
                .get(&target)
                .expect("Turn B observer must remain active");
            assert_eq!(live_b.id.as_deref(), Some(turn_b_id.as_str()));
            assert_eq!(live_b.observer_generation, obs_b_gen);
            assert_eq!(p.thread(&thread_id).unwrap().turns.len(), 2);
            assert_eq!(p.thread(&thread_id).unwrap().turns[1].id, turn_b_id);
        });
        fs::write(&stop_observe, "done").unwrap();
    }

    #[gpui_kit::test]
    fn delayed_create_fork_and_inline_acks_do_not_restore_threads_deleted_via_ssh_list(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt as _;
        use std::rc::Rc;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let created_id = uuid::Uuid::new_v4().to_string();
        let forked_id = uuid::Uuid::new_v4().to_string();
        let create_gate = root.join("release_create");
        let fork_gate = root.join("release_fork");
        let inline_gate = root.join("release_inline");
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };
        let helper = root.join("fake-ssh-deleted-create-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))

def wait_for(gate):
    deadline = time.time() + 10
    while not Path(gate).exists() and time.time() < deadline:
        time.sleep(0.01)

def make_row(tid, title, turns):
    return {{
        "id": tid,
        "title": title,
        "agent": {{"executable": "/usr/bin/false", "arguments": []}},
        "turns": turns,
        "session": None,
        "updated": 100,
    }}

if op == "Create":
    wait_for({create_gate:?})
    row = make_row({created_id:?}, "Created remotely deleted", [])
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Fork":
    wait_for({fork_gate:?})
    row = make_row({forked_id:?}, "Forked remotely deleted", [])
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Start":
    wait_for({inline_gate:?})
    turn = agent_req["Start"]["turn"]
    row = make_row(turn, "Inline remotely deleted", [{{
        "id": turn,
        "actor": "agent",
        "prompt": "Inline remotely deleted",
        "response": "",
        "activity": [],
        "links": [],
        "context": {{"attachments": []}},
        "inline": True,
        "status": "Running",
        "session": None,
    }}])
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "data": {{"Finished": "Complete"}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                create_gate = create_gate.display().to_string(),
                fork_gate = fork_gate.display().to_string(),
                inline_gate = inline_gate.display().to_string(),
                created_id = created_id,
                forked_id = forked_id,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(300.)),
            |_, _| gpui_kit::Empty,
        );
        let window_id = window.window_id();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            p.set_test_store(store);
            p.set_test_runtime(runtime);
            p
        });

        let created_events: Rc<RefCell<Vec<String>>> = Rc::default();
        let inline_events: Rc<RefCell<Vec<String>>> = Rc::default();
        let created_sub = created_events.clone();
        let inline_sub = inline_events.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&project, move |_, event, _| match event {
                ProjectEvent::Created { id, .. } => created_sub.borrow_mut().push(id.clone()),
                ProjectEvent::InlineSubmitted { id, error: None } => {
                    inline_sub.borrow_mut().push(id.clone());
                }
                _ => {}
            })
        });

        let make_row = |id: &str, title: &str| -> AgentThread {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "title": title,
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "turns": [],
                "session": null,
                "updated": 100
            }))
            .unwrap()
        };

        // 1. Delayed create ack after SSH list 1 shows thread and SSH list 2 omits it (deleted by another client).
        project.update(cx, |p, cx| {
            p.create(adapter.clone(), window_id, cx);
            let tok1 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(
                vec![make_row(&created_id, "Created remotely deleted")],
                &tok1,
                cx,
            ));
            assert!(p.thread(&created_id).is_some());
            let tok2 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![], &tok2, cx));
            assert!(p.thread(&created_id).is_none());
            assert!(p.is_thread_deleted(&created_id));
        });
        fs::write(&create_gate, "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while project.read_with(cx, |p, _| p.creating) {
            cx.run_until_parked();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&created_id).is_none(),
                "delayed create ack must NOT restore thread deleted via SSH list"
            );
        });
        assert!(created_events.borrow().is_empty());

        // 2. Delayed fork ack after SSH list 1 shows forked thread and SSH list 2 omits it.
        project.update(cx, |p, cx| {
            p.fork(
                ConversationFork {
                    thread: created_id.clone(),
                    through_turn: "turn-1".into(),
                    branch: "exp".into(),
                    agent: adapter.clone(),
                    confirm_provider_change: true,
                },
                window_id,
                cx,
            );
            let tok1 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(
                vec![make_row(&forked_id, "Forked remotely deleted")],
                &tok1,
                cx,
            ));
            assert!(p.thread(&forked_id).is_some());
            let tok2 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![], &tok2, cx));
            assert!(p.thread(&forked_id).is_none());
            assert!(p.is_thread_deleted(&forked_id));
        });
        fs::write(&fork_gate, "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while project.read_with(cx, |p, _| p.creating) {
            cx.run_until_parked();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&forked_id).is_none(),
                "delayed fork ack must NOT restore thread deleted via SSH list"
            );
        });
        assert!(created_events.borrow().is_empty());

        // 3. Delayed inline-create ack after SSH list 1 shows inline thread and SSH list 2 omits it.
        let inline_id = project.update(cx, |p, cx| {
            let id = p
                .start(
                    None,
                    adapter,
                    "Inline remotely deleted".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            let tok1 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(
                vec![make_row(&id, "Inline remotely deleted")],
                &tok1,
                cx,
            ));
            assert!(p.thread(&id).is_some());
            let tok2 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![], &tok2, cx));
            assert!(p.thread(&id).is_none());
            assert!(p.is_thread_deleted(&id));
            id
        });
        fs::write(&inline_gate, "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while project.read_with(cx, |p, _| p.live.contains_key(&ThreadId(inline_id.clone()))) {
            cx.run_until_parked();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&inline_id).is_none(),
                "delayed inline-create ack must NOT restore thread deleted via SSH list"
            );
            assert!(!p.live.contains_key(&ThreadId(inline_id.clone())));
        });
        assert!(inline_events.borrow().is_empty());
    }

    #[gpui_kit::test]
    fn delayed_history_reload_and_rename_ack_do_not_restore_remotely_deleted_thread(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reload_thread_id = uuid::Uuid::new_v4().to_string();
        let reload_turn_id = uuid::Uuid::new_v4().to_string();
        let unsaved_thread_id = uuid::Uuid::new_v4().to_string();
        let unsaved_turn_id = uuid::Uuid::new_v4().to_string();
        let rename_thread_id = uuid::Uuid::new_v4().to_string();
        let reload_gate = root.join("release_reload");
        let rename_gate = root.join("release_rename");
        let call_log = root.join("calls.log");

        let reload_row_json = serde_json::json!({
            "id": reload_thread_id,
            "title": "Reload Deleted Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 10,
            "turns": [{
                "id": reload_turn_id, "actor": "agent", "prompt": "Run", "response": "old reply",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            }]
        });
        let unsaved_row_json = serde_json::json!({
            "id": unsaved_thread_id,
            "title": "Unsaved Deleted Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 15,
            "turns": [{
                "id": unsaved_turn_id, "actor": "agent", "prompt": "Draft", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
            }]
        });
        let rename_row_json = serde_json::json!({
            "id": rename_thread_id,
            "title": "Original Title",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 20,
            "turns": []
        });
        let renamed_row_json = serde_json::json!({
            "id": rename_thread_id,
            "title": "Renamed Remotely Deleted",
            "title_custom": true,
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 25,
            "turns": []
        });

        let helper = root.join("fake-delayed-reload-rename-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))

def wait_for(gate):
    deadline = time.time() + 10
    while not Path(gate).exists() and time.time() < deadline:
        time.sleep(0.01)

with open({call_log:?}, "a") as f:
    f.write(op + "\n")

if op == "Read":
    wait_for({reload_gate:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({reload_row:?})}}}}) + "\n")
elif op == "Rename":
    wait_for({rename_gate:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({renamed_row:?})}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                call_log = call_log.display().to_string(),
                reload_gate = reload_gate.display().to_string(),
                rename_gate = rename_gate.display().to_string(),
                reload_row = reload_row_json.to_string(),
                renamed_row = renamed_row_json.to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let reload_row: AgentThread = serde_json::from_value(reload_row_json).unwrap();
        let unsaved_row: AgentThread = serde_json::from_value(unsaved_row_json).unwrap();
        let rename_row: AgentThread = serde_json::from_value(rename_row_json).unwrap();
        let reload_target = ThreadId(reload_thread_id.clone());
        let unsaved_target = ThreadId(unsaved_thread_id.clone());
        let rename_target = ThreadId(rename_thread_id.clone());

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![reload_row.clone(), unsaved_row.clone(), rename_row.clone()],
            );
            p.set_test_store(store);

            // Disconnected observer starts delayed reload_thread on reload_thread_id.
            let live = LiveTurn::fixture(&reload_turn_id, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(reload_target.clone(), live);
            p.observer_disconnected(
                &reload_target,
                &reload_turn_id,
                obs_gen,
                "SSH dropped".into(),
                cx,
            );
            assert!(p.has_pending_read(&reload_thread_id, &reload_turn_id, obs_gen));

            // Thread with an unsaved live reply that will also be deleted remotely.
            let mut unsaved_live = LiveTurn::fixture(&unsaved_turn_id, "Draft");
            unsaved_live.status = TurnStatus::Complete;
            unsaved_live.text = "keep my unsaved reply".into();
            unsaved_live.unsaved = true;
            p.live.insert(unsaved_target.clone(), unsaved_live);

            // Start delayed rename on rename_thread_id.
            p.change_thread(
                rename_target.clone(),
                ThreadChange::Rename("Renamed Remotely Deleted".into()),
                cx,
            );
            assert!(p.pending_changes.contains(&rename_target));
            p
        });

        // All three threads are deleted remotely; an accepted complete list omits them!
        project.update(cx, |p, cx| {
            let tok = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![], &tok, cx));
            assert!(p.thread(&reload_thread_id).is_none());
            assert!(p.thread(&unsaved_thread_id).is_none());
            assert!(p.thread(&rename_thread_id).is_none());
            assert!(
                !p.live.contains_key(&reload_target),
                "confirmed remote removal must drop saved observer even with pending reload"
            );
            assert!(
                !p.has_pending_read_for_thread(&reload_thread_id),
                "confirmed remote removal must invalidate matching pending_reads"
            );
            assert!(
                !p.live.contains_key(&unsaved_target),
                "confirmed remote removal must remove live observer while preserving unsaved reply"
            );
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["keep my unsaved reply"]);
            assert!(p.is_thread_deleted(&reload_thread_id));
            assert!(p.is_thread_deleted(&rename_thread_id));
        });

        // Release BOTH delayed reload and delayed rename ack!
        fs::write(&reload_gate, "go").unwrap();
        fs::write(&rename_gate, "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let calls = fs::read_to_string(&call_log).unwrap_or_default();
            let rename_done =
                project.read_with(cx, |p, _| !p.pending_changes.contains(&rename_target));
            let ops_done = project.read_with(cx, |p, _| p.active_operation_generations.is_empty());
            if calls.contains("Read") && calls.contains("Rename") && rename_done && ops_done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for delayed reload and rename callbacks"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&reload_thread_id).is_none(),
                "delayed history reload MUST NOT restore remotely deleted thread"
            );
            assert!(
                p.thread(&rename_thread_id).is_none(),
                "delayed rename ack MUST NOT restore remotely deleted thread"
            );
            assert!(!p.live.contains_key(&reload_target));
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["keep my unsaved reply"]);
        });
    }

    #[gpui_kit::test]
    fn history_reload_for_finished_turn_a_removes_a_and_attaches_to_newer_running_turn_b(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_a_id = uuid::Uuid::new_v4().to_string();
        let turn_b_id = uuid::Uuid::new_v4().to_string();
        let observed_log = root.join("observed.log");
        let stop_observe = root.join("stop_observe");

        let only_a_running_json = serde_json::json!({
            "id": thread_id,
            "title": "Concurrent Turn B Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 10,
            "turns": [{
                "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
            }]
        });
        let a_complete_b_running_json = serde_json::json!({
            "id": thread_id,
            "title": "Concurrent Turn B Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 20,
            "turns": [
                {
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                },
                {
                    "id": turn_b_id, "actor": "agent", "prompt": "B", "response": "",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
                }
            ]
        });

        let helper = root.join("fake-reload-a-finds-b-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({a_and_b:?})}}}}) + "\n")
    sys.stdout.flush()
elif op == "Observe":
    turn = agent_req["Observe"]["turn"]
    with open({observed:?}, "a") as f:
        f.write(turn + "\n")
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 1, "data": {{"Text": "Live B output"}}}}) + "\n")
    sys.stdout.flush()
    deadline = time.time() + 10
    while not Path({stop_observe:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
    sys.stdout.flush()
"#,
                a_and_b = a_complete_b_running_json.to_string(),
                observed = observed_log.display().to_string(),
                stop_observe = stop_observe.display().to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let only_a_running: AgentThread = serde_json::from_value(only_a_running_json).unwrap();
        let target = ThreadId(thread_id.clone());

        let (project, obs_a_gen) = {
            let mut obs_a_gen = 0;
            let project = cx.new(|cx| {
                let mut p = Project::with_threads(root.clone(), vec![only_a_running]);
                p.set_test_store(store);
                p.set_test_runtime(runtime);
                let mut live_a = LiveTurn::fixture(&turn_a_id, "A");
                live_a.text = "Reply A".into();
                obs_a_gen = live_a.observer_generation;
                p.live.insert(target.clone(), live_a);
                // Finish Turn A; before its reload_thread returns, another client started Turn B!
                p.finish(&target, obs_a_gen, TurnStatus::Complete, cx);
                p
            });
            (project, obs_a_gen)
        };

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if observed_log.exists()
                && project.read_with(cx, |p, _| {
                    p.live.get(&target).is_some_and(|l| {
                        l.id.as_deref() == Some(turn_b_id.as_str())
                            && l.text.contains("Live B output")
                    })
                })
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for reload of Turn A to attach automatically to running Turn B"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(fs::read_to_string(&observed_log).unwrap().trim(), turn_b_id);
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p
                .live
                .get(&target)
                .expect("must have attached to running Turn B");
            assert_eq!(
                live.id.as_deref(),
                Some(turn_b_id.as_str()),
                "Turn A's completed observer must be replaced by Turn B (never showing A twice)"
            );
            assert!(live.observer_generation > obs_a_gen);
            assert_eq!(live.status, TurnStatus::Running);
            let saved = p.thread(&thread_id).unwrap();
            assert_eq!(saved.turns.len(), 2);
            assert_eq!(saved.turns[0].id, turn_a_id);
            assert_eq!(saved.turns[0].status, TurnStatus::Complete);
            assert_eq!(saved.turns[1].id, turn_b_id);
            assert_eq!(saved.turns[1].status, TurnStatus::Running);
            assert!(p.error.is_none());
        });
        fs::write(&stop_observe, "done").unwrap();
    }

    #[gpui_kit::test]
    fn failed_history_reload_after_accepted_list_confirmed_completion_unblocks_thread(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let unsaved_thread_id = uuid::Uuid::new_v4().to_string();
        let unsaved_turn_id = uuid::Uuid::new_v4().to_string();
        let read_gate = root.join("release_failed_read");

        let running_row: AgentThread = serde_json::from_value(serde_json::json!({
            "id": thread_id,
            "title": "Reload Err Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 10,
            "turns": [{
                "id": turn_id, "actor": "agent", "prompt": "Run", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
            }]
        }))
        .unwrap();
        let completed_row: AgentThread = serde_json::from_value(serde_json::json!({
            "id": thread_id,
            "title": "Reload Err Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 20,
            "turns": [{
                "id": turn_id, "actor": "agent", "prompt": "Run", "response": "Completed on host",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            }]
        }))
        .unwrap();
        let unsaved_running_row: AgentThread = serde_json::from_value(serde_json::json!({
            "id": unsaved_thread_id,
            "title": "Unsaved Reload Err Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 10,
            "turns": [{
                "id": unsaved_turn_id, "actor": "agent", "prompt": "Save me", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
            }]
        }))
        .unwrap();
        let unsaved_failed_row: AgentThread = serde_json::from_value(serde_json::json!({
            "id": unsaved_thread_id,
            "title": "Unsaved Reload Err Thread",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 20,
            "turns": [{
                "id": unsaved_turn_id, "actor": "agent", "prompt": "Save me", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] },
                "status": { "Failed": "interrupted" }
            }]
        }))
        .unwrap();

        let helper = root.join("fake-failing-reload-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
deadline = time.time() + 10
while not Path({read_gate:?}).exists() and time.time() < deadline:
    time.sleep(0.01)
sys.stdout.write(json.dumps({{"error": "transient ssh read failure"}}) + "\n")
sys.stdout.flush()
"#,
                read_gate = read_gate.display().to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target = ThreadId(thread_id.clone());
        let unsaved_target = ThreadId(unsaved_thread_id.clone());

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![running_row.clone(), unsaved_running_row.clone()],
            );
            p.set_test_store(store);

            // Capture an accepted list token BEFORE attaching the disconnected observers
            // so the list confirms completion in `self.threads` while the in-flight reload
            // callback still runs for the newer observer generation!
            let token = p.begin_list_refresh();

            let live = LiveTurn::fixture(&turn_id, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, obs_gen, "SSH dropped".into(), cx);
            assert!(p.busy(&target));

            let mut unsaved_live = LiveTurn::fixture(&unsaved_turn_id, "Save me");
            let unsaved_obs_gen = unsaved_live.observer_generation;
            unsaved_live.text = "unsaved text preserved on err".into();
            unsaved_live.unsaved = true;
            p.live.insert(unsaved_target.clone(), unsaved_live);
            p.observer_disconnected(
                &unsaved_target,
                &unsaved_turn_id,
                unsaved_obs_gen,
                "SSH dropped".into(),
                cx,
            );

            // Accepted list confirms BOTH turns terminal BEFORE the failing reloads return.
            assert!(p.reconcile_saved_threads_with_token(
                vec![completed_row.clone(), unsaved_failed_row.clone()],
                &token,
                cx,
            ));
            p
        });

        // Release both failing reload_thread requests (returning Err).
        fs::write(&read_gate, "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !project.read_with(cx, |p, _| p.active_operation_generations.is_empty()) {
            cx.run_until_parked();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.run_until_parked();

        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                !p.live.contains_key(&target),
                "failed reload after accepted completion must remove disconnected observer"
            );
            assert!(
                !p.busy(&target),
                "failed reload after accepted completion must NOT leave thread busy"
            );
            assert!(
                !p.reconnect_attempts
                    .contains_key(&(thread_id.clone(), turn_id.clone()))
            );
            assert!(p.error.is_none(), "unexpected error: {:?}", p.error);

            // Unsaved reply with conflicting accepted terminal status must unblock the thread
            // while preserving the unsaved reply separately in `unsaved_replies`.
            assert!(!p.live.contains_key(&unsaved_target));
            assert!(!p.busy(&unsaved_target));
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["unsaved text preserved on err"]
            );
        });
    }

    #[gpui_kit::test]
    fn deleted_thread_ids_never_evicts_records_needed_by_inflight_operations_past_256_cap(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt as _;
        use std::rc::Rc;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let created_id = uuid::Uuid::new_v4().to_string();
        let create_gate = root.join("release_create_256");
        let adapter = AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        };

        let helper = root.join("fake-delayed-create-cap-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
deadline = time.time() + 10
while not Path({create_gate:?}).exists() and time.time() < deadline:
    time.sleep(0.01)
row = {{
    "id": {created_id:?},
    "title": "Deleted While 260 More Deleted",
    "agent": {{"executable": "/usr/bin/false", "arguments": []}},
    "turns": [],
    "session": None,
    "updated": 100,
}}
sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
sys.stdout.flush()
"#,
                create_gate = create_gate.display().to_string(),
                created_id = created_id,
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(300.)),
            |_, _| gpui_kit::Empty,
        );
        let window_id = window.window_id();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            p.set_test_store(store);
            p
        });

        let created_events: Rc<RefCell<Vec<String>>> = Rc::default();
        let created_sub = created_events.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&project, move |_, event, _| {
                if let ProjectEvent::Created { id, .. } = event {
                    created_sub.borrow_mut().push(id.clone());
                }
            })
        });

        let make_row = |id: &str| -> AgentThread {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "title": id,
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "turns": [],
                "session": null,
                "updated": 100
            }))
            .unwrap()
        };

        project.update(cx, |p, cx| {
            // Start delayed create operation -> pins deletion records >= start_generation.
            p.create(adapter, window_id, cx);
            assert_eq!(p.active_operation_generations.len(), 1);

            // Thread appears in SSH list and is then deleted remotely.
            let tok1 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![make_row(&created_id)], &tok1, cx));
            let tok2 = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![], &tok2, cx));
            assert!(p.is_thread_deleted(&created_id));

            // Record >256 additional deletions while the create ack is still in flight!
            for i in 0..(MAX_DELETED_THREAD_IDS + 10) {
                let extra_id = format!("extra-deleted-{i}");
                p.apply_test_delete(&extra_id, cx);
            }
            assert!(
                p.deleted_thread_ids.len() > MAX_DELETED_THREAD_IDS,
                "active in-flight operation must prevent evicting deletion records >= min_active_start_generation"
            );
            assert!(
                p.is_thread_deleted(&created_id),
                "first deletion record must NOT be evicted while create ack is still pending"
            );
        });

        // Release delayed create ack: MUST NOT restore or select the deleted thread,
        // and MUST prune expired deletion records back to <= MAX_DELETED_THREAD_IDS!
        fs::write(&create_gate, "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while project.read_with(cx, |p, _| p.creating) {
            cx.run_until_parked();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&created_id).is_none(),
                "delayed create ack must NOT restore deleted thread after >256 other deletions"
            );
            assert!(p.active_operation_generations.is_empty());
            assert!(
                p.deleted_thread_ids.len() <= MAX_DELETED_THREAD_IDS,
                "expired deletion records must be pruned once no active operation depends on them (len={})",
                p.deleted_thread_ids.len()
            );
        });
        assert!(
            created_events.borrow().is_empty(),
            "delayed create ack for deleted thread must NOT emit Created selection event"
        );
    }

    #[gpui_kit::test]
    fn delayed_rename_ack_on_remotely_deleted_thread_preserves_retained_unsaved_reply(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let rename_gate = root.join("release_same_thread_rename");
        let call_log = root.join("same_thread_calls.log");

        let initial_row_json = serde_json::json!({
            "id": thread_id,
            "title": "Thread A",
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 10,
            "turns": [{
                "id": turn_id, "actor": "agent", "prompt": "Draft", "response": "",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
            }]
        });
        let recovered_and_renamed_json = serde_json::json!({
            "id": thread_id,
            "title": "Thread A Renamed",
            "title_custom": true,
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": 25,
            "turns": [{
                "id": turn_id, "actor": "agent", "prompt": "Draft", "response": "keep my unsaved reply",
                "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
            }]
        });

        let helper = root.join("fake-same-thread-rename-helper");
        fs::write(
            &helper,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
with open({call_log:?}, "a") as f:
    f.write(op + "\n")

if op == "RecoverReply":
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({renamed_row:?})}}}}) + "\n")
elif op == "Rename":
    deadline = time.time() + 10
    while not Path({rename_gate:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({renamed_row:?})}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                call_log = call_log.display().to_string(),
                rename_gate = rename_gate.display().to_string(),
                renamed_row = recovered_and_renamed_json.to_string(),
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let initial_row: AgentThread = serde_json::from_value(initial_row_json).unwrap();
        let target = ThreadId(thread_id.clone());

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![initial_row]);
            p.set_test_store(store);

            // Retain an unsaved completed reply on Thread A, then start rename on the SAME Thread A.
            let mut unsaved_live = LiveTurn::fixture(&turn_id, "Draft");
            unsaved_live.status = TurnStatus::Complete;
            unsaved_live.text = "keep my unsaved reply".into();
            unsaved_live.unsaved = true;
            p.live.insert(target.clone(), unsaved_live);
            p.retain_unsaved(&target);

            p.change_thread(
                target.clone(),
                ThreadChange::Rename("Thread A Renamed".into()),
                cx,
            );
            assert!(p.pending_changes.contains(&target));
            p
        });

        // Thread A is deleted remotely and an accepted complete list omits Thread A
        // before the rename callback delivers its response, preserving the retained
        // unsaved reply locally.
        project.update(cx, |p, cx| {
            let tok = p.begin_list_refresh();
            assert!(p.reconcile_saved_threads_with_token(vec![], &tok, cx));
            assert!(p.thread(&thread_id).is_none());
            assert!(!p.live.contains_key(&target));
            assert!(p.is_thread_deleted(&thread_id));
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["keep my unsaved reply"]);
        });

        // Delayed rename ack arrives containing the recovered reply: MUST reject the entire
        // delayed rename response BEFORE confirming/removing the preserved unsaved reply!
        fs::write(&rename_gate, "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let calls = fs::read_to_string(&call_log).unwrap_or_default();
            let done = project.read_with(cx, |p, _| {
                !p.pending_changes.contains(&target) && p.active_operation_generations.is_empty()
            });
            if calls.contains("RecoverReply") && calls.contains("Rename") && done {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        cx.update(|cx| {
            let p = project.read(cx);
            assert!(
                p.thread(&thread_id).is_none(),
                "delayed rename ack must NOT restore remotely deleted Thread A"
            );
            assert!(
                p.has_unsaved_hosted_replies(),
                "delayed rename ack on deleted Thread A must NOT discard preserved unsaved reply"
            );
            assert_eq!(p.unsaved_hosted_replies(), vec!["keep my unsaved reply"]);
        });
    }

    #[gpui_kit::test]
    fn older_complete_list_and_history_reload_discover_newer_running_turn_b_in_both_orders(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();

        for list_arrives_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let thread_id = uuid::Uuid::new_v4().to_string();
            let turn_a_id = uuid::Uuid::new_v4().to_string();
            let turn_b_id = uuid::Uuid::new_v4().to_string();
            let reload_gate = root.join("release_reload");
            let observed_log = root.join("observed.log");
            let list_count = root.join("list_count.txt");
            let stop_observe = root.join("stop_observe");

            let only_a_running_json = serde_json::json!({
                "id": thread_id,
                "title": "Both Orders Thread",
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "updated": 10,
                "turns": [{
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
                }]
            });
            let only_a_complete_json = serde_json::json!({
                "id": thread_id,
                "title": "Both Orders Thread",
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "updated": 15,
                "turns": [{
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                }]
            });
            let a_complete_b_running_json = serde_json::json!({
                "id": thread_id,
                "title": "Both Orders Thread",
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "updated": 20,
                "turns": [
                    {
                        "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                        "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                    },
                    {
                        "id": turn_b_id, "actor": "agent", "prompt": "B", "response": "",
                        "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
                    }
                ]
            });

            let helper = root.join("fake-both-orders-helper");
            fs::write(
                &helper,
                format!(
                    r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))

if op == "Read":
    deadline = time.time() + 10
    while not Path({reload_gate:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({a_and_b:?})}}}}) + "\n")
    sys.stdout.flush()
elif op == "ListReadOnly":
    counter = Path({list_count:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({a_and_b:?})]}}}}) + "\n")
    sys.stdout.flush()
elif op == "Observe":
    turn = agent_req["Observe"]["turn"]
    with open({observed:?}, "a") as f:
        f.write(turn + "\n")
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 1, "data": {{"Text": "Live B output"}}}}) + "\n")
    sys.stdout.flush()
    deadline = time.time() + 10
    while not Path({stop_observe:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
    sys.stdout.flush()
"#,
                    reload_gate = reload_gate.display().to_string(),
                    list_count = list_count.display().to_string(),
                    a_and_b = a_complete_b_running_json.to_string(),
                    observed = observed_log.display().to_string(),
                    stop_observe = stop_observe.display().to_string(),
                ),
            )
            .unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

            let store = ThreadStore::open_hosted(&root, &helper).unwrap();
            let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
            let only_a_running: AgentThread = serde_json::from_value(only_a_running_json).unwrap();
            let only_a_complete: AgentThread =
                serde_json::from_value(only_a_complete_json).unwrap();
            let target = ThreadId(thread_id.clone());

            let (project, older_list_token, obs_a_gen) = {
                let mut token = None;
                let mut obs_a_gen = 0;
                let project = cx.new(|cx| {
                    let mut p = Project::with_threads(root.clone(), vec![only_a_running]);
                    p.set_test_store(store);
                    p.set_test_runtime(runtime);
                    let mut live_a = LiveTurn::fixture(&turn_a_id, "A");
                    live_a.text = "Reply A".into();
                    obs_a_gen = live_a.observer_generation;
                    p.live.insert(target.clone(), live_a);
                    // Finish Turn A -> starts gated reload_thread that will read [A(Complete), B(Running)].
                    p.finish(&target, obs_a_gen, TurnStatus::Complete, cx);
                    assert!(p.has_pending_read(&thread_id, &turn_a_id, obs_a_gen));
                    // Capture complete list token while A's observer is still present.
                    token = Some(p.begin_list_refresh());
                    p
                });
                (project, token.unwrap(), obs_a_gen)
            };

            if list_arrives_first {
                // Order 1 (P2.6): Older complete list [A(Complete)] applies FIRST, removing A's
                // observer and invalidating its pending read. Then reload_thread returns
                // [A(Complete), B(Running)] -> must trigger fresh read-only refresh so B attaches!
                project.update(cx, |p, cx| {
                    assert!(p.reconcile_saved_threads_with_token(
                        vec![only_a_complete.clone()],
                        &older_list_token,
                        cx,
                    ));
                    assert!(!p.live.contains_key(&target));
                    assert!(!p.has_pending_read(&thread_id, &turn_a_id, obs_a_gen));
                });
                fs::write(&reload_gate, "go").unwrap();
            } else {
                // Order 2: reload_thread applies FIRST (discovering & attaching to B), then the
                // older complete list [A(Complete)] arrives -> must be rejected as stale while
                // keeping B visible and attached!
                fs::write(&reload_gate, "go").unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    cx.run_until_parked();
                    if project.read_with(cx, |p, _| {
                        p.thread(&thread_id).is_some_and(|t| t.turns.len() == 2)
                            && p.live
                                .get(&target)
                                .is_some_and(|l| l.id.as_deref() == Some(turn_b_id.as_str()))
                    }) {
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                }
                project.update(cx, |p, cx| {
                    assert!(
                        !p.reconcile_saved_threads_with_token(
                            vec![only_a_complete.clone()],
                            &older_list_token,
                            cx,
                        ),
                        "older complete list arriving after reload must be rejected"
                    );
                });
            }

            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                cx.run_until_parked();
                if observed_log.exists()
                    && list_count.exists()
                    && project.read_with(cx, |p, _| {
                        p.thread(&thread_id).is_some_and(|t| t.turns.len() == 2)
                            && p.live.get(&target).is_some_and(|l| {
                                l.id.as_deref() == Some(turn_b_id.as_str())
                                    && l.text.contains("Live B output")
                            })
                    })
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for running Turn B to appear and attach (list_arrives_first={list_arrives_first})"
                );
                std::thread::sleep(Duration::from_millis(10));
            }

            cx.update(|cx| {
                let p = project.read(cx);
                let saved = p.thread(&thread_id).unwrap();
                assert_eq!(saved.turns.len(), 2);
                assert_eq!(saved.turns[0].id, turn_a_id);
                assert_eq!(saved.turns[0].status, TurnStatus::Complete);
                assert_eq!(saved.turns[1].id, turn_b_id);
                assert_eq!(saved.turns[1].status, TurnStatus::Running);
                let live = p
                    .live
                    .get(&target)
                    .expect("running Turn B must be attached");
                assert_eq!(live.id.as_deref(), Some(turn_b_id.as_str()));
                assert_eq!(live.status, TurnStatus::Running);
                assert!(live.observer_generation > obs_a_gen);
                assert!(live.text.contains("Live B output"));
                assert!(p.error.is_none());
            });
            fs::write(&stop_observe, "done").unwrap();
        }

        // Preservation checks: an invalidated reload_thread containing newer turns MUST NOT
        // schedule a refresh when the thread was deleted OR when a replacement observer is active.
        for replacement_observer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let thread_id = uuid::Uuid::new_v4().to_string();
            let turn_a_id = uuid::Uuid::new_v4().to_string();
            let turn_b_id = uuid::Uuid::new_v4().to_string();
            let reload_gate = root.join("release_guard_reload");
            let list_count = root.join("guard_list_count.txt");

            let only_a_running: AgentThread = serde_json::from_value(serde_json::json!({
                "id": thread_id,
                "title": "Guard Thread",
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "updated": 10,
                "turns": [{
                    "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "",
                    "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
                }]
            }))
            .unwrap();
            let a_complete_b_running_json = serde_json::json!({
                "id": thread_id,
                "title": "Guard Thread",
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "updated": 20,
                "turns": [
                    {
                        "id": turn_a_id, "actor": "agent", "prompt": "A", "response": "Reply A",
                        "activity": [], "links": [], "context": { "attachments": [] }, "status": "Complete"
                    },
                    {
                        "id": turn_b_id, "actor": "agent", "prompt": "B", "response": "",
                        "activity": [], "links": [], "context": { "attachments": [] }, "status": "Running"
                    }
                ]
            });

            let helper = root.join("fake-guard-helper");
            fs::write(
                &helper,
                format!(
                    r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))

if op == "Read":
    deadline = time.time() + 10
    while not Path({reload_gate:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({a_and_b:?})}}}}) + "\n")
elif op == "ListReadOnly":
    counter = Path({list_count:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({a_and_b:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                    reload_gate = reload_gate.display().to_string(),
                    list_count = list_count.display().to_string(),
                    a_and_b = a_complete_b_running_json.to_string(),
                ),
            )
            .unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

            let store = ThreadStore::open_hosted(&root, &helper).unwrap();
            let target = ThreadId(thread_id.clone());

            let project = cx.new(|cx| {
                let mut p = Project::with_threads(root.clone(), vec![only_a_running]);
                p.set_test_store(store);
                let live_a = LiveTurn::fixture(&turn_a_id, "A");
                let obs_a_gen = live_a.observer_generation;
                p.live.insert(target.clone(), live_a);
                p.finish(&target, obs_a_gen, TurnStatus::Complete, cx);
                if replacement_observer {
                    // Attach a replacement observer (superseding pending reads for obs_a_gen).
                    p.clear_pending_reads_for_thread(&thread_id);
                    let replacement = LiveTurn::fixture(&turn_b_id, "B");
                    assert!(replacement.observer_generation > obs_a_gen);
                    p.live.insert(target.clone(), replacement);
                } else {
                    // Delete the thread remotely via complete list.
                    let tok = p.begin_list_refresh();
                    assert!(p.reconcile_saved_threads_with_token(vec![], &tok, cx));
                }
                p
            });

            fs::write(&reload_gate, "go").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !project.read_with(cx, |p, _| p.active_operation_generations.is_empty()) {
                cx.run_until_parked();
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            cx.run_until_parked();

            assert!(
                !list_count.exists(),
                "invalidated reload must NOT trigger ListReadOnly when replacement_observer={replacement_observer}"
            );
            if !replacement_observer {
                cx.update(|cx| {
                    assert!(project.read(cx).thread(&thread_id).is_none());
                });
            }
        }
    }

    #[gpui_kit::test]
    fn combined_refresh_and_delayed_recovery_preserve_unsaved_reply_of_remotely_deleted_thread(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.executor().allow_parking();

        let make_row = |tid: &str, uid: &str, status: &str, resp: &str, updated: u128| {
            serde_json::json!({
                "id": tid,
                "title": tid,
                "agent": { "executable": "/usr/bin/false", "arguments": [] },
                "updated": updated,
                "turns": [{
                    "id": uid,
                    "actor": "agent",
                    "prompt": "Ask",
                    "response": resp,
                    "activity": [],
                    "links": [],
                    "context": { "attachments": [] },
                    "status": status
                }]
            })
        };

        // Case 1: Combined SSH refresh where host saves Thread A (and unaffected Thread B),
        // then another client deletes Thread A remotely BEFORE `list_readonly()` returns `[B]`.
        // Thread A's retained unsaved reply MUST stay intact (not discarded before deletion is
        // processed), while unaffected Thread B's unsaved reply IS confirmed and cleared!
        {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let thread_a = uuid::Uuid::new_v4().to_string();
            let turn_a = uuid::Uuid::new_v4().to_string();
            let thread_b = uuid::Uuid::new_v4().to_string();
            let turn_b = uuid::Uuid::new_v4().to_string();
            let running_a_json = make_row(&thread_a, &turn_a, "Running", "", 1);
            let saved_a_json = make_row(&thread_a, &turn_a, "Complete", "Unsaved A", 2);
            let running_b_json = make_row(&thread_b, &turn_b, "Running", "", 1);
            let saved_b_json = make_row(&thread_b, &turn_b, "Complete", "Unsaved B", 2);

            let helper = root.join("fake-combined-remote-delete-helper");
            fs::write(
                &helper,
                format!(
                    r#"#!/usr/bin/env python3
import json, sys

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "RecoverReply":
    tid = agent_req["RecoverReply"]["reply"]["thread_id"]
    row = json.loads({saved_a:?}) if tid == {thread_a:?} else json.loads({saved_b:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "ListReadOnly":
    # Another client deleted Thread A after RecoverReply succeeded and before ListReadOnly ran.
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({saved_b:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                    thread_a = thread_a,
                    saved_a = saved_a_json.to_string(),
                    saved_b = saved_b_json.to_string(),
                ),
            )
            .unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

            let store = ThreadStore::open_hosted(&root, &helper).unwrap();
            let target_a = ThreadId(thread_a.clone());
            let target_b = ThreadId(thread_b.clone());
            let project = cx.new(|_| {
                let mut p = Project::with_threads(
                    root.clone(),
                    vec![
                        serde_json::from_value(running_a_json).unwrap(),
                        serde_json::from_value(running_b_json).unwrap(),
                    ],
                );
                p.set_test_store(store);
                p.set_test_remote(SshConnection {
                    destination: "user@remote".into(),
                    executable: PathBuf::from("/usr/bin/false"),
                });
                for (target, uid, text) in [
                    (&target_a, &turn_a, "Unsaved A"),
                    (&target_b, &turn_b, "Unsaved B"),
                ] {
                    let mut live = LiveTurn::fixture(uid, "Ask");
                    live.status = TurnStatus::Complete;
                    live.text = text.into();
                    live.unsaved = true;
                    p.live.insert(target.clone(), live);
                }
                p.set_error(
                    crate::agent_runtime::HistoryWarning::SaveReply
                        .message()
                        .into(),
                );
                p
            });

            project.update(cx, |p, cx| p.refresh_remote(cx));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while project.read_with(cx, |p, _| {
                p.refreshing_remote || !p.active_operation_generations.is_empty()
            }) {
                cx.run_until_parked();
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            cx.run_until_parked();

            cx.update(|cx| {
                let p = project.read(cx);
                assert!(p.thread(&thread_a).is_none());
                assert!(p.is_thread_deleted(&thread_a));
                assert!(!p.live.contains_key(&target_a));
                assert_eq!(
                    p.thread(&thread_b).unwrap().turns[0].response,
                    "Unsaved B",
                    "unaffected Thread B must still update cleanly"
                );
                assert!(
                    !p.live.contains_key(&target_b),
                    "unaffected Thread B must be confirmed and removed from live"
                );
                assert!(
                    p.has_unsaved_hosted_replies(),
                    "remotely deleted Thread A must keep its retained unsaved reply"
                );
                assert_eq!(p.unsaved_hosted_replies(), vec!["Unsaved A"]);
                assert_eq!(
                    p.error.as_deref(),
                    Some(crate::agent_runtime::HistoryWarning::SaveReply.message())
                );
            });
        }

        // Case 2: Combined refresh where ONLY Thread A exists, host saves A, another client
        // deletes A before list returns `[]` -> retained unsaved reply MUST survive!
        // Also test a stale combined refresh (where A was in both `recovered` and `threads`)
        // arriving AFTER an accepted remote-deletion list already deleted A.
        {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let thread_a = uuid::Uuid::new_v4().to_string();
            let turn_a = uuid::Uuid::new_v4().to_string();
            let thread_b = uuid::Uuid::new_v4().to_string();
            let turn_b = uuid::Uuid::new_v4().to_string();
            let running_a: AgentThread =
                serde_json::from_value(make_row(&thread_a, &turn_a, "Running", "", 1)).unwrap();
            let saved_a: AgentThread = serde_json::from_value(make_row(
                &thread_a,
                &turn_a,
                "Complete",
                "Last local copy A",
                2,
            ))
            .unwrap();
            let running_b: AgentThread =
                serde_json::from_value(make_row(&thread_b, &turn_b, "Running", "", 1)).unwrap();
            let saved_b: AgentThread =
                serde_json::from_value(make_row(&thread_b, &turn_b, "Complete", "Unaffected B", 2))
                    .unwrap();
            let target_a = ThreadId(thread_a.clone());
            let target_b = ThreadId(thread_b.clone());

            let project = cx.new(|_| {
                let mut p =
                    Project::with_threads(root.clone(), vec![running_a.clone(), running_b.clone()]);
                for (target, uid, text) in [
                    (&target_a, &turn_a, "Last local copy A"),
                    (&target_b, &turn_b, "Unaffected B"),
                ] {
                    let mut live = LiveTurn::fixture(uid, "Ask");
                    live.status = TurnStatus::Complete;
                    live.text = text.into();
                    live.unsaved = true;
                    p.live.insert(target.clone(), live);
                }
                p.set_error(
                    crate::agent_runtime::HistoryWarning::SaveReply
                        .message()
                        .into(),
                );
                p
            });

            project.update(cx, |p, cx| {
                let stale_combined_tok = p.begin_list_refresh();
                let newer_delete_tok = p.begin_list_refresh();

                // Newer complete list omits Thread A (remote delete) while keeping Thread B running.
                assert!(p.reconcile_saved_threads_with_token(
                    vec![running_b.clone()],
                    &newer_delete_tok,
                    cx,
                ));
                assert!(p.thread(&thread_a).is_none());
                assert!(p.is_thread_deleted(&thread_a));
                assert_eq!(p.unsaved_hosted_replies().len(), 2);

                // Older combined refresh arrives containing BOTH A and B in `recovered` and `threads`:
                // MUST NOT confirm/discard Thread A (deleted since token), MUST still confirm Thread B!
                assert!(!p.reconcile_refresh_with_token(
                    vec![saved_a.clone(), saved_b.clone()],
                    vec![saved_a.clone(), saved_b.clone()],
                    &stale_combined_tok,
                    cx,
                ));
                assert!(p.thread(&thread_a).is_none());
                assert!(p.has_unsaved_hosted_replies());
                assert_eq!(p.unsaved_hosted_replies(), vec!["Last local copy A"]);
            });
        }

        // Case 3: Delayed recovery-only response (`reconcile_recovered_threads_with_token` via
        // `refresh_remote` when `list_readonly()` fails) arriving AFTER an accepted remote delete
        // of Thread A MUST keep Thread A's retained unsaved reply while confirming unaffected Thread B!
        {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let gate = root.join("release_delayed_recovery");
            let thread_a = uuid::Uuid::new_v4().to_string();
            let turn_a = uuid::Uuid::new_v4().to_string();
            let thread_b = uuid::Uuid::new_v4().to_string();
            let turn_b = uuid::Uuid::new_v4().to_string();
            let running_a_json = make_row(&thread_a, &turn_a, "Running", "", 1);
            let saved_a_json = make_row(&thread_a, &turn_a, "Complete", "Delayed unsaved A", 2);
            let running_b_json = make_row(&thread_b, &turn_b, "Running", "", 1);
            let saved_b_json = make_row(&thread_b, &turn_b, "Complete", "Delayed unsaved B", 2);

            let helper = root.join("fake-delayed-recovery-only-helper");
            fs::write(
                &helper,
                format!(
                    r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path

req = json.loads(sys.stdin.readline())
agent_req = req["call"]["Agent"]["request"]
op = agent_req if isinstance(agent_req, str) else next(iter(agent_req.keys()))
if op == "RecoverReply":
    tid = agent_req["RecoverReply"]["reply"]["thread_id"]
    row = json.loads({saved_a:?}) if tid == {thread_a:?} else json.loads({saved_b:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row}}}}) + "\n")
elif op == "ListReadOnly":
    deadline = time.time() + 10
    while not Path({gate:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
    # Fail first list so refresh_remote takes the recovery-only reconciliation path.
    marker = Path({marker:?})
    if not marker.exists():
        marker.write_text("failed-once")
        sys.stdout.write(json.dumps({{"error": {{"message": "transient ssh drop"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({saved_b:?})]}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                    gate = gate.display().to_string(),
                    marker = root.join("list_failed_once").display().to_string(),
                    thread_a = thread_a,
                    saved_a = saved_a_json.to_string(),
                    saved_b = saved_b_json.to_string(),
                ),
            )
            .unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

            let store = ThreadStore::open_hosted(&root, &helper).unwrap();
            let running_b: AgentThread = serde_json::from_value(running_b_json.clone()).unwrap();
            let target_a = ThreadId(thread_a.clone());
            let target_b = ThreadId(thread_b.clone());

            let project = cx.new(|_| {
                let mut p = Project::with_threads(
                    root.clone(),
                    vec![
                        serde_json::from_value(running_a_json).unwrap(),
                        running_b.clone(),
                    ],
                );
                p.set_test_store(store);
                p.set_test_remote(SshConnection {
                    destination: "user@remote".into(),
                    executable: PathBuf::from("/usr/bin/false"),
                });
                for (target, uid, text) in [
                    (&target_a, &turn_a, "Delayed unsaved A"),
                    (&target_b, &turn_b, "Delayed unsaved B"),
                ] {
                    let mut live = LiveTurn::fixture(uid, "Ask");
                    live.status = TurnStatus::Complete;
                    live.text = text.into();
                    live.unsaved = true;
                    p.live.insert(target.clone(), live);
                }
                p.set_error(
                    crate::agent_runtime::HistoryWarning::SaveReply
                        .message()
                        .into(),
                );
                p
            });

            // Start SSH refresh (persists A and B, then blocks on failing ListReadOnly).
            project.update(cx, |p, cx| p.refresh_remote(cx));

            // Before the delayed recovery-only response returns, an accepted remote-deletion list
            // removes Thread A (retaining A's unsaved reply locally) while keeping Thread B.
            project.update(cx, |p, cx| {
                let del_tok = p.begin_list_refresh();
                assert!(p.reconcile_saved_threads_with_token(
                    vec![running_b.clone()],
                    &del_tok,
                    cx,
                ));
                assert!(p.thread(&thread_a).is_none());
                assert!(p.is_thread_deleted(&thread_a));
                assert!(p.has_unsaved_hosted_replies());
            });

            // Release the delayed recovery-only response!
            fs::write(&gate, "go").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while project.read_with(cx, |p, _| {
                p.refreshing_remote
                    || p.pending_followup_refresh
                    || !p.active_operation_generations.is_empty()
            }) {
                cx.run_until_parked();
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            cx.run_until_parked();

            cx.update(|cx| {
                let p = project.read(cx);
                assert!(
                    p.thread(&thread_a).is_none(),
                    "delayed recovery-only response must NOT resurrect deleted Thread A"
                );
                assert_eq!(
                    p.thread(&thread_b).unwrap().turns[0].response,
                    "Delayed unsaved B",
                    "unaffected Thread B must be confirmed and updated via followup refresh"
                );
                assert!(
                    p.has_unsaved_hosted_replies(),
                    "delayed recovery-only response must NOT discard retained unsaved reply for deleted Thread A"
                );
                assert_eq!(p.unsaved_hosted_replies(), vec!["Delayed unsaved A"]);
            });
        }
    }

    #[gpui_kit::test]
    fn discard_confirmed_unsaved_replies_only_clears_exact_confirmed_versions(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_deleted = ThreadId("thread-deleted".into());
        let thread_live = ThreadId("thread-live".into());
        let thread_updated = ThreadId("thread-updated".into());

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            // Retained unsaved reply on a remotely deleted thread.
            p.record_deleted_thread(thread_deleted.0.clone(), 1);
            p.unsaved_replies.insert(
                (thread_deleted.0.clone(), "turn-del".into()),
                UnsavedReply {
                    text: "Deleted thread reply".into(),
                    activity: vec![],
                    links: vec![],
                    status: TurnStatus::Complete,
                },
            );
            // Live unsaved reply whose text will stay unchanged.
            let mut live_same = LiveTurn::fixture("turn-live", "Prompt");
            live_same.status = TurnStatus::Complete;
            live_same.text = "Unchanged live reply".into();
            live_same.unsaved = true;
            p.live.insert(thread_live.clone(), live_same);
            // Live unsaved reply whose text/status will change before discard.
            let mut live_updated = LiveTurn::fixture("turn-upd", "Prompt");
            live_updated.status = TurnStatus::Running;
            live_updated.text = "Partial text".into();
            live_updated.unsaved = true;
            p.live.insert(thread_updated.clone(), live_updated);
            p.retain_unsaved(&thread_updated);
            p.set_error(
                crate::agent_runtime::HistoryWarning::SaveReply
                    .message()
                    .into(),
            );
            p
        });

        let confirmed = project.read_with(cx, |p, _| p.unsaved_hosted_reply_versions());
        assert_eq!(confirmed.len(), 3);
        assert_eq!(UnsavedHostedReplyVersion::distinct_count(&confirmed), 3);

        // While prompt is open:
        // 1) thread_updated receives more text and finishes Complete.
        // 2) A brand-new unsaved reply arrives on thread-new.
        project.update(cx, |p, _| {
            let upd = p.live.get_mut(&thread_updated).unwrap();
            upd.text = "Partial text + final sentence".into();
            upd.status = TurnStatus::Complete;
            p.retain_unsaved(&thread_updated);

            p.unsaved_replies.insert(
                ("thread-new".into(), "turn-new".into()),
                UnsavedReply {
                    text: "Newly arrived reply".into(),
                    activity: vec![],
                    links: vec![],
                    status: TurnStatus::Complete,
                },
            );
        });

        // Discarding confirmed versions clears ONLY the exact matches (thread_deleted & thread_live).
        project.update(cx, |p, cx| {
            assert!(p.discard_confirmed_unsaved_replies(&confirmed, cx));
            assert!(p.thread(&thread_deleted.0).is_none());
            assert!(p.is_thread_deleted(&thread_deleted.0));
            assert!(
                !p.unsaved_replies
                    .contains_key(&(thread_deleted.0.clone(), "turn-del".into()))
            );
            assert!(!p.live.contains_key(&thread_live));

            // Updated reply and newly arrived reply MUST remain intact!
            assert!(p.has_unsaved_hosted_replies());
            let mut remaining = p.unsaved_hosted_replies();
            remaining.sort();
            assert_eq!(
                remaining,
                vec!["Newly arrived reply", "Partial text + final sentence"]
            );
            // Warning stays while other unsaved replies remain.
            assert!(p.error.is_some());
        });

        // Snapshotting and discarding the remaining versions clears everything and the warning.
        let remaining_confirmed = project.read_with(cx, |p, _| p.unsaved_hosted_reply_versions());
        project.update(cx, |p, cx| {
            assert!(p.discard_confirmed_unsaved_replies(&remaining_confirmed, cx));
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
            assert!(p.thread(&thread_deleted.0).is_none());
        });
    }
}
