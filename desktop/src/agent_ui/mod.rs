//! Project-wide agent state shared by notebook windows.
mod catalog;
mod turn;
mod unsaved;

pub(crate) use catalog::{CatalogLedger, ThreadFreshness};
pub(crate) use turn::{
    HostedTurnState, LiveTurn, MAX_AUTO_RECONNECT_ATTEMPTS, ObserverConnection, Permission,
    ProviderProgress, ReconnectPolicy,
};
pub(crate) use unsaved::{UnsavedHostedReplyVersion, UnsavedReplyLedger};

use crate::{
    agent_runtime::{
        AgentRuntime, AgentThread, Attachment, CliAgent, ConversationFork, HistoryWarning,
        RecoveredReply, RunningTurn, ThreadStore, TurnContext, TurnEvent, TurnStatus, user_error,
    },
    preferences::AdapterConfig,
};
use anyhow::{Context as _, Result, bail};
use catalog::ListRefreshToken;
use gpui_kit::{AppContext as _, Context, Entity, EventEmitter, Global, WeakEntity, WindowId};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use turbobook::hosting::SshConnection;
use unsaved::saved_confirms_unsaved;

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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum RefreshState {
    #[default]
    Idle,
    InFlight {
        followup_requested: bool,
    },
}

enum WatchOrigin {
    Inline {
        op_id: u64,
        start_generation: u64,
    },
    Reply {
        op_id: u64,
        start_generation: u64,
        submitted_prompt: String,
        submitted_attachments: Vec<(String, Option<String>)>,
        previous_unsaved_live: Option<Box<LiveTurn>>,
    },
    FreshRetry {
        op_id: u64,
        start_generation: u64,
    },
    Rejoin,
}

impl WatchOrigin {
    fn take_op_id(&mut self) -> Option<u64> {
        match self {
            Self::Inline { op_id, .. }
            | Self::Reply { op_id, .. }
            | Self::FreshRetry { op_id, .. } => {
                let id = *op_id;
                *op_id = 0;
                (id != 0).then_some(id)
            }
            Self::Rejoin => None,
        }
    }

    fn start_generation(&self) -> Option<u64> {
        match self {
            Self::Inline {
                start_generation, ..
            }
            | Self::Reply {
                start_generation, ..
            }
            | Self::FreshRetry {
                start_generation, ..
            } => Some(*start_generation),
            Self::Rejoin => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseVerification {
    AllSaved,
    RetryNeeded,
    PromptUser,
}

fn program_name(executable: &str) -> &'static str {
    if let Some(cli) = CliAgent::ALL
        .iter()
        .find(|agent| agent.program() == executable)
    {
        return cli.label();
    }
    match executable {
        "claude-code-acp" => CliAgent::Claude.label(),
        "codex-acp" => CliAgent::Codex.label(),
        "fx" => "fx",
        "gemini" | "gemini-cli" => "Gemini CLI",
        "opencode" => "OpenCode",
        "cursor-agent" => "Cursor Agent",
        "kiro-cli" => "Kiro",
        _ => "Agent",
    }
}

pub(crate) fn actor_name(id: &str) -> &'static str {
    match id {
        "vscode" => "VS Code",
        "zed" => "Zed",
        _ => match id.strip_prefix("agent:") {
            Some(actor) => actor
                .split_once('@')
                .map_or("Agent", |(_, executable)| program_name(executable)),
            None => "CLI",
        },
    }
}

pub(crate) fn configured_agent_name(config: &AdapterConfig) -> &'static str {
    if let Some(cli) = config.cli {
        return cli.label();
    }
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

#[derive(Default)]
struct Projects(HashMap<(PathBuf, Option<SshConnection>), WeakEntity<Project>>);
impl Global for Projects {}

#[derive(Debug)]
pub(crate) struct DraftSource {
    pub capture: Attachment,
    pub cells: usize,
}

fn persist_recovered_batch(
    store: &ThreadStore,
    records: Vec<RecoveredReply>,
    context_label: &str,
) -> (Vec<AgentThread>, bool) {
    let mut persisted = Vec::new();
    let mut all_persisted = true;
    for record in records {
        match store.persist_recovered_reply(record) {
            Ok(row) => persisted.push(row),
            Err(error) => {
                eprintln!(
                    "Turbobook could not persist the hosted agent reply{context_label}: {error:#}"
                );
                all_persisted = false;
            }
        }
    }
    (persisted, all_persisted)
}

#[derive(Default)]
pub(crate) struct Project {
    pub root: PathBuf,
    remote: Option<SshConnection>,
    remote_fx: Option<PathBuf>,
    pub available_agents: Vec<AdapterConfig>,
    refresh: RefreshState,
    windows: HashSet<WindowId>,
    store: Option<ThreadStore>,
    runtime: Option<Arc<AgentRuntime>>,
    catalog: CatalogLedger,
    pub attachments: HashMap<String, Vec<DraftSource>>,
    pub live: HashMap<ThreadId, LiveTurn>,
    unsaved: UnsavedReplyLedger,
    pub error: Option<String>,
    pub creating: bool,
    pending_changes: HashSet<ThreadId>,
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

    pub fn threads(&self) -> &[AgentThread] {
        self.catalog.threads()
    }

    pub fn catalog_revision(&self) -> u64 {
        self.catalog.revision()
    }

    pub fn thread(&self, id: &str) -> Option<&AgentThread> {
        self.catalog.thread(id)
    }

    pub fn is_thread_deleted(&self, id: &str) -> bool {
        self.catalog.is_deleted(id)
    }

    pub fn has_running_turn(&self) -> bool {
        self.live.values().any(LiveTurn::is_running)
    }

    pub fn unprotected_store(&self) -> Option<ThreadStore> {
        self.store
            .as_ref()
            .filter(|store| store.has_unprotected_replies())
            .cloned()
    }

    pub fn is_live_unsaved(&self, target: &ThreadId) -> bool {
        self.live
            .get(target)
            .is_some_and(|live| self.unsaved.contains(&target.0, &live.id))
    }

    pub fn has_unsaved_hosted_replies(&self) -> bool {
        !self.unsaved.is_empty()
    }

    pub fn unsaved_hosted_replies(&self) -> Vec<String> {
        self.unsaved.texts()
    }

    pub fn unsaved_hosted_reply_versions(&self) -> Vec<UnsavedHostedReplyVersion> {
        self.unsaved.versions()
    }

    pub fn discard_confirmed_unsaved_replies(
        &mut self,
        confirmed: &[UnsavedHostedReplyVersion],
        cx: &mut Context<Self>,
    ) -> bool {
        if confirmed.is_empty() {
            return false;
        }
        let discarded = self.unsaved.discard_confirmed(confirmed);
        if discarded.is_empty() {
            return false;
        }
        for (thread_id, turn_id) in discarded {
            let target = ThreadId(thread_id);
            let remove_live = self.live.get(&target).is_some_and(|live| {
                live.id == turn_id && (!live.is_running() || !self.catalog.contains(&target.0))
            });
            if remove_live {
                self.live.remove(&target);
            }
        }
        self.clear_save_warning_if_saved();
        self.catalog.bump_revision();
        cx.emit(ProjectEvent::Catalog);
        true
    }

    pub fn display_error(&self) -> Option<&str> {
        self.error
            .as_deref()
            .or_else(|| self.live.values().find_map(LiveTurn::reload_error))
    }

    pub fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        for live in self.live.values_mut() {
            live.set_reload_error(None);
        }
        cx.emit(ProjectEvent::Catalog);
    }

    fn set_error(&mut self, error: String) {
        self.error = Some(error);
    }

    fn clear_error(&mut self) {
        self.error = None;
    }

    fn clear_save_warning_if_saved(&mut self) {
        if !self.has_unsaved_hosted_replies()
            && self.error.as_deref().is_some_and(|message| {
                message == HistoryWarning::SaveReply.message()
                    || message == PERSIST_BEFORE_FOLLOWUP_ERROR
            })
        {
            self.clear_error();
        }
    }

