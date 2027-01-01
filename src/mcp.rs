//! Model Context Protocol tools for the session that owns a notebook.
pub(crate) mod guided;
use crate::{branches::BranchRequest, client::Client, protocol::*, storage};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    policy: Option<crate::guided::Policy>,
    actor: String,
    turn_id: Option<String>,
    notebook: Option<PathBuf>,
    session: Option<String>,
    cell: Option<String>,
    revision: Option<u64>,
}

fn open_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::getuid() },
        "file must be private and owned by the current user"
    );
    Ok(file)
}

impl Scope {
    fn read(path: &Path) -> Result<Self> {
        let file = open_private(path).context("no active notebook tool scope")?;
        let scope: Self = serde_json::from_reader(file)?;
        ensure!(
            !scope.actor.is_empty() && scope.actor.len() <= 256,
            "invalid scope actor"
        );
        let inline = scope.cell.is_some();
        ensure!(
            inline == scope.revision.is_some()
                && (scope.policy.is_some() || inline == scope.session.is_some())
                && (!inline || scope.notebook.is_some() || scope.policy.is_some())
                && scope.session.as_deref().is_none_or(|id| !id.is_empty()),
            "inline scope requires a notebook, session ID, cell, and revision"
        );
        ensure!(
            !scope.actor.starts_with("agent:") || scope.turn_id.is_some(),
            "managed agent scope requires a turn identifier"
        );
        if let Some(id) = &scope.turn_id {
            ensure!(
                (1..=100).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "invalid turn identifier"
            );
            let lease = open_private(&path.with_added_extension(format!("{id}.lock")))
                .context("no active agent turn lease")?;
            match lease.try_lock() {
                Ok(()) => bail!("agent turn is no longer active"),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => {
                    return Err(error).context("check agent turn lease");
                }
            }
        }
        Ok(scope)
    }
}

