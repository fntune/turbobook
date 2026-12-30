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

pub(crate) struct LiveTurn {
    pub id: Option<String>,
    pub stream: u64,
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
    disconnected: bool,
    handle: Option<RunningTurn>,
    pub cancel_requested: bool,
}

impl LiveTurn {
    fn new(id: String, prompt: String, context: TurnContext) -> Self {
        Self {
            id: Some(id),
            stream: NEXT_LIVE_STREAM.fetch_add(1, Ordering::Relaxed),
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
            disconnected: false,
            handle: None,
            cancel_requested: false,
        }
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
    status: TurnStatus,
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
    pub error: Option<String>,
    pub creating: bool,
    pending_reads: HashMap<String, String>,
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
        !self.unsaved_replies.is_empty()
            || self.live.values().any(|turn| {
                turn.unsaved && !turn.disconnected && turn.status != TurnStatus::Running
            })
    }

    pub fn unsaved_hosted_replies(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut replies = Vec::new();
        for ((thread_id, turn_id), reply) in &self.unsaved_replies {
            if seen.insert((thread_id.clone(), turn_id.clone())) {
                replies.push(reply.text.clone());
            }
        }
        for (target, turn) in &self.live {
            if turn.unsaved && !turn.disconnected && turn.status != TurnStatus::Running {
                let key = (target.0.clone(), turn.id.clone().unwrap_or_default());
                if seen.insert(key) {
                    replies.push(turn.text.clone());
                }
            }
        }
        replies
    }

    fn retain_unsaved(&mut self, target: &ThreadId) {
        if let Some(live) = self.live.get(target)
            && live.unsaved
            && !live.disconnected
            && live.status != TurnStatus::Running
            && let Some(turn_id) = live.id.clone()
        {
            self.unsaved_replies.insert(
                (target.0.clone(), turn_id),
                UnsavedReply {
                    text: live.text.clone(),
                    status: live.status.clone(),
                },
            );
        }
    }