    /// Persist any unsaved terminal hosted replies and verify thread history read-only
    /// (never running cancelling crash recovery) before closing or switching projects.
    pub(crate) fn persist_and_verify_unsaved_replies(
        &mut self,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Task<CloseVerification> {
        if !self.has_unsaved_hosted_replies() {
            return gpui_kit::Task::ready(CloseVerification::AllSaved);
        }
        let Some(store) = self.store.clone() else {
            return gpui_kit::Task::ready(CloseVerification::PromptUser);
        };
        let records = self.unsaved.terminal_records();
        let attempted_keys: HashSet<(String, String)> = records
            .iter()
            .map(|record| (record.thread_id.clone(), record.turn_id.clone()))
            .collect();
        let has_non_terminal = self.unsaved.has_non_terminal();
        let unsaved_thread_ids = self.unsaved.thread_ids();
        let token = self.catalog.begin_list_refresh(&self.live);
        let (op_id, _) = self.catalog.begin_tracked_operation();
        let job = cx.background_spawn(async move {
            // Submit retained unsaved replies through the dedicated recovery write
            // operation BEFORE listing threads, and ALWAYS use read-only listing
            // (never cancelling crash recovery) so a reply arriving concurrently
            // while another is being persisted can never be cancelled.
            let (mut persisted, all_persisted) = persist_recovered_batch(&store, records, "");
            if all_persisted && !has_non_terminal {
                match store.list_readonly() {
                    Ok(threads) => return Ok((Some(threads), persisted)),
                    Err(error) => return Err((error, persisted)),
                }
            }
            for thread_id in unsaved_thread_ids {
                if persisted.iter().any(|row| row.id == thread_id) {
                    continue;
                }
                if let Ok(row) = store.read_latest(&thread_id) {
                    persisted.push(row);
                }
            }
            Ok((None, persisted))
        });
        cx.spawn(async move |weak, cx| {
            let refreshed = job.await;
            let outcome = weak.update(cx, |project, cx| {
                match refreshed {
                    Ok((Some(threads), persisted)) => {
                        project.reconcile_refresh_with_token(persisted, threads, &token, cx);
                    }
                    Ok((None, recovered)) => {
                        if !recovered.is_empty() {
                            project.reconcile_recovered_threads_with_token(recovered, &token, cx);
                        }
                    }
                    Err((error, recovered)) => {
                        if !recovered.is_empty() {
                            project.reconcile_recovered_threads_with_token(recovered, &token, cx);
                        }
                        eprintln!("Turbobook could not verify the hosted agent reply: {error:#}");
                    }
                }
                project.catalog.finish_tracked_operation(op_id);
                if !project.has_unsaved_hosted_replies() {
                    CloseVerification::AllSaved
                } else if project.unsaved.terminal_records().iter().any(|record| {
                    !attempted_keys.contains(&(record.thread_id.clone(), record.turn_id.clone()))
                }) {
                    CloseVerification::RetryNeeded
                } else {
                    CloseVerification::PromptUser
                }
            });
            outcome.unwrap_or(CloseVerification::AllSaved)
        })
    }

    fn reconcile_saved_threads_with_token(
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
        if self.catalog.is_token_stale_refresh(token) {
            if confirmed_unsaved {
                self.refresh_catalog_readonly(cx);
            }
            return false;
        }
        if self.catalog.is_token_stale_mutation(token) {
            self.refresh_catalog_readonly(cx);
            return false;
        }
        self.catalog
            .accept_refresh_generation(token.refresh_generation);
        self.reconcile_saved_threads_inner(threads, Some(token), cx);
        true
    }

    fn reconcile_saved_threads_inner(
        &mut self,
        threads: Vec<AgentThread>,
        token: Option<&ListRefreshToken>,
        cx: &mut Context<Self>,
    ) {
        let removed_ids = self.catalog.apply_full_list(threads, token, &self.live);
        for id in removed_ids {
            let target = ThreadId(id);
            if let Some(live) = self.live.remove(&target) {
                self.unsaved.sync_from_live_if_tracked(&target.0, &live);
            }
        }
        let previously_unsaved: HashSet<(String, String)> = self
            .live
            .iter()
            .filter(|(target, live)| self.unsaved.contains(&target.0, &live.id))
            .map(|(target, live)| (target.0.clone(), live.id.clone()))
            .collect();
        self.unsaved
            .confirm_from_catalog(self.catalog.threads(), self.catalog.indices());
        let catalog = &self.catalog;
        let unsaved = &self.unsaved;
        self.live.retain(|target, live| {
            // Never remove an observer created or replaced after this full-list request started.
            if token.is_some_and(|tok| {
                tok.observer_generations.get(target) != Some(&live.observer_generation)
            }) {
                return true;
            }
            let key = (target.0.clone(), live.id.clone());
            if unsaved.contains(&target.0, &live.id) {
                return true;
            }
            if previously_unsaved.contains(&key) {
                // Saved catalog just confirmed this previously unsaved turn durable.
                return false;
            }
            if live.is_disconnected() {
                let Some(thread) = catalog.thread(&target.0) else {
                    return false;
                };
                let matching_saved = thread.turns.iter().rev().find(|turn| turn.id == live.id);
                if matching_saved.is_some_and(|saved| saved.status != TurnStatus::Running) {
                    return false;
                }
                if live.reload_in_flight() {
                    return true;
                }
                return matching_saved.is_some_and(|saved| saved.status == TurnStatus::Running);
            }
            if live.is_running() {
                return true;
            }
            let Some(thread) = catalog.thread(&target.0) else {
                return false;
            };
            let matching_saved = thread.turns.iter().rev().find(|turn| turn.id == live.id);
            !matching_saved.is_some_and(|saved| saved.status != TurnStatus::Running)
        });
        self.clear_save_warning_if_saved();
        self.rejoin_host_turns(cx);
        self.catalog.bump_revision();
        cx.emit(ProjectEvent::Catalog);
    }

    fn confirm_recovered_replies(&mut self, recovered: &[AgentThread]) -> bool {
        let mut changed = false;
        for row in recovered {
            let confirmed = self.unsaved.confirm_from_thread(row);
            if !confirmed.is_empty() {
                changed = true;
                let target = ThreadId(row.id.clone());
                if self
                    .live
                    .get(&target)
                    .is_some_and(|live| confirmed.iter().any(|(_, turn_id)| turn_id == &live.id))
                {
                    self.live.remove(&target);
                }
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
            recovered.retain(|row| !self.catalog.was_deleted_since(&row.id, generation));
        }
        if !recovered.is_empty() {
            self.confirm_recovered_replies(&recovered);
            if replace_rows {
                for row in recovered {
                    if only_if_newer {
                        self.catalog.upsert_if_newer(row);
                    } else {
                        self.catalog.replace_thread(row);
                    }
                }
            }
        }
        self.catalog.bump_revision();
        cx.emit(ProjectEvent::Catalog);
    }

    fn reconcile_recovered_threads_with_token(
        &mut self,
        mut recovered: Vec<AgentThread>,
        token: &ListRefreshToken,
        cx: &mut Context<Self>,
    ) -> bool {
        recovered.retain(|row| {
            !self
                .catalog
                .was_deleted_since(&row.id, token.catalog_mutation_generation)
        });
        let confirmed = if recovered.is_empty() {
            false
        } else {
            self.confirm_recovered_replies(&recovered)
        };
        if self.catalog.is_token_stale_refresh(token) {
            if confirmed {
                self.refresh_catalog_readonly(cx);
                self.catalog.bump_revision();
                cx.emit(ProjectEvent::Catalog);
            }
            return false;
        }
        if self.catalog.is_token_stale_mutation(token) {
            self.refresh_catalog_readonly(cx);
            if confirmed {
                self.catalog.bump_revision();
                cx.emit(ProjectEvent::Catalog);
            }
            return false;
        }
        for row in recovered {
            self.catalog.replace_thread(row);
        }
        self.catalog
            .accept_refresh_generation(token.refresh_generation);
        self.catalog.bump_mutation_generation();
        self.catalog.bump_revision();
        cx.emit(ProjectEvent::Catalog);
        true
    }

    fn reconcile_refresh_with_token(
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
                    && !self
                        .catalog
                        .was_deleted_since(&row.id, token.catalog_mutation_generation)
            });
            if recovered.is_empty() {
                false
            } else {
                self.confirm_recovered_replies(&recovered)
            }
        };
        let applied = self.reconcile_saved_threads_with_token_inner(threads, token, confirmed, cx);
        if !applied && confirmed {
            self.catalog.bump_revision();
            cx.emit(ProjectEvent::Catalog);
        }
        applied
    }

    fn refresh_catalog_readonly(&mut self, cx: &mut Context<Self>) {
        if self.is_remote() {
            if matches!(self.refresh, RefreshState::InFlight { .. }) {
                if self.store.is_some() {
                    self.refresh = RefreshState::InFlight {
                        followup_requested: true,
                    };
                }
                return;
            }
            self.refresh_remote(cx);
            return;
        }
        if matches!(self.refresh, RefreshState::InFlight { .. }) {
            if self.store.is_some() {
                self.refresh = RefreshState::InFlight {
                    followup_requested: true,
                };
            }
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        self.refresh = RefreshState::InFlight {
            followup_requested: false,
        };
        let token = self.catalog.begin_list_refresh(&self.live);
        let job = cx.background_spawn(async move { store.list_readonly() });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |this, cx| {
                let followup = matches!(
                    std::mem::take(&mut this.refresh),
                    RefreshState::InFlight {
                        followup_requested: true,
                    }
                );
                if let Ok(threads) = result {
                    this.reconcile_saved_threads_with_token(threads, &token, cx);
                }
                if followup && matches!(this.refresh, RefreshState::Idle) {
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
                    (store, executable, None, CliAgent::installed())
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
                            p.catalog.set_initial_threads(threads);
                            p.remote_fx = fx;
                            p.available_agents = agents;
                            p.runtime = Some(runtime);
                            p.rejoin_host_turns(cx);
                        }
                        Err(e) => p.set_error(user_error(
                            &e,
                            "Could not open the project’s thread history.",
                        )),
                    }
                    p.catalog.bump_revision();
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
            .filter(|_| self.is_remote() && matches!(self.refresh, RefreshState::Idle))
        else {
            return;
        };
        self.refresh = RefreshState::InFlight {
            followup_requested: false,
        };
        let token = self.catalog.begin_list_refresh(&self.live);
        let (op_id, _) = self.catalog.begin_tracked_operation();
        let records = self.unsaved.terminal_records();
        let job = cx.background_spawn(async move {
            let (persisted, _) = persist_recovered_batch(&store, records, " during SSH refresh");
            // Never run cancelling crash recovery during SSH refresh; completed
            // unsaved replies (including Explore proposals) may still be retained
            // in memory or arrive while the refresh is in flight.
            let list_result = store.list_readonly();
            (persisted, list_result)
        });
        cx.spawn(async move |weak, cx| {
            let (persisted, result) = job.await;
            let _ = weak.update(cx, |this, cx| {
                let followup = matches!(
                    std::mem::take(&mut this.refresh),
                    RefreshState::InFlight {
                        followup_requested: true,
                    }
                );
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
                this.catalog.finish_tracked_operation(op_id);
                if followup && matches!(this.refresh, RefreshState::Idle) {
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
            .catalog
            .threads()
            .iter()
            .filter_map(|thread| {
                let last = thread
                    .turns
                    .last()
                    .filter(|last| last.status == TurnStatus::Running)?;
                let turn = uuid::Uuid::parse_str(&last.id).ok()?;
                let target = ThreadId(thread.id.clone());
                if self.unsaved.contains(&thread.id, &last.id) || self.is_live_unsaved(&target) {
                    return None;
                }
                let blocked_by_live = self.live.get(&target).is_some_and(|live| {
                    (live.id == last.id && live.reload_in_flight())
                        || (live.is_running()
                            && (live.needs_manual_reconnect()
                                || !live.is_disconnected()
                                || live.is_reconnecting()
                                || (live.id == last.id
                                    && live.reconnect_attempts() >= MAX_AUTO_RECONNECT_ATTEMPTS)))
                });
                (!blocked_by_live)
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
        if let Some(prev) = self.live.get(target) {
            self.unsaved.sync_from_live_if_tracked(&target.0, prev);
        }
        let turn_str = turn.to_string();
        let prev_same_turn = self.live.get(target).filter(|live| live.id == turn_str);
        let attempts = if automatic {
            prev_same_turn
                .map_or(0, LiveTurn::reconnect_attempts)
                .saturating_add(1)
        } else {
            // A manual Reconnect performs one explicit attempt without restarting auto-retry.
            MAX_AUTO_RECONNECT_ATTEMPTS
        };
        let prev_cancel = prev_same_turn.is_some_and(LiveTurn::cancel_requested);
        let live = LiveTurn::new_reconnecting(turn_str, prompt, context, attempts, prev_cancel);
        let observer_generation = live.observer_generation;
        // Replacing `self.live` supersedes any delayed history reload or reload error from
        // the earlier observer instance automatically.
        self.live.insert(target.clone(), live);
        let job = cx.background_spawn(async move {
            StartOutcome {
                persisted: Vec::new(),
                result: runtime.rejoin(turn).map_err(StartError::StartTurn),
            }
        });
        self.watch_turn(
            target.clone(),
            turn,
            observer_generation,
            WatchOrigin::Rejoin,
            job,
            cx,
        );
    }

    pub fn reconnect(&mut self, target: &ThreadId, cx: &mut Context<Self>) {
        if self.is_live_unsaved(target) {
            return;
        }
        let Some((turn_uuid, prompt, context)) = self.live.get(target).and_then(|live| {
            if !live.is_running() || !live.is_disconnected() {
                return None;
            }
            let turn_uuid = uuid::Uuid::parse_str(&live.id).ok()?;
            Some((turn_uuid, live.prompt.clone(), live.context.clone()))
        }) else {
            return;
        };
        self.reattach_observer(target, turn_uuid, prompt, context, false, cx);
        self.turn_changed(target, true, cx);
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
            self.catalog.bump_revision();
        }
        cx.emit(ProjectEvent::Turn {
            target: target.clone(),
            summary_changed,
        });
    }

    pub fn busy(&self, target: &ThreadId) -> bool {
        self.live
            .get(target)
            .is_some_and(|t| t.is_running() || t.reload_in_flight())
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
        let (op_id, start_generation) = self.catalog.begin_tracked_operation();
        let job = cx.background_spawn(async move { create(store) });
        cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |p, cx| {
                p.creating = false;
                match result {
                    Ok(row) => {
                        let id = row.id.clone();
                        let deleted = p.catalog.was_deleted_since(&id, start_generation);
                        p.catalog.finish_tracked_operation(op_id);
                        if deleted {
                            p.catalog.bump_revision();
                            cx.emit(ProjectEvent::Catalog);
                            return;
                        }
                        p.catalog.clear_deleted_tombstone(&id);
                        p.catalog.upsert_if_newer(row);
                        p.catalog.bump_mutation_generation();
                        p.catalog.bump_revision();
                        cx.emit(ProjectEvent::Created { id, window });
                    }
                    Err(e) => {
                        p.catalog.finish_tracked_operation(op_id);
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
        let rename_op = (!deleting).then(|| self.catalog.begin_tracked_operation());
        let runtime = self.runtime.clone();
        let recovered_for_thread: Vec<_> = if !deleting {
            self.unsaved
                .terminal_records()
                .into_iter()
                .filter(|record| record.thread_id == id)
                .collect()
        } else {
            Vec::new()
        };
        let job = cx.background_spawn(async move {
            match change {
                ThreadChange::Rename(title) => {
                    let _ = persist_recovered_batch(&store, recovered_for_thread, " before rename");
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
                        p.catalog.remove_thread(&target.0);
                        p.attachments.remove(&target.0);
                        p.live.remove(&target);
                        p.unsaved.remove_thread(&target.0);
                        p.clear_save_warning_if_saved();
                        let deletion_generation = p.catalog.bump_mutation_generation();
                        p.catalog
                            .record_deleted(target.0.clone(), deletion_generation);
                        p.catalog.bump_revision();
                        cx.emit(ProjectEvent::Deleted {
                            target,
                            origin: row.origin().cloned(),
                        });
                    }
                    Ok(row) => {
                        if let Some((op_id, start_generation)) = rename_op {
                            let deleted = p.catalog.was_deleted_since(&target.0, start_generation)
                                || p.catalog.was_deleted_since(&row.id, start_generation);
                            p.catalog.finish_tracked_operation(op_id);
                            if deleted {
                                p.catalog.bump_revision();
                                cx.emit(ProjectEvent::Catalog);
                                return;
                            }
                            p.catalog.bump_mutation_generation();
                            p.reconcile_persisted_threads(
                                vec![row],
                                true,
                                false,
                                Some(start_generation),
                                cx,
                            );
                        } else {
                            p.catalog.bump_mutation_generation();
                            p.reconcile_persisted_threads(vec![row], true, false, None, cx);
                        }
                    }
                    Err(error) => {
                        if let Some((op_id, _)) = rename_op {
                            p.catalog.finish_tracked_operation(op_id);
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
        if let Some(live) = self.live.get(&target) {
            self.unsaved.sync_from_live_if_tracked(&target.0, live);
        }
        let (recovered_for_thread, has_non_terminal_unsaved) = if thread.is_some() {
            self.unsaved
                .records_for_thread(&id, self.catalog.thread(&id))
        } else {
            (Vec::new(), false)
        };
        if has_non_terminal_unsaved {
            bail!(
                "Could not confirm the previous reply in thread history yet. Retry saving before sending another message."
            );
        }
        let previous_unsaved_live = if thread.is_some() && self.is_live_unsaved(&target) {
            self.live.remove(&target).map(Box::new)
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
        let (op_id, start_generation) = self.catalog.begin_tracked_operation();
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
        let origin = if inline {
            WatchOrigin::Inline {
                op_id,
                start_generation,
            }
        } else if fresh {
            WatchOrigin::FreshRetry {
                op_id,
                start_generation,
            }
        } else {
            WatchOrigin::Reply {
                op_id,
                start_generation,
                submitted_prompt,
                submitted_attachments,
                previous_unsaved_live,
            }
        };
        self.clear_error();
        self.turn_changed(&target, true, cx);
        self.watch_turn(target, turn_id, observer_generation, origin, job, cx);
        Ok(submission)
    }

    fn watch_turn(
        &self,
        target: ThreadId,
        turn_id: uuid::Uuid,
        observer_generation: u64,
        mut origin: WatchOrigin,
        job: gpui_kit::Task<StartOutcome>,
        cx: &mut Context<Self>,
    ) {
        let owner = cx.entity();
        let submission = turn_id.to_string();
        cx.spawn(async move |weak, cx| {
            let _owner = owner;
            let outcome = job.await;
            let persisted = outcome.persisted;
            let mut running = match outcome.result {
                Ok(handle) => {
                    if !persisted.is_empty() {
                        let start_gen = origin.start_generation();
                        let _ = weak.update(cx, |p, cx| {
                            p.catalog.bump_mutation_generation();
                            p.reconcile_persisted_threads(persisted, true, true, start_gen, cx);
                        });
                    }
                    handle
                }
                Err(error) => {
                    let _ = weak.update(cx, |p, cx| {
                        let start_gen = origin.start_generation();
                        if !persisted.is_empty() {
                            p.catalog.bump_mutation_generation();
                            p.reconcile_persisted_threads(persisted, true, true, start_gen, cx);
                        }
                        if let Some(op_id) = origin.take_op_id() {
                            p.catalog.finish_tracked_operation(op_id);
                        }
                        let matches_current = p.live.get(&target).is_some_and(|t| {
                            t.id == submission && t.observer_generation == observer_generation
                        });
                        let restore_unsaved_live =
                            |p: &mut Self, previous: Option<Box<LiveTurn>>| {
                                if let Some(prev) = previous
                                    && p.unsaved.contains(&target.0, &prev.id)
                                {
                                    p.live.insert(target.clone(), *prev);
                                } else {
                                    p.live.remove(&target);
                                }
                            };
                        match error {
                            StartError::PersistPreviousReply(e) => {
                                let message = user_error(&e, PERSIST_BEFORE_FOLLOWUP_ERROR);
                                p.set_error(message.clone());
                                match origin {
                                    WatchOrigin::Reply {
                                        submitted_prompt,
                                        previous_unsaved_live,
                                        ..
                                    } => {
                                        if matches_current {
                                            restore_unsaved_live(p, previous_unsaved_live);
                                        }
                                        cx.emit(ProjectEvent::ReplySubmitted {
                                            target: target.clone(),
                                            submission: submission.clone(),
                                            prompt: submitted_prompt,
                                            error: Some(message),
                                        });
                                    }
                                    WatchOrigin::FreshRetry { .. } => {
                                        if matches_current {
                                            p.live.remove(&target);
                                        }
                                    }
                                    WatchOrigin::Inline { .. } | WatchOrigin::Rejoin => {
                                        if matches_current {
                                            p.live.remove(&target);
                                        }
                                    }
                                }
                                p.turn_changed(&target, true, cx);
                            }
                            StartError::StartTurn(e) => {
                                let message =
                                    user_error(&e, "Could not send the message. Try again.");
                                match origin {
                                    WatchOrigin::Rejoin => {
                                        if matches_current
                                            && let Some(t) = p.live.get_mut(&target)
                                            && let HostedTurnState::Running {
                                                connection,
                                                cancel_requested,
                                                ..
                                            } = &mut t.state
                                        {
                                            let attempts = match connection {
                                                ObserverConnection::Reconnecting { attempts } => {
                                                    *attempts
                                                }
                                                ObserverConnection::Connected {
                                                    reconnect_attempts,
                                                } => *reconnect_attempts,
                                                ObserverConnection::Disconnected {
                                                    recovery:
                                                        ReconnectPolicy::AutoRetry { attempts, .. },
                                                    ..
                                                } => *attempts,
                                                ObserverConnection::Disconnected {
                                                    recovery: ReconnectPolicy::ManualRequired,
                                                    ..
                                                } => MAX_AUTO_RECONNECT_ATTEMPTS,
                                            };
                                            let can_retry = attempts < MAX_AUTO_RECONNECT_ATTEMPTS
                                                && p.store.is_some()
                                                && p.runtime.is_some();
                                            *cancel_requested = false;
                                            *connection = ObserverConnection::Disconnected {
                                                reason: message,
                                                recovery: if can_retry {
                                                    ReconnectPolicy::AutoRetry {
                                                        attempts,
                                                        reload_in_flight: false,
                                                    }
                                                } else {
                                                    ReconnectPolicy::ManualRequired
                                                },
                                                reload_error: None,
                                            };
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
                                    }
                                    WatchOrigin::Inline { .. } => {
                                        if matches_current {
                                            p.live.remove(&target);
                                        }
                                        cx.emit(ProjectEvent::InlineSubmitted {
                                            id: submission.clone(),
                                            error: Some(message),
                                        });
                                        p.turn_changed(&target, true, cx);
                                    }
                                    WatchOrigin::Reply {
                                        submitted_prompt,
                                        previous_unsaved_live,
                                        ..
                                    } => {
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
                                    }
                                    WatchOrigin::FreshRetry { .. } => {
                                        if matches_current {
                                            p.finish(
                                                &target,
                                                observer_generation,
                                                TurnStatus::Failed(message),
                                                cx,
                                            );
                                        }
                                    }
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
                let start_generation = origin.start_generation();
                let is_rejoin = matches!(origin, WatchOrigin::Rejoin);
                if let Some(row) = running.created_thread.take() {
                    let id = row.id.clone();
                    let deleted = start_generation
                        .is_some_and(|start| p.catalog.was_deleted_since(&id, start));
                    if let Some(op_id) = origin.take_op_id() {
                        p.catalog.finish_tracked_operation(op_id);
                    }
                    if deleted {
                        if p.live.get(&target).is_some_and(|t| {
                            t.id == submission && t.observer_generation == observer_generation
                        }) {
                            p.live.remove(&target);
                        }
                        discarded_deleted = true;
                        p.catalog.bump_revision();
                        cx.emit(ProjectEvent::Catalog);
                        return;
                    }
                    p.catalog.clear_deleted_tombstone(&id);
                    p.catalog.upsert_if_newer(row);
                    p.catalog.bump_mutation_generation();
                    cx.emit(ProjectEvent::InlineSubmitted { id, error: None });
                    p.turn_changed(&target, true, cx);
                } else {
                    let deleted = start_generation
                        .is_some_and(|start| p.catalog.was_deleted_since(&target.0, start));
                    if let Some(op_id) = origin.take_op_id() {
                        p.catalog.finish_tracked_operation(op_id);
                    }
                    if deleted {
                        if p.live.get(&target).is_some_and(|t| {
                            t.id == submission && t.observer_generation == observer_generation
                        }) {
                            p.live.remove(&target);
                        }
                        discarded_deleted = true;
                        p.catalog.bump_revision();
                        cx.emit(ProjectEvent::Catalog);
                        return;
                    }
                    if !is_rejoin {
                        p.catalog.bump_mutation_generation();
                    }
                    if let WatchOrigin::Reply {
                        submitted_prompt,
                        submitted_attachments,
                        ..
                    } = origin
                    {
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
                if let Some(t) = p
                    .live
                    .get_mut(&target)
                    .filter(|t| t.id == submission && t.observer_generation == observer_generation)
                    && let HostedTurnState::Running {
                        connection,
                        cancel_requested,
                        handle,
                        ..
                    } = &mut t.state
                {
                    let reconnect_attempts = match connection {
                        ObserverConnection::Connected { reconnect_attempts } => *reconnect_attempts,
                        ObserverConnection::Reconnecting { attempts } => *attempts,
                        ObserverConnection::Disconnected {
                            recovery: ReconnectPolicy::AutoRetry { attempts, .. },
                            ..
                        } => *attempts,
                        ObserverConnection::Disconnected {
                            recovery: ReconnectPolicy::ManualRequired,
                            ..
                        } => MAX_AUTO_RECONNECT_ATTEMPTS,
                    };
                    *connection = ObserverConnection::Connected { reconnect_attempts };
                    if *cancel_requested {
                        pending_cancel = Some(running.cancel_with_outcome());
                    }
                    *handle = Some(Box::new(running));
                    notify_rejoin = is_rejoin;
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
                        if let Some(t) = p.live.get_mut(&target)
                            && let HostedTurnState::Running {
                                cancel_requested, ..
                            } = &mut t.state
                        {
                            *cancel_requested = false;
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
                        let is_tracked_unsaved = p.unsaved.contains(&target.0, &submission);
                        let Some(t) = p.live.get_mut(&target).filter(|t| {
                            t.id == submission && t.observer_generation == observer_generation
                        }) else {
                            return true;
                        };
                        let pending = t.permissions().len();
                        let previous_len = t.text.len();
                        let mut text_only = true;
                        let mut became_unsaved = is_tracked_unsaved;
                        let mut sync_unsaved = false;
                        for event in batch {
                            text_only &= matches!(event, TurnEvent::Text(_));
                            match event {
                                TurnEvent::Text(text) => {
                                    t.text.push_str(&text);
                                    if became_unsaved {
                                        sync_unsaved = true;
                                    }
                                }
                                TurnEvent::Provider { phase, started } => {
                                    t.provider = Some(ProviderProgress {
                                        started,
                                        phase: Some(phase),
                                    });
                                }
                                TurnEvent::Activity(text) => {
                                    if let Some(progress) = &mut t.provider {
                                        progress.phase = None;
                                    }
                                    t.activity.push(text);
                                    if became_unsaved {
                                        sync_unsaved = true;
                                    }
                                }
                                TurnEvent::Permission {
                                    request_id,
                                    title,
                                    options,
                                } => {
                                    if let HostedTurnState::Running { permissions, .. } =
                                        &mut t.state
                                    {
                                        permissions.push(Permission {
                                            id: request_id,
                                            title,
                                            choices: options,
                                        });
                                    }
                                }
                                TurnEvent::PermissionClosed(request) => {
                                    if let HostedTurnState::Running { permissions, .. } =
                                        &mut t.state
                                    {
                                        permissions.retain(|permission| permission.id != request);
                                    }
                                }
                                TurnEvent::ControlFailed(error) => {
                                    if let HostedTurnState::Running {
                                        cancel_requested, ..
                                    } = &mut t.state
                                    {
                                        *cancel_requested = false;
                                    }
                                    p.error = Some(error);
                                }
                                TurnEvent::Link(link) => {
                                    t.links.push(link);
                                    if became_unsaved {
                                        sync_unsaved = true;
                                    }
                                }
                                TurnEvent::HistoryWarning(warning) => {
                                    if matches!(warning, HistoryWarning::SaveReply) {
                                        became_unsaved = true;
                                        sync_unsaved = true;
                                    }
                                    p.error = Some(warning.message().into());
                                }
                                TurnEvent::Disconnected(reason) => {
                                    if sync_unsaved {
                                        p.unsaved.record_from_live(&target.0, t);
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
                                    if sync_unsaved {
                                        p.unsaved.record_from_live(&target.0, t);
                                    }
                                    p.finish(&target, observer_generation, status, cx);
                                    return true;
                                }
                                TurnEvent::FinishedUnsaved { status, warning } => {
                                    if matches!(warning, HistoryWarning::SaveReply) {
                                        p.unsaved.record_from_live(&target.0, t);
                                    }
                                    p.set_error(warning.message().into());
                                    p.finish(&target, observer_generation, status, cx);
                                    return true;
                                }
                            }
                        }
                        let new_len = t.text.len();
                        let new_pending = t.permissions().len();
                        if sync_unsaved {
                            p.unsaved.record_from_live(&target.0, t);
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
            t.id == turn_id && t.observer_generation == observer_generation && t.is_running()
        }) else {
            return;
        };
        let attempts = t.reconnect_attempts();
        if let HostedTurnState::Running {
            connection,
            permissions,
            ..
        } = &mut t.state
        {
            *connection = ObserverConnection::Disconnected {
                reason,
                recovery: ReconnectPolicy::AutoRetry {
                    attempts,
                    reload_in_flight: false,
                },
                reload_error: None,
            };
            permissions.clear();
        }
        self.unsaved.sync_from_live_if_tracked(&target.0, t);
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
        t.state = HostedTurnState::Finished {
            status,
            reload_in_flight: false,
            reload_error: None,
        };
        let turn_id = t.id.clone();
        self.unsaved.sync_from_live_if_tracked(&target.0, t);
        self.reload_thread(target.0.clone(), turn_id, observer_generation, cx);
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
                if p.unsaved.contains(&target.0, &turn_id) {
                    return;
                }
                let still_waiting = p.live.get(&target).is_some_and(|live| {
                    live.id == turn_id
                        && live.observer_generation == observer_generation
                        && matches!(
                            live.state,
                            HostedTurnState::Running {
                                connection: ObserverConnection::Disconnected {
                                    recovery: ReconnectPolicy::AutoRetry {
                                        reload_in_flight: false,
                                        ..
                                    },
                                    ..
                                },
                                ..
                            }
                        )
                });
                if !still_waiting {
                    return;
                }
                if p.store.is_none() {
                    if let Some(live) = p.live.get_mut(&target)
                        && let HostedTurnState::Running {
                            connection: ObserverConnection::Disconnected { recovery, .. },
                            ..
                        } = &mut live.state
                    {
                        *recovery = ReconnectPolicy::ManualRequired;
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
            && ThreadFreshness::has_additional_or_newer_turns(row, existing)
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
        let target = ThreadId(thread_id.clone());
        let Some(live) = self
            .live
            .get_mut(&target)
            .filter(|live| live.id == turn_id && live.observer_generation == observer_generation)
        else {
            return;
        };
        live.set_reload_in_flight(true);
        let (op_id, start_generation) = self.catalog.begin_tracked_operation();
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
                let deleted = p.catalog.was_deleted_since(&thread_id, start_generation)
                    || result
                        .as_ref()
                        .is_ok_and(|(row, _)| p.catalog.was_deleted_since(&row.id, start_generation));
                p.catalog.finish_tracked_operation(op_id);
                let target = ThreadId(thread_id.clone());
                let valid_in_flight = p.live.get(&target).is_some_and(|live| {
                    live.id == turn_id
                        && live.observer_generation == observer_generation
                        && live.reload_in_flight()
                });
                if !valid_in_flight {
                    p.maybe_refresh_after_invalidated_reload(
                        &thread_id,
                        observer_generation,
                        deleted,
                        &result,
                        cx,
                    );
                    return;
                }
                if let Some(live) = p.live.get_mut(&target) {
                    live.set_reload_in_flight(false);
                }
                if deleted {
                    if let Some(live) = p.live.remove(&target) {
                        p.unsaved.sync_from_live_if_tracked(&target.0, &live);
                    }
                    p.clear_save_warning_if_saved();
                    p.turn_changed(&target, true, cx);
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
                    if let Some(live) = p.live.remove(&target) {
                        let needs_unsaved_preserve = (p.unsaved.contains(&target.0, &live.id)
                            || (!live.is_disconnected() && *live.status() == TurnStatus::Complete))
                            && !saved_confirms_unsaved(&accepted, &live.text, live.status());
                        if needs_unsaved_preserve {
                            p.unsaved.record_from_live(&target.0, &live);
                        }
                    }
                    p.clear_save_warning_if_saved();
                    p.rejoin_host_turns(cx);
                    p.turn_changed(&target, true, cx);
                    return;
                }
                match result {
                    Ok((row, host_live)) => {
                        let was_unsaved = p.unsaved.contains(&thread_id, &turn_id);
                        p.unsaved.confirm_from_thread(&row);
                        let still_unsaved = p.unsaved.contains(&thread_id, &turn_id);
                        let mut remove_live = false;
                        let mut record_unsaved = false;
                        let mut reattach: Option<(uuid::Uuid, String, TurnContext)> = None;
                        let has_runtime = p.runtime.is_some();
                        if let Some(live) = p.live.get_mut(&target) {
                            live.set_reload_error(None);
                            let saved = row.turns.iter().rev().find(|t| t.id == turn_id);
                            if was_unsaved {
                                if !still_unsaved {
                                    remove_live = true;
                                } else {
                                    record_unsaved = true;
                                    p.set_error(HistoryWarning::SaveReply.message().into());
                                }
                            } else if let HostedTurnState::Running {
                                connection:
                                    ObserverConnection::Disconnected {
                                        reason,
                                        recovery,
                                        ..
                                    },
                                ..
                            } = &mut live.state
                            {
                                let attempts = match *recovery {
                                    ReconnectPolicy::AutoRetry { attempts, .. } => attempts,
                                    ReconnectPolicy::ManualRequired => MAX_AUTO_RECONNECT_ATTEMPTS,
                                };
                                if let Some(saved) =
                                    saved.filter(|s| s.status == TurnStatus::Running)
                                {
                                    let confirmed_dead = matches!(host_live, Some(Ok(false)));
                                    if confirmed_dead || attempts >= MAX_AUTO_RECONNECT_ATTEMPTS {
                                        *recovery = ReconnectPolicy::ManualRequired;
                                        *reason = if confirmed_dead {
                                            "The host agent is no longer running. Reconnect to check its status.".into()
                                        } else {
                                            "Lost connection to the agent. Reconnect to check its status.".into()
                                        };
                                    } else if has_runtime {
                                        if let Ok(turn_uuid) = uuid::Uuid::parse_str(&turn_id) {
                                            reattach = Some((
                                                turn_uuid,
                                                saved.prompt.clone(),
                                                saved.context.clone(),
                                            ));
                                        } else {
                                            *recovery = ReconnectPolicy::ManualRequired;
                                            *reason = "Lost connection to the agent. Reconnect to check its status.".into();
                                        }
                                    }
                                } else {
                                    remove_live = true;
                                }
                            } else if let HostedTurnState::Finished { status, .. } = &live.state
                                && let Some(saved) = saved
                            {
                                if saved.status == *status {
                                    remove_live = true;
                                } else {
                                    record_unsaved = true;
                                    p.set_error(HistoryWarning::SaveReply.message().into());
                                }
                            }
                        }
                        if record_unsaved
                            && let Some(live) = p.live.get(&target)
                        {
                            p.unsaved.record_from_live(&target.0, live);
                        }
                        if remove_live {
                            p.live.remove(&target);
                        }
                        p.clear_save_warning_if_saved();
                        let existing_ahead = p.thread(&thread_id).is_some_and(|existing| {
                            ThreadFreshness::has_additional_or_newer_turns(existing, &row)
                        });
                        if !existing_ahead {
                            p.catalog.replace_thread(row);
                            p.catalog.bump_mutation_generation();
                        }
                        if let Some((turn_uuid, prompt, context)) = reattach {
                            p.reattach_observer(&target, turn_uuid, prompt, context, true, cx);
                        } else if remove_live {
                            p.rejoin_host_turns(cx);
                        }
                    }
                    Err(e) => {
                        let error = user_error(&e, "Could not reload thread history.");
                        let was_unsaved = p.unsaved.contains(&thread_id, &turn_id);
                        let mut record_unsaved = false;
                        let mut retry_reload = false;
                        let has_store = p.store.is_some();
                        if let Some(live) = p.live.get_mut(&target) {
                            live.set_reload_error(Some(error));
                            if was_unsaved
                                || matches!(
                                    live.state,
                                    HostedTurnState::Finished {
                                        status: TurnStatus::Complete,
                                        ..
                                    }
                                )
                            {
                                record_unsaved = true;
                            } else if let HostedTurnState::Running {
                                connection:
                                    ObserverConnection::Disconnected {
                                        reason, recovery, ..
                                    },
                                ..
                            } = &mut live.state
                            {
                                match recovery {
                                    ReconnectPolicy::AutoRetry { attempts, .. }
                                        if *attempts < MAX_AUTO_RECONNECT_ATTEMPTS && has_store =>
                                    {
                                        *attempts += 1;
                                        retry_reload = true;
                                    }
                                    _ => {
                                        *recovery = ReconnectPolicy::ManualRequired;
                                        *reason = "Lost connection to the agent. Reconnect to check its status.".into();
                                    }
                                }
                            }
                        }
                        if record_unsaved
                            && let Some(live) = p.live.get(&target)
                        {
                            p.unsaved.record_from_live(&target.0, live);
                        }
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
                    if let Some(t) = p.live.get_mut(&target).filter(|t| t.id == turn_id)
                        && let HostedTurnState::Running {
                            cancel_requested, ..
                        } = &mut t.state
                    {
                        *cancel_requested = false;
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
            let HostedTurnState::Running {
                cancel_requested,
                handle,
                ..
            } = &mut t.state
            else {
                return None;
            };
            if *cancel_requested {
                return None;
            }
            *cancel_requested = true;
            let dispatch = handle.as_deref().map(RunningTurn::cancel_with_outcome);
            Some((t.id.clone(), dispatch))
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
                if let Some(t) = self.live.get_mut(target)
                    && let HostedTurnState::Running {
                        cancel_requested, ..
                    } = &mut t.state
                {
                    *cancel_requested = false;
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
        let Some(t) = self.live.get_mut(target) else {
            return;
        };
        let HostedTurnState::Running {
            permissions,
            handle: Some(handle),
            ..
        } = &mut t.state
        else {
            return;
        };
        if !permissions.iter().any(|p| p.id == request) {
            return;
        }
        match handle.answer(request, option) {
            Ok(()) if !hosted => permissions.retain(|p| p.id != request),
            Ok(()) => {}
            Err(e) => self.set_error(user_error(&e, "Could not send your choice to the agent.")),
        }
        self.turn_changed(target, true, cx);
    }

    #[cfg(test)]
    pub(crate) fn with_threads(root: PathBuf, threads: Vec<AgentThread>) -> Self {
        let mut catalog = CatalogLedger::default();
        catalog.set_initial_threads(threads);
        Self {
            root,
            catalog,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_store(&mut self, store: ThreadStore) {
        self.store = Some(store);
    }

    #[cfg(test)]
    pub(crate) fn insert_test_unsaved_hosted_reply(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        prompt: &str,
        text: &str,
        status: TurnStatus,
    ) {
        let target = ThreadId(thread_id.to_owned());
        let mut live = if status == TurnStatus::Running {
            LiveTurn::new(
                turn_id.to_owned(),
                prompt.to_owned(),
                TurnContext::default(),
            )
        } else {
            LiveTurn::with_state(
                turn_id.to_owned(),
                prompt.to_owned(),
                TurnContext::default(),
                HostedTurnState::Finished {
                    status,
                    reload_in_flight: false,
                    reload_error: None,
                },
            )
        };
        live.text = text.to_owned();
        self.unsaved.record_from_live(thread_id, &live);
        self.live.insert(target, live);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use std::{cell::RefCell, fs, os::unix::fs::PermissionsExt as _, rc::Rc};

    fn test_adapter() -> AdapterConfig {
        AdapterConfig {
            cli: None,
            executable: "/usr/bin/false".into(),
            arguments: vec![],
        }
    }

    fn turn_json(
        id: &str,
        prompt: &str,
        response: &str,
        status: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "actor": "agent",
            "prompt": prompt,
            "response": response,
            "activity": [],
            "links": [],
            "context": { "attachments": [] },
            "status": status
        })
    }

    fn thread_json(
        id: &str,
        title: &str,
        updated: u128,
        turns: Vec<serde_json::Value>,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "title": title,
            "agent": { "executable": "/usr/bin/false", "arguments": [] },
            "updated": updated,
            "turns": turns
        })
    }

    fn make_thread(
        id: &str,
        title: &str,
        updated: u128,
        turns: Vec<serde_json::Value>,
    ) -> AgentThread {
        serde_json::from_value(thread_json(id, title, updated, turns)).unwrap()
    }

    fn thread_file_in(state_dir: &Path, thread_id: &str) -> PathBuf {
        let dir = fs::read_dir(state_dir.join("threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        dir.join(format!("{thread_id}.json"))
    }

    fn write_turns(
        state_dir: &Path,
        base: &AgentThread,
        updated: Option<u128>,
        turns: Vec<serde_json::Value>,
    ) {
        let mut record = serde_json::to_value(base).unwrap();
        if let Some(u) = updated {
            record["updated"] = serde_json::json!(u);
        }
        record["turns"] = serde_json::Value::Array(turns);
        fs::write(
            thread_file_in(state_dir, &base.id),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }

    fn write_helper(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn live_turn(id: &str, prompt: &str) -> LiveTurn {
        LiveTurn::new(id.to_owned(), prompt.to_owned(), TurnContext::default())
    }

    fn set_disconnected(live: &mut LiveTurn, reason: &str, manual: bool) {
        live.state = HostedTurnState::Running {
            connection: ObserverConnection::Disconnected {
                reason: reason.to_owned(),
                recovery: if manual {
                    ReconnectPolicy::ManualRequired
                } else {
                    ReconnectPolicy::AutoRetry {
                        attempts: 0,
                        reload_in_flight: false,
                    }
                },
                reload_error: None,
            },
            permissions: Vec::new(),
            cancel_requested: false,
            handle: None,
        };
    }

    fn set_reconnecting(live: &mut LiveTurn, attempts: u32) {
        live.state = HostedTurnState::Running {
            connection: ObserverConnection::Reconnecting { attempts },
            permissions: Vec::new(),
            cancel_requested: false,
            handle: None,
        };
    }

    fn set_connected_preserving_attempts(live: &mut LiveTurn) {
        let attempts = live.reconnect_attempts();
        live.state = HostedTurnState::Running {
            connection: ObserverConnection::Connected {
                reconnect_attempts: attempts,
            },
            permissions: Vec::new(),
            cancel_requested: false,
            handle: None,
        };
    }

    fn reconcile_fresh(p: &mut Project, threads: Vec<AgentThread>, cx: &mut Context<Project>) {
        let token = p.catalog.begin_list_refresh(&p.live);
        assert!(p.reconcile_saved_threads_with_token(threads, &token, cx));
    }

    fn remote_stub(executable: PathBuf) -> SshConnection {
        SshConnection {
            destination: "user@remote".into(),
            executable,
        }
    }

    fn wait_until(
        cx: &mut TestAppContext,
        message: &str,
        mut predicate: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if predicate(cx) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn drain_background(cx: &mut TestAppContext, marker: &Path) {
        wait_until(cx, "timed out waiting for helper marker", |_| {
            marker.exists()
        });
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn failed_history_save_leaves_the_completed_reply_visible(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let first = store.create("Thread", test_adapter()).unwrap();
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(
                "turn-1",
                "Inspect",
                "",
                serde_json::json!("Running"),
            )],
        );

        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root, vec![first]);
            p.set_test_store(store.clone());
            let mut reply = live_turn("turn-1", "Inspect");
            let observer_gen = reply.observer_generation;
            reply.text = "42".into();
            p.live.insert(target.clone(), reply);
            p.finish(&target, observer_gen, TurnStatus::Complete, cx);
            p
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let state = project.read(cx);
            assert_eq!(*state.live[&target].status(), TurnStatus::Complete);
            assert_eq!(state.live[&target].text, "42");
            assert_eq!(
                state.error.as_deref(),
                Some(HistoryWarning::SaveReply.message())
            );
        });
        assert_eq!(
            store.read_saved(&target.0).unwrap().turns[0].status,
            TurnStatus::Running
        );
    }

    #[gpui_kit::test]
    fn finishing_one_turn_refreshes_only_its_thread(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let first = store.create("First", test_adapter()).unwrap();
        let other = store.create("Second", test_adapter()).unwrap();
        let rows = store.list().unwrap();

        // Corrupt the sibling thread file; finishing `first` must still refresh cleanly.
        fs::write(thread_file_in(&state, &other.id), b"{").unwrap();
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(
                "turn-1",
                "Inspect",
                "42",
                serde_json::json!("Complete"),
            )],
        );

        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root, rows);
            p.set_test_store(store);
            let live = live_turn("turn-1", "Inspect");
            let observer_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.finish(&target, observer_gen, TurnStatus::Complete, cx);
            assert!(p.busy(&target));
            p
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.error.is_none(), "{:?}", p.error);
            assert!(!p.busy(&target));
            assert!(!p.live.contains_key(&target));
            assert_eq!(p.thread(&first.id).unwrap().turns[0].response, "42");
            assert_eq!(p.thread(&other.id).unwrap().title, "Second");
        });
    }

    #[gpui_kit::test]
    fn ssh_observer_disconnect_never_marks_unsaved_and_allows_rejoin_and_close(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let first = store.create("SSH Thread", test_adapter()).unwrap();
        let turn_id = uuid::Uuid::new_v4().to_string();
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(&turn_id, "Run", "", serde_json::json!("Running"))],
        );

        let lock_path = thread_file_in(&state, &first.id).with_extension("lock");
        let host_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .unwrap();
        host_lock.try_lock().unwrap();

        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.set_test_store(store.clone());
            let live = live_turn(&turn_id, "Run");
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
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.unsaved_hosted_replies().is_empty());
            let live = p.live.get(&target).expect("active remote turn stays live");
            assert_eq!(*live.status(), TurnStatus::Running);
            assert!(live.disconnected_reason().is_some());
            assert!(!p.is_live_unsaved(&target));
        });

        // Reconciling while Running triggers auto-reattach; failed rejoin keeps Running + Disconnected.
        let rejoin_runtime = Arc::new(AgentRuntime::new(
            store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));
        let prev_gen = project.read_with(cx, |p, _| p.live[&target].observer_generation);
        project.update(cx, |p, cx| {
            p.runtime = Some(rejoin_runtime);
            let running_row = store.read_latest(&first.id).unwrap();
            reconcile_fresh(p, vec![running_row], cx);
            let live = p.live.get(&target).expect("reattached observer");
            assert_eq!(*live.status(), TurnStatus::Running);
            assert!(live.is_reconnecting());
            assert!(live.observer_generation > prev_gen);
            assert!(!p.has_unsaved_hosted_replies());
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p.live.get(&target).expect("running turn stays live");
            assert_eq!(*live.status(), TurnStatus::Running);
            assert!(live.disconnected_reason().is_some());
            assert!(!p.has_unsaved_hosted_replies());
        });

        // Reload confirming Running with live host lock also auto-reattaches.
        let gen_before_reload = project.update(cx, |p, cx| {
            let live = live_turn(&turn_id, "Run");
            let observer_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, observer_gen, "SSH dropped".into(), cx);
            observer_gen
        });
        cx.run_until_parked();
        drop(host_lock);
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p.live.get(&target).expect("reload reattached");
            assert!(live.observer_generation > gen_before_reload);
            assert_eq!(*live.status(), TurnStatus::Running);
            assert!(!p.has_unsaved_hosted_replies());
        });

        // Disconnecting after host already saved Complete clears live cleanly.
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(
                &turn_id,
                "Run",
                "finished on host",
                serde_json::json!("Complete"),
            )],
        );
        project.update(cx, |p, cx| {
            p.runtime = None;
            let live = live_turn(&turn_id, "Run");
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
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let first = store.create("Race Thread", test_adapter()).unwrap();
        let turn_id = uuid::Uuid::new_v4().to_string();
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(
                &turn_id,
                "Run",
                "done",
                serde_json::json!("Complete"),
            )],
        );

        let target = ThreadId(first.id.clone());
        let mut replacement_gen = 0;
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.set_test_store(store);
            let obs1 = live_turn(&turn_id, "Run");
            let gen1 = obs1.observer_generation;
            p.live.insert(target.clone(), obs1);
            p.observer_disconnected(&target, &turn_id, gen1, "SSH dropped".into(), cx);
            assert!(p.live[&target].reload_in_flight());

            let obs2 = live_turn(&turn_id, "Run");
            replacement_gen = obs2.observer_generation;
            assert!(replacement_gen > gen1);
            p.live.insert(target.clone(), obs2);
            p
        });

        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            let live = p
                .live
                .get(&target)
                .expect("delayed response from obs1 must not remove obs2");
            assert_eq!(live.observer_generation, replacement_gen);
            assert_eq!(*live.status(), TurnStatus::Running);
            assert!(!live.is_disconnected());
        });
    }

    #[gpui_kit::test]
    fn disconnect_between_save_reply_warning_and_finished_preserves_reply_across_reload(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let first = store
            .create("SaveReply Disconnect", test_adapter())
            .unwrap();
        let turn_id = uuid::Uuid::new_v4().to_string();
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(
                &turn_id,
                "Summarize",
                "",
                serde_json::json!("Running"),
            )],
        );

        let target = ThreadId(first.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.set_test_store(store.clone());
            p.insert_test_unsaved_hosted_reply(
                &first.id,
                &turn_id,
                "Summarize",
                "unsaved reply before disconnect",
                TurnStatus::Running,
            );
            p.set_error(HistoryWarning::SaveReply.message().into());
            let obs_gen = p.live[&target].observer_generation;
            p.observer_disconnected(&target, &turn_id, obs_gen, "SSH dropped".into(), cx);
            p
        });

        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.live.contains_key(&target));
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["unsaved reply before disconnect"]
            );
        });

        // Crash recovery writing Failed with empty text must NOT clear the retained reply.
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(
                &turn_id,
                "Summarize",
                "",
                serde_json::json!({"Failed": "The app closed before the agent finished."}),
            )],
        );
        project.update(cx, |p, cx| {
            let row = store.read_latest(&first.id).unwrap();
            reconcile_fresh(p, vec![row], cx);
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["unsaved reply before disconnect"]
            );
        });

        // Only Complete with exact reply text clears unsaved entry and SaveReply warning.
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(
                &turn_id,
                "Summarize",
                "unsaved reply before disconnect",
                serde_json::json!("Complete"),
            )],
        );
        project.update(cx, |p, cx| {
            let row = store.read_latest(&first.id).unwrap();
            reconcile_fresh(p, vec![row], cx);
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
        });
    }

    #[gpui_kit::test]
    fn stop_recovers_from_failed_command_after_observer_disconnect(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cancel_count = root.join("cancel_count.txt");
        let turn_uuid = uuid::Uuid::new_v4();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let row_json = thread_json(
            &thread_id,
            "Stop test",
            1,
            vec![turn_json(
                &turn_uuid.to_string(),
                "Run",
                "",
                serde_json::json!("Running"),
            )],
        );
        let helper = write_helper(
            &root,
            "fake-stop-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
if "Observe" in req:
    sys.stdout.write(json.dumps({{"error": {{"message": "observer stream gone"}}}}) + "\n")
elif "Read" in req:
    sys.stdout.write(json.dumps({{"ok": {{"value": {row}}}}}) + "\n")
elif "TurnLive" in req:
    sys.stdout.write(json.dumps({{"ok": {{"value": False}}}}) + "\n")
elif "Control" in req:
    counter = Path({counter:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    resp = {{"error": {{"message": "temporary cancel failure"}}}} if n == 0 else {{"ok": {{"value": None}}}}
    sys.stdout.write(json.dumps(resp) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                row = row_json,
                counter = cancel_count.display().to_string(),
            ),
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let thread: AgentThread = serde_json::from_value(row_json).unwrap();
        let target = ThreadId(thread.id.clone());

        let running = runtime.rejoin(turn_uuid).unwrap();
        assert!(matches!(
            running.events.recv_blocking().unwrap(),
            TurnEvent::Disconnected(_)
        ));
        running.events.close();

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![thread]);
            p.set_test_store(store);
            p.runtime = Some(runtime);
            let mut live = live_turn(&turn_uuid.to_string(), "Run");
            let obs_gen = live.observer_generation;
            if let HostedTurnState::Running { handle, .. } = &mut live.state {
                *handle = Some(Box::new(running));
            }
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

        // Exercise both disconnected with handle AND disconnected with handle == None.
        for drop_handle in [false, true] {
            if drop_handle {
                fs::write(&cancel_count, "0").unwrap();
                project.update(cx, |p, _| {
                    if let HostedTurnState::Running {
                        handle,
                        cancel_requested,
                        ..
                    } = &mut p.live.get_mut(&target).unwrap().state
                    {
                        *handle = None;
                        *cancel_requested = false;
                    }
                    p.error = None;
                });
            }
            project.update(cx, |p, cx| {
                assert!(p.live[&target].disconnected_reason().is_some());
                p.cancel(&target, cx);
                assert!(p.live[&target].cancel_requested());
            });
            cx.run_until_parked();
            cx.update(|cx| {
                let p = project.read(cx);
                assert!(!p.live[&target].cancel_requested());
                assert!(p.error.is_some());
            });
            assert_eq!(fs::read_to_string(&cancel_count).unwrap().trim(), "1");

            project.update(cx, |p, cx| {
                p.cancel(&target, cx);
                assert!(p.live[&target].cancel_requested());
            });
            cx.run_until_parked();
            assert_eq!(fs::read_to_string(&cancel_count).unwrap().trim(), "2");
            assert!(project.read_with(cx, |p, _| p.live[&target].cancel_requested()));
        }
    }

    #[gpui_kit::test]
    fn dead_host_and_exhausted_retries_switch_to_manual_reconnect_without_looping(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let first = store.create("Dead Host", test_adapter()).unwrap();
        let turn_id = uuid::Uuid::new_v4().to_string();
        write_turns(
            &state,
            &first,
            None,
            vec![turn_json(&turn_id, "Run", "", serde_json::json!("Running"))],
        );

        let target = ThreadId(first.id.clone());
        let runtime = Arc::new(AgentRuntime::new(
            store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));

        // Part A: Dead host (no lock held) switches straight to manual Reconnect.
        let initial_gen = std::cell::Cell::new(0u64);
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![first.clone()]);
            p.set_test_store(store.clone());
            p.runtime = Some(runtime);
            let live = live_turn(&turn_id, "Run");
            let obs_gen = live.observer_generation;
            initial_gen.set(obs_gen);
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, obs_gen, "host died".into(), cx);
            p
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let live = &project.read(cx).live[&target];
            assert_eq!(live.observer_generation, initial_gen.get());
            assert!(live.needs_manual_reconnect());
        });

        // Part B: Live host exhausting MAX_AUTO_RECONNECT_ATTEMPTS switches to manual Reconnect.
        let host_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(thread_file_in(&state, &first.id).with_extension("lock"))
            .unwrap();
        host_lock.try_lock().unwrap();

        project.update(cx, |p, _| {
            p.live.insert(target.clone(), live_turn(&turn_id, "Run"));
        });
        for attempt in 1..=MAX_AUTO_RECONNECT_ATTEMPTS {
            let before_gen = project.update(cx, |p, cx| {
                let live = p.live.get_mut(&target).unwrap();
                set_connected_preserving_attempts(live);
                let obs_gen = live.observer_generation;
                p.observer_disconnected(&target, &turn_id, obs_gen, "flaky SSH".into(), cx);
                obs_gen
            });
            cx.run_until_parked();
            cx.update(|cx| {
                let live = &project.read(cx).live[&target];
                assert!(live.observer_generation > before_gen);
                assert_eq!(live.reconnect_attempts(), attempt);
            });
        }

        let exhausted_gen = project.update(cx, |p, cx| {
            let live = p.live.get_mut(&target).unwrap();
            set_connected_preserving_attempts(live);
            let obs_gen = live.observer_generation;
            p.observer_disconnected(&target, &turn_id, obs_gen, "flaky SSH again".into(), cx);
            obs_gen
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let live = &project.read(cx).live[&target];
            assert_eq!(live.observer_generation, exhausted_gen);
            assert!(live.needs_manual_reconnect());
        });

        project.update(cx, |p, cx| {
            let row = store.read_latest(&first.id).unwrap();
            reconcile_fresh(p, vec![row], cx);
            assert_eq!(p.live[&target].observer_generation, exhausted_gen);
            assert!(p.live[&target].needs_manual_reconnect());

            p.reconnect(&target, cx);
            assert!(p.live[&target].observer_generation > exhausted_gen);
            assert!(p.live[&target].is_reconnecting());
        });
        cx.run_until_parked();
        drop(host_lock);
    }

    #[gpui_kit::test]
    fn stale_full_thread_list_response_preserves_replacement_observer(cx: &mut TestAppContext) {
        let target = ThreadId("t-race".into());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                "/remote".into(),
                vec![make_thread(
                    "t-race",
                    "t-race",
                    1,
                    vec![turn_json(
                        "turn-1",
                        "Prompt",
                        "",
                        serde_json::json!("Running"),
                    )],
                )],
            );
            let mut obs1 = live_turn("turn-1", "Prompt");
            set_disconnected(&mut obs1, "SSH dropped", false);
            p.live.insert(target.clone(), obs1);
            p
        });

        project.update(cx, |p, cx| {
            let stale_token = p.catalog.begin_list_refresh(&p.live);

            let mut obs2 = live_turn("turn-1", "Prompt");
            set_reconnecting(&mut obs2, 1);
            let obs2_gen = obs2.observer_generation;
            p.live.insert(target.clone(), obs2);

            let new_target = ThreadId("t-new".into());
            p.catalog.replace_thread(make_thread(
                "t-new",
                "t-new",
                1,
                vec![turn_json(
                    "turn-new",
                    "Prompt",
                    "",
                    serde_json::json!("Running"),
                )],
            ));
            let mut new_obs = live_turn("turn-new", "Prompt");
            set_reconnecting(&mut new_obs, 1);
            let new_obs_gen = new_obs.observer_generation;
            p.live.insert(new_target.clone(), new_obs);

            p.reconcile_saved_threads_with_token(
                vec![make_thread(
                    "t-race",
                    "t-race",
                    1,
                    vec![turn_json(
                        "turn-1",
                        "Prompt",
                        "old",
                        serde_json::json!("Complete"),
                    )],
                )],
                &stale_token,
                cx,
            );
            assert_eq!(p.live[&target].observer_generation, obs2_gen);
            assert_eq!(p.live[&new_target].observer_generation, new_obs_gen);
            assert!(p.thread("t-new").is_some());

            // Out-of-order refresh generations ignore older responses.
            let older_token = p.catalog.begin_list_refresh(&p.live);
            let newer_token = p.catalog.begin_list_refresh(&p.live);
            p.reconcile_saved_threads_with_token(
                vec![make_thread(
                    "t-race",
                    "t-race",
                    1,
                    vec![turn_json(
                        "turn-1",
                        "Prompt",
                        "fresh",
                        serde_json::json!("Complete"),
                    )],
                )],
                &newer_token,
                cx,
            );
            p.reconcile_saved_threads_with_token(
                vec![make_thread(
                    "t-race",
                    "t-race",
                    1,
                    vec![turn_json(
                        "turn-1",
                        "Prompt",
                        "",
                        serde_json::json!("Running"),
                    )],
                )],
                &older_token,
                cx,
            );
            assert_eq!(p.thread("t-race").unwrap().turns[0].response, "fresh");
        });
    }

    #[gpui_kit::test]
    fn ssh_refresh_before_retry_save_persists_unsaved_reply_and_never_calls_cancelling_list(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log_file = root.join("calls.jsonl");
        let mode_file = root.join("mode.txt");
        fs::write(&mode_file, "readonly").unwrap();

        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let running_json = thread_json(
            &thread_id,
            "Explore SSH",
            1,
            vec![turn_json(
                &turn_id,
                "Explore",
                "",
                serde_json::json!("Running"),
            )],
        );
        let saved_json = thread_json(
            &thread_id,
            "Explore SSH",
            2,
            vec![turn_json(
                &turn_id,
                "Explore",
                "Explore proposal ready.",
                serde_json::json!("Complete"),
            )],
        );

        let helper = write_helper(
            &root,
            "fake-ssh-refresh-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
with Path({log:?}).open("a") as f:
    f.write(op + "\n")
mode = Path({mode:?}).read_text().strip()
if op == "RecoverReply":
    resp = {{"error": {{"message": "storage still read-only"}}}} if mode == "readonly" else {{"ok": {{"value": {saved}}}}}
elif op == "ListReadOnly":
    resp = {{"ok": {{"value": [{running} if mode == "readonly" else {saved}]}}}}
elif op == "List":
    resp = {{"error": {{"message": "cancelling List must NEVER be called during SSH refresh"}}}}
else:
    resp = {{"ok": {{"value": None}}}}
sys.stdout.write(json.dumps(resp) + "\n")
sys.stdout.flush()
"#,
                log = log_file.display().to_string(),
                mode = mode_file.display().to_string(),
                running = running_json,
                saved = saved_json,
            ),
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![serde_json::from_value(running_json).unwrap()],
            );
            p.set_test_store(store);
            p.remote = Some(remote_stub(helper.clone()));
            p.insert_test_unsaved_hosted_reply(
                &thread_id,
                &turn_id,
                "Explore",
                "Explore proposal ready.",
                TurnStatus::Complete,
            );
            p.set_error(HistoryWarning::SaveReply.message().into());
            p
        });

        project.update(cx, |p, cx| p.refresh_remote(cx));
        cx.run_until_parked();
        assert_eq!(
            fs::read_to_string(&log_file)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            vec!["RecoverReply", "ListReadOnly"]
        );
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(p.unsaved_hosted_replies(), vec!["Explore proposal ready."]);
        });

        fs::write(&mode_file, "writable").unwrap();
        fs::write(&log_file, "").unwrap();
        project.update(cx, |p, cx| p.refresh_remote(cx));
        cx.run_until_parked();
        assert_eq!(
            fs::read_to_string(&log_file)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            vec!["RecoverReply", "ListReadOnly"]
        );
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
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_uuid = uuid::Uuid::new_v4();
        let turn_id = turn_uuid.to_string();
        let running_json = thread_json(
            &thread_id,
            "Atomic Unsaved",
            1,
            vec![turn_json(
                &turn_id,
                "Analyze",
                "",
                serde_json::json!("Running"),
            )],
        );

        let helper = write_helper(
            &root,
            "fake-atomic-unsaved-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
if op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 0, "data": {{"Text": "atomic unsaved reply"}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 1, "data": {{"FinishedUnsaved": {{"status": "Complete", "warning": "SaveReply"}}}}}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
elif op == "Read":
    sys.stdout.write(json.dumps({{"ok": {{"value": {running}}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
sys.stdout.flush()
"#,
                running = running_json,
            ),
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let running_thread: AgentThread = serde_json::from_value(running_json).unwrap();
        let target = ThreadId(thread_id.clone());

        let running = runtime.rejoin(turn_uuid).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while running.events.len() < 2 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![running_thread]);
            p.set_test_store(store);
            p.runtime = Some(runtime);
            let live = live_turn(&turn_id, "Analyze");
            let observer_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.watch_turn(
                target.clone(),
                turn_uuid,
                observer_gen,
                WatchOrigin::Rejoin,
                gpui_kit::Task::ready(StartOutcome {
                    persisted: Vec::new(),
                    result: Ok(running),
                }),
                cx,
            );
            p
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.has_unsaved_hosted_replies());
            assert!(!p.unsaved.has_non_terminal());
            let records = p.unsaved.terminal_records();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].thread_id, thread_id);
            assert_eq!(records[0].turn_id, turn_id);
            assert_eq!(records[0].response, "atomic unsaved reply");
            assert_eq!(records[0].status, TurnStatus::Complete);
            assert_eq!(
                p.error.as_deref(),
                Some(HistoryWarning::SaveReply.message())
            );
        });
    }

    #[gpui_kit::test]
    fn failed_history_read_and_observer_startup_retry_then_enable_manual_reconnect(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let read_count = root.join("read_count.txt");
        let mode_file = root.join("read_mode.txt");
        fs::write(&mode_file, "fail_once").unwrap();

        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let completed_json = thread_json(
            &thread_id,
            "Flaky Read",
            2,
            vec![turn_json(
                &turn_id,
                "Run",
                "finished while disconnected",
                serde_json::json!("Complete"),
            )],
        );

        let helper = write_helper(
            &root,
            "fake-flaky-read-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
if op == "Read":
    counter = Path({counter:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    mode = Path({mode:?}).read_text().strip()
    if mode == "always_fail" or (mode == "fail_once" and n == 0):
        resp = {{"error": {{"message": "temporary SSH read failure"}}}}
    else:
        resp = {{"ok": {{"value": {completed}}}}}
else:
    resp = {{"ok": {{"value": None}}}}
sys.stdout.write(json.dumps(resp) + "\n")
sys.stdout.flush()
"#,
                counter = read_count.display().to_string(),
                mode = mode_file.display().to_string(),
                completed = completed_json,
            ),
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let target = ThreadId(thread_id.clone());

        // A1: Transient history-read failure retries automatically and recovers.
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            p.set_test_store(store);
            p.runtime = Some(runtime);
            let live = live_turn(&turn_id, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id, obs_gen, "SSH dropped".into(), cx);
            p
        });
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&read_count).unwrap().trim(), "1");
        assert!(!project.read_with(cx, |p, _| p.live[&target].needs_manual_reconnect()));

        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&read_count).unwrap().trim(), "2");
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.live.contains_key(&target));
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[0].response,
                "finished while disconnected"
            );
        });

        // A2: Persistent history-read failures exhaust budget and enable manual Reconnect.
        let turn_id_a2 = uuid::Uuid::new_v4().to_string();
        fs::write(&mode_file, "always_fail").unwrap();
        fs::write(&read_count, "0").unwrap();
        project.update(cx, |p, cx| {
            let live = live_turn(&turn_id_a2, "Run 2");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_id_a2, obs_gen, "SSH dropped".into(), cx);
        });
        cx.run_until_parked();
        for expected_attempt in 1..=MAX_AUTO_RECONNECT_ATTEMPTS {
            cx.update(|cx| {
                let live = &project.read(cx).live[&target];
                assert!(!live.needs_manual_reconnect());
                assert_eq!(live.reconnect_attempts(), expected_attempt);
            });
            cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
            cx.run_until_parked();
        }
        assert!(project.read_with(cx, |p, _| p.live[&target].needs_manual_reconnect()));

        // Part B: Observer startup failures (`runtime.rejoin` error) exhaust budget -> manual.
        let local_dir = tempfile::tempdir().unwrap();
        let local_root = local_dir.path().canonicalize().unwrap();
        let local_state = local_root.join("state");
        let local_store = ThreadStore::at(&local_root, &local_state).unwrap();
        let created = local_store
            .create("Rejoin Startup Failure", test_adapter())
            .unwrap();
        let rejoin_turn_id = uuid::Uuid::new_v4().to_string();
        write_turns(
            &local_state,
            &created,
            None,
            vec![turn_json(
                &rejoin_turn_id,
                "Run",
                "",
                serde_json::json!("Running"),
            )],
        );
        let host_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(thread_file_in(&local_state, &created.id).with_extension("lock"))
            .unwrap();
        host_lock.try_lock().unwrap();

        let local_runtime = Arc::new(AgentRuntime::new(
            local_store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));
        let rejoin_target = ThreadId(created.id.clone());
        let rejoin_project = cx.new(|cx| {
            let mut p = Project::with_threads(local_root, vec![created]);
            p.set_test_store(local_store);
            p.runtime = Some(local_runtime);
            let live = live_turn(&rejoin_turn_id, "Run");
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

        cx.run_until_parked();
        for expected in 1..MAX_AUTO_RECONNECT_ATTEMPTS {
            cx.update(|cx| {
                let live = &rejoin_project.read(cx).live[&rejoin_target];
                assert_eq!(live.reconnect_attempts(), expected);
                assert!(!live.needs_manual_reconnect());
            });
            cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
            cx.run_until_parked();
        }
        cx.update(|cx| {
            let live = &rejoin_project.read(cx).live[&rejoin_target];
            assert_eq!(live.reconnect_attempts(), MAX_AUTO_RECONNECT_ATTEMPTS);
            assert!(live.needs_manual_reconnect());
        });
        drop(host_lock);
    }

    #[gpui_kit::test]
    fn older_ssh_refresh_preserves_local_mutations_and_reloads_and_triggers_fresh_refresh(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let original = store.create("Original", test_adapter()).unwrap();
        write_turns(
            &state,
            &original,
            Some(1),
            vec![turn_json(
                "turn-done",
                "Hi",
                "Hello",
                serde_json::json!("Complete"),
            )],
        );
        let original = store.read_latest(&original.id).unwrap();

        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(300.)),
            |_, _| gpui_kit::Empty,
        );
        let window_id = window.window_id();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![original.clone()]);
            p.set_test_store(store.clone());
            p.remote = Some(remote_stub(PathBuf::from("/usr/bin/false")));
            p
        });

        // 1. Stale list after create & fork is rejected and triggers fresh refresh.
        let stale_token = project.update(cx, |p, _| p.catalog.begin_list_refresh(&p.live));
        project.update(cx, |p, cx| p.create(test_adapter(), window_id, cx));
        cx.run_until_parked();
        let created_id = project.read_with(cx, |p, _| {
            p.threads()
                .iter()
                .find(|t| t.id != original.id)
                .unwrap()
                .id
                .clone()
        });
        project.update(cx, |p, cx| {
            p.fork(
                ConversationFork {
                    thread: original.id.clone(),
                    through_turn: "turn-done".into(),
                    branch: "trial-branch".into(),
                    agent: test_adapter(),
                    confirm_provider_change: true,
                },
                window_id,
                cx,
            );
        });
        cx.run_until_parked();
        let forked_id = project.read_with(cx, |p, _| {
            p.threads()
                .iter()
                .find(|t| t.id != original.id && t.id != created_id)
                .unwrap()
                .id
                .clone()
        });

        project.update(cx, |p, cx| {
            assert!(!p.reconcile_saved_threads_with_token(
                vec![original.clone()],
                &stale_token,
                cx,
            ));
            assert!(p.thread(&created_id).is_some());
            assert!(p.thread(&forked_id).is_some());
            assert!(matches!(p.refresh, RefreshState::InFlight { .. }));
        });
        cx.run_until_parked();

        // 2. Stale list after independent history reload (Turn 2 committed) is rejected.
        let before_reload = project.update(cx, |p, _| p.catalog.begin_list_refresh(&p.live));
        write_turns(
            &state,
            &original,
            Some(2),
            vec![
                turn_json("turn-done", "Hi", "Hello", serde_json::json!("Complete")),
                turn_json(
                    "turn-2",
                    "Two",
                    "Second reply",
                    serde_json::json!("Complete"),
                ),
            ],
        );
        let orig_target = ThreadId(original.id.clone());
        project.update(cx, |p, cx| {
            let live = live_turn("turn-2", "Two");
            let obs_gen = live.observer_generation;
            p.live.insert(orig_target.clone(), live);
            p.finish(&orig_target, obs_gen, TurnStatus::Complete, cx);
        });
        cx.run_until_parked();
        project.update(cx, |p, cx| {
            assert!(!p.reconcile_saved_threads_with_token(
                vec![original.clone()],
                &before_reload,
                cx,
            ));
            assert_eq!(p.thread(&original.id).unwrap().turns.len(), 2);
            assert_eq!(
                p.thread(&original.id).unwrap().turns[1].response,
                "Second reply"
            );
            assert!(matches!(p.refresh, RefreshState::InFlight { .. }));
        });
        cx.run_until_parked();

        // 3. Stale list after rename and delete cannot revert rename or resurrect deleted thread.
        let before_rename = project.update(cx, |p, _| p.catalog.begin_list_refresh(&p.live));
        project.update(cx, |p, cx| {
            p.change_thread(
                ThreadId(created_id.clone()),
                ThreadChange::Rename("Renamed Thread".into()),
                cx,
            );
        });
        cx.run_until_parked();
        project.update(cx, |p, cx| {
            assert!(!p.reconcile_saved_threads_with_token(
                vec![original.clone()],
                &before_rename,
                cx,
            ));
            assert_eq!(p.thread(&created_id).unwrap().title, "Renamed Thread");
        });
        cx.run_until_parked();

        let before_delete = project.update(cx, |p, _| p.catalog.begin_list_refresh(&p.live));
        project.update(cx, |p, cx| {
            p.change_thread(ThreadId(forked_id.clone()), ThreadChange::Delete, cx);
        });
        cx.run_until_parked();
        project.update(cx, |p, cx| {
            let stale_with_deleted = vec![
                original.clone(),
                make_thread(&forked_id, "Branch conversation", 1, vec![]),
            ];
            assert!(!p.reconcile_saved_threads_with_token(stale_with_deleted, &before_delete, cx,));
            assert!(p.thread(&forked_id).is_none());
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn hosted_followup_calls_recover_reply_strictly_before_start_and_skips_start_on_failure(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log_file = root.join("calls.jsonl");
        let mode_file = root.join("mode.txt");
        fs::write(&mode_file, "fail").unwrap();

        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn1_id = uuid::Uuid::new_v4().to_string();
        let running_json = thread_json(
            &thread_id,
            "Hosted Followup",
            1,
            vec![turn_json(
                &turn1_id,
                "Ask 1",
                "",
                serde_json::json!("Running"),
            )],
        );
        let saved_turn1_json = thread_json(
            &thread_id,
            "Hosted Followup",
            2,
            vec![turn_json(
                &turn1_id,
                "Ask 1",
                "Ask 1 unsaved reply",
                serde_json::json!("Complete"),
            )],
        );

        let helper = write_helper(
            &root,
            "fake-hosted-followup-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
with Path({log:?}).open("a") as f:
    f.write(op + "\n")
mode = Path({mode:?}).read_text().strip()
if op == "RecoverReply":
    resp = {{"error": {{"message": "storage unavailable"}}}} if mode == "fail" else {{"ok": {{"value": {saved1}}}}}
    sys.stdout.write(json.dumps(resp) + "\n")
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
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let target = ThreadId(thread_id.clone());
        type SubmissionLog = Rc<RefCell<Vec<(String, Option<String>)>>>;
        let submissions: SubmissionLog = Rc::default();
        let submissions_sub = submissions.clone();

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![serde_json::from_value(running_json).unwrap()],
            );
            p.set_test_store(store);
            p.runtime = Some(runtime);
            p.insert_test_unsaved_hosted_reply(
                &thread_id,
                &turn1_id,
                "Ask 1",
                "Ask 1 unsaved reply",
                TurnStatus::Complete,
            );
            cx.subscribe(&cx.entity(), move |_, _, event: &ProjectEvent, _| {
                if let ProjectEvent::ReplySubmitted { prompt, error, .. } = event {
                    submissions_sub
                        .borrow_mut()
                        .push((prompt.clone(), error.clone()));
                }
            })
            .detach();
            p
        });

        // Failed RecoverReply blocks Start, emits ReplySubmitted error, and preserves live reply.
        project.update(cx, |p, cx| {
            p.start(
                Some(thread_id.clone()),
                test_adapter(),
                "Ask 2".into(),
                TurnContext::default(),
                false,
                cx,
            )
            .unwrap();
        });
        cx.run_until_parked();
        assert_eq!(
            fs::read_to_string(&log_file)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            vec!["RecoverReply"]
        );
        assert_eq!(submissions.borrow().len(), 1);
        assert!(submissions.borrow()[0].1.is_some());
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.live[&target].text, "Ask 1 unsaved reply");
            assert!(p.is_live_unsaved(&target));
        });

        // Once RecoverReply succeeds, RecoverReply runs strictly before Start.
        submissions.borrow_mut().clear();
        fs::write(&mode_file, "ok").unwrap();
        fs::write(&log_file, "").unwrap();
        project.update(cx, |p, cx| {
            p.start(
                Some(thread_id.clone()),
                test_adapter(),
                "Ask 2".into(),
                TurnContext::default(),
                false,
                cx,
            )
            .unwrap();
        });
        wait_until(cx, "hosted follow-up did not finish", |cx| {
            project.read_with(cx, |p, _| !p.busy(&target))
        });
        let ok_ops: Vec<String> = fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(ok_ops.len() >= 2 && ok_ops[0] == "RecoverReply" && ok_ops[1] == "Start");
        assert_eq!(*submissions.borrow(), vec![("Ask 2".into(), None)]);
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.has_unsaved_hosted_replies());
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
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let thread_a = store.create("Thread A", test_adapter()).unwrap();
        let thread_b = store.create("Old Title B", test_adapter()).unwrap();
        let thread_c = store.create("Thread C", test_adapter()).unwrap();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        let turn_c = uuid::Uuid::new_v4().to_string();
        for (thread, tid) in [
            (&thread_a, &turn_a),
            (&thread_b, &turn_b),
            (&thread_c, &turn_c),
        ] {
            write_turns(
                &state,
                thread,
                None,
                vec![turn_json(tid, "Ask", "", serde_json::json!("Running"))],
            );
        }

        let initial_a = store.read_latest(&thread_a.id).unwrap();
        let initial_b = store.read_latest(&thread_b.id).unwrap();
        let initial_c = store.read_latest(&thread_c.id).unwrap();
        let recovered = |base: &AgentThread, text: &str| {
            let mut row = base.clone();
            row.turns[0].status = TurnStatus::Complete;
            row.turns[0].response = text.into();
            row
        };

        let project = cx.new(|_| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![initial_a.clone(), initial_b.clone(), initial_c.clone()],
            );
            p.set_test_store(store.clone());
            p.remote = Some(remote_stub(PathBuf::from("/usr/bin/false")));
            for (tid, uid, text) in [
                (&thread_a.id, &turn_a, "Recovered A"),
                (&thread_b.id, &turn_b, "Recovered B"),
                (&thread_c.id, &turn_c, "Recovered C"),
            ] {
                p.insert_test_unsaved_hosted_reply(tid, uid, "Ask", text, TurnStatus::Complete);
            }
            p.set_error(HistoryWarning::SaveReply.message().into());
            p
        });

        let stale_token = project.update(cx, |p, _| p.catalog.begin_list_refresh(&p.live));
        write_turns(
            &state,
            &thread_c,
            None,
            vec![turn_json(
                &turn_c,
                "Ask",
                "Recovered C",
                serde_json::json!("Complete"),
            )],
        );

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

        project.update(cx, |p, cx| {
            let applied = p.reconcile_recovered_threads_with_token(
                vec![
                    recovered(&initial_a, "Recovered A"),
                    recovered(&initial_b, "Recovered B"),
                    recovered(&initial_c, "Recovered C"),
                ],
                &stale_token,
                cx,
            );
            assert!(!applied);
            assert!(p.thread(&thread_a.id).is_none());
            assert_eq!(p.thread(&thread_b.id).unwrap().title, "New Title B");
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
            assert!(matches!(p.refresh, RefreshState::InFlight { .. }));
        });

        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&thread_a.id).is_none());
            assert_eq!(p.thread(&thread_b.id).unwrap().title, "New Title B");
            assert_eq!(
                p.thread(&thread_c.id).unwrap().turns[0].response,
                "Recovered C"
            );
        });
    }

    #[gpui_kit::test]
    fn concurrent_ssh_refresh_and_create_fork_inline_acks_merge_without_duplicates(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let created_id = uuid::Uuid::new_v4().to_string();
        let forked_id = uuid::Uuid::new_v4().to_string();

        let helper = write_helper(
            &root,
            "fake-create-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
def row(tid, title, turns, updated=100):
    return {{"id": tid, "title": title, "agent": {{"executable": "/usr/bin/false", "arguments": []}}, "turns": turns, "session": None, "updated": updated}}
if op == "Create":
    sys.stdout.write(json.dumps({{"ok": {{"value": row({created_id:?}, "New thread", [])}}}}) + "\n")
elif op == "Fork":
    sys.stdout.write(json.dumps({{"ok": {{"value": row({forked_id:?}, "Forked thread", [])}}}}) + "\n")
elif op == "Start":
    t = req["Start"]["turn"]
    turn = {{"id": t, "actor": "agent", "prompt": "Inline", "response": "", "activity": [], "links": [], "context": {{"attachments": []}}, "inline": True, "status": "Running", "session": None}}
    sys.stdout.write(json.dumps({{"ok": {{"value": row(t, "Inline", [turn])}}}}) + "\n")
elif op == "Observe":
    sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 0, "data": {{"Finished": "Complete"}}}}) + "\n")