const ALL_TOOLS: &[(&str, &str, &[&str])] = &[
    (
        "list_branches",
        "List notebook branches in this family.",
        &["notebook"],
    ),
    (
        "list_checkpoints",
        "List the available checkpoints.",
        &["notebook"],
    ),
    (
        "create_checkpoint",
        "Capture selected values from the idle runtime.",
        &["notebook", "names"],
    ),
    (
        "create_branch",
        "Create a new notebook from the specified checkpoint.",
        &["notebook", "checkpoint", "name"],
    ),
    (
        "compare_branches",
        "Compare source with the specified branch.",
        &["notebook", "branch"],
    ),
    (
        "keep_cells",
        "Preview selected child cells for user review. Only the user can apply the preview. No cells are inserted or executed.",
        &["notebook", "branch", "cells"],
    ),
    (
        "close_branch",
        "Stop the specified branch session. Keep the saved notebook.",
        &["notebook", "branch"],
    ),
    (
        "delete_branch",
        "Delete the specified branch only after explicit user confirmation.",
        &["notebook", "branch", "confirm"],
    ),
    (
        "read_notebook",
        "Read live cell IDs, sources, revisions, and output references. Supply cell to read one cell.",
        &["notebook", "cell?"],
    ),
    (
        "add_cell",
        "Append a code, markdown, or sql cell to the live notebook.",
        &["notebook", "source", "request_id", "type?"],
    ),
    (
        "edit_cell",
        "Replace one cell at the specified source revision.",
        &["notebook", "cell", "revision", "source", "request_id"],
    ),
    (
        "delete_cell",
        "Delete one cell at the specified source revision.",
        &["notebook", "cell", "revision", "request_id"],
    ),
    (
        "run_cell",
        "Queue one cell at the specified source revision. Use get_run to read its result.",
        &["notebook", "cell", "revision", "request_id"],
    ),
    (
        "run_scratch",
        "Run Python in a disposable interpreter without access to live variables. Use get_run to read its result.",
        &["notebook", "source", "request_id"],
    ),
    (
        "get_run",
        "Read submitted source, status, output count, and bounded output previews.",
        &["notebook", "run"],
    ),
    (
        "get_edit",
        "Read the accepted change, author, cell revisions, and previous and replacement source.",
        &["notebook", "edit"],
    ),
    (
        "restart_kernel",
        "Restart the live Python kernel, optionally switching to another interpreter.",
        &["notebook", "python?"],
    ),
    (
        "clear_outputs",
        "Clear outputs on one cell or all cells in the live notebook.",
        &["notebook", "cell?"],
    ),
    (
        "run_all",
        "Queue all code cells in order. Use get_run to read results.",
        &["notebook", "request_id"],
    ),
    (
        "run_above",
        "Queue all code cells above the specified cell. Use get_run to read results.",
        &["notebook", "cell", "request_id"],
    ),
    (
        "run_below",
        "Queue the specified cell and all code cells below it. Use get_run to read results.",
        &["notebook", "cell", "request_id"],
    ),
    (
        "move_cell",
        "Move one cell up, down, or to a 0-based index at the specified source revision.",
        &["notebook", "cell", "revision", "direction?", "index?"],
    ),
    (
        "duplicate_cell",
        "Duplicate one cell at the specified source revision and insert the copy below it.",
        &["notebook", "cell", "revision"],
    ),
    (
        "set_cell_type",
        "Change one cell's type between code, markdown, and sql at the specified source revision.",
        &["notebook", "cell", "revision", "type"],
    ),
    (
        "split_cell",
        "Split one cell at a UTF-8 byte offset and insert the lower half right below.",
        &["notebook", "cell", "offset", "revision?"],
    ),
    (
        "merge_cells",
        "Merge one cell with the next cell below, joining their sources with a newline.",
        &["notebook", "cell", "revision?"],
    ),
    (
        "set_cell_collapsed",
        "Collapse or expand a cell's source and/or output.",
        &["notebook", "cell", "collapsed?", "output_collapsed?"],
    ),
    (
        "set_sql_meta",
        "Set optional SQL connection name and target DataFrame variable name on a cell.",
        &["notebook", "cell", "connection?", "into?"],
    ),
    (
        "undo_structure",
        "Undo the most recent structural cell change.",
        &["notebook"],
    ),
    (
        "redo_structure",
        "Redo the most recently undone structural cell change.",
        &["notebook"],
    ),
    (
        "restart_and_run_all",
        "Restart the live kernel and queue all executable cells in order.",
        &["notebook"],
    ),
    (
        "variables",
        "List live user variables in the running Python kernel.",
        &["notebook"],
    ),
    (
        "connections",
        "List configured SQL connections with redacted metadata (never secrets).",
        &["notebook"],
    ),
    (
        "schema",
        "Inspect cached or live table and column schema for a named SQL connection.",
        &["notebook", "connection", "refresh?"],
    ),
    (
        "colab_status",
        "Check Google Colab authentication status, active session kernel backend, and Google Drive sync state.",
        &["notebook"],
    ),
    (
        "colab_runtimes",
        "List active Google Colab runtimes and available accelerator specs (sanitized, never secrets).",
        &["notebook"],
    ),
    (
        "switch_backend",
        "Switch the live notebook kernel between local Python and a Google Colab CPU/GPU/TPU runtime.",
        &[
            "notebook",
            "target",
            "runtime?",
            "accelerator?",
            "high_mem?",
            "python?",
        ],
    ),
    (
        "colab_upload",
        "Upload a file inside the project workspace to the attached Google Colab runtime.",
        &["notebook", "local_path", "remote_path"],
    ),
    (
        "colab_download",
        "Download a file from the attached Google Colab runtime into the project workspace.",
        &["notebook", "remote_path", "local_path"],
    ),
    (
        "drive_sync",
        "Push or pull a Google Drive-linked notebook with remote revision conflict detection.",
        &["notebook", "force?", "pull?"],
    ),
];