    pub fn reconcile_saved_threads(&mut self, threads: Vec<AgentThread>, cx: &mut Context<Self>) {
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
                !matching_saved.is_some_and(|saved| saved.status == unsaved.status)
            });
        self.live.retain(|target, live| {
            if live.status == TurnStatus::Running {
                return true;
            }
            if live.disconnected && !live.unsaved {
                return false;
            }
            let Some(thread) = indices.get(&target.0).map(|&ix| &threads[ix]) else {
                return live.unsaved;
            };
            let matching_saved = live
                .id
                .as_deref()
                .and_then(|id| thread.turns.iter().rev().find(|turn| turn.id == id));
            if live.unsaved {
                !matching_saved.is_some_and(|saved| saved.status == live.status)
            } else {
                !matching_saved.is_some_and(|saved| saved.status != TurnStatus::Running)
            }
        });
        self.rejoin_host_turns(cx);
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
        let job = cx.background_spawn(async move { store.list() });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |this, cx| {
                this.refreshing_remote = false;
                match result {
                    Ok(threads) => {
                        this.reconcile_saved_threads(threads, cx);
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
        let Some(runtime) = self.runtime.clone() else {
            return;
        };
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
                (!self
                    .unsaved_replies
                    .contains_key(&(thread.id.clone(), last.id.clone()))
                    && !self
                        .live
                        .get(&target)
                        .is_some_and(|turn| turn.status == TurnStatus::Running || turn.unsaved))
                .then(|| (target, turn, last.prompt.clone(), last.context.clone()))
            })
            .collect();
        for (target, turn, prompt, context) in running {
            self.retain_unsaved(&target);
            self.live.insert(
                target.clone(),
                LiveTurn::new(turn.to_string(), prompt, context),
            );
            let runtime = runtime.clone();
            let job = cx.background_spawn(async move { runtime.rejoin(turn) });
            self.watch_turn(
                target,
                turn,
                false,
                true,
                String::new(),
                Vec::new(),
                job,
                cx,
            );
        }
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
        self.live.insert(
            target.clone(),
            LiveTurn::new(submission.clone(), prompt.clone(), context.clone()),
        );
        let job = cx.background_spawn(async move {
            runtime.start(turn_id, config, thread, prompt, context, fresh)
        });
        self.error = None;
        self.turn_changed(&target, true, cx);
        self.watch_turn(
            target,
            turn_id,
            inline,
            fresh,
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
        inline: bool,
        fresh: bool,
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
                        let matches_current = p.live.get(&target).and_then(|t| t.id.as_deref())
                            == Some(submission.as_str());
                        if inline {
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
                            p.finish(&target, TurnStatus::Failed(message), cx);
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
                } else if !inline && !fresh {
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
                if let Some(t) = p
                    .live
                    .get_mut(&target)
                    .filter(|t| t.id.as_deref() == Some(submission.as_str()))
                {
                    if t.cancel_requested {
                        let _ = running.cancel();
                    }
                    t.handle = Some(running);
                }
            });
            while let Ok(first) = events.recv().await {
                let batch = std::iter::once(first)
                    .chain(std::iter::from_fn(|| events.try_recv().ok()))
                    .take(256)
                    .collect::<Vec<_>>();
                if weak
                    .update(cx, |p, cx| {
                        let Some(t) = p
                            .live
                            .get_mut(&target)
                            .filter(|t| t.id.as_deref() == Some(submission.as_str()))
                        else {
                            return true;
                        };
                        let pending = t.permissions.len();
                        let previous_len = t.text.len();
                        let mut text_only = true;
                        for event in batch {
                            text_only &= matches!(event, TurnEvent::Text(_));
                            match event {
                                TurnEvent::Text(text) => t.text.push_str(&text),
                                TurnEvent::Provider { phase, started } => {
                                    t.provider_started = Some(started);
                                    t.provider_phase = Some(phase);
                                }
                                TurnEvent::Activity(text) => {
                                    t.provider_phase = None;
                                    t.activity.push(text);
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
                                TurnEvent::Link(link) => t.links.push(link),
                                TurnEvent::HistoryWarning(warning) => {
                                    if matches!(
                                        warning,
                                        crate::agent_runtime::HistoryWarning::SaveReply
                                    ) {
                                        t.unsaved = true;
                                    }
                                    p.error = Some(warning.message().into());
                                }
                                TurnEvent::Disconnected(reason) => {
                                    p.observer_disconnected(&target, &submission, reason, cx);
                                    return true;
                                }
                                TurnEvent::Finished(status) => {
                                    p.finish(&target, status, cx);
                                    return true;
                                }
                            }
                        }
                        if text_only {
                            if t.text.len() != previous_len {
                                cx.emit(ProjectEvent::ReplyAppended(target.clone()));
                            }
                        } else {
                            let summary_changed = pending != t.permissions.len();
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
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let Some(t) = self
            .live
            .get_mut(target)
            .filter(|t| t.id.as_deref() == Some(turn_id))
        else {
            return;
        };
        t.disconnected = true;
        t.status = TurnStatus::Failed(reason);
        t.handle = None;
        t.permissions.clear();
        t.cancel_requested = false;
        self.reload_thread(target.0.clone(), turn_id.to_owned(), cx);
        self.turn_changed(target, true, cx);
    }

    fn finish(&mut self, target: &ThreadId, status: TurnStatus, cx: &mut Context<Self>) {
        if let Some(t) = self.live.get_mut(target) {
            t.status = status;
            t.handle = None;
            t.permissions.clear();
        }
        self.retain_unsaved(target);
        if let Some(id) = self.live.get(target).and_then(|t| t.id.clone()) {
            self.reload_thread(target.0.clone(), id, cx);
        }
        self.turn_changed(target, true, cx);
    }

    fn reload_thread(&mut self, thread_id: String, turn_id: String, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        self.pending_reads
            .insert(thread_id.clone(), turn_id.clone());
        let read_id = thread_id.clone();
        // Reading without crash recovery keeps a failed final save from turning
        // the reply into a false interruption while its result is visible.
        let job = cx.background_spawn(async move { store.read_latest(&read_id) });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |p, cx| {
                if p.pending_reads.get(&thread_id) != Some(&turn_id) {
                    return;
                }
                p.pending_reads.remove(&thread_id);
                let target = ThreadId(thread_id.clone());
                match result {
                    Ok(row) => {
                        p.unsaved_replies.retain(|(tid, uid), unsaved| {
                            if tid != &thread_id {
                                return true;
                            }
                            !row.turns
                                .iter()
                                .rev()
                                .find(|t| t.id == *uid)
                                .is_some_and(|saved| saved.status == unsaved.status)
                        });
                        let mut remove_live = false;
                        let mut mark_unsaved = false;
                        if let Some(saved) = row.turns.last().filter(|t| t.id == turn_id)
                            && let Some(live) = p
                                .live
                                .get_mut(&target)
                                .filter(|t| t.id.as_ref() == Some(&turn_id))
                        {
                            if saved.status == live.status
                                || (live.disconnected
                                    && !live.unsaved
                                    && saved.status != TurnStatus::Running)
                            {
                                remove_live = true;
                            } else if !live.disconnected {
                                live.unsaved = true;
                                mark_unsaved = true;
                                p.error = Some(
                                    crate::agent_runtime::HistoryWarning::SaveReply
                                        .message()
                                        .into(),
                                );
                            }
                        }
                        if mark_unsaved {
                            p.retain_unsaved(&target);
                        }
                        if remove_live {
                            p.live.remove(&target);
                        }
                        p.replace_thread(row);
                    }
                    Err(e) => {
                        let mut mark_unsaved = false;
                        if let Some(live) = p.live.get_mut(&target).filter(|t| {
                            t.id.as_ref() == Some(&turn_id)
                                && !t.disconnected
                                && t.status == TurnStatus::Complete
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

    pub fn cancel(&mut self, target: &ThreadId, cx: &mut Context<Self>) {
        if let Some(t) = self.live.get_mut(target)
            && t.status == TurnStatus::Running
            && !t.cancel_requested
        {
            t.cancel_requested = true;
            if let Some(h) = &t.handle
                && let Err(e) = h.cancel()
            {
                t.cancel_requested = false;
                self.error = Some(user_error(&e, "Could not cancel the request."));
            }
            self.turn_changed(target, false, cx);
        }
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
            reply.text = "42".into();
            project.live.insert(target.clone(), reply);
            project.finish(&target, TurnStatus::Complete, cx);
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
            project
                .live
                .insert(target.clone(), LiveTurn::fixture("turn-1", "Inspect"));
            project.finish(&target, TurnStatus::Complete, cx);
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
            stale.status = TurnStatus::Failed("The agent connection closed.".into());
            stale.disconnected = true;
            p.live.insert(stale_target.clone(), stale);

            let mut deleted = LiveTurn::fixture("t-del", "Prompt");
            deleted.status = TurnStatus::Failed("The agent connection closed.".into());
            deleted.disconnected = true;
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

        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.store = Some(store.clone());
            p.live
                .insert(target.clone(), LiveTurn::fixture(&turn_id, "Run"));
            p.observer_disconnected(
                &target,
                &turn_id,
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
            assert!(
                p.live
                    .get(&target)
                    .is_some_and(|t| t.disconnected && !t.unsaved)
            );
        });

        // Reconciling with Running clears the disconnected placeholder so rejoin can attach.
        project.update(cx, |p, cx| {
            let running_row = store.read_latest(&first.id).unwrap();
            p.reconcile_saved_threads(vec![running_row], cx);
            assert!(!p.live.contains_key(&target));
            assert!(!p.has_unsaved_hosted_replies());
        });

        // Disconnecting when host history already shows Complete clears cleanly too.
        write_turn("Complete", "finished on host");
        project.update(cx, |p, cx| {
            p.live
                .insert(target.clone(), LiveTurn::fixture(&turn_id, "Run"));
            p.observer_disconnected(
                &target,
                &turn_id,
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
}