elif op == "Read":
    t = req["Read"]["thread"]
    turn = {{"id": t, "actor": "agent", "prompt": "Inline", "response": "Inline answer from host", "activity": [], "links": [], "context": {{"attachments": []}}, "inline": True, "status": "Complete", "session": None}}
    sys.stdout.write(json.dumps({{"ok": {{"value": row(t, "Inline", [turn], 200)}}}}) + "\n")
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
sys.stdout.flush()
"#,
                created_id = created_id,
                forked_id = forked_id,
            ),
        );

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
            p.runtime = Some(runtime);
            p
        });

        let mut refreshed_created = make_thread(&created_id, "Renamed via refresh", 150, vec![]);
        refreshed_created.title_custom = true;
        project.update(cx, |p, cx| {
            p.create(test_adapter(), window_id, cx);
            reconcile_fresh(p, vec![refreshed_created.clone()], cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(p.threads().iter().filter(|t| t.id == created_id).count(), 1);
            assert_eq!(p.thread(&created_id).unwrap().title, "Renamed via refresh");
        });

        let mut refreshed_forked = make_thread(&forked_id, "Newer forked title", 160, vec![]);
        refreshed_forked.title_custom = true;
        project.update(cx, |p, cx| {
            p.fork(
                ConversationFork {
                    thread: created_id.clone(),
                    through_turn: "turn-1".into(),
                    branch: "exp".into(),
                    agent: test_adapter(),
                    confirm_provider_change: true,
                },
                window_id,
                cx,
            );
            reconcile_fresh(
                p,
                vec![refreshed_created.clone(), refreshed_forked.clone()],
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(p.threads().iter().filter(|t| t.id == forked_id).count(), 1);
            assert_eq!(p.thread(&forked_id).unwrap().title, "Newer forked title");
        });

        let inline_id = project.update(cx, |p, cx| {
            let id = p
                .start(
                    None,
                    test_adapter(),
                    "Inline".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            let mut turn = turn_json(
                &id,
                "Inline",
                "Inline answer from host",
                serde_json::json!("Complete"),
            );
            turn["inline"] = serde_json::json!(true);
            let refreshed_inline = make_thread(&id, "Inline", 200, vec![turn]);
            reconcile_fresh(
                p,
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
        wait_until(cx, "inline turn did not finish", |cx| {
            project.read_with(cx, |p, _| !p.busy(&inline_target))
        });
        cx.update(|cx| {
            let p = project.read(cx);
            assert_eq!(p.threads().iter().filter(|t| t.id == inline_id).count(), 1);
            assert_eq!(
                p.thread(&inline_id).unwrap().turns[0].response,
                "Inline answer from host"
            );
            assert_eq!(p.threads().len(), 3);
        });
    }

    #[gpui_kit::test]
    fn unreadable_thread_during_ssh_refresh_preserves_disconnected_observer_and_reload_error_scope(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let thread_a = store.create("Flaky Disk Thread", test_adapter()).unwrap();
        let thread_b = store.create("Sibling Thread", test_adapter()).unwrap();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        write_turns(
            &state,
            &thread_a,
            None,
            vec![turn_json(
                &turn_a,
                "Long run",
                "",
                serde_json::json!("Running"),
            )],
        );
        write_turns(
            &state,
            &thread_b,
            None,
            vec![turn_json(
                &turn_b,
                "Sibling",
                "B done",
                serde_json::json!("Complete"),
            )],
        );
        let initial_a = store.read_latest(&thread_a.id).unwrap();
        let initial_b = store.read_latest(&thread_b.id).unwrap();

        fs::write(thread_file_in(&state, &thread_a.id), b"{").unwrap();

        let target_a = ThreadId(thread_a.id.clone());
        let target_b = ThreadId(thread_b.id.clone());
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(root.clone(), vec![initial_a, initial_b]);
            p.set_test_store(store.clone());
            p.remote = Some(remote_stub(PathBuf::from("/usr/bin/false")));
            let live = live_turn(&turn_a, "Long run");
            let obs_gen = live.observer_generation;
            p.live.insert(target_a.clone(), live);
            p.observer_disconnected(&target_a, &turn_a, obs_gen, "SSH dropped".into(), cx);
            p
        });

        // Initial read fails -> reload error owned by Thread A, retry scheduled.
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.live[&target_a].needs_manual_reconnect());
            assert_eq!(p.display_error(), Some("Could not reload thread history."));
        });

        // Sibling Thread B succeeding must NOT clear Thread A's reload error.
        project.update(cx, |p, cx| {
            let live_b = live_turn(&turn_b, "Sibling");
            let gen_b = live_b.observer_generation;
            p.live.insert(target_b.clone(), live_b);
            p.observer_disconnected(&target_b, &turn_b, gen_b, "SSH dropped".into(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.display_error().map(str::to_owned)),
            Some("Could not reload thread history.".into())
        );

        // SSH refresh encountering unreadable thread fails list_readonly instead of deleting it.
        project.update(cx, |p, cx| p.refresh_remote(cx));
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&thread_a.id).is_some());
            assert!(!p.live[&target_a].needs_manual_reconnect());
        });

        // Restore valid completed history -> 500ms retry recovers and clears Thread A's reload error.
        write_turns(
            &state,
            &thread_a,
            None,
            vec![turn_json(
                &turn_a,
                "Long run",
                "Recovered after temporary read error",
                serde_json::json!("Complete"),
            )],
        );
        cx.executor().advance_clock(AUTO_RECONNECT_RETRY_DELAY);
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.live.contains_key(&target_a));
            assert_eq!(
                p.thread(&thread_a.id).unwrap().turns[0].response,
                "Recovered after temporary read error"
            );
            // Refresh failure error from earlier unreadable list_readonly is unrelated and preserved,
            // while Thread A's per-turn reload error cleared.
            assert_eq!(p.display_error(), Some(REFRESH_REMOTE_ERROR));
        });
    }

    #[gpui_kit::test]
    fn followup_aborts_when_persist_recovered_reply_detects_conflicting_turn_after_event_recovery(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let events_dir = state.join("agent-events");
        fs::create_dir_all(&events_dir).unwrap();
        fs::set_permissions(&events_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let store = ThreadStore::at(&root, &state).unwrap();
        let created = store.create("Conflict Followup", test_adapter()).unwrap();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();

        write_turns(
            &state,
            &created,
            None,
            vec![
                turn_json(
                    &turn_a,
                    "First",
                    "",
                    serde_json::json!({ "Failed": "interrupted by peer" }),
                ),
                turn_json(&turn_b, "Second", "", serde_json::json!("Running")),
            ],
        );
        let log_path = events_dir.join(format!("{turn_b}.jsonl"));
        let log = format!(
            "{}\n{}\n",
            serde_json::to_string(&TurnEvent::Text("Peer reply B".into())).unwrap(),
            serde_json::to_string(&TurnEvent::Finished(TurnStatus::Complete)).unwrap(),
        );
        fs::write(&log_path, log).unwrap();
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600)).unwrap();

        let runtime = Arc::new(AgentRuntime::new(
            store.clone(),
            PathBuf::from("/usr/bin/false"),
        ));
        let target = ThreadId(created.id.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![created.clone()]);
            p.set_test_store(store.clone());
            p.runtime = Some(runtime);
            p.insert_test_unsaved_hosted_reply(
                &created.id,
                &turn_a,
                "First",
                "Retained unsaved reply A",
                TurnStatus::Complete,
            );
            p
        });

        project.update(cx, |p, cx| {
            p.start(
                Some(created.id.clone()),
                test_adapter(),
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
                Some("The turn already finished with a different result.")
            );
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.live[&target].id, turn_a);
        });
        let saved = store.read_saved(&created.id).unwrap();
        assert_eq!(saved.turns.len(), 2);
        assert_eq!(saved.turns[1].status, TurnStatus::Complete);
        assert_eq!(saved.turns[1].response, "Peer reply B");
    }

    #[gpui_kit::test]
    fn rejected_refresh_confirming_unsaved_reply_schedules_fresh_read_and_queues_followup(
        cx: &mut TestAppContext,
    ) {
        // Part A: Rejected refresh confirming unsaved reply schedules a fresh read.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let store = ThreadStore::at(&root, &state).unwrap();
        let thread_a = store.create("Overlap A", test_adapter()).unwrap();
        let turn_a = uuid::Uuid::new_v4().to_string();

        write_turns(
            &state,
            &thread_a,
            Some(1),
            vec![turn_json(&turn_a, "Ask", "", serde_json::json!("Running"))],
        );
        let older_running_a = store.read_latest(&thread_a.id).unwrap();
        write_turns(
            &state,
            &thread_a,
            Some(2),
            vec![turn_json(
                &turn_a,
                "Ask",
                "Recovered A",
                serde_json::json!("Complete"),
            )],
        );
        let recovered_a = store.read_latest(&thread_a.id).unwrap();

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![older_running_a.clone()]);
            p.set_test_store(store);
            p.remote = Some(remote_stub(PathBuf::from("/usr/bin/false")));
            p.insert_test_unsaved_hosted_reply(
                &thread_a.id,
                &turn_a,
                "Ask",
                "Recovered A",
                TurnStatus::Complete,
            );
            p.set_error(HistoryWarning::SaveReply.message().into());
            p
        });

        let ssh_token = project.update(cx, |p, _| p.catalog.begin_list_refresh(&p.live));
        let close_guard_token = project.update(cx, |p, _| p.catalog.begin_list_refresh(&p.live));
        project.update(cx, |p, cx| {
            assert!(p.reconcile_recovered_threads_with_token(
                vec![older_running_a.clone()],
                &close_guard_token,
                cx,
            ));
            assert!(!p.reconcile_refresh_with_token(
                vec![recovered_a.clone()],
                vec![recovered_a.clone()],
                &ssh_token,
                cx,
            ));
            assert!(!p.has_unsaved_hosted_replies());
            assert!(p.error.is_none());
            assert!(matches!(p.refresh, RefreshState::InFlight { .. }));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(matches!(p.refresh, RefreshState::Idle));
            assert_eq!(
                p.thread(&thread_a.id).unwrap().turns[0].response,
                "Recovered A"
            );
        });

        // Part B: While a refresh is already InFlight, a rejected recovery confirming an unsaved
        // reply queues exactly one followup refresh.
        let dir_b = tempfile::tempdir().unwrap();
        let root_b = dir_b.path().canonicalize().unwrap();
        let list_count = root_b.join("list_count.txt");
        let thread_b = uuid::Uuid::new_v4().to_string();
        let turn_b = uuid::Uuid::new_v4().to_string();
        let running_b_json = thread_json(
            &thread_b,
            "Followup B",
            1,
            vec![turn_json(
                &turn_b,
                "Ask B",
                "",
                serde_json::json!("Running"),
            )],
        );
        let saved_b_json = thread_json(
            &thread_b,
            "Followup B",
            2,
            vec![turn_json(
                &turn_b,
                "Ask B",
                "Recovered B",
                serde_json::json!("Complete"),
            )],
        );
        let helper_b = write_helper(
            &root_b,
            "fake-followup-refresh-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
if op == "ListReadOnly":
    counter = Path({count:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    row = json.loads({running:?}) if n == 0 else json.loads({saved:?})
    resp = {{"ok": {{"value": [row]}}}}
elif op == "RecoverReply":
    resp = {{"error": {{"message": "busy"}}}}
else:
    resp = {{"ok": {{"value": []}}}}
sys.stdout.write(json.dumps(resp) + "\n")
sys.stdout.flush()
"#,
                count = list_count.display().to_string(),
                running = running_b_json.to_string(),
                saved = saved_b_json.to_string(),
            ),
        );

        let store_b = ThreadStore::open_hosted(&root_b, &helper_b).unwrap();
        let running_b: AgentThread = serde_json::from_value(running_b_json).unwrap();
        let saved_b: AgentThread = serde_json::from_value(saved_b_json).unwrap();
        let project_b = cx.new(|_| {
            let mut p = Project::with_threads(root_b.clone(), vec![running_b.clone()]);
            p.set_test_store(store_b);
            p.remote = Some(remote_stub(PathBuf::from("/usr/bin/false")));
            p.insert_test_unsaved_hosted_reply(
                &thread_b,
                &turn_b,
                "Ask B",
                "Recovered B",
                TurnStatus::Complete,
            );
            p
        });

        project_b.update(cx, |p, cx| {
            let older_token = p.catalog.begin_list_refresh(&p.live);
            let newer_token = p.catalog.begin_list_refresh(&p.live);
            assert!(p.reconcile_recovered_threads_with_token(
                vec![running_b.clone()],
                &newer_token,
                cx,
            ));
            p.refresh_remote(cx);
            assert!(!p.reconcile_recovered_threads_with_token(
                vec![saved_b.clone()],
                &older_token,
                cx,
            ));
            assert!(!p.has_unsaved_hosted_replies());
            assert_eq!(
                p.refresh,
                RefreshState::InFlight {
                    followup_requested: true
                }
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project_b.read(cx);
            assert_eq!(p.refresh, RefreshState::Idle);
            assert_eq!(
                p.thread(&thread_b).unwrap().turns[0].response,
                "Recovered B"
            );
        });
        assert_eq!(fs::read_to_string(&list_count).unwrap().trim(), "2");
    }

    #[gpui_kit::test]
    fn older_ssh_list_preserves_followup_observer_after_host_acceptance_and_pending_reload(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_a = uuid::Uuid::new_v4().to_string();
        let accepted_turn_file = root.join("accepted_turn.txt");
        let turn_a_val = turn_json(
            &turn_a,
            "First",
            "First reply",
            serde_json::json!("Complete"),
        );
        let old_thread = make_thread(&thread_id, "Followup Thread", 1, vec![turn_a_val.clone()]);

        let helper = write_helper(
            &root,
            "fake-followup-accept-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
turn_file = Path({turn_file:?})
turn_a = json.loads({turn_a:?})
def row_with_b():
    tid_b = turn_file.read_text().strip()
    return {{
        "id": {thread_id:?}, "title": "Followup Thread",
        "agent": {{"executable": "/usr/bin/false", "arguments": []}}, "updated": 2,
        "turns": [turn_a, {{"id": tid_b, "actor": "agent", "prompt": "Follow-up B", "response": "Recovered B from reload", "activity": [], "links": [], "context": {{"attachments": []}}, "status": "Complete"}}],
    }}
if op == "Start":
    turn_file.write_text(req["Start"]["turn"])
    resp = {{"ok": {{"value": None}}}}
elif op == "Observe":
    resp = {{"error": {{"message": "SSH dropped right after accept"}}}}
elif op == "Read":
    resp = {{"ok": {{"value": row_with_b()}}}}
elif op == "ListReadOnly":
    resp = {{"ok": {{"value": [row_with_b()]}}}}
else:
    resp = {{"ok": {{"value": None}}}}
sys.stdout.write(json.dumps(resp) + "\n")
sys.stdout.flush()
"#,
                turn_file = accepted_turn_file.display().to_string(),
                thread_id = thread_id,
                turn_a = turn_a_val.to_string(),
            ),
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
        let target = ThreadId(thread_id.clone());

        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![old_thread.clone()]);
            p.set_test_store(store);
            p.runtime = Some(runtime);
            p.remote = Some(remote_stub(PathBuf::from("/usr/bin/false")));
            p
        });

        let (turn_b_id, older_list_token) = project.update(cx, |p, cx| {
            let turn_b = p
                .start(
                    Some(thread_id.clone()),
                    test_adapter(),
                    "Follow-up B".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            let token = p.catalog.begin_list_refresh(&p.live);
            (turn_b, token)
        });

        wait_until(cx, "follow-up did not finish reload", |cx| {
            project.read_with(cx, |p, _| {
                !p.busy(&target) && p.thread(&thread_id).is_some_and(|t| t.turns.len() == 2)
            })
        });

        project.update(cx, |p, cx| {
            assert!(!p.reconcile_saved_threads_with_token(
                vec![old_thread.clone()],
                &older_list_token,
                cx,
            ));
            assert!(matches!(p.refresh, RefreshState::InFlight { .. }));
            assert_eq!(p.thread(&thread_id).unwrap().turns[1].id, turn_b_id);
        });
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |p, _| p.thread(&thread_id).unwrap().turns[1]
                .response
                .clone()),
            "Recovered B from reload"
        );

        // Part B: Stale list omitting Turn B while disconnected observer has pending reload keeps observer.
        let dir2 = tempfile::tempdir().unwrap();
        let root2 = dir2.path().canonicalize().unwrap();
        let state2 = root2.join("state");
        let store2 = ThreadStore::at(&root2, &state2).unwrap();
        let created2 = store2
            .create("Pending Reload Thread", test_adapter())
            .unwrap();
        let turn_a2 = uuid::Uuid::new_v4().to_string();
        let turn_b2 = uuid::Uuid::new_v4().to_string();
        let t_a2 = turn_json(&turn_a2, "A", "Reply A", serde_json::json!("Complete"));
        write_turns(&state2, &created2, Some(1), vec![t_a2.clone()]);
        let stale_row = store2.read_latest(&created2.id).unwrap();
        write_turns(
            &state2,
            &created2,
            Some(2),
            vec![
                t_a2,
                turn_json(
                    &turn_b2,
                    "B",
                    "Reply B recovered",
                    serde_json::json!("Complete"),
                ),
            ],
        );

        let target2 = ThreadId(created2.id.clone());
        let project2 = cx.new(|cx| {
            let mut p = Project::with_threads(root2, vec![stale_row.clone()]);
            p.set_test_store(store2);
            let live = live_turn(&turn_b2, "B");
            let obs_gen = live.observer_generation;
            p.live.insert(target2.clone(), live);
            p.observer_disconnected(&target2, &turn_b2, obs_gen, "SSH dropped".into(), cx);
            reconcile_fresh(&mut p, vec![stale_row], cx);
            assert!(p.live.contains_key(&target2));
            p
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let p = project2.read(cx);
            assert!(!p.live.contains_key(&target2));
            assert_eq!(
                p.thread(&created2.id).unwrap().turns[1].response,
                "Reply B recovered"
            );
        });
    }

    #[gpui_kit::test]
    fn delayed_create_fork_and_inline_acks_do_not_restore_locally_or_remotely_deleted_threads(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let created_id = uuid::Uuid::new_v4().to_string();
        let forked_id = uuid::Uuid::new_v4().to_string();
        let real_deleted_id = uuid::Uuid::new_v4().to_string();
        let create_gate = root.join("release_create");
        let fork_gate = root.join("release_fork");
        let inline_gate = root.join("release_inline");

        let helper = write_helper(
            &root,
            "fake-deleted-create-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
def wait_for(gate):
    deadline = time.time() + 10
    while not Path(gate).exists() and time.time() < deadline:
        time.sleep(0.01)
def row(tid, title, turns):
    return {{"id": tid, "title": title, "agent": {{"executable": "/usr/bin/false", "arguments": []}}, "turns": turns, "session": None, "updated": 100}}
if op == "Create":
    wait_for({create_gate:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row({created_id:?}, "Created", [])}}}}) + "\n")