fn listed_tools() -> Vec<Value> {
    ALL_TOOLS.iter().map(|(name,description,fields)| {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        for field in *fields {
            let key = field.trim_end_matches('?');
            let schema = match key {
                "names" | "cells" => json!({"type":"array","minItems":1,"items":{"type":"string","minLength":1},"uniqueItems":true}),
                "confirm" => json!({"type":"boolean","const":true}),
                "revision" => json!({"type":"integer","minimum":1}),
                "index" | "offset" => json!({"type":"integer","minimum":0}),
                "collapsed" | "output_collapsed" | "refresh" | "high_mem" | "force" | "pull" => {
                    json!({"type":"boolean"})
                }
                "connection" | "into" | "runtime" | "accelerator" | "local_path" | "remote_path" => {
                    json!({"type":"string"})
                }
                "target" => {
                    json!({"type":"string","enum":["local","colab_existing","colab_new"]})
                }
                "type" => json!({"type":"string","enum":["code","markdown","sql"]}),
                "direction" => json!({"type":"string","enum":["up","down"]}),
                "python" => json!({"type":"string","minLength":1,"description":"Optional Python 3.12+ interpreter path."}),
                "source" => json!({"type":"string"}),
                "request_id" => json!({"type":"string","minLength":1,"maxLength":256,
                    "description":"Unique request ID. Reuse the same ID and input when retrying."}),
                "notebook" => json!({"type":"string","minLength":1,"description":"Explicit .tb or .ipynb path inside this project, absolute or project-relative. Open it in Turbobook or run turbobook session start PATH before using these tools."}),
                _ => json!({"type":"string","minLength":1}),
            };
            properties.insert(key.into(), schema);
            if key == *field { required.push(key); }
        }
        json!({"name":name,"description":description,"inputSchema":{
            "type":"object","properties":properties,"required":required,"additionalProperties":false}})
    }).collect()
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MoveDirection {
    Up,
    Down,
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Tool {
    ListBranches {
        notebook: PathBuf,
    },
    ListCheckpoints {
        notebook: PathBuf,
    },
    CreateCheckpoint {
        notebook: PathBuf,
        names: Vec<String>,
    },
    CreateBranch {
        notebook: PathBuf,
        checkpoint: String,
        name: String,
    },
    CompareBranches {
        notebook: PathBuf,
        branch: String,
    },
    KeepCells {
        notebook: PathBuf,
        branch: String,
        cells: Vec<String>,
    },
    CloseBranch {
        notebook: PathBuf,
        branch: String,
    },
    DeleteBranch {
        notebook: PathBuf,
        branch: String,
        confirm: bool,
    },
    ReadNotebook {
        notebook: PathBuf,
        cell: Option<String>,
    },
    AddCell {
        notebook: PathBuf,
        source: String,
        request_id: String,
        #[serde(default, rename = "type")]
        kind: CellKind,
    },
    EditCell {
        notebook: PathBuf,
        cell: String,
        revision: u64,
        source: String,
        request_id: String,
    },
    DeleteCell {
        notebook: PathBuf,
        cell: String,
        revision: u64,
        request_id: String,
    },
    RunCell {
        notebook: PathBuf,
        cell: String,
        revision: u64,
        request_id: String,
    },
    RunScratch {
        notebook: PathBuf,
        source: String,
        request_id: String,
    },
    GetRun {
        notebook: PathBuf,
        run: String,
    },
    GetEdit {
        notebook: PathBuf,
        edit: String,
    },
    RestartKernel {
        notebook: PathBuf,
        python: Option<PathBuf>,
    },
    ClearOutputs {
        notebook: PathBuf,
        cell: Option<String>,
    },
    RunAll {
        notebook: PathBuf,
        request_id: String,
    },
    RunAbove {
        notebook: PathBuf,
        cell: String,
        request_id: String,
    },
    RunBelow {
        notebook: PathBuf,
        cell: String,
        request_id: String,
    },
    MoveCell {
        notebook: PathBuf,
        cell: String,
        revision: u64,
        direction: Option<MoveDirection>,
        index: Option<usize>,
    },
    DuplicateCell {
        notebook: PathBuf,
        cell: String,
        revision: u64,
    },
    SetCellType {
        notebook: PathBuf,
        cell: String,
        revision: u64,
        #[serde(rename = "type")]
        kind: CellKind,
    },
    SplitCell {
        notebook: PathBuf,
        cell: String,
        offset: usize,
        revision: Option<u64>,
    },
    MergeCells {
        notebook: PathBuf,
        cell: String,
        revision: Option<u64>,
    },
    SetCellCollapsed {
        notebook: PathBuf,
        cell: String,
        collapsed: Option<bool>,
        output_collapsed: Option<bool>,
    },
    SetSqlMeta {
        notebook: PathBuf,
        cell: String,
        connection: Option<String>,
        into: Option<String>,
    },
    UndoStructure {
        notebook: PathBuf,
    },
    RedoStructure {
        notebook: PathBuf,
    },
    RestartAndRunAll {
        notebook: PathBuf,
    },
    Variables {
        notebook: PathBuf,
    },
    Connections {
        notebook: PathBuf,
    },
    Schema {
        notebook: PathBuf,
        connection: String,
        #[serde(default)]
        refresh: bool,
    },
    ColabStatus {
        notebook: PathBuf,
    },
    ColabRuntimes {
        notebook: PathBuf,
    },
    SwitchBackend {
        notebook: PathBuf,
        target: String,
        runtime: Option<String>,
        accelerator: Option<String>,
        #[serde(default)]
        high_mem: bool,
        python: Option<PathBuf>,
    },
    ColabUpload {
        notebook: PathBuf,
        local_path: PathBuf,
        remote_path: String,
    },
    ColabDownload {
        notebook: PathBuf,
        remote_path: String,
        local_path: PathBuf,
    },
    DriveSync {
        notebook: PathBuf,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        pull: bool,
    },
}

impl Tool {
    fn path(&self) -> &Path {
        match self {
            Self::ListBranches { notebook }
            | Self::ListCheckpoints { notebook }
            | Self::CreateCheckpoint { notebook, .. }
            | Self::CreateBranch { notebook, .. }
            | Self::CompareBranches { notebook, .. }
            | Self::KeepCells { notebook, .. }
            | Self::CloseBranch { notebook, .. }
            | Self::DeleteBranch { notebook, .. }
            | Self::ReadNotebook { notebook, .. }
            | Self::AddCell { notebook, .. }
            | Self::EditCell { notebook, .. }
            | Self::DeleteCell { notebook, .. }
            | Self::RunCell { notebook, .. }
            | Self::RunScratch { notebook, .. }
            | Self::GetRun { notebook, .. }
            | Self::GetEdit { notebook, .. }
            | Self::RestartKernel { notebook, .. }
            | Self::ClearOutputs { notebook, .. }
            | Self::RunAll { notebook, .. }
            | Self::RunAbove { notebook, .. }
            | Self::RunBelow { notebook, .. }
            | Self::MoveCell { notebook, .. }
            | Self::DuplicateCell { notebook, .. }
            | Self::SetCellType { notebook, .. }
            | Self::SplitCell { notebook, .. }
            | Self::MergeCells { notebook, .. }
            | Self::SetCellCollapsed { notebook, .. }
            | Self::SetSqlMeta { notebook, .. }
            | Self::UndoStructure { notebook }
            | Self::RedoStructure { notebook }
            | Self::RestartAndRunAll { notebook }
            | Self::Variables { notebook }
            | Self::Connections { notebook }
            | Self::Schema { notebook, .. }
            | Self::ColabStatus { notebook }
            | Self::ColabRuntimes { notebook }
            | Self::SwitchBackend { notebook, .. }
            | Self::ColabUpload { notebook, .. }
            | Self::ColabDownload { notebook, .. }
            | Self::DriveSync { notebook, .. } => notebook,
        }
    }

    fn authorize(&self, scope: &Scope, project: &Path, path: &Path) -> Result<()> {
        if let (Some(cell), Some(base)) = (&scope.cell, scope.revision) {
            let target = scope
                .notebook
                .as_ref()
                .context("inline scope needs a notebook")?;
            ensure!(
                storage::absolute(&project.join(target))? == path,
                "inline scope belongs to another notebook"
            );
            match self {
                Self::ReadNotebook { .. }
                | Self::GetRun { .. }
                | Self::GetEdit { .. }
                | Self::Variables { .. }
                | Self::Connections { .. }
                | Self::Schema { .. }
                | Self::ColabStatus { .. }
                | Self::ColabRuntimes { .. } => {}
                Self::EditCell {
                    cell: id, revision, ..
                } if id == cell && *revision == base => {}
                Self::RunCell { cell: id, .. } if id == cell => {}
                Self::ClearOutputs { cell: Some(id), .. } if id == cell => {}
                _ => bail!(
                    "inline scope permits edits and runs only on the selected cell at its reviewed revision"
                ),
            }
        }
        Ok(())
    }

    fn changes_notebook(&self) -> bool {
        !matches!(
            self,
            Self::ListBranches { .. }
                | Self::ListCheckpoints { .. }
                | Self::CompareBranches { .. }
                | Self::KeepCells { .. }
                | Self::ReadNotebook { .. }
                | Self::GetRun { .. }
                | Self::GetEdit { .. }
                | Self::Variables { .. }
                | Self::Connections { .. }
                | Self::Schema { .. }
                | Self::ColabStatus { .. }
                | Self::ColabRuntimes { .. }
        )
    }

    fn request(self, scope: &Scope, project: &Path) -> Result<Request> {
        let run_key = |key: String| -> Result<String> {
            ensure!(
                !key.is_empty() && key.len() <= 256,
                "request ID must contain 1 to 256 bytes"
            );
            Ok(storage::digest(&serde_json::to_vec(&(
                "mcp-run",
                &scope.actor,
                key,
            ))?))
        };
        Ok(match self {
            Self::ListBranches { .. } => Request::Branch {
                action: BranchRequest::ListBranches,
            },
            Self::ListCheckpoints { .. } => Request::Branch {
                action: BranchRequest::ListCheckpoints,
            },
            Self::CreateCheckpoint { names, .. } => Request::Branch {
                action: BranchRequest::CreateCheckpoint { names },
            },
            Self::CreateBranch {
                checkpoint, name, ..
            } => Request::Branch {
                action: BranchRequest::CreateBranch { checkpoint, name },
            },
            Self::CompareBranches { branch, .. } => Request::Branch {
                action: BranchRequest::CompareBranches { branch },
            },
            Self::KeepCells { branch, cells, .. } => Request::Branch {
                action: BranchRequest::PreviewKeep { branch, cells },
            },
            Self::CloseBranch { branch, .. } => Request::Branch {
                action: BranchRequest::CloseBranch { branch },
            },
            Self::DeleteBranch {
                branch, confirm, ..
            } => {
                ensure!(confirm, "Deleting a branch requires explicit confirmation.");
                Request::Branch {
                    action: BranchRequest::DeleteBranch { branch, confirm },
                }
            }
            Self::ReadNotebook { cell, .. } => Request::NotebookCells { cell },
            Self::AddCell {
                source,
                request_id,
                kind,
                ..
            } => Request::ApplyEdit {
                request_id,
                operation: EditOperation::Add { kind, source },
            },
            Self::EditCell {
                cell,
                revision,
                source,
                request_id,
                ..
            } => Request::ApplyEdit {
                request_id,
                operation: EditOperation::Edit {
                    cell,
                    revision,
                    source,
                },
            },
            Self::DeleteCell {
                cell,
                revision,
                request_id,
                ..
            } => Request::ApplyEdit {
                request_id,
                operation: EditOperation::Delete { cell, revision },
            },
            Self::RunCell {
                cell,
                revision,
                request_id,
                ..
            } => {
                let request_id = run_key(request_id)?;
                match scope.revision {
                    Some(base_revision) => Request::RunInline {
                        cell,
                        revision,
                        base_revision,
                        request_id,
                    },
                    None => Request::RunMetadata {
                        cell,
                        revision,
                        request_id,
                    },
                }
            }
            Self::RunScratch {
                source, request_id, ..
            } => Request::EvalMetadata {
                source,
                request_id: run_key(request_id)?,
            },
            Self::GetRun { run, .. } => Request::RunDetails { id: run },
            Self::GetEdit { edit, .. } => Request::GetEdit { id: edit },
            Self::RestartKernel { python, .. } => {
                let python = python
                    .map(|path| std::path::absolute(project.join(path)))
                    .transpose()?;
                Request::RestartKernel { python }
            }
            Self::ClearOutputs { cell, .. } => Request::ClearOutputs { cell },
            Self::RunAll { request_id, .. } => Request::RunRange {
                scope: RunScope::All,
                cell: None,
                request_id: run_key(request_id)?,
                expected_cells: None,
            },
            Self::RunAbove {
                cell, request_id, ..
            } => Request::RunRange {
                scope: RunScope::Above,
                cell: Some(cell),
                request_id: run_key(request_id)?,
                expected_cells: None,
            },
            Self::RunBelow {
                cell, request_id, ..
            } => Request::RunRange {
                scope: RunScope::Below,
                cell: Some(cell),
                request_id: run_key(request_id)?,
                expected_cells: None,
            },
            Self::MoveCell {
                cell,
                revision,
                direction,
                index,
                ..
            } => {
                let target = match (direction, index) {
                    (Some(MoveDirection::Up), None) => MoveTarget::Up,
                    (Some(MoveDirection::Down), None) => MoveTarget::Down,
                    (None, Some(index)) => MoveTarget::Index { index },
                    _ => bail!("specify either direction ('up' or 'down') or index"),
                };
                Request::MoveCell {
                    cell,
                    revision,
                    target,
                }
            }
            Self::DuplicateCell { cell, revision, .. } => Request::DuplicateCell { cell, revision },
            Self::SetCellType {
                cell,
                revision,
                kind,
                ..
            } => Request::SetCellKind {
                cell,
                revision,
                kind,
            },
            Self::SplitCell {
                cell,
                offset,
                revision,
                ..
            } => Request::SplitCell {
                id: cell,
                offset,
                expected_revision: revision,
            },
            Self::MergeCells { cell, revision, .. } => Request::MergeCells {
                id: cell,
                expected_revision: revision,
            },
            Self::SetCellCollapsed {
                cell,
                collapsed,
                output_collapsed,
                ..
            } => Request::SetCellCollapsed {
                id: cell,
                collapsed,
                output_collapsed,
            },
            Self::SetSqlMeta {
                cell,
                connection,
                into,
                ..
            } => Request::SetSqlMeta {
                id: cell,
                connection,
                into,
                expected_revision: None,
            },
            Self::UndoStructure { .. } => Request::UndoStructure,
            Self::RedoStructure { .. } => Request::RedoStructure,
            Self::RestartAndRunAll { .. } => Request::RestartAndRunAll,
            Self::Variables { .. } => Request::Variables,
            Self::Connections { .. } => Request::Connections,
            Self::Schema {
                connection,
                refresh,
                ..
            } => Request::IntrospectSchema {
                connection,
                refresh,
            },
            Self::ColabStatus { .. } | Self::ColabRuntimes { .. } => Request::Snapshot,
            Self::SwitchBackend {
                target,
                runtime,
                accelerator,
                high_mem,
                python,
                ..
            } => {
                let target = match target.as_str() {
                    "local" => crate::colab::KernelTarget::Local {
                        python: python
                            .map(|p| std::path::absolute(project.join(p)))
                            .transpose()?,
                    },
                    "colab_existing" => crate::colab::KernelTarget::ColabExisting {
                        runtime_name: runtime
                            .filter(|s| !s.trim().is_empty())
                            .context("runtime is required when target is 'colab_existing'")?,
                    },
                    "colab_new" => {
                        let spec = crate::colab::parse_accelerator_spec(
                            accelerator.as_deref().unwrap_or("cpu"),
                            high_mem,
                        )?;
                        crate::colab::KernelTarget::ColabNew {
                            variant: spec.variant,
                            accelerator: spec.accelerator,
                            shape: spec.shape,
                        }
                    }
                    other => bail!("unsupported backend target '{other}'"),
                };
                Request::SwitchBackend { target }
            }
            Self::ColabUpload {
                local_path,
                remote_path,
                ..
            } => {
                let abs = storage::absolute(&project.join(local_path))?;
                ensure!(
                    abs.starts_with(project),
                    "local_path must stay inside the project workspace"
                );
                Request::ColabUpload {
                    local_path: abs,
                    remote_path,
                }
            }
            Self::ColabDownload {
                remote_path,
                local_path,
                ..
            } => {
                let abs = storage::absolute(&project.join(local_path))?;
                ensure!(
                    abs.starts_with(project),
                    "local_path must stay inside the project workspace"
                );
                Request::ColabDownload {
                    remote_path,
                    local_path: abs,
                }
            }
            Self::DriveSync { force, pull, .. } => Request::DriveSync {
                force,
                pull,
                discard_local: false,
                expected_revision: None,
                expected_draft_generation: None,
                expected_file_id: None,
                operation_id: Some(uuid::Uuid::new_v4().simple().to_string()),
            },
        })
    }
}

fn result_for(reply: Reply) -> Result<Value> {
    Ok(match reply {
        Reply::Branch(mut state) => {
            if let Some(preview) = &mut state.comparison {
                preview.token = None;
            }
            json!(state)
        }
        Reply::NotebookCells { revision, cells } => json!({"revision":revision,"cells":cells}),
        Reply::Snapshot(snapshot) => {
            json!({
                "revision": snapshot.revision,
                "cells": snapshot.cells,
                "backend": snapshot.backend,
                "drive": snapshot.drive,
            })
        }
        Reply::ColabTransfer(report) => json!(report),
        Reply::DriveSynced(outcome) => json!(outcome),
        Reply::Variables(variables) => json!({"variables":variables}),
        Reply::Connections(connections) => json!({"connections":connections}),
        Reply::Schema(schema) => json!({
            "connection": schema.connection,
            "updated_at": schema.updated_at,
            "tables": schema.tables,
        }),
        Reply::EditApplied {
            cell,
            revision,
            edit,
        } => json!({"cell":cell,"revision":revision,"edit":edit}),
        Reply::Cell(cell) => json!({
            "cell":cell.id,
            "revision":cell.revision,
            "type":cell.kind,
            "collapsed":cell.collapsed,
            "output_collapsed":cell.output_collapsed,
            "sql_connection":cell.sql_connection,
            "sql_into":cell.sql_into,
        }),
        Reply::RunState { run, pause } => {
            json!({"run":run.id,"cell":run.cell,"revision":run.revision,"outcome":run.outcome,"pause":pause})
        }
        Reply::Runs(runs) => {
            let items: Vec<_> = runs
                .into_iter()
                .map(|run| {
                    json!({"run":run.id,"cell":run.cell,"revision":run.revision,"outcome":run.outcome})
                })
                .collect();
            json!({"runs":items})
        }
        Reply::RunDetails {
            run,
            pause,
            outputs,
            ..
        } => {
            json!({"run":run.id,"cell":run.cell,"revision":run.revision,"detail":run,"pause":pause,"outputs":outputs})
        }
        Reply::Edit(edit) => {
            json!({"edit":edit.change.id,"cell":edit.change.cell,"revision":edit.change.after_revision,"detail":edit})
        }
        Reply::Ok => json!({"ok":true}),
        _ => bail!("unexpected notebook reply"),
    })
}

fn append_link(scope_file: &Path, turn: &str, value: &Value) -> Result<()> {
    let path = scope_file.with_added_extension(format!("{turn}.jsonl"));
    let mut link = serde_json::Map::new();
    for key in [
        "notebook",
        "session",
        "cell",
        "revision",
        "edit",
        "run",
        "interactive_chart",
    ] {
        if !value[key].is_null() {
            link.insert(key.into(), value[key].clone());
        }
    }
    let mut line = serde_json::to_vec(&link)?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(&line)?;
    file.sync_data()?;
    Ok(())
}

fn call(tool: Tool, project: &Path, scope_file: &Path) -> Result<Value> {
    let scope = Scope::read(scope_file)?;
    ensure!(
        scope.policy.is_none(),
        "Managed turns require the restricted tool set."
    );
    let path = storage::absolute(&project.join(tool.path()))?;
    ensure!(
        path.starts_with(project)
            && path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("tb") || ext.eq_ignore_ascii_case("ipynb")
            }),
        "notebook must be a .tb or .ipynb file inside the project"
    );
    tool.authorize(&scope, project, &path)?;
    let is_colab_status = matches!(&tool, Tool::ColabStatus { .. });
    let is_colab_runtimes = matches!(&tool, Tool::ColabRuntimes { .. });
    let action = tool.changes_notebook();
    let request = tool.request(&scope, project)?;
    let client = Client::connect(Some(&path), None)?.named(scope.actor);
    let reply = client
        .call(Request::AtNotebook {
            path: path.clone(),
            expected_session: scope.session,
            request: Box::new(request),
        })?
        .checked()?;
    let mut value = if is_colab_status {
        let Reply::Snapshot(snapshot) = reply else {
            bail!("unexpected colab_status reply");
        };
        let py = (!snapshot.python.as_os_str().is_empty()).then_some(snapshot.python.as_path());
        let auth = crate::colab::auth_status(py)?;
        json!({
            "auth": auth,
            "backend": snapshot.backend,
            "drive": snapshot.drive,
            "python_version": snapshot.python_version,
        })
    } else if is_colab_runtimes {
        let Reply::Snapshot(snapshot) = reply else {
            bail!("unexpected colab_runtimes reply");
        };
        let py = (!snapshot.python.as_os_str().is_empty()).then_some(snapshot.python.as_path());
        let runtimes = crate::colab::list_runtimes(py)?;
        let specs = crate::colab::list_specs(py).unwrap_or_default();
        json!({
            "runtimes": runtimes,
            "specs": specs,
            "active_backend": snapshot.backend,
        })
    } else {
        result_for(reply)?
    };
    value["notebook"] = json!(path);
    value["session"] = json!(client.id());
    if action && let Some(turn) = scope.turn_id {
        if !value["edit"].is_null() || !value["run"].is_null() {
            append_link(scope_file, &turn, &value).context(
                "notebook accepted the request but recording its link failed; retry with the same ID",
            )?;
        } else if let Some(runs) = value["runs"].as_array() {
            for run in runs {
                let mut item = run.clone();
                item["notebook"] = json!(path);
                item["session"] = json!(client.id());
                append_link(scope_file, &turn, &item).context(
                    "notebook accepted the request but recording its link failed; retry with the same ID",
                )?;
            }
        }
    }
    Ok(value)
}

