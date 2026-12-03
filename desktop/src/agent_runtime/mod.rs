//! Local ACP sessions and private project conversation history.
mod acp;
#[cfg(test)]
mod real;
mod recovery;
mod storage;
#[cfg(test)]
pub(crate) mod tests;
mod transport;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

use crate::preferences::AdapterConfig;
pub use storage::ThreadStore;
use transport::{Input, Transport};

#[derive(Debug)]
pub(super) struct UserError(pub(super) &'static str);

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for UserError {}

pub(crate) fn user_error(error: &anyhow::Error, fallback: &str) -> String {
    eprintln!("Turbobook agent: {error:#}");
    error
        .downcast_ref::<UserError>()
        .map_or(fallback, |message| message.0)
        .into()
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TurnContext {
    pub notebook: Option<PathBuf>,
    #[serde(default)]
    pub session: Option<String>,
    pub cell: Option<String>,
    pub revision: Option<u64>,
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    pub uri: String,
    pub title: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

impl Attachment {
    pub(crate) fn source(&self) -> Option<(PathBuf, Option<String>, u64)> {
        let uri = url::Url::parse(&self.uri).ok()?;
        let path = uri.to_file_path().ok()?;
        let mut cell = None;
        let mut revision = None;
        for (key, value) in url::form_urlencoded::parse(uri.fragment()?.as_bytes()) {
            match key.as_ref() {
                "cell" => cell = Some(value.into_owned()),
                "revision" => revision = value.parse::<u64>().ok(),
                _ => {}
            }
        }
        Some((path, cell, revision?))
    }

    pub(crate) fn is_capture(&self, uri: &str, session: Option<&str>) -> bool {
        self.uri == uri && self.session.as_deref() == session
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NotebookLink {
    pub notebook: PathBuf,
    pub session: String,
    pub cell: Option<String>,
    pub revision: Option<u64>,
    pub edit: Option<String>,
    pub run: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TurnStatus {
    Running,
    Complete,
    Cancelled,
    Failed(String),
    NeedsNewSession(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnRecord {
    pub id: String,
    pub actor: String,
    pub prompt: String,
    pub response: String,
    pub activity: Vec<String>,
    pub links: Vec<NotebookLink>,
    pub context: TurnContext,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    pub status: TurnStatus,
    pub session: Option<String>,
    scope: Option<PathBuf>,
}

impl TurnRecord {
    fn running(&self) -> bool {
        self.status == TurnStatus::Running
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentThread {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_custom: bool,
    pub agent: AdapterConfig,
    pub turns: Vec<TurnRecord>,
    pub session: Option<String>,
    pub updated: u128,
}

impl AgentThread {
    fn empty(id: String, title: &str, agent: AdapterConfig) -> Self {
        Self {
            id,
            title: title.into(),
            title_custom: false,
            agent,
            turns: Vec::new(),
            session: None,
            updated: storage::now(),
        }
    }

    pub fn origin(&self) -> Option<&TurnContext> {
        self.turns
            .first()
            .filter(|turn| turn.inline)
            .map(|turn| &turn.context)
    }
}

#[derive(Clone, Debug)]
pub enum TurnEvent {
    Text(String),
    Activity(String),
    Link(NotebookLink),
    Permission {
        request_id: String,
        title: String,
        options: Vec<(String, String)>,
    },
    HistoryWarning(HistoryWarning),
    Finished(TurnStatus),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryWarning {
    CloseRequest,
    ReadActions,
    RecoveredReply,
    SaveReply,
    CloseHistory,
}

impl HistoryWarning {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::CloseRequest => "Could not finish closing the agent request.",
            Self::ReadActions => "Could not load all actions from this reply.",
            Self::RecoveredReply => {
                "Thread history could not be updated. A recovery copy is saved. You can close this project."
            }
            Self::SaveReply => {
                "Could not save this reply or its recovery copy. Keep this project open until you can save the reply."
            }
            Self::CloseHistory => "Could not finish updating thread history.",
        }
    }
}

pub struct RunningTurn {
    pub id: String,
    pub events: async_channel::Receiver<TurnEvent>,
    pub created_thread: Option<AgentThread>,
    control: mpsc::Sender<Input>,
}

impl RunningTurn {
    pub fn cancel(&self) -> Result<()> {
        Ok(self.control.send(Input::Cancel(self.id.clone()))?)
    }

    pub fn answer(&self, request_id: &str, option_id: Option<&str>) -> Result<()> {
        Ok(self.control.send(Input::Answer {
            turn: self.id.clone(),
            request: request_id.into(),
            option: option_id.map(str::to_owned),
        })?)
    }
}

impl Drop for RunningTurn {
    fn drop(&mut self) {
        let _ = self.cancel();
    }
}

// Only transports without a durable resume path need to stay alive between cell asks.
const MAX_IDLE_ADAPTERS: usize = 4;

#[derive(Default)]
struct IdleAdapters(VecDeque<(String, Transport)>);

impl IdleAdapters {
    fn take(&mut self, id: &str) -> Option<Transport> {
        let index = self.0.iter().position(|(thread, _)| thread == id)?;
        self.0.remove(index).map(|(_, transport)| transport)
    }

    fn retain(&mut self, id: String, transport: Transport) -> Option<Transport> {
        self.0.push_back((id, transport));
        if self.0.len() > MAX_IDLE_ADAPTERS {
            return self.0.pop_front().map(|(_, transport)| transport);
        }
        None
    }
}

pub struct AgentRuntime {
    store: ThreadStore,
    helper: PathBuf,
    idle: Arc<Mutex<IdleAdapters>>,
}

impl AgentRuntime {
    pub fn new(store: ThreadStore, helper: PathBuf) -> Self {
        Self {
            store,
            helper,
            idle: Default::default(),
        }
    }

    pub(crate) fn delete(&self, id: &str) -> Result<AgentThread> {
        let row = self.store.delete(id)?;
        let adapter = self.idle.lock().expect("idle agents").take(id);
        drop(adapter);
        Ok(row)
    }

    pub fn start(
        &self,
        turn_id: Uuid,
        agent: AdapterConfig,
        thread_id: Option<String>,
        prompt: String,
        context: TurnContext,
        new_session: bool,
    ) -> Result<RunningTurn> {
        ensure!(
            !agent.executable.as_os_str().is_empty(),
            UserError("Choose a local agent in Settings.")
        );
        ensure!(!prompt.trim().is_empty(), UserError("Enter a message."));
        ensure!(
            self.helper.is_absolute(),
            "The notebook helper needs an absolute path."
        );
        let inline = thread_id.is_none();
        context.validate(&self.store.project, inline)?;
        let id = turn_id.to_string();
        let thread_id = thread_id.unwrap_or_else(|| id.clone());
        let lease = self.store.lock(&thread_id)?;
        let mut row = if inline {
            ensure!(
                !self
                    .store
                    .dir
                    .join(format!("{thread_id}.json"))
                    .try_exists()?,
                UserError("This message was already sent.")
            );
            AgentThread::empty(thread_id.clone(), "New thread", agent.clone())
        } else {
            self.store.read_locked(&thread_id)?
        };
        ensure!(
            row.agent == agent,
            UserError("This thread uses a different agent.")
        );
        ensure!(
            !row.turns.iter().any(|turn| turn.id == id),
            UserError("This message was already sent.")
        );
        let idle = self.idle.lock().expect("idle agents").take(&thread_id);
        // Another app process can advance a thread while this adapter is idle.
        let current = idle.filter(|transport| {
            !new_session
                && transport.last_turn.as_deref()
                    == row
                        .turns
                        .iter()
                        .rev()
                        .find(|turn| turn.session.is_some())
                        .map(|turn| turn.id.as_str())
        });
        let mut transport = match current {
            Some(transport) => transport,
            None => Transport::new(&self.store.dir)?,
        };
        let turn = TurnRecord {
            actor: actor(&agent, &id),
            id: id.clone(),
            prompt,
            context,
            inline,
            response: String::new(),
            activity: Vec::new(),
            links: Vec::new(),
            status: TurnStatus::Running,
            session: None,
            scope: Some(transport.scope()),
        };
        let (events, receiver) = async_channel::bounded(256);
        if row.turns.is_empty() && !row.title_custom && row.title == "New thread" {
            row.title = turn
                .prompt
                .trim()
                .lines()
                .next()
                .expect("validated prompt")
                .chars()
                .take(120)
                .collect();
        }
        row.turns.push(turn.clone());
        row.updated = storage::now();
        self.store.save(&row)?;
        let created_thread = inline.then(|| row.clone());
        let mut work = Work {
            store: self.store.clone(),
            row,
            turn,
            events,
            last_save: Instant::now(),
            receipt_offset: 0,
            tool_titles: HashMap::new(),
            owner: None,
        };
        let helper = self.helper.clone();
        let pool = Arc::downgrade(&self.idle);
        let control = transport.tx.clone();
        thread::Builder::new()
            .name("notebook-agent".into())
            .spawn(move || {
                let scope = transport.scope();
                let result = transport.run(&agent, &helper, new_session, &mut work);
                let reuse = matches!(result, Ok(TurnStatus::Complete | TurnStatus::Cancelled))
                    && transport.reusable()
                    && (work.row.origin().is_none() || !transport.can_reopen());
                let status = result.unwrap_or_else(|error| {
                    TurnStatus::Failed(user_error(&error, "The agent could not finish its reply."))
                });
                let mut history_warning = None;
                let scope_closed = match disable_scope(&scope) {
                    Ok(()) => true,
                    Err(error) => {
                        eprintln!("Turbobook agent notebook access: {error:#}");
                        history_warning = Some(HistoryWarning::CloseRequest);
                        false
                    }
                };
                if let Err(error) = work.receipts() {
                    eprintln!("Turbobook agent action history: {error:#}");
                    history_warning.get_or_insert(HistoryWarning::ReadActions);
                }
                work.owner.take();
                work.turn.scope = None;
                work.turn.status = status.clone();
                let mut lease = Some(lease);
                if let Err(error) = work.save() {
                    eprintln!("Turbobook agent reply history: {error:#}");
                    history_warning = Some(work.store.preserve_reply(work.row, &mut lease));
                }
                if reuse
                    && scope_closed
                    && let Some(pool) = pool.upgrade()
                {
                    transport.last_turn = Some(work.turn.id.clone());
                    let evicted = pool
                        .lock()
                        .expect("idle agents")
                        .retain(thread_id, transport);
                    drop(evicted);
                }
                // A concurrent fork can carry a copy of the descriptor until exec.
                // Release the shared lock before reporting that a follow-up can start.
                if let Some(lease) = lease
                    && let Err(error) = lease.unlock()
                {
                    eprintln!("Turbobook agent history lock: {error:#}");
                    history_warning.get_or_insert(HistoryWarning::CloseHistory);
                }
                if let Some(warning) = history_warning {
                    let _ = work
                        .events
                        .send_blocking(TurnEvent::HistoryWarning(warning));
                }
                let _ = work.events.send_blocking(TurnEvent::Finished(status));
            })
            .context("start the agent worker")?;
        Ok(RunningTurn {
            id,
            events: receiver,
            created_thread,
            control,
        })
    }
}

impl TurnContext {
    fn validate(&self, project: &Path, inline: bool) -> Result<()> {
        if let Some(path) = &self.notebook {
            ensure!(
                path.is_absolute()
                    && turbobook::absolute(path)?.starts_with(project)
                    && !path.is_dir(),
                UserError("Choose a notebook in this project.")
            );
        }
        ensure!(
            self.cell.is_some() == self.revision.is_some(),
            UserError("Select a current cell and try again.")
        );
        ensure!(
            !inline
                || (self.notebook.is_some()
                    && self.cell.is_some()
                    && self.session.as_deref().is_some_and(|s| !s.is_empty())),
            UserError("Connect to Python and select an applied cell before you ask the agent.")
        );
        ensure!(
            self.revision.is_none_or(|r| r > 0)
                && self.cell.as_deref().is_none_or(|s| !s.is_empty()),
            UserError("Select a current cell and try again.")
        );
        for attachment in &self.attachments {
            url::Url::parse(&attachment.uri).context(UserError("Attach the source again."))?;
        }
        Ok(())
    }
}

fn actor(agent: &AdapterConfig, id: &str) -> String {
    let mut actor = format!("agent:{id}@");
    let name = agent
        .executable
        .file_name()
        .unwrap_or(agent.executable.as_os_str())
        .to_string_lossy();
    for c in name.chars().filter(|c| !c.is_control()) {
        if actor.len() + c.len_utf8() > 256 {
            break;
        }
        actor.push(c);
    }
    actor
}

// The kernel releases this lock even if the app is killed during a prompt.
// The MCP helper requires the lock to be held before it sends a notebook command.
struct TurnOwner {
    _lock: File,
    path: PathBuf,
}

impl TurnOwner {
    fn acquire(scope: &Path, turn: &str) -> Result<Self> {
        let path = scope.with_added_extension(format!("{turn}.lock"));
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        lock.try_lock().context("claim the notebook tool scope")?;
        Ok(Self { _lock: lock, path })
    }
}

impl Drop for TurnOwner {
    fn drop(&mut self) {
        let _ = storage::remove_if_present(&self.path);
    }
}

struct Work {
    store: ThreadStore,
    row: AgentThread,
    turn: TurnRecord,
    events: async_channel::Sender<TurnEvent>,
    last_save: Instant,
    receipt_offset: u64,
    tool_titles: HashMap<String, String>,
    owner: Option<TurnOwner>,
}

impl Work {
    fn save(&mut self) -> Result<()> {
        *self.row.turns.last_mut().expect("started turn") = self.turn.clone();
        self.row.updated = storage::now();
        self.store.save(&self.row)?;
        self.last_save = Instant::now();
        Ok(())
    }

    fn activate(&mut self, session: &str) -> Result<()> {
        self.turn.session = Some(session.into());
        let inline = self.turn.inline;
        self.row.session = Some(session.into());
        self.save()?;
        let path = self.turn.scope.as_ref().expect("active scope");
        self.owner = Some(TurnOwner::acquire(path, &self.turn.id)?);
        let c = &self.turn.context;
        let scope = json!({
            "actor": self.turn.actor, "turn_id": self.turn.id, "notebook": c.notebook,
            "session": if inline { c.session.as_ref() } else { None },
            "cell": if inline { c.cell.as_ref() } else { None },
            "revision": if inline { c.revision } else { None },
        });
        turbobook::write_atomic(path, &serde_json::to_vec(&scope)?)
    }

    fn send(&self, event: TurnEvent) -> Result<()> {
        self.events
            .send_blocking(event)
            .context("the agent view closed")
    }

    fn update(&mut self, update: &acp::SessionUpdate) -> Result<()> {
        match update {
            acp::SessionUpdate::AgentMessageChunk { content } => {
                if let Some(text) = content.text.as_deref() {
                    self.turn.response.push_str(text);
                    self.send(TurnEvent::Text(text.into()))?;
                }
            }
            acp::SessionUpdate::ToolCall {
                tool_call_id,
                title,
                status,
            }
            | acp::SessionUpdate::ToolCallUpdate {
                tool_call_id,
                title,
                status,
            } => {
                if let (Some(id), Some(title)) = (tool_call_id.as_deref(), title.as_deref()) {
                    self.tool_titles.insert(id.into(), title.into());
                }
                if title.is_some() || status.is_some() {
                    let name = title
                        .as_deref()
                        .or_else(|| {
                            tool_call_id
                                .as_deref()
                                .and_then(|id| self.tool_titles.get(id).map(String::as_str))
                        })
                        .unwrap_or("Agent tool");
                    let label = match status.and_then(acp::ToolCallStatus::label) {
                        Some(status) => format!("{name} · {status}"),
                        None => name.into(),
                    };
                    if self.turn.activity.last() != Some(&label) {
                        self.activity(label)?;
                    }
                }
                self.receipts()?;
            }
            acp::SessionUpdate::Plan { entries } => {
                let steps = entries
                    .iter()
                    .filter_map(|entry| entry.content.as_deref())
                    .collect::<Vec<_>>();
                if !steps.is_empty() {
                    self.activity(steps.join("\n"))?;
                }
            }
            acp::SessionUpdate::Other => {}
        }
        if self.last_save.elapsed() >= Duration::from_secs(1) {
            self.save()?;
        }
        Ok(())
    }

    fn activity(&mut self, text: String) -> Result<()> {
        self.turn.activity.push(text.clone());
        self.send(TurnEvent::Activity(text))
    }

    fn receipts(&mut self) -> Result<()> {
        let scope = self.turn.scope.as_ref().context("missing turn scope")?;
        for link in read_receipts(scope, &self.turn.id, &mut self.receipt_offset)? {
            if !self.turn.links.contains(&link) {
                self.turn.links.push(link.clone());
                self.send(TurnEvent::Link(link))?;
            }
        }
        Ok(())
    }

    fn prompt(&self, embedded: bool) -> Vec<acp::PromptContentBlock> {
        let c = &self.turn.context;
        let instructions = if self.turn.inline {
            "Use the turbobook MCP edit_cell tool for the selected cell at its supplied revision. Apply the requested edit. Never write the notebook file directly."
        } else {
            "Use the turbobook MCP tools for notebook actions. Specify the notebook and revision required by each tool. Never write the notebook file directly."
        };
        let mut parts = vec![acp::PromptContentBlock::Text {
            text: instructions.into(),
        }];
        if let Some(path) = &c.notebook {
            parts.push(acp::PromptContentBlock::Text {
                text: format!(
                    "Notebook context: {}",
                    json!({"notebook": path, "cell": c.cell, "revision": c.revision})
                ),
            });
        }
        for a in &c.attachments {
            parts.push(if embedded {
                acp::PromptContentBlock::Resource {
                    resource: acp::EmbeddedResource {
                        uri: a.uri.clone(),
                        mime_type: "text/plain".into(),
                        text: a.text.clone(),
                    },
                }
            } else {
                acp::PromptContentBlock::Text {
                    text: format!("{} ({})\n{}", a.title, a.uri, a.text),
                }
            });
        }
        parts.push(acp::PromptContentBlock::Text {
            text: self.turn.prompt.clone(),
        });
        parts
    }
}

fn tool_status(status: &str) -> Option<&'static str> {
    match status {
        "pending" => Some("Waiting"),
        "in_progress" => Some("Running"),
        "completed" => Some("Completed"),
        "failed" => Some("Failed"),
        _ => None,
    }
}

pub(crate) fn activity_label(label: &str) -> String {
    if let Some((name, status)) = label.rsplit_once(" · ")
        && let Some(status) = tool_status(status)
    {
        return format!("{name} · {status}");
    }
    label.into()
}

fn disable_scope(scope: &Path) -> Result<()> {
    storage::remove_if_present(scope)
}

fn take_receipts(scope: &Path, turn: &str) -> Result<Vec<NotebookLink>> {
    read_receipts(scope, turn, &mut 0)
}

fn read_receipts(scope: &Path, turn: &str, offset: &mut u64) -> Result<Vec<NotebookLink>> {
    let path = scope.with_added_extension(format!("{turn}.jsonl"));
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    file.seek(SeekFrom::Start(*offset))?;
    let mut reader = BufReader::new(file);
    let mut links = Vec::new();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let size = reader.read_until(b'\n', &mut bytes)?;
        if bytes.last() != Some(&b'\n') {
            break;
        }
        links.push(serde_json::from_slice(&bytes)?);
        *offset += size as u64;
    }
    Ok(links)
}