elif op == "Fork":
    wait_for({fork_gate:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": row({forked_id:?}, "Forked", [])}}}}) + "\n")
elif op == "Delete":
    tid = req["Delete"]["thread"]
    sys.stdout.write(json.dumps({{"ok": {{"value": row(tid, "Deleted", [])}}}}) + "\n")
elif op == "Start":
    wait_for({inline_gate:?})
    t = req["Start"]["turn"]
    turn = {{"id": t, "actor": "agent", "prompt": "Inline", "response": "", "activity": [], "links": [], "context": {{"attachments": []}}, "inline": True, "status": "Running", "session": None}}
    sys.stdout.write(json.dumps({{"ok": {{"value": row(t, "Inline", [turn])}}}}) + "\n")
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
        );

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
            p.runtime = Some(runtime);
            p
        });

        let created_events: Rc<RefCell<Vec<String>>> = Rc::default();
        let inline_events: Rc<RefCell<Vec<String>>> = Rc::default();
        let c_sub = created_events.clone();
        let i_sub = inline_events.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&project, move |_, event, _| match event {
                ProjectEvent::Created { id, .. } => c_sub.borrow_mut().push(id.clone()),
                ProjectEvent::InlineSubmitted { id, error: None } => {
                    i_sub.borrow_mut().push(id.clone())
                }
                _ => {}
            })
        });

        // 0. Real local change_thread(Delete) records the deletion tombstone with a strictly
        // newer generation so only earlier in-flight operations are rejected.
        let before_delete = project.update(cx, |p, cx| {
            let tok = p.catalog.begin_list_refresh(&p.live);
            reconcile_fresh(
                p,
                vec![make_thread(&real_deleted_id, "Local delete", 100, vec![])],
                cx,
            );
            p.change_thread(ThreadId(real_deleted_id.clone()), ThreadChange::Delete, cx);
            tok
        });
        wait_until(cx, "local delete did not finish", |cx| {
            project.read_with(cx, |p, _| {
                !p.pending_changes
                    .contains(&ThreadId(real_deleted_id.clone()))
            })
        });
        project.update(cx, |p, _| {
            let after_delete = p.catalog.begin_list_refresh(&p.live);
            assert!(p.thread(&real_deleted_id).is_none());
            assert!(
                p.catalog
                    .was_deleted_since(&real_deleted_id, before_delete.catalog_mutation_generation)
            );
            assert!(
                !p.catalog
                    .was_deleted_since(&real_deleted_id, after_delete.catalog_mutation_generation)
            );
        });

        // 1. Delayed create ack after remote deletion via SSH list neither resurrects nor selects.
        project.update(cx, |p, cx| {
            p.create(test_adapter(), window_id, cx);
            reconcile_fresh(p, vec![make_thread(&created_id, "Seen", 100, vec![])], cx);
            reconcile_fresh(p, vec![], cx);
            assert!(p.is_thread_deleted(&created_id));
        });
        fs::write(&create_gate, "go").unwrap();
        wait_until(cx, "create did not settle", |cx| {
            project.read_with(cx, |p, _| !p.creating)
        });
        assert!(project.read_with(cx, |p, _| p.thread(&created_id).is_none()));
        assert!(created_events.borrow().is_empty());

        // 2. Delayed fork ack after deletion neither resurrects nor selects.
        project.update(cx, |p, cx| {
            p.fork(
                ConversationFork {
                    thread: created_id.clone(),
                    through_turn: "turn-1".into(),
                    branch: "exp".into(),
                    agent: test_adapter(),
                    confirm_provider_change: true,
                },
                window_id,
                cx,
            );
            reconcile_fresh(p, vec![make_thread(&forked_id, "Seen", 100, vec![])], cx);
            reconcile_fresh(p, vec![], cx);
            assert!(p.is_thread_deleted(&forked_id));
        });
        fs::write(&fork_gate, "go").unwrap();
        wait_until(cx, "fork did not settle", |cx| {
            project.read_with(cx, |p, _| !p.creating)
        });
        assert!(project.read_with(cx, |p, _| p.thread(&forked_id).is_none()));
        assert!(created_events.borrow().is_empty());

        // 3. Delayed inline start ack after deletion neither resurrects nor keeps live observer.
        let inline_id = project.update(cx, |p, cx| {
            let id = p
                .start(
                    None,
                    test_adapter(),
                    "Inline".into(),
                    TurnContext::default(),
                    false,
                    cx,
                )
                .unwrap();
            reconcile_fresh(p, vec![make_thread(&id, "Seen", 100, vec![])], cx);
            reconcile_fresh(p, vec![], cx);
            assert!(p.is_thread_deleted(&id));
            id
        });
        fs::write(&inline_gate, "go").unwrap();
        wait_until(cx, "inline ack did not settle", |cx| {
            project.read_with(cx, |p, _| {
                !p.live.contains_key(&ThreadId(inline_id.clone()))
            })
        });
        assert!(project.read_with(cx, |p, _| p.thread(&inline_id).is_none()));
        assert!(inline_events.borrow().is_empty());
    }

    #[gpui_kit::test]
    fn delayed_history_reload_and_rename_ack_do_not_restore_deleted_thread_or_discard_unsaved_reply(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reload_id = uuid::Uuid::new_v4().to_string();
        let reload_turn = uuid::Uuid::new_v4().to_string();
        let rename_id = uuid::Uuid::new_v4().to_string();
        let rename_turn = uuid::Uuid::new_v4().to_string();
        let reload_gate = root.join("release_reload");
        let rename_gate = root.join("release_rename");
        let read_done = root.join("read_done");
        let call_log = root.join("calls.log");

        let reload_row = thread_json(
            &reload_id,
            "Reload Deleted",
            10,
            vec![turn_json(
                &reload_turn,
                "Run",
                "old reply",
                serde_json::json!("Complete"),
            )],
        );
        let rename_initial = thread_json(
            &rename_id,
            "Thread A",
            10,
            vec![turn_json(
                &rename_turn,
                "Draft",
                "",
                serde_json::json!("Running"),
            )],
        );
        let mut rename_recovered = thread_json(
            &rename_id,
            "Thread A Renamed",
            25,
            vec![turn_json(
                &rename_turn,
                "Draft",
                "keep my unsaved reply",
                serde_json::json!("Complete"),
            )],
        );
        rename_recovered["title_custom"] = serde_json::json!(true);

        let helper = write_helper(
            &root,
            "fake-delayed-reload-rename-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
def wait_for(gate):
    deadline = time.time() + 10
    while not Path(gate).exists() and time.time() < deadline:
        time.sleep(0.01)
with open({call_log:?}, "a") as f:
    f.write(op + "\n")
if op == "Read":
    wait_for({reload_gate:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({reload_row:?})}}}}) + "\n")
    sys.stdout.flush()
    Path({read_done:?}).write_text("done")