fn rpc_error(code: i32, message: &str) -> Value {
    json!({"code":code,"message":message})
}

fn dispatch(
    request: &Value,
    project: &Path,
    scope: &Path,
    initialized: &mut bool,
    managed: bool,
) -> std::result::Result<Value, Value> {
    match request["method"].as_str() {
        Some("initialize") => {
            let requested = request["params"]["protocolVersion"]
                .as_str()
                .ok_or_else(|| rpc_error(-32602, "protocolVersion is required"))?;
            let version = match requested {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => requested,
                _ => "2025-11-25",
            };
            *initialized = true;
            Ok(
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"turbobook","version":env!("CARGO_PKG_VERSION")}}),
            )
        }
        Some("ping") => Ok(json!({})),
        _ if !*initialized => Err(rpc_error(-32002, "initialize the server first")),
        Some("tools/list") => {
            Ok(json!({"tools": if managed {guided::tools()} else {listed_tools()}}))
        }
        Some("tools/call") => {
            let params = &request["params"];
            let name = params["name"]
                .as_str()
                .ok_or_else(|| rpc_error(-32602, "missing tool name"))?;
            if managed {
                return Ok(match guided::call(params, scope) {
                    Ok(value) => {
                        json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value})
                    }
                    Err(error) => {
                        json!({"isError":true,"content":[{"type":"text","text":format!("{error:#}")}]})
                    }
                });
            }
            if !ALL_TOOLS.iter().any(|tool| tool.0 == name) {
                return Err(rpc_error(-32602, "unknown tool"));
            }
            let parsed =
                serde_json::from_value(json!({"name":name,"arguments":params["arguments"]}));
            let result = parsed
                .map_err(anyhow::Error::from)
                .and_then(|tool| call(tool, project, scope));
            Ok(match result {
                Ok(value) => {
                    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value})
                }
                Err(error) => {
                    json!({"isError":true,"content":[{"type":"text","text":format!("{error:#}")}]})
                }
            })
        }
        _ => Err(rpc_error(-32601, "method not found")),
    }
}

