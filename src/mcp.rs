//! Model Context Protocol tools for the session that owns a notebook.
use crate::{client::Client, protocol::*, storage};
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
                && inline == scope.session.is_some()
                && (!inline || scope.notebook.is_some())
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
        "read_notebook",
        "Read live cell IDs, sources, revisions, and output references. Supply cell to read one cell.",
        &["notebook", "cell?"],
    ),
    (
        "add_cell",
        "Append a Python cell to the live notebook.",
        &["notebook", "source", "request_id"],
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
        "Queue Python in the live notebook kernel without adding a cell. Use get_run to read its result.",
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
];

fn listed_tools() -> Vec<Value> {
    ALL_TOOLS.iter().map(|(name,description,fields)| {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        for field in *fields {
            let key = field.trim_end_matches('?');
            let schema = match key {
                "revision" => json!({"type":"integer","minimum":1}),
                "source" => json!({"type":"string"}),
                "request_id" => json!({"type":"string","minLength":1,"maxLength":256,
                    "description":"Unique request ID. Reuse the same ID and input when retrying."}),
                "notebook" => json!({"type":"string","minLength":1,"description":"Explicit .tb path inside this project, absolute or project-relative. Open it in Turbobook or run turbobook session start PATH before using these tools."}),
                _ => json!({"type":"string","minLength":1}),
            };
            properties.insert(key.into(), schema);
            if key == *field { required.push(key); }
        }
        json!({"name":name,"description":description,"inputSchema":{
            "type":"object","properties":properties,"required":required,"additionalProperties":false}})
    }).collect()
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Tool {
    ReadNotebook {
        notebook: PathBuf,
        cell: Option<String>,
    },
    AddCell {
        notebook: PathBuf,
        source: String,
        request_id: String,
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
}

impl Tool {
    fn path(&self) -> &Path {
        match self {
            Self::ReadNotebook { notebook, .. }
            | Self::AddCell { notebook, .. }
            | Self::EditCell { notebook, .. }
            | Self::DeleteCell { notebook, .. }
            | Self::RunCell { notebook, .. }
            | Self::RunScratch { notebook, .. }
            | Self::GetRun { notebook, .. }
            | Self::GetEdit { notebook, .. } => notebook,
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
                Self::ReadNotebook { .. } | Self::GetRun { .. } | Self::GetEdit { .. } => {}
                Self::EditCell {
                    cell: id, revision, ..
                } if id == cell && *revision == base => {}
                Self::RunCell { cell: id, .. } if id == cell => {}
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
            Self::ReadNotebook { .. } | Self::GetRun { .. } | Self::GetEdit { .. }
        )
    }

    fn request(self, scope: &Scope) -> Result<Request> {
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
            Self::ReadNotebook { cell, .. } => Request::NotebookCells { cell },
            Self::AddCell {
                source, request_id, ..
            } => Request::ApplyEdit {
                request_id,
                operation: EditOperation::Add { source },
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
        })
    }
}

fn result_for(reply: Reply) -> Result<Value> {
    Ok(match reply {
        Reply::NotebookCells { revision, cells } => json!({"revision":revision,"cells":cells}),
        Reply::EditApplied {
            cell,
            revision,
            edit,
        } => json!({"cell":cell,"revision":revision,"edit":edit}),
        Reply::RunState { run, pause } => {
            json!({"run":run.id,"cell":run.cell,"revision":run.revision,"outcome":run.outcome,"pause":pause})
        }
        Reply::RunDetails {
            run,
            pause,
            outputs,
        } => {
            json!({"run":run.id,"cell":run.cell,"revision":run.revision,"detail":run,"pause":pause,"outputs":outputs})
        }
        Reply::Edit(edit) => {
            json!({"edit":edit.change.id,"cell":edit.change.cell,"revision":edit.change.after_revision,"detail":edit})
        }
        _ => bail!("unexpected notebook reply"),
    })
}

fn append_link(scope_file: &Path, turn: &str, value: &Value) -> Result<()> {
    let path = scope_file.with_added_extension(format!("{turn}.jsonl"));
    let mut link = serde_json::Map::new();
    for key in ["notebook", "session", "cell", "revision", "edit", "run"] {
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
    let path = storage::absolute(&project.join(tool.path()))?;
    ensure!(
        path.starts_with(project)
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tb")),
        "notebook must be a .tb file inside the project"
    );
    tool.authorize(&scope, project, &path)?;
    let action = tool.changes_notebook();
    let request = tool.request(&scope)?;
    let client = Client::connect(Some(&path), None)?.named(scope.actor);
    let reply = client
        .call(Request::AtNotebook {
            path: path.clone(),
            expected_session: scope.session,
            request: Box::new(request),
        })?
        .checked()?;
    let mut value = result_for(reply)?;
    value["notebook"] = json!(path);
    value["session"] = json!(client.id());
    if action
        && let Some(turn) = scope.turn_id
        && (!value["edit"].is_null() || !value["run"].is_null())
    {
        append_link(scope_file, &turn, &value).context(
            "notebook accepted the request but recording its link failed; retry with the same ID",
        )?;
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
        Some("tools/list") => Ok(json!({"tools":listed_tools()})),
        Some("tools/call") => {
            let params = &request["params"];
            let name = params["name"]
                .as_str()
                .ok_or_else(|| rpc_error(-32602, "missing tool name"))?;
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

pub fn serve(project: &Path, scope_file: &Path) -> Result<()> {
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
                dispatch(&request, &project, scope_file, &mut initialized),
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
