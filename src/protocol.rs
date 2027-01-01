use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

pub const CHART_MIME: &str = "application/vnd.turbobook.chart+json";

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
    #[serde(rename = "sql")]
    Sql,
}

impl CellKind {
    pub fn is_executable(self) -> bool {
        matches!(self, Self::Code | Self::Sql)
    }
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_into: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_view: Option<String>,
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

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ExperimentRef {
    pub id: String,
    pub session: String,
    pub actor: String,
}

impl ExperimentRef {
    pub fn is_valid(&self) -> bool {
        [&self.id, &self.session]
            .into_iter()
            .all(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            && self.actor.starts_with("agent:")
            && self.actor.len() <= 256
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExperimentEvidence {
    pub session: String,
    pub run: Run,
}

pub const EXPERIMENT_EVIDENCE_BATCH: usize = 3;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionSummary {
    pub id: String,
    pub cell: String,
    pub revision: u64,
    pub actor: Actor,
    pub started_at_unix_ms: i64,
    pub outcome: Outcome,
    pub duration_ms: Option<u64>,
    pub output_count: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionRuntime {
    pub session: String,
    pub generation: u64,
    pub backend: crate::colab::KernelBackend,
    pub python_version: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<ExecutionRuntime>,
    #[serde(flatten)]
    pub summary: ExecutionSummary,
    pub kind: CellKind,
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_previews: Vec<OutputPreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_into: Option<String>,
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

fn deserialize_optional_shape<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<String>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(de)?;
    Ok(match value {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => (!s.is_empty()).then_some(s),
        Some(serde_json::Value::Array(items)) => {
            let parts: Vec<String> = items
                .into_iter()
                .map(|item| match item {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                })
                .collect();
            Some(format!("({})", parts.join(", ")))
        }
        Some(other) => Some(other.to_string()),
    })
}

fn deserialize_nullable_columns<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<(String, String)>, D::Error> {
    Ok(Option::<Vec<(String, String)>>::deserialize(de)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct VarInfo {
    pub name: String,
    pub type_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_shape"
    )]
    pub shape: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub preview: String,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_nullable_columns"
    )]
    pub columns: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CompletionItem {
    pub label: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_text: Option<String>,
    #[serde(default)]
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConnectionSummary {
    pub name: String,
    pub kind: crate::connections::ConnectionKind,
    pub detail: String,
}

impl From<&crate::connections::ConnectionConfig> for ConnectionSummary {
    fn from(config: &crate::connections::ConnectionConfig) -> Self {
        Self {
            name: config.name.clone(),
            kind: config.kind,
            detail: config.redacted_detail(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StdinPrompt {
    pub run: String,
    pub prompt: String,
    #[serde(default)]
    pub password: bool,
    #[serde(default)]
    pub sequence: u64,
}

pub const MAX_DRIVE_SYNC_OPERATION_ID_BYTES: usize = 128;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DrivePullCompletion {
    pub operation_id: String,
    pub committed: bool,
    #[serde(default)]
    pub discard_drafts: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionStatus {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_digest: Option<String>,
    pub event: u64,
    pub kernel_generation: u64,
    pub drive_sync_in_flight: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_sync_operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_drive_pull_outcome: Option<DrivePullCompletion>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_prompt: Option<StdinPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_rss_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_version: Option<String>,
    #[serde(default)]
    pub vars_generation: u64,
    #[serde(default)]
    pub backend: crate::colab::KernelBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<crate::drive::DriveSyncMeta>,
    #[serde(default)]
    pub draft_generation: u64,
    #[serde(default)]
    pub kernel_generation: u64,
    #[serde(default)]
    pub drive_sync_in_flight: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_sync_operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_drive_pull_outcome: Option<DrivePullCompletion>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_into: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_view: Option<String>,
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
            collapsed: self.collapsed,
            output_collapsed: self.output_collapsed,
            sql_connection: self.sql_connection,
            sql_into: self.sql_into,
            cell_view: self.cell_view,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_generation: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_prompt: Option<StdinPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_rss_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_version: Option<String>,
    #[serde(default)]
    pub vars_generation: u64,
    #[serde(default)]
    pub backend: crate::colab::KernelBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<crate::drive::DriveSyncMeta>,
    #[serde(default)]
    pub draft_generation: u64,
    #[serde(default)]
    pub kernel_generation: u64,
    #[serde(default)]
    pub drive_sync_in_flight: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_sync_operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_drive_pull_outcome: Option<DrivePullCompletion>,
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
            stdin_prompt: self.stdin_prompt,
            kernel_pid: self.kernel_pid,
            kernel_rss_bytes: self.kernel_rss_bytes,
            python_version: self.python_version,
            vars_generation: self.vars_generation,
            backend: self.backend,
            drive: self.drive,
            draft_generation: self.draft_generation,
            kernel_generation: self.kernel_generation,
            drive_sync_in_flight: self.drive_sync_in_flight,
            drive_sync_operation_id: self.drive_sync_operation_id,
            last_drive_pull_outcome: self.last_drive_pull_outcome,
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
#[allow(clippy::large_enum_variant)]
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
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BlockAction {
    Run {
        request_id: String,
    },
    Delete,
    Move {
        down: bool,
    },
    Paste {
        above: bool,
        cells: Vec<(CellKind, String)>,
    },
    Convert {
        to: CellKind,
    },
    Undo,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct BranchDeletionVersion {
    pub branch: String,
    pub session: String,
    pub revision: u64,
    pub variables: u64,
    pub file_hash: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    Branch {
        action: crate::branches::BranchRequest,
    },
    CellBlock {
        cells: Vec<(String, u64)>,
        operation: BlockAction,
    },
    Explore {
        action: crate::guided::ExploreOp,
    },
    EvalWithImports {
        names: Vec<String>,
        source: String,
        request_id: String,
    },
    SubmitReview {
        item: crate::guided::Submission,
    },
    FindReview {
        item: crate::guided::Submission,
    },
    PendingReviews,
    ReviewStatus {
        id: String,
    },
    GetReview {
        id: String,
    },
    ReviewedData {
        id: String,
    },
    ResolveReview {
        id: String,
        decision: crate::guided::Decision,
    },
    EndAgentTurn {
        turn: String,
        cancel: bool,
    },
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
    Status,
    HoldSession,
    Snapshot,
    BranchSnapshot {
        outputs: bool,
    },
    BranchCatalogChanged {
        family: String,
    },
    BranchDeletionVersion,
    StopForBranchDeletion {
        expected: BranchDeletionVersion,
    },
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
    GetRunState {
        id: String,
    },
    ExperimentEvidence {
        notebook: PathBuf,
        references: Vec<ExperimentRef>,
    },
    ExecutionHistory {
        cell: Option<String>,
        before: Option<String>,
    },
    GetExecution {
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
    SwitchBackend {
        target: crate::colab::KernelTarget,
    },
    ColabUpload {
        local_path: PathBuf,
        remote_path: String,
    },
    ColabDownload {
        remote_path: String,
        local_path: PathBuf,
    },
    DriveSync {
        #[serde(default)]
        force: bool,
        #[serde(default)]
        pull: bool,
        #[serde(default)]
        discard_local: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_draft_generation: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_file_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operation_id: Option<String>,
    },
    ClearOutputs {
        cell: Option<String>,
    },
    RunRange {
        scope: RunScope,
        cell: Option<String>,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_cells: Option<Vec<(String, u64)>>,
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
    SplitCell {
        id: String,
        offset: usize,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
    MergeCells {
        id: String,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
    SetCellCollapsed {
        id: String,
        #[serde(default)]
        collapsed: Option<bool>,
        #[serde(default)]
        output_collapsed: Option<bool>,
    },
    SetSqlMeta {
        id: String,
        #[serde(default)]
        connection: Option<String>,
        #[serde(default)]
        into: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<u64>,
    },
    UndoStructure,
    RedoStructure,
    RestartAndRunAll,
    Variables,
    Connections,
    IntrospectSchema {
        connection: String,
        #[serde(default)]
        refresh: bool,
    },
    Complete {
        cell: String,
        line: usize,
        col: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    StdinReply {
        run: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
    },
    WidgetUpdate {
        widget_id: String,
        value: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kernel_generation: Option<u64>,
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
        #[serde(default)]
        strip_outputs: bool,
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

impl Request {
    /// Single source of truth for requests permitted inside `Request::AtNotebook`.
    /// Rejects nested `Request::AtNotebook` and session-control commands (`Stop`, `Attach`, etc.).
    pub(crate) fn at_notebook_allowed(&self) -> bool {
        matches!(
            self,
            Self::ApplyEdit { .. }
                | Self::Branch { .. }
                | Self::Explore { .. }
                | Self::NotebookCells { .. }
                | Self::RunInline { .. }
                | Self::RunMetadata { .. }
                | Self::EvalMetadata { .. }
                | Self::RunDetails { .. }
                | Self::GetRunState { .. }
                | Self::FindReview { .. }
                | Self::GetReview { .. }
                | Self::GetEdit { .. }
                | Self::RestartKernel { .. }
                | Self::SwitchBackend { .. }
                | Self::ColabUpload { .. }
                | Self::ColabDownload { .. }
                | Self::DriveSync { .. }
                | Self::Status
                | Self::Snapshot
                | Self::ClearOutputs { .. }
                | Self::RunRange { .. }
                | Self::MoveCell { .. }
                | Self::DuplicateCell { .. }
                | Self::SetCellKind { .. }
                | Self::SplitCell { .. }
                | Self::MergeCells { .. }
                | Self::SetCellCollapsed { .. }
                | Self::SetSqlMeta { .. }
                | Self::UndoStructure
                | Self::RedoStructure
                | Self::RestartAndRunAll
                | Self::Variables
                | Self::Connections
                | Self::IntrospectSchema { .. }
                | Self::Complete { .. }
        )
    }

    /// True for requests that mutate notebook document, execution, kernel, or sync state
    /// and therefore must be rejected while pending recovery is unresolved.
    pub(crate) fn is_mutating(&self) -> bool {
        matches!(
            self,
            Self::ApplyEdit { .. }
                | Self::Add { .. }
                | Self::Edit { .. }
                | Self::Delete { .. }
                | Self::Run { .. }
                | Self::Eval { .. }
                | Self::EvalWithImports { .. }
                | Self::SubmitReview { .. }
                | Self::ResolveReview { .. }
                | Self::RestartKernel { .. }
                | Self::SwitchBackend { .. }
                | Self::DriveSync { .. }
                | Self::ClearOutputs { .. }
                | Self::RunRange { .. }
                | Self::MoveCell { .. }
                | Self::DuplicateCell { .. }
                | Self::SetCellKind { .. }
                | Self::SplitCell { .. }
                | Self::MergeCells { .. }
                | Self::SetCellCollapsed { .. }
                | Self::SetSqlMeta { .. }
                | Self::CellBlock { .. }
                | Self::UndoStructure
                | Self::RedoStructure
                | Self::RestartAndRunAll
                | Self::Keep { .. }
                | Self::Save { .. }
                | Self::Draft { .. }
        )
    }

    /// True for requests blocked while the session is locked in `reopen_required` state.
    pub(crate) fn blocked_while_reopen_required(&self) -> bool {
        self.is_mutating()
            || matches!(
                self,
                Self::WidgetUpdate { .. } | Self::Resume { .. } | Self::Resolve { .. }
            )
    }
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
#[allow(clippy::large_enum_variant)]
pub enum Reply {
    Branch(Box<crate::branches::BranchState>),
    BranchDeletionVersion(BranchDeletionVersion),
    BlockAccepted {
        cursor: Cursor,
        selection: Vec<String>,
    },
    Exploration(serde_json::Value),
    ReviewDataPending,
    Reviews(Vec<crate::guided::Review>),
    Review(crate::guided::Review),
    RunDetails {
        run: RunState,
        pause: Option<Pause>,
        outputs: Vec<OutputPreview>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interactive_chart: Option<bool>,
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
    Status(SessionStatus),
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
    ExperimentEvidence(Vec<ExperimentEvidence>),
    ExecutionHistory {
        executions: Vec<ExecutionSummary>,
        next_before: Option<String>,
    },
    Execution(ExecutionRecord),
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
    Variables(Vec<VarInfo>),
    Connections(Vec<ConnectionSummary>),
    Schema(crate::connections::SchemaCache),
    Completions(Vec<CompletionItem>),
    ColabTransfer(crate::colab::ColabTransferReport),
    DriveSynced(crate::drive::DriveSyncOutcome),
    DriveSyncCommittedWithError {
        outcome: crate::drive::DriveSyncOutcome,
        message: String,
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
            Self::DriveSyncCommittedWithError { message, .. } => Err(SessionRefusal {
                code: "drive_sync_incomplete".into(),
                message,
                cause: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_save_request_defaults_strip_outputs_to_false() {
        let legacy = json!({"command": "save", "revision": 5, "path": null});
        let parsed: Request = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            parsed,
            Request::Save {
                revision: 5,
                path: None,
                overwrite: false,
                strip_outputs: false,
            }
        );

        let legacy_range = json!({
            "command": "run_range",
            "scope": "above",
            "cell": "c2",
            "request_id": "req-1"
        });
        let parsed_range: Request = serde_json::from_value(legacy_range).unwrap();
        assert_eq!(
            parsed_range,
            Request::RunRange {
                scope: RunScope::Above,
                cell: Some("c2".into()),
                request_id: "req-1".into(),
                expected_cells: None,
            }
        );
    }

    #[test]
    fn cell_kind_sql_and_var_info_deserialize_flexibly() {
        let kind: CellKind = serde_json::from_value(json!("sql")).unwrap();
        assert_eq!(kind, CellKind::Sql);
        assert_eq!(serde_json::to_value(kind).unwrap(), json!("sql"));
        assert!(kind.is_executable());
        assert!(!CellKind::Markdown.is_executable());

        let var_arr: VarInfo = serde_json::from_value(json!({
            "name": "df",
            "type_name": "DataFrame",
            "module": "pandas",
            "shape": [10, 3],
            "size_bytes": 1024,
            "preview": "10x3",
            "columns": [["a", "int64"], ["b", "str"]]
        }))
        .unwrap();
        assert_eq!(var_arr.shape.as_deref(), Some("(10, 3)"));
        assert_eq!(var_arr.columns.len(), 2);

        let var_str: VarInfo = serde_json::from_value(json!({
            "name": "x",
            "type_name": "int",
            "shape": null,
            "preview": "42",
            "columns": null
        }))
        .unwrap();
        assert_eq!(var_str.shape, None);
        assert!(var_str.columns.is_empty());
    }

    #[test]
    fn connection_summary_redacts_secrets_and_schema_requests_round_trip() {
        let cfg = crate::connections::ConnectionConfig {
            name: "prod".into(),
            kind: crate::connections::ConnectionKind::Postgres,
            path: Some("postgres://alice:top-secret-pw@db.example.com:5432/analytics".into()),
            host: Some("db.example.com".into()),
            port: Some(5432),
            database: Some("analytics".into()),
            user: Some("alice".into()),
            password_env: Some("PROD_SECRET_ENV".into()),
            password_cmd: Some("echo secret-cmd".into()),
            ssl_mode: Some("require".into()),
            account: None,
            warehouse: None,
            authenticator: None,
            extra: BTreeMap::from([("api_token".into(), "tok_secret_123".into())]),
        };
        let summary = ConnectionSummary::from(&cfg);
        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("top-secret-pw"));
        assert!(!serialized.contains("PROD_SECRET_ENV"));
        assert!(!serialized.contains("secret-cmd"));
        assert!(!serialized.contains("tok_secret_123"));
        assert_eq!(summary.name, "prod");
        assert_eq!(summary.kind, crate::connections::ConnectionKind::Postgres);
        assert!(summary.detail.contains("[REDACTED]"));

        let req: Request = serde_json::from_value(json!({
            "command": "introspect_schema",
            "connection": "prod"
        }))
        .unwrap();
        assert_eq!(
            req,
            Request::IntrospectSchema {
                connection: "prod".into(),
                refresh: false,
            }
        );
    }

    #[test]
    fn drive_sync_committed_with_error_round_trips_and_checked_maps_to_refusal() {
        let outcome = crate::drive::DriveSyncOutcome {
            action: "pulled".into(),
            conflict: false,
            local_path: PathBuf::from("/tmp/demo.ipynb"),
            drive: crate::drive::DriveSyncMeta {
                file_id: "file-123".into(),
                name: "demo.ipynb".into(),
                web_view_link: None,
                last_synced_at: None,
                remote_modified_time: None,
                head_revision_id: None,
                state: crate::drive::DriveSyncState::Dirty,
                message: Some("manifest failed".into()),
            },
            remote: None,
        };
        let reply = Reply::DriveSyncCommittedWithError {
            outcome: outcome.clone(),
            message: "notebook was replaced, but manifest write failed".into(),
        };
        let encoded = serde_json::to_value(&reply).unwrap();
        let decoded: Reply = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, reply);

        let err = decoded.checked().unwrap_err();
        let refusal = err
            .downcast_ref::<SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(refusal.code, "drive_sync_incomplete");
        assert_eq!(refusal.cause, None);
        assert!(refusal.message.contains("manifest write failed"));
    }

    #[test]
    fn drive_sync_operation_id_and_pull_completion_are_backwards_compatible() {
        let legacy_req: Request = serde_json::from_value(json!({
            "command": "drive_sync",
            "pull": true,
            "discard_local": true
        }))
        .unwrap();
        assert_eq!(
            legacy_req,
            Request::DriveSync {
                force: false,
                pull: true,
                discard_local: true,
                expected_revision: None,
                expected_draft_generation: None,
                expected_file_id: None,
                operation_id: None,
            }
        );

        let with_op = Request::DriveSync {
            force: false,
            pull: true,
            discard_local: true,
            expected_revision: Some(3),
            expected_draft_generation: Some(1),
            expected_file_id: Some("file-1".into()),
            operation_id: Some("op-uuid-1".into()),
        };
        let encoded_req = serde_json::to_value(&with_op).unwrap();
        assert_eq!(encoded_req["operation_id"], "op-uuid-1");
        let decoded_req: Request = serde_json::from_value(encoded_req).unwrap();
        assert_eq!(decoded_req, with_op);

        let completion = DrivePullCompletion {
            operation_id: "op-uuid-1".into(),
            committed: true,
            discard_drafts: true,
        };
        let encoded_comp = serde_json::to_value(&completion).unwrap();
        assert_eq!(
            encoded_comp,
            json!({
                "operation_id": "op-uuid-1",
                "committed": true,
                "discard_drafts": true
            })
        );
        let decoded_comp: DrivePullCompletion = serde_json::from_value(encoded_comp).unwrap();
        assert_eq!(decoded_comp, completion);

        // Legacy payload without `discard_drafts` MUST default safely to `false`.
        let legacy_comp: DrivePullCompletion = serde_json::from_value(json!({
            "operation_id": "op-legacy",
            "committed": true
        }))
        .unwrap();
        assert_eq!(
            legacy_comp,
            DrivePullCompletion {
                operation_id: "op-legacy".into(),
                committed: true,
                discard_drafts: false,
            }
        );

        let status_req: Request = serde_json::from_value(json!({"command": "status"})).unwrap();
        assert_eq!(status_req, Request::Status);
        assert_eq!(
            serde_json::to_value(&status_req).unwrap(),
            json!({"command": "status"})
        );

        let status = SessionStatus {
            id: "sess-123".into(),
            path: None,
            path_digest: Some(crate::storage::digest(b"/tmp/huge.ipynb")),
            event: 42,
            kernel_generation: 3,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: Some(completion),
        };
        let status_reply = Reply::Status(status.clone());
        let encoded_status = serde_json::to_value(&status_reply).unwrap();
        let decoded_status: Reply = serde_json::from_value(encoded_status).unwrap();
        assert_eq!(decoded_status, status_reply);

        let minimal_status: SessionStatus = serde_json::from_value(json!({
            "id": "sess-min",
            "path": null,
            "event": 0,
            "kernel_generation": 0,
            "drive_sync_in_flight": false
        }))
        .unwrap();
        assert_eq!(minimal_status.path, None);
        assert_eq!(minimal_status.path_digest, None);
        assert_eq!(minimal_status.drive_sync_operation_id, None);
        assert_eq!(minimal_status.last_drive_pull_outcome, None);

        // Worst-case `SessionStatus` with all fields at maximum permitted sizes and a 4,096-byte
        // notebook path MUST serialize strictly within <= 1,024 bytes!
        let long_path = format!("/{}", "a".repeat(4095));
        assert_eq!(long_path.len(), 4096);
        let max_op_id = "o".repeat(MAX_DRIVE_SYNC_OPERATION_ID_BYTES);
        let max_status = SessionStatus {
            id: "i".repeat(64),
            path: None,
            path_digest: Some(crate::storage::digest(long_path.as_bytes())),
            event: u64::MAX,
            kernel_generation: u64::MAX,
            drive_sync_in_flight: true,
            drive_sync_operation_id: Some(max_op_id.clone()),
            last_drive_pull_outcome: Some(DrivePullCompletion {
                operation_id: max_op_id,
                committed: true,
                discard_drafts: true,
            }),
        };
        let encoded_max = serde_json::to_vec(&Reply::Status(max_status)).unwrap();
        assert!(
            encoded_max.len() <= 1024,
            "worst-case Reply::Status MUST stay <= 1024 bytes, got {} bytes",
            encoded_max.len()
        );
    }
}