elif op == "RecoverReply":
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({renamed_row:?})}}}}) + "\n")
    sys.stdout.flush()
elif op == "Rename":
    wait_for({rename_gate:?})
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({renamed_row:?})}}}}) + "\n")
    sys.stdout.flush()
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
    sys.stdout.flush()
"#,
                call_log = call_log.display().to_string(),
                reload_gate = reload_gate.display().to_string(),
                rename_gate = rename_gate.display().to_string(),
                read_done = read_done.display().to_string(),
                reload_row = reload_row.to_string(),
                renamed_row = rename_recovered.to_string(),
            ),
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let reload_target = ThreadId(reload_id.clone());
        let rename_target = ThreadId(rename_id.clone());

        let project = cx.new(|cx| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![
                    serde_json::from_value(reload_row).unwrap(),
                    serde_json::from_value(rename_initial).unwrap(),
                ],
            );
            p.set_test_store(store);

            let live = live_turn(&reload_turn, "Run");
            let obs_gen = live.observer_generation;
            p.live.insert(reload_target.clone(), live);
            p.observer_disconnected(
                &reload_target,
                &reload_turn,
                obs_gen,
                "SSH dropped".into(),
                cx,
            );

            // Retain an unsaved reply on `rename_id`, then start rename on the same thread.
            p.insert_test_unsaved_hosted_reply(
                &rename_id,
                &rename_turn,
                "Draft",
                "keep my unsaved reply",
                TurnStatus::Complete,
            );
            p.change_thread(
                rename_target.clone(),
                ThreadChange::Rename("Thread A Renamed".into()),
                cx,
            );
            assert!(p.pending_changes.contains(&rename_target));
            p
        });

        // Both threads deleted remotely via accepted complete list.
        project.update(cx, |p, cx| {
            reconcile_fresh(p, vec![], cx);
            assert!(p.thread(&reload_id).is_none());
            assert!(p.thread(&rename_id).is_none());
            assert!(!p.live.contains_key(&reload_target));
            assert!(!p.live.contains_key(&rename_target));
            assert!(p.is_thread_deleted(&reload_id));
            assert!(p.is_thread_deleted(&rename_id));
            assert_eq!(p.unsaved_hosted_replies(), vec!["keep my unsaved reply"]);
        });

        // Release both delayed reload and delayed rename (which also carries recovered reply).
        fs::write(&reload_gate, "go").unwrap();
        fs::write(&rename_gate, "go").unwrap();
        wait_until(cx, "rename callback did not settle", |cx| {
            let calls = fs::read_to_string(&call_log).unwrap_or_default();
            calls.contains("Read")
                && calls.contains("RecoverReply")
                && calls.contains("Rename")
                && project.read_with(cx, |p, _| !p.pending_changes.contains(&rename_target))
        });
        drain_background(cx, &read_done);

        cx.update(|cx| {
            let p = project.read(cx);
            assert!(p.thread(&reload_id).is_none());
            assert!(p.thread(&rename_id).is_none());
            assert!(!p.live.contains_key(&reload_target));
            assert!(p.has_unsaved_hosted_replies());
            assert_eq!(p.unsaved_hosted_replies(), vec!["keep my unsaved reply"]);
        });
    }

    #[gpui_kit::test]
    fn accepted_list_confirming_finished_turn_invalidates_pending_reload_and_handles_stale_or_failed_read(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_a_id = uuid::Uuid::new_v4().to_string();
        let turn_b_id = uuid::Uuid::new_v4().to_string();
        let unsaved_thread_id = uuid::Uuid::new_v4().to_string();
        let unsaved_turn_id = uuid::Uuid::new_v4().to_string();
        let mode_file = root.join("mode.txt");
        let read_gate = root.join("read_gate");
        let call_log = root.join("calls.log");
        fs::write(&mode_file, "stale_running").unwrap();
        fs::write(&read_gate, "go").unwrap();

        let t_a = turn_json(&turn_a_id, "A", "Reply A", serde_json::json!("Complete"));
        let omitted_b = make_thread(&thread_id, "Race Thread", 5, vec![t_a.clone()]);
        let running_b_json = thread_json(
            &thread_id,
            "Race Thread",
            10,
            vec![
                t_a.clone(),
                turn_json(&turn_b_id, "B", "", serde_json::json!("Running")),
            ],
        );
        let running_b: AgentThread = serde_json::from_value(running_b_json.clone()).unwrap();
        let completed_b = make_thread(
            &thread_id,
            "Race Thread",
            20,
            vec![
                t_a,
                turn_json(
                    &turn_b_id,
                    "B",
                    "Completed B reply",
                    serde_json::json!("Complete"),
                ),
            ],
        );
        let unsaved_running = make_thread(
            &unsaved_thread_id,
            "Unsaved Err Thread",
            10,
            vec![turn_json(
                &unsaved_turn_id,
                "Save me",
                "",
                serde_json::json!("Running"),
            )],
        );
        let unsaved_failed = make_thread(
            &unsaved_thread_id,
            "Unsaved Err Thread",
            20,
            vec![turn_json(
                &unsaved_turn_id,
                "Save me",
                "",
                serde_json::json!({ "Failed": "interrupted" }),
            )],
        );

        let helper = write_helper(
            &root,
            "fake-reload-race-helper",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
with open({call_log:?}, "a") as f:
    f.write(op + "\n")
deadline = time.time() + 10
while not Path({read_gate:?}).exists() and time.time() < deadline:
    time.sleep(0.01)
mode = Path({mode:?}).read_text().strip()
if op == "Read":
    resp = {{"error": "transient ssh read failure"}} if mode == "fail" else {{"ok": {{"value": json.loads({running:?})}}}}
elif op == "TurnLive":
    resp = {{"ok": {{"value": False}}}}
else:
    resp = {{"ok": {{"value": []}}}}
sys.stdout.write(json.dumps(resp) + "\n")
sys.stdout.flush()
"#,
                call_log = call_log.display().to_string(),
                read_gate = read_gate.display().to_string(),
                mode = mode_file.display().to_string(),
                running = running_b_json.to_string(),
            ),
        );

        let store = ThreadStore::open_hosted(&root, &helper).unwrap();
        let target = ThreadId(thread_id.clone());
        let unsaved_target = ThreadId(unsaved_thread_id.clone());

        // Case 1: Omitted/Running lists preserve pending reload; Complete list drops it so
        // delayed (Read=Running, TurnLive=false) never reverts Complete to Running.
        let project = cx.new(|cx| {
            let mut p = Project::with_threads(
                root.clone(),
                vec![running_b.clone(), unsaved_running.clone()],
            );
            p.set_test_store(store);
            let live = live_turn(&turn_b_id, "B");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_b_id, obs_gen, "SSH dropped".into(), cx);
            p
        });

        project.update(cx, |p, cx| {
            reconcile_fresh(p, vec![omitted_b, unsaved_running.clone()], cx);
            assert!(p.live[&target].reload_in_flight());
            reconcile_fresh(p, vec![running_b.clone(), unsaved_running.clone()], cx);
            assert!(p.live[&target].reload_in_flight());

            reconcile_fresh(p, vec![completed_b.clone(), unsaved_running.clone()], cx);
            assert!(!p.live.contains_key(&target));
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[1].response,
                "Completed B reply"
            );
        });
        cx.run_until_parked();
        let calls = fs::read_to_string(&call_log).unwrap();
        assert!(calls.contains("Read") && calls.contains("TurnLive"));
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.live.contains_key(&target));
            assert_eq!(
                p.thread(&thread_id).unwrap().turns[1].status,
                TurnStatus::Complete
            );
        });

        // Case 2: Failing delayed reload after accepted list confirmed terminal (with older
        // observer token so live stayed attached) unblocks thread AND preserves conflicting unsaved reply.
        fs::write(&mode_file, "fail").unwrap();
        let _ = fs::remove_file(&read_gate);
        project.update(cx, |p, cx| {
            let token = p.catalog.begin_list_refresh(&p.live);
            let live = live_turn(&turn_b_id, "B");
            let obs_gen = live.observer_generation;
            p.live.insert(target.clone(), live);
            p.observer_disconnected(&target, &turn_b_id, obs_gen, "SSH dropped".into(), cx);

            p.insert_test_unsaved_hosted_reply(
                &unsaved_thread_id,
                &unsaved_turn_id,
                "Save me",
                "unsaved text preserved on err",
                TurnStatus::Running,
            );
            let unsaved_gen = p.live[&unsaved_target].observer_generation;
            p.observer_disconnected(
                &unsaved_target,
                &unsaved_turn_id,
                unsaved_gen,
                "SSH dropped".into(),
                cx,
            );

            assert!(p.reconcile_saved_threads_with_token(
                vec![completed_b.clone(), unsaved_failed.clone()],
                &token,
                cx,
            ));
        });
        fs::write(&read_gate, "go").unwrap();
        wait_until(cx, "failing reload did not unblock threads", |cx| {
            project.read_with(cx, |p, _| {
                !p.live.contains_key(&target) && !p.live.contains_key(&unsaved_target)
            })
        });
        cx.update(|cx| {
            let p = project.read(cx);
            assert!(!p.busy(&target));
            assert!(!p.busy(&unsaved_target));
            assert!(p.error.is_none(), "{:?}", p.error);
            assert_eq!(
                p.unsaved_hosted_replies(),
                vec!["unsaved text preserved on err"]
            );
        });
    }

    #[gpui_kit::test]
    fn finished_turn_a_and_newer_running_turn_b_attach_across_list_and_reload_races(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();

        enum RaceOrder {
            ListWithBothFirst,
            ListWithOnlyAFirst,
            ReloadFirstThenStaleList,
        }

        for order in [
            RaceOrder::ListWithBothFirst,
            RaceOrder::ListWithOnlyAFirst,
            RaceOrder::ReloadFirstThenStaleList,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let thread_id = uuid::Uuid::new_v4().to_string();
            let turn_a_id = uuid::Uuid::new_v4().to_string();
            let turn_b_id = uuid::Uuid::new_v4().to_string();
            let reload_gate = root.join("release_reload");
            let observed_log = root.join("observed.log");
            let stop_observe = root.join("stop_observe");

            let a_running = make_thread(
                &thread_id,
                "Turn Race",
                10,
                vec![turn_json(&turn_a_id, "A", "", serde_json::json!("Running"))],
            );
            let a_complete_json = thread_json(
                &thread_id,
                "Turn Race",
                15,
                vec![turn_json(
                    &turn_a_id,
                    "A",
                    "Reply A",
                    serde_json::json!("Complete"),
                )],
            );
            let a_and_b_json = thread_json(
                &thread_id,
                "Turn Race",
                20,
                vec![
                    turn_json(&turn_a_id, "A", "Reply A", serde_json::json!("Complete")),
                    turn_json(&turn_b_id, "B", "", serde_json::json!("Running")),
                ],
            );
            let read_payload = if matches!(order, RaceOrder::ListWithBothFirst) {
                a_complete_json.to_string()
            } else {
                a_and_b_json.to_string()
            };

            let helper = write_helper(
                &root,
                "fake-turn-race-helper",
                &format!(
                    r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
if op == "Read":
    deadline = time.time() + 10
    while not Path({reload_gate:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({read_payload:?})}}}}) + "\n")
    sys.stdout.flush()
