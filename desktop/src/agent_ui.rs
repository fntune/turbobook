//! Project-wide agent state shared by notebook windows.
use crate::{
    agent_runtime::{
        AgentRuntime, AgentThread, Attachment, NotebookLink, RunningTurn, ThreadStore, TurnContext,
        TurnEvent, TurnStatus, user_error,
    },
    preferences::AdapterConfig,
};
use anyhow::{Context as _, Result, bail};
use gpui_kit::{AppContext as _, Context, Entity, EventEmitter, Global, WeakEntity, WindowId};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

fn program_name(executable: &str) -> &'static str {
    match executable {
        "claude" | "claude-code-acp" => "Claude Code",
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
    pub context: TurnContext,
    pub revision: u64,
    pub prompt: String,
    pub text: String,
    pub activity: Vec<String>,
    pub links: Vec<NotebookLink>,
    pub permissions: Vec<Permission>,
    pub status: TurnStatus,
    handle: Option<RunningTurn>,
    pub cancel_requested: bool,
}

impl LiveTurn {
    fn new(id: String, prompt: String, context: TurnContext) -> Self {
        Self {
            id: Some(id),
            context,
            revision: 0,
            prompt,
            text: String::new(),
            activity: vec![],
            links: vec![],
            permissions: vec![],
            status: TurnStatus::Running,
            handle: None,
            cancel_requested: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(id: &str, prompt: &str) -> Self {
        Self::new(id.to_owned(), prompt.to_owned(), TurnContext::default())
    }
}

#[derive(Default)]
struct Projects(HashMap<PathBuf, WeakEntity<Project>>);
impl Global for Projects {}

#[derive(Default)]
pub(crate) struct Project {
    pub root: PathBuf,
    windows: HashSet<WindowId>,
    store: Option<ThreadStore>,
    runtime: Option<Arc<AgentRuntime>>,
    pub threads: Vec<AgentThread>,
    thread_indices: HashMap<String, usize>,
    cell_threads: HashMap<PathBuf, HashMap<String, Vec<String>>>,
    pub catalog_revision: u64,
    pub attachments: HashMap<String, Vec<Attachment>>,
    pub live: HashMap<ThreadId, LiveTurn>,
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

    pub fn open(root: PathBuf, cx: &mut gpui_kit::App) -> Entity<Self> {
        if let Some(p) = cx
            .try_global::<Projects>()
            .and_then(|all| all.0.get(&root))
            .and_then(WeakEntity::upgrade)
        {
            return p;
        }
        let project = cx.new(|cx| {
            let root_copy = root.clone();
            let load = cx.background_spawn(async move {
                let store = ThreadStore::open(&root_copy)?;
                let threads = store.list()?;
                let runtime = helper().map(|bin| Arc::new(AgentRuntime::new(store.clone(), bin)));
                anyhow::Ok((store, threads, runtime))
            });
            cx.spawn(async move |weak, cx| {
                let result = load.await;
                let _ = weak.update(cx, |p: &mut Self, cx| {
                    match result {
                        Ok((store, threads, runtime)) => {
                            p.store = Some(store);
                            p.threads = threads;
                            p.index_threads();
                            match runtime {
                                Ok(r) => p.runtime = Some(r),
                                Err(e) => p.error = Some(user_error(&e, "The notebook helper is unavailable. Reopen or reinstall Turbobook.")),
                            }
                        }
                        Err(e) => p.error = Some(user_error(&e, "Could not open the project’s thread history.")),
                    }
                    p.catalog_revision += 1;
                    cx.emit(ProjectEvent::Ready);
                });
            })
            .detach();
            Self {
                root: root.clone(),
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
            .insert(root, project.downgrade());
        project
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

    fn index_threads(&mut self) {
        self.thread_indices.clear();
        self.cell_threads.clear();
        for (index, thread) in self.threads.iter().enumerate() {
            self.thread_indices.insert(thread.id.clone(), index);
            if let Some(context) = thread.origin()
                && let (Some(path), Some(cell)) = (&context.notebook, &context.cell)
            {
                self.cell_threads
                    .entry(path.clone())
                    .or_default()
                    .entry(cell.clone())
                    .or_default()
                    .push(thread.id.clone());
            }
        }
    }

    pub fn cell_threads(&self, path: &Path, cell: &str) -> &[String] {
        self.cell_threads
            .get(path)
            .and_then(|cells| cells.get(cell))
            .map(Vec::as_slice)
            .unwrap_or_default()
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
        let Some(store) = self.store.clone() else {
            self.error = Some("Wait for the project history to open.".into());
            cx.emit(ProjectEvent::Catalog);
            return;
        };
        if self.creating {
            return;
        }
        self.creating = true;
        let job = cx.background_spawn(async move { store.create("New thread", config) });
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
        self.live.insert(
            target.clone(),
            LiveTurn::new(turn_id.to_string(), prompt.clone(), context.clone()),
        );
        let job = cx.background_spawn(async move {
            runtime.start(turn_id, config, thread, prompt, context, fresh)
        });
        // A submitted turn stays attached until its adapter finishes, even if its window closes.
        self.error = None;
        self.turn_changed(&target, true, cx);
        let owner = cx.entity();
        cx.spawn(async move |weak, cx| {
            let _owner = owner;
            let mut running = match job.await {
                Ok(handle) => handle,
                Err(e) => {
                    let _ = weak.update(cx, |p, cx| {
                        let message = user_error(&e, "Could not send the message. Try again.");
                        if inline {
                            p.live.remove(&target);
                            cx.emit(ProjectEvent::InlineSubmitted {
                                id: turn_id.to_string(),
                                error: Some(message),
                            });
                            p.turn_changed(&target, true, cx);
                        } else {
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
                }
                if let Some(t) = p.live.get_mut(&target) {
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
                        let Some(t) = p.live.get_mut(&target) else {
                            return true;
                        };
                        let pending = t.permissions.len();
                        for event in batch {
                            match event {
                                TurnEvent::Text(text) => t.text.push_str(&text),
                                TurnEvent::Activity(text) => t.activity.push(text),
                                TurnEvent::Permission {
                                    request_id,
                                    title,
                                    options,
                                } => t.permissions.push(Permission {
                                    id: request_id,
                                    title,
                                    choices: options,
                                }),
                                TurnEvent::Link(link) => t.links.push(link),
                                TurnEvent::HistoryWarning(warning) => {
                                    p.error = Some(warning.message().into());
                                }
                                TurnEvent::Finished(status) => {
                                    p.finish(&target, status, cx);
                                    return true;
                                }
                            }
                        }
                        let summary_changed = pending != t.permissions.len();
                        p.turn_changed(&target, summary_changed, cx);
                        false
                    })
                    .unwrap_or(true)
                {
                    return;
                }
            }
            let _ = weak.update(cx, |p, cx| {
                p.finish(
                    &target,
                    TurnStatus::Failed("The agent connection closed.".into()),
                    cx,
                )
            });
        })
        .detach();
        Ok(id)
    }

    fn finish(&mut self, target: &ThreadId, status: TurnStatus, cx: &mut Context<Self>) {
        if let Some(t) = self.live.get_mut(target) {
            t.status = status;
            t.handle = None;
            t.permissions.clear();
        }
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
                        if let Some(saved) = row.turns.last().filter(|t| t.id == turn_id)
                            && let Some(live) = p
                                .live
                                .get(&target)
                                .filter(|t| t.id.as_ref() == Some(&turn_id))
                        {
                            if saved.status == live.status {
                                p.live.remove(&target);
                            } else {
                                p.error = Some(
                                    crate::agent_runtime::HistoryWarning::SaveReply
                                        .message()
                                        .into(),
                                );
                            }
                        }
                        p.replace_thread(row);
                    }
                    Err(e) => {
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
        if let Some(t) = self.live.get_mut(target)
            && t.permissions.iter().any(|p| p.id == request)
            && let Some(h) = &t.handle
        {
            match h.answer(request, option) {
                Ok(()) => t.permissions.retain(|p| p.id != request),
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
}
