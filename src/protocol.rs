use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    Editor,
    Headless,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Interrupted,
    Canceled,
    Unknown,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Output {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evalue: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub traceback: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CellKind {
    #[default]
    Code,
    Markdown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunScope {
    All,
    Above,
    Below,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MoveTarget {
    Index { index: usize },
    Up,
    Down,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Cell {
    pub id: String,
    #[serde(default, rename = "type")]
    pub kind: CellKind,
    pub source: String,
    pub revision: u64,
    pub outputs: Vec<Output>,
    pub result_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_actor: Option<Actor>,
    pub previous_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Run {
    pub id: String,
    pub cell: Option<String>,
    pub revision: Option<u64>,
    pub source: String,
    pub actor: String,
    pub started: bool,
    pub outcome: Option<Outcome>,
    pub outputs: Vec<Output>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Pause {
    pub id: String,
    pub run: String,
    pub reason: PauseReason,
    pub submitted_revision: Option<u64>,
    pub current_revision: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    RunFailed,
    SourceChanged,
    WorkerLost,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Submitted,
    Current,
    Cancel,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Snapshot {
    pub id: String,
    pub path: Option<PathBuf>,
    pub lifetime: Lifetime,
    pub python: PathBuf,
    pub revision: u64,
    pub saved_revision: u64,
    pub cells: Vec<Cell>,
    pub active: Option<String>,
    pub pending: Vec<String>,
    pub pause: Option<Pause>,
    pub drafts: Vec<String>,
    pub editor_count: usize,
    pub recovery_available: bool,
    pub recovered_drafts: Vec<Draft>,
    pub unknown_runs: Vec<String>,
    pub event: u64,
}

impl Snapshot {
    pub fn dirty(&self) -> bool {
        self.revision != self.saved_revision
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Draft {
    pub cell: Option<String>,
    pub base_revision: Option<u64>,
    pub base: String,
    pub source: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Cli,
    Editor,
    Terminal,
    Mac,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Actor {
    pub id: String,
    pub kind: ActorKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Cursor {
    pub session: String,
    pub sequence: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CellSubmission {
    Add {
        #[serde(default, rename = "type")]
        kind: CellKind,
        source: String,
        index: Option<usize>,
        run: Option<String>,
    },
    Edit {
        cell: String,
        revision: u64,
        source: String,
        run: Option<String>,
    },
    Run {
        cell: String,
        revision: u64,
        request_id: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AcceptedCell {
    pub cursor: Cursor,
    pub id: String,
    pub revision: u64,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputTarget {
    Cell { id: String },
    Run { id: String },
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputOwner {
    Cell { id: String, generation: u64 },
    Run { id: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OutputRange {
    pub owner: OutputOwner,
    pub count: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OutputChunk {
    pub offset: usize,
    pub total: usize,
    pub data: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CellState {
    pub id: String,
    #[serde(default, rename = "type")]
    pub kind: CellKind,
    pub source: String,
    pub revision: u64,
    pub outputs: OutputRange,
    pub result_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_actor: Option<Actor>,
    pub previous_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_ms: Option<u64>,
}

impl CellState {
    pub fn into_cell(self, outputs: Vec<Output>) -> Cell {
        Cell {
            id: self.id,
            kind: self.kind,
            source: self.source,
            revision: self.revision,
            outputs,
            result_revision: self.result_revision,
            result_actor: self.result_actor,
            previous_session: self.previous_session,
            exec_count: self.exec_count,
            exec_ms: self.exec_ms,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RunState {
    pub id: String,
    pub cell: Option<String>,
    pub revision: Option<u64>,
    pub source: String,
    pub actor: Actor,
    pub started: bool,
    pub outcome: Option<Outcome>,
    pub outputs: OutputRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RunEntry {
    pub id: String,
    pub cell: Option<String>,
    pub actor: Actor,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RunStatus {
    pub id: String,
    pub cell: Option<String>,
    pub revision: Option<u64>,
    pub actor: String,
    pub started: bool,
    pub outcome: Option<Outcome>,
    pub outputs: OutputRange,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputPreview {
    Complete { output: Output },
    Reference { text: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CellPreview {
    pub owner: OutputOwner,
    pub outputs: Vec<OutputPreview>,
}

impl RunState {
    pub fn into_run(self, outputs: Vec<Output>) -> Run {
        Run {
            id: self.id,
            cell: self.cell,
            revision: self.revision,
            source: self.source,
            actor: self.actor.id,
            started: self.started,
            outcome: self.outcome,
            outputs,
            duration_ms: self.duration_ms,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionState {
    pub path: Option<PathBuf>,
    pub lifetime: Lifetime,
    pub python: PathBuf,
    pub revision: u64,
    pub saved_revision: u64,
    pub active: Option<String>,
    pub pending: Vec<String>,
    pub pause: Option<Pause>,
    pub drafts: Vec<String>,
    pub editor_count: usize,
    pub recovery_available: bool,
    pub recovered_drafts: Vec<Draft>,
    pub unknown_runs: Vec<String>,
}

impl SessionState {
    pub fn into_snapshot(self, cursor: &Cursor, cells: Vec<Cell>) -> Snapshot {
        Snapshot {
            id: cursor.session.clone(),
            path: self.path,
            lifetime: self.lifetime,
            python: self.python,
            revision: self.revision,
            saved_revision: self.saved_revision,
            cells,
            active: self.active,
            pending: self.pending,
            pause: self.pause,
            drafts: self.drafts,
            editor_count: self.editor_count,
            recovery_available: self.recovery_available,
            recovered_drafts: self.recovered_drafts,
            unknown_runs: self.unknown_runs,
            event: cursor.sequence,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Projection {
    pub cursor: Cursor,
    pub state: SessionState,
    pub cells: Vec<CellState>,
    pub runs: Vec<RunState>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CellChange {
    Upsert { index: usize, cell: CellState },
    Delete { id: String },
    Move { id: String, index: usize },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunChange {
    Upsert { run: RunState },
    Output { id: String, outputs: OutputRange },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditKind {
    Add,
    Edit,
    Delete,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EditRef {
    pub id: String,
    pub cell: String,
    pub actor: Actor,
    pub kind: EditKind,
    pub before_revision: Option<u64>,
    pub after_revision: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EditDetail {
    pub change: EditRef,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditOperation {
    Add {
        #[serde(default, rename = "type")]
        kind: CellKind,
        source: String,
    },
    Edit {
        cell: String,
        revision: u64,
        source: String,
    },
    Delete {
        cell: String,
        revision: u64,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<EditRef>,
    pub cursor: Cursor,
    pub kind: String,
    pub actor: Option<Actor>,
    pub state: Option<SessionState>,
    pub cell: Option<CellChange>,
    pub run: Option<RunChange>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum StreamFrame {
    Projection(Box<Projection>),
    Resumed(Cursor),
    Change(Box<SessionChange>),
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub(crate) enum SubscriptionFrame {
    Projection(Box<Projection>),
    Resumed(Cursor),
    Change(Box<SessionChange>),
    ProjectionStart(Cursor),
    ProjectionChunk(String),
    ProjectionEnd,
}

pub(crate) const STREAM_PROTOCOL_VERSION: u32 = 2;
pub(crate) const OUTPUT_CHUNK_BYTES: usize = 64 * 1024;
pub(crate) const PROJECTION_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    AtNotebook {
        path: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        expected_session: Option<String>,
        request: Box<Request>,
    },
    NotebookCells {
        cell: Option<String>,
    },
    RunDetails {
        id: String,
    },
    ListEdits {
        cell: Option<String>,
        before: Option<String>,
        limit: usize,
    },
    GetEdit {
        id: String,
    },
    ApplyEdit {
        request_id: String,
        operation: EditOperation,
    },
    Ping,
    Snapshot,
    GetCell {
        id: String,
    },
    GetCellRevision {
        id: String,
    },
    GetCellRevisionAt {
        number: usize,
    },
    NotebookPreviews,
    Runs,
    RunIndex,
    GetRun {
        id: String,
    },
    RunPreview {
        id: String,
    },
    SubmitCell {
        submission: CellSubmission,
    },
    Add {
        #[serde(default, rename = "type")]
        kind: CellKind,
        source: String,
        index: Option<usize>,
        run: Option<String>,
    },
    Edit {
        cell: String,
        revision: u64,
        source: String,
        run: Option<String>,
    },
    Delete {
        cell: String,
        revision: u64,
    },
    Run {
        cell: String,
        revision: u64,
        request_id: String,
    },
    RunInline {
        cell: String,
        revision: u64,
        base_revision: u64,
        request_id: String,
    },
    RunMetadata {
        cell: String,
        revision: u64,
        request_id: String,
    },
    EvalMetadata {
        source: String,
        request_id: String,
    },
    Eval {
        source: String,
        request_id: String,
    },
    RestartKernel {
        #[serde(default)]
        python: Option<PathBuf>,
    },
    ClearOutputs {
        cell: Option<String>,
    },
    RunRange {
        scope: RunScope,
        cell: Option<String>,
        request_id: String,
    },
    MoveCell {
        cell: String,
        revision: u64,
        target: MoveTarget,
    },
    DuplicateCell {
        cell: String,
        revision: u64,
    },
    SetCellKind {
        cell: String,
        revision: u64,
        kind: CellKind,
    },
    Keep {
        id: String,
    },
    Cancel {
        id: String,
    },
    Interrupt {
        id: String,
    },
    Resume {
        pause: String,
    },
    Resolve {
        pause: String,
        choice: Resolution,
        revision: Option<u64>,
    },
    Save {
        revision: u64,
        path: Option<PathBuf>,
        #[serde(default)]
        overwrite: bool,
    },
    Draft {
        draft: Option<Draft>,
    },
    Recover {
        restore: bool,
    },
    Stop {
        force: bool,
    },
    Attach,
    AttachAs {
        kind: ActorKind,
    },
    CloseEditor {
        discard: bool,
    },
    Events {
        after: u64,
    },
    Subscribe {
        after: Option<Cursor>,
    },
    OutputRange {
        target: OutputTarget,
    },
    FetchOutput {
        owner: OutputOwner,
        index: usize,
        offset: usize,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Event {
    pub sequence: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Output>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Reply {
    RunDetails {
        run: RunState,
        pause: Option<Pause>,
        outputs: Vec<OutputPreview>,
    },
    NotebookCells {
        revision: u64,
        cells: Vec<CellState>,
    },
    Edits(Vec<EditRef>),
    Edit(EditDetail),
    EditApplied {
        cell: String,
        revision: Option<u64>,
        edit: Option<String>,
    },
    Snapshot(Snapshot),
    Cell(Cell),
    AcceptedCell(AcceptedCell),
    CellRevision {
        session: String,
        id: String,
        revision: u64,
    },
    NotebookPreviews(Vec<CellPreview>),
    Run(Run),
    Runs(Vec<Run>),
    RunIndex(Vec<RunEntry>),
    RunState {
        run: RunStatus,
        pause: Option<Pause>,
    },
    RunPreview {
        count: usize,
        outputs: Vec<OutputPreview>,
    },
    Events(Vec<Event>),
    OutputRange(OutputRange),
    OutputChunk(OutputChunk),
    Saved {
        revision: u64,
        path: PathBuf,
        drafts: Vec<String>,
    },
    Ok,
    Error {
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<ErrorCause>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCause {
    IsDirectory,
    PermissionDenied,
    NotFound,
    DiskFull,
    Disconnected,
    CellChanged,
    NotebookChanged,
    FileChanged,
    DestinationExists,
    DestinationOpen,
    DestinationRecovery,
    #[serde(other)]
    Other,
}

impl ErrorCause {
    pub fn from_error(error: &anyhow::Error) -> Option<Self> {
        use std::io::{Error, ErrorKind};
        match error.downcast_ref::<Error>()?.kind() {
            ErrorKind::IsADirectory => Some(Self::IsDirectory),
            ErrorKind::PermissionDenied => Some(Self::PermissionDenied),
            ErrorKind::NotFound => Some(Self::NotFound),
            ErrorKind::StorageFull => Some(Self::DiskFull),
            ErrorKind::BrokenPipe
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::UnexpectedEof => Some(Self::Disconnected),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct SessionRefusal {
    pub cause: Option<ErrorCause>,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for SessionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SessionRefusal {}

impl Reply {
    pub fn checked(self) -> anyhow::Result<Self> {
        match self {
            Self::Error {
                code,
                message,
                cause,
            } => Err(SessionRefusal {
                code,
                message,
                cause,
            }
            .into()),
            reply => Ok(reply),
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Envelope {
    pub version: u32,
    pub actor: String,
    pub request: Request,
}
