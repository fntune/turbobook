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
    time::SystemTime,
};

static NEXT_LIVE_STREAM: AtomicU64 = AtomicU64::new(1);
static NEXT_OBSERVER_GENERATION: AtomicU64 = AtomicU64::new(1);
const MAX_AUTO_RECONNECT_ATTEMPTS: u32 = 3;

#[derive(Clone, Debug)]
pub(crate) struct ListRefreshToken {
    refresh_generation: u64,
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
    pub error: Option<String>,
    pub creating: bool,
    pending_reads: HashMap<String, (String, u64)>,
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

    fn clear_save_warning_if_saved(&mut self) {
        if !self.has_unsaved_hosted_replies()
            && self.error.as_deref()
                == Some(crate::agent_runtime::HistoryWarning::SaveReply.message())
        {
            self.error = None;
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
            observer_generations,
        }
    }

    #[cfg(test)]
    pub fn reconcile_saved_threads(&mut self, threads: Vec<AgentThread>, cx: &mut Context<Self>) {
        self.next_refresh_generation += 1;
        self.applied_refresh_generation = self.next_refresh_generation;
        self.reconcile_saved_threads_inner(threads, None, cx);
    }

    pub fn reconcile_saved_threads_with_token(
        &mut self,
        threads: Vec<AgentThread>,
        token: &ListRefreshToken,
        cx: &mut Context<Self>,
    ) {
        if token.refresh_generation < self.applied_refresh_generation {
            return;
        }
        self.applied_refresh_generation = token.refresh_generation;
        self.reconcile_saved_threads_inner(threads, Some(token), cx);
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
        self.threads = threads;
        self.index_threads();
        let threads = &self.threads;
        let indices = &self.thread_indices;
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
                let Some(thread) = indices.get(&target.0).map(|&ix| &threads[ix]) else {
                    return false;
                };
                let matching_saved = live
                    .id
                    .as_deref()
                    .and_then(|id| thread.turns.iter().rev().find(|turn| turn.id == id));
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
        self.rejoin_host_turns(cx);
        self.catalog_revision += 1;
        cx.emit(ProjectEvent::Catalog);
    }