pub fn serve(project: &Path, scope_file: &Path, managed: bool) -> Result<()> {
    let project = fs::canonicalize(project)?;
    ensure!(project.is_dir(), "project must be a directory");
    let mut initialized = false;
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let parsed = serde_json::from_str::<Value>(&line);
        let (id, result) = match parsed {
            Err(_) => (Value::Null, Err(rpc_error(-32700, "parse error"))),
            Ok(request) if request["jsonrpc"] != "2.0" || !request["method"].is_string() => {
                (Value::Null, Err(rpc_error(-32600, "invalid request")))
            }
            Ok(request) if request.get("id").is_none() => continue,
            Ok(request) => (
                request["id"].clone(),
                dispatch(&request, &project, scope_file, &mut initialized, managed),
            ),
        };
        let response = match result {
            Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
            Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
        };
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_cell_tool_description_documents_sql_cells() {
        let (_, description, _) = ALL_TOOLS
            .iter()
            .find(|(name, _, _)| *name == "add_cell")
            .expect("add_cell tool must exist");
        assert!(
            description.contains("code")
                && description.contains("markdown")
                && description.contains("sql"),
            "unexpected add_cell description: {description}"
        );
    }

    #[test]
    fn mcp_drive_sync_request_populates_unique_bounded_operation_id() -> Result<()> {
        let project = tempfile::tempdir()?;
        let scope = Scope {
            policy: None,
            actor: "agent:test".into(),
            turn_id: None,
            notebook: None,
            session: None,
            cell: None,
            revision: None,
        };
        let req1 = Tool::DriveSync {
            notebook: "demo.ipynb".into(),
            force: false,
            pull: true,
        }
        .request(&scope, project.path())?;
        let req2 = Tool::DriveSync {
            notebook: "demo.ipynb".into(),
            force: true,
            pull: false,
        }
        .request(&scope, project.path())?;
        let Request::DriveSync {
            operation_id: Some(op1),
            pull: pull1,
            force: force1,
            ..
        } = req1
        else {
            panic!("expected DriveSync with operation_id");
        };
        let Request::DriveSync {
            operation_id: Some(op2),
            pull: pull2,
            force: force2,
            ..
        } = req2
        else {
            panic!("expected DriveSync with operation_id");
        };
        assert!(pull1 && !force1);
        assert!(!pull2 && force2);
        assert!(!op1.is_empty() && op1.len() <= 128);
        assert!(!op2.is_empty() && op2.len() <= 128);
        assert_ne!(op1, op2);
        Ok(())
    }
}