elif op == "ListReadOnly":
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({a_and_b:?})]}}}}) + "\n")
    sys.stdout.flush()
elif op == "Observe":
    turn = req["Observe"]["turn"]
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
                    read_payload = read_payload,
                    a_and_b = a_and_b_json.to_string(),
                    observed = observed_log.display().to_string(),
                    stop_observe = stop_observe.display().to_string(),
                ),
            );

            let store = ThreadStore::open_hosted(&root, &helper).unwrap();
            let runtime = Arc::new(AgentRuntime::new(store.clone(), helper));
            let a_complete: AgentThread = serde_json::from_value(a_complete_json).unwrap();
            let a_and_b: AgentThread = serde_json::from_value(a_and_b_json).unwrap();
            let target = ThreadId(thread_id.clone());

            let (project, token, obs_a_gen) = {
                let mut token = None;
                let mut obs_a_gen = 0;
                let project = cx.new(|cx| {
                    let mut p = Project::with_threads(root.clone(), vec![a_running]);
                    p.set_test_store(store);
                    p.runtime = Some(runtime);
                    let mut live_a = live_turn(&turn_a_id, "A");
                    live_a.text = "Reply A".into();
                    obs_a_gen = live_a.observer_generation;
                    p.live.insert(target.clone(), live_a);
                    p.finish(&target, obs_a_gen, TurnStatus::Complete, cx);
                    token = Some(p.catalog.begin_list_refresh(&p.live));
                    p
                });
                (project, token.unwrap(), obs_a_gen)
            };

            match order {
                RaceOrder::ListWithBothFirst => {
                    project.update(cx, |p, cx| {
                        assert!(p.reconcile_saved_threads_with_token(vec![a_and_b], &token, cx));
                        assert_eq!(p.live[&target].id, turn_b_id);
                    });
                    fs::write(&reload_gate, "go").unwrap();
                }
                RaceOrder::ListWithOnlyAFirst => {
                    project.update(cx, |p, cx| {
                        assert!(
                            p.reconcile_saved_threads_with_token(vec![a_complete], &token, cx,)
                        );
                        assert!(!p.live.contains_key(&target));
                    });
                    fs::write(&reload_gate, "go").unwrap();
                }
                RaceOrder::ReloadFirstThenStaleList => {
                    fs::write(&reload_gate, "go").unwrap();
                    wait_until(cx, "reload did not attach Turn B", |cx| {
                        project.read_with(cx, |p, _| {
                            p.thread(&thread_id).is_some_and(|t| t.turns.len() == 2)
                                && p.live.get(&target).is_some_and(|l| l.id == turn_b_id)
                        })
                    });
                    project.update(cx, |p, cx| {
                        assert!(!p.reconcile_saved_threads_with_token(
                            vec![a_complete],
                            &token,
                            cx,
                        ));
                    });
                }
            }

            wait_until(cx, "Turn B did not stream", |cx| {
                observed_log.exists()
                    && project.read_with(cx, |p, _| {
                        p.thread(&thread_id).is_some_and(|t| t.turns.len() == 2)
                            && p.live.get(&target).is_some_and(|l| {
                                l.id == turn_b_id && l.text.contains("Live B output")
                            })
                    })
            });
            cx.update(|cx| {
                let p = project.read(cx);
                let live = &p.live[&target];
                assert_eq!(live.id, turn_b_id);
                assert!(live.observer_generation > obs_a_gen);
                assert_eq!(*live.status(), TurnStatus::Running);
                assert!(p.error.is_none());
            });
            fs::write(&stop_observe, "done").unwrap();
        }

        // Guard: Invalidated reload must NOT trigger ListReadOnly when deleted or replaced.
        for replacement_observer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let thread_id = uuid::Uuid::new_v4().to_string();
            let turn_a_id = uuid::Uuid::new_v4().to_string();
            let turn_b_id = uuid::Uuid::new_v4().to_string();
            let reload_gate = root.join("release_guard");
            let read_done = root.join("read_done");
            let list_called = root.join("list_called");

            let a_running = make_thread(
                &thread_id,
                "Guard",
                10,
                vec![turn_json(&turn_a_id, "A", "", serde_json::json!("Running"))],
            );
            let a_and_b_json = thread_json(
                &thread_id,
                "Guard",
                20,
                vec![
                    turn_json(&turn_a_id, "A", "Reply A", serde_json::json!("Complete")),
                    turn_json(&turn_b_id, "B", "", serde_json::json!("Running")),
                ],
            );
            let helper = write_helper(
                &root,
                "fake-guard-helper",
                &format!(
                    r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
if op == "Read":
    deadline = time.time() + 10
    while not Path({reload_gate:?}).exists() and time.time() < deadline:
        time.sleep(0.01)
    sys.stdout.write(json.dumps({{"ok": {{"value": json.loads({a_and_b:?})}}}}) + "\n")
    sys.stdout.flush()
    Path({read_done:?}).write_text("done")
elif op == "ListReadOnly":
    Path({list_called:?}).write_text("called")
    sys.stdout.write(json.dumps({{"ok": {{"value": [json.loads({a_and_b:?})]}}}}) + "\n")
    sys.stdout.flush()
else:
    sys.stdout.write(json.dumps({{"ok": {{"value": []}}}}) + "\n")
    sys.stdout.flush()
"#,
                    reload_gate = reload_gate.display().to_string(),
                    read_done = read_done.display().to_string(),
                    list_called = list_called.display().to_string(),
                    a_and_b = a_and_b_json.to_string(),
                ),
            );

            let store = ThreadStore::open_hosted(&root, &helper).unwrap();
            let target = ThreadId(thread_id.clone());
            let project = cx.new(|cx| {
                let mut p = Project::with_threads(root.clone(), vec![a_running]);
                p.set_test_store(store);
                let live_a = live_turn(&turn_a_id, "A");
                let obs_a_gen = live_a.observer_generation;
                p.live.insert(target.clone(), live_a);
                p.finish(&target, obs_a_gen, TurnStatus::Complete, cx);
                if replacement_observer {
                    p.live.insert(target.clone(), live_turn(&turn_b_id, "B"));
                } else {
                    reconcile_fresh(&mut p, vec![], cx);
                }
                p
            });

            fs::write(&reload_gate, "go").unwrap();
            drain_background(cx, &read_done);
            assert!(!list_called.exists());
            if !replacement_observer {
                assert!(project.read_with(cx, |p, _| p.thread(&thread_id).is_none()));
            }
        }
    }

    #[gpui_kit::test]
    fn combined_refresh_and_delayed_recovery_preserve_unsaved_reply_of_remotely_deleted_thread(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();

        // Case 1 & Case 3: Remote delete of Thread A during combined refresh (list omits A) AND
        // during delayed recovery-only refresh (list fails first, then omits A) both retain A's
        // unsaved reply while confirming unaffected Thread B.
        for delayed_recovery_only in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let gate = root.join("release");
            let marker = root.join("list_failed_once");
            let thread_a = uuid::Uuid::new_v4().to_string();
            let turn_a = uuid::Uuid::new_v4().to_string();
            let thread_b = uuid::Uuid::new_v4().to_string();
            let turn_b = uuid::Uuid::new_v4().to_string();
            let running_a = make_thread(
                &thread_a,
                "A",
                1,
                vec![turn_json(&turn_a, "Ask", "", serde_json::json!("Running"))],
            );
            let running_b = make_thread(
                &thread_b,
                "B",
                1,
                vec![turn_json(&turn_b, "Ask", "", serde_json::json!("Running"))],
            );
            let saved_a_json = thread_json(
                &thread_a,
                "A",
                2,
                vec![turn_json(
                    &turn_a,
                    "Ask",
                    "Unsaved A",
                    serde_json::json!("Complete"),
                )],
            );
            let saved_b_json = thread_json(
                &thread_b,
                "B",
                2,
                vec![turn_json(
                    &turn_b,
                    "Ask",
                    "Unsaved B",
                    serde_json::json!("Complete"),
                )],
            );

            let helper = write_helper(
                &root,
                "fake-remote-delete-refresh-helper",
                &format!(
                    r#"#!/usr/bin/env python3
import json, sys, time
from pathlib import Path
req = json.loads(sys.stdin.readline())["call"]["Agent"]["request"]
op = req if isinstance(req, str) else next(iter(req.keys()))
if op == "RecoverReply":
    tid = req["RecoverReply"]["reply"]["thread_id"]
    row = json.loads({saved_a:?}) if tid == {thread_a:?} else json.loads({saved_b:?})
    resp = {{"ok": {{"value": row}}}}
elif op == "ListReadOnly":
    if {delayed}:
        deadline = time.time() + 10
        while not Path({gate:?}).exists() and time.time() < deadline:
            time.sleep(0.01)
        m = Path({marker:?})
        if not m.exists():
            m.write_text("1")
            resp = {{"error": {{"message": "transient ssh drop"}}}}
        else:
            resp = {{"ok": {{"value": [json.loads({saved_b:?})]}}}}
    else:
        resp = {{"ok": {{"value": [json.loads({saved_b:?})]}}}}
else:
    resp = {{"ok": {{"value": []}}}}
sys.stdout.write(json.dumps(resp) + "\n")
sys.stdout.flush()
"#,
                    thread_a = thread_a,
                    saved_a = saved_a_json.to_string(),
                    saved_b = saved_b_json.to_string(),
                    delayed = if delayed_recovery_only {
                        "True"
                    } else {
                        "False"
                    },
                    gate = gate.display().to_string(),
                    marker = marker.display().to_string(),
                ),
            );

            let store = ThreadStore::open_hosted(&root, &helper).unwrap();
            let target_a = ThreadId(thread_a.clone());
            let target_b = ThreadId(thread_b.clone());
            let project = cx.new(|_| {
                let mut p =
                    Project::with_threads(root.clone(), vec![running_a.clone(), running_b.clone()]);
                p.set_test_store(store);
                p.remote = Some(remote_stub(PathBuf::from("/usr/bin/false")));
                p.insert_test_unsaved_hosted_reply(
                    &thread_a,
                    &turn_a,
                    "Ask",
                    "Unsaved A",
                    TurnStatus::Complete,
                );
                p.insert_test_unsaved_hosted_reply(
                    &thread_b,
                    &turn_b,
                    "Ask",
                    "Unsaved B",
                    TurnStatus::Complete,
                );
                p.set_error(HistoryWarning::SaveReply.message().into());
                p
            });

            project.update(cx, |p, cx| p.refresh_remote(cx));
            if delayed_recovery_only {
                project.update(cx, |p, cx| {
                    reconcile_fresh(p, vec![running_b.clone()], cx);
                    assert!(p.thread(&thread_a).is_none());
                });
                fs::write(&gate, "go").unwrap();
            }

            wait_until(cx, "refresh did not settle", |cx| {
                project.read_with(cx, |p, _| {
                    matches!(p.refresh, RefreshState::Idle)
                        && p.thread(&thread_b)
                            .is_some_and(|t| t.turns[0].response == "Unsaved B")
                })
            });
            cx.update(|cx| {
                let p = project.read(cx);
                assert!(p.thread(&thread_a).is_none());
                assert!(p.is_thread_deleted(&thread_a));
                assert!(!p.live.contains_key(&target_a));
                assert!(!p.live.contains_key(&target_b));
                assert_eq!(p.thread(&thread_b).unwrap().turns[0].response, "Unsaved B");
                assert_eq!(p.unsaved_hosted_replies(), vec!["Unsaved A"]);
            });
        }

        // Case 2: Stale combined refresh arriving AFTER remote delete keeps A's reply & confirms B.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let running_a = make_thread(
            "t-a",
            "A",
            1,
            vec![turn_json("u-a", "Ask", "", serde_json::json!("Running"))],
        );
        let saved_a = make_thread(
            "t-a",
            "A",
            2,
            vec![turn_json(
                "u-a",
                "Ask",
                "Last local copy A",
                serde_json::json!("Complete"),
            )],
        );
        let running_b = make_thread(
            "t-b",
            "B",
            1,
            vec![turn_json("u-b", "Ask", "", serde_json::json!("Running"))],
        );
        let saved_b = make_thread(
            "t-b",
            "B",
            2,
            vec![turn_json(
                "u-b",
                "Ask",
                "Unaffected B",
                serde_json::json!("Complete"),
            )],
        );
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root, vec![running_a, running_b.clone()]);
            p.insert_test_unsaved_hosted_reply(
                "t-a",
                "u-a",
                "Ask",
                "Last local copy A",
                TurnStatus::Complete,
            );
            p.insert_test_unsaved_hosted_reply(
                "t-b",
                "u-b",
                "Ask",
                "Unaffected B",
                TurnStatus::Complete,
            );
            p
        });
        project.update(cx, |p, cx| {
            let stale_combined_tok = p.catalog.begin_list_refresh(&p.live);
            reconcile_fresh(p, vec![running_b], cx);
            assert!(!p.reconcile_refresh_with_token(
                vec![saved_a.clone(), saved_b.clone()],
                vec![saved_a, saved_b],
                &stale_combined_tok,
                cx,
            ));
            assert!(p.thread("t-a").is_none());
            assert_eq!(p.unsaved_hosted_replies(), vec!["Last local copy A"]);
        });
    }
}