    pub fn reconcile_recovered_threads(
        &mut self,
        recovered: Vec<AgentThread>,
        cx: &mut Context<Self>,
    ) {
        for row in recovered {
            let thread_id = row.id.clone();
            self.unsaved_replies.retain(|(tid, uid), unsaved| {
                if tid != &thread_id {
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
            let target = ThreadId(thread_id);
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
            }
            self.replace_thread(row);
        }
        self.clear_save_warning_if_saved();
        self.catalog_revision += 1;
        cx.emit(ProjectEvent::Catalog);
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
                        Err(e) => {
                            p.error = Some(user_error(
                                &e,
                                "Could not open the project’s thread history.",
                            ))
                        }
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
        let job = cx.background_spawn(async move { store.list() });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |this, cx| {
                this.refreshing_remote = false;
                match result {
                    Ok(threads) => {
                        this.reconcile_saved_threads_with_token(threads, &token, cx);
                    }
                    Err(error) => {
                        this.error = Some(user_error(
                            &error,
                            "Could not refresh the SSH agent's threads.",
                        ));
                        cx.emit(ProjectEvent::Catalog);
                    }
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
                (!exhausted
                    && !self.unsaved_replies.contains_key(&key)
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
        let prev_cancel = self
            .live
            .get(target)
            .filter(|live| live.id.as_deref() == Some(turn_str.as_str()))
            .is_some_and(|live| live.cancel_requested);
        let mut live = LiveTurn::new(turn_str, prompt, context);
        live.connection_state = ConnectionState::Reconnecting;
        live.manual_reconnect = false;
        live.cancel_requested = prev_cancel;
        let observer_generation = live.observer_generation;
        // Supersede any delayed history reconciliation from an earlier observer instance.
        self.pending_reads.remove(&target.0);
        self.live.insert(target.clone(), live);
        let job = cx.background_spawn(async move { runtime.rejoin(turn) });
        self.watch_turn(
            target.clone(),
            turn,
            observer_generation,
            false,
            false,
            true,
            String::new(),
            Vec::new(),
            job,
            cx,
        );
    }

    pub fn reconnect(&mut self, target: &ThreadId, cx: &mut Context<Self>) {
        let Some((turn_uuid, turn_str, prompt, context)) = self.live.get(target).and_then(|live| {
            if live.status != TurnStatus::Running || !live.is_disconnected() || live.unsaved {
                return None;
            }
            let turn_str = live.id.clone()?;
            let turn_uuid = uuid::Uuid::parse_str(&turn_str).ok()?;
            Some((
                turn_uuid,
                turn_str,
                live.prompt.clone(),
                live.context.clone(),
            ))
        }) else {
            return;
        };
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
            || self.pending_reads.contains_key(&target.0)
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
            self.error = Some("Wait for the project history to open.".into());
            cx.emit(ProjectEvent::Catalog);
            return;
        };
        if self.creating {
            return;
        }
        self.creating = true;
        let job = cx.background_spawn(async move { create(store) });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |p, cx| {
                p.creating = false;
                match result {
                    Ok(row) => {
                        let id = row.id.clone();
                        p.threads.insert(0, row);
                        p.index_threads();
                        p.catalog_revision += 1;
                        cx.emit(ProjectEvent::Created { id, window });
                    }
                    Err(e) => {
                        p.error = Some(user_error(&e, "Could not create the thread."));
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
            self.error = Some("Wait for the current reply to finish, then try again.".into());
            cx.emit(ProjectEvent::Catalog);
            return;
        }
        self.error = None;
        self.pending_changes.insert(target.clone());
        let id = target.0.clone();
        let deleting = matches!(change, ThreadChange::Delete);
        let runtime = self.runtime.clone();
        let job = cx.background_spawn(async move {
            match change {
                ThreadChange::Rename(title) => store.rename(&id, &title),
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
                        p.unsaved_replies
                            .retain(|(thread_id, _), _| thread_id != &target.0);
                        p.reconnect_attempts
                            .retain(|(thread_id, _), _| thread_id != &target.0);
                        p.clear_save_warning_if_saved();
                        p.index_threads();
                        p.catalog_revision += 1;
                        cx.emit(ProjectEvent::Deleted {
                            target,
                            origin: row.origin().cloned(),
                        });
                    }
                    Ok(row) => {
                        p.replace_thread(row);
                        p.catalog_revision += 1;
                        cx.emit(ProjectEvent::Catalog);
                    }
                    Err(error) => {
                        p.error = Some(user_error(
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
        let live = LiveTurn::new(submission.clone(), prompt.clone(), context.clone());
        let observer_generation = live.observer_generation;
        self.pending_reads.remove(&target.0);
        self.live.insert(target.clone(), live);
        let job = cx.background_spawn(async move {
            runtime.start(turn_id, config, thread, prompt, context, fresh)
        });
        self.error = None;
        self.turn_changed(&target, true, cx);
        self.watch_turn(
            target,
            turn_id,
            observer_generation,
            inline,
            fresh,
            false,
            submitted_prompt,
            submitted_attachments,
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
        inline: bool,
        fresh: bool,
        rejoin: bool,
        submitted_prompt: String,
        submitted_attachments: Vec<(String, Option<String>)>,
        job: gpui_kit::Task<Result<RunningTurn>>,
        cx: &mut Context<Self>,
    ) {
        let owner = cx.entity();
        let submission = turn_id.to_string();
        cx.spawn(async move |weak, cx| {
            let _owner = owner;
            let mut running = match job.await {
                Ok(handle) => handle,
                Err(e) => {
                    let _ = weak.update(cx, |p, cx| {
                        let message = user_error(&e, "Could not send the message. Try again.");
                        let matches_current = p.live.get(&target).is_some_and(|t| {
                            t.id.as_deref() == Some(submission.as_str())
                                && t.observer_generation == observer_generation
                        });
                        if rejoin {
                            let exhausted = p
                                .reconnect_attempts
                                .get(&(target.0.clone(), submission.clone()))
                                .copied()
                                .unwrap_or(0)
                                >= MAX_AUTO_RECONNECT_ATTEMPTS;
                            if matches_current
                                && let Some(t) = p.live.get_mut(&target)
                                && t.status == TurnStatus::Running
                            {
                                // Keep active remote turn Running and controllable on rejoin error;
                                // reset queued cancel_requested if we never delivered a Stop command,
                                // and require manual Reconnect once retries are exhausted.
                                t.connection_state = ConnectionState::Disconnected(message);
                                t.cancel_requested = false;
                                if exhausted {
                                    t.manual_reconnect = true;
                                }
                                p.turn_changed(&target, true, cx);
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
                                p.live.remove(&target);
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
                    });
                    return;
                }
            };
            let events = running.events.clone();
            let _ = weak.update(cx, |p, cx| {
                if let Some(row) = running.created_thread.take() {
                    let id = row.id.clone();
                    p.threads.insert(0, row);
                    p.index_threads();
                    cx.emit(ProjectEvent::InlineSubmitted { id, error: None });
                    p.turn_changed(&target, true, cx);
                } else if !inline && !fresh && !rejoin {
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
                        p.error = Some(user_error(&e, "Could not cancel the request."));
                        p.turn_changed(&target, false, cx);
                    }
                    None => {}
                }
                if notify_rejoin {
                    p.turn_changed(&target, true, cx);
                }
            });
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
        self.pending_reads
            .insert(thread_id.clone(), (turn_id.clone(), observer_generation));
        let read_id = thread_id.clone();
        let check_turn_id = turn_id.clone();
        // Reading without crash recovery keeps a failed final save from turning
        // the reply into a false interruption while its result is visible.
        // Also verify host liveness/ownership before spawning another observer.
        let job = cx.background_spawn(async move {
            let row = store.read_latest(&read_id)?;
            let still_running = row
                .turns
                .last()
                .is_some_and(|t| t.id == check_turn_id && t.status == TurnStatus::Running);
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
                if p.pending_reads.get(&thread_id) != Some(&(turn_id.clone(), observer_generation))
                {
                    return;
                }
                p.pending_reads.remove(&thread_id);
                let target = ThreadId(thread_id.clone());
                // Reject stale responses if a replacement observer has already attached.
                if p.live
                    .get(&target)
                    .is_some_and(|live| live.observer_generation != observer_generation)
                {
                    return;
                }
                match result {
                    Ok((row, host_live)) => {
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
                            let saved = row.turns.last().filter(|t| t.id == turn_id);
                            if live.unsaved {
                                if saved.is_some_and(|s| {
                                    saved_confirms_unsaved(s, &live.text, &live.status)
                                }) {
                                    remove_live = true;
                                    clear_retries = true;
                                } else {
                                    mark_unsaved = true;
                                    p.error = Some(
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
                                    } else if has_runtime
                                        && let Ok(turn_uuid) = uuid::Uuid::parse_str(&turn_id)
                                    {
                                        reattach = Some((
                                            turn_uuid,
                                            saved.prompt.clone(),
                                            saved.context.clone(),
                                        ));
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
                                    p.error = Some(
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
                        p.replace_thread(row);
                        if let Some((turn_uuid, prompt, context)) = reattach {
                            p.reattach_observer(&target, turn_uuid, prompt, context, true, cx);
                        }
                    }
                    Err(e) => {
                        let mut mark_unsaved = false;
                        if let Some(live) = p.live.get_mut(&target).filter(|t| {
                            t.id.as_ref() == Some(&turn_id)
                                && t.observer_generation == observer_generation
                                && ((t.unsaved)
                                    || (!t.is_disconnected() && t.status == TurnStatus::Complete))
                        }) {
                            live.unsaved = true;
                            mark_unsaved = true;
                        }
                        if mark_unsaved {
                            p.retain_unsaved(&target);
                        }
                        let error = user_error(&e, "Could not reload thread history.");
                        p.error.get_or_insert(error);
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
                        p.error = Some(user_error(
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
                self.error = Some(user_error(&e, "Could not cancel the request."));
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
                    self.error = Some(user_error(&e, "Could not send your choice to the agent."))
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
            assert_eq!(
                p.pending_reads.get(&first.id),
                Some(&(turn_id.clone(), gen1))
            );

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
}
