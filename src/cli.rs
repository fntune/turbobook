use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::PathBuf,
    time::Duration,
};
use turbobook::{
    client::{self, Client},
    protocol::*,
};

#[derive(Parser)]
#[command(
    version,
    about = "Python notebooks with a shared live session",
    subcommand_precedence_over_arg = true
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(value_name = "FILE")]
    file: Option<PathBuf>,
    #[arg(long, global = true, conflicts_with = "session")]
    notebook: Option<PathBuf>,
    #[arg(long, global = true)]
    session: Option<String>,
    #[arg(long, global = true)]
    python: Option<PathBuf>,
    #[arg(long, global = true, default_value = "cli")]
    actor: String,
}

#[derive(Subcommand)]
enum Command {
    /// Serve live notebook tools over MCP standard input and output.
    Mcp {
        #[arg(long)]
        project: PathBuf,
        #[arg(long)]
        scope_file: PathBuf,
    },
    /// Start, inspect, or stop a shared Python session.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Read, edit, and run notebook cells by stable ID.
    Cell {
        #[command(subcommand)]
        command: CellCommand,
    },
    /// Run Python from standard input in the live session.
    Eval {
        #[arg(long, required = true)]
        stdin: bool,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        detach: bool,
    },
    /// Inspect a run, retrieve output, or control execution.
    Run {
        #[command(subcommand)]
        command: RunCommand,
    },
    /// Inspect pending runs or resume a paused queue.
    Queue {
        #[command(subcommand)]
        command: Option<QueueCommand>,
    },
    /// Stream ordered session events as newline-delimited JSON.
    Watch {
        #[arg(long, default_value_t = 0)]
        after: u64,
    },
    /// Save the reviewed shared notebook revision.
    Save {
        #[arg(long, help = "Notebook revision returned by session status")]
        revision: u64,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Run a saved notebook in a fresh interpreter.
    Verify { file: PathBuf },
    /// Restore or discard work from an interrupted session.
    Recover {
        #[arg(value_enum)]
        choice: RecoveryChoice,
    },
}

#[derive(Clone, ValueEnum)]
enum RecoveryChoice {
    Restore,
    Discard,
}

#[derive(Subcommand)]
enum SessionCommand {
    Start {
        file: Option<PathBuf>,
        #[arg(long, help = "Return session metadata and output references")]
        metadata: bool,
    },
    List,
    Status {
        #[arg(long, help = "Return session metadata and output references")]
        metadata: bool,
        #[arg(
            long,
            requires = "metadata",
            help = "Include bounded previews of cell results"
        )]
        previews: bool,
    },
    Stop {
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum CellCommand {
    List,
    Get {
        id: String,
        #[arg(long, help = "Return only the cell ID, revision, and session ID")]
        metadata: bool,
    },
    /// Resolve a 1-based cell number to its stable ID and revision.
    Locate {
        number: usize,
    },
    Add {
        #[arg(long, required = true)]
        stdin: bool,
        #[arg(long)]
        index: Option<usize>,
        #[arg(long, requires = "request_id")]
        run: bool,
        #[arg(long, requires = "run")]
        request_id: Option<String>,
        #[arg(long, requires = "run")]
        detach: bool,
    },
    Edit {
        id: String,
        #[arg(long, help = "Cell revision returned by cell get ID")]
        revision: u64,
        #[arg(long, required = true)]
        stdin: bool,
        #[arg(long, requires = "request_id")]
        run: bool,
        #[arg(long, requires = "run")]
        request_id: Option<String>,
        #[arg(long, requires = "run")]
        detach: bool,
    },
    Delete {
        id: String,
        #[arg(long, help = "Cell revision returned by cell get ID")]
        revision: u64,
    },
    Run {
        id: String,
        #[arg(long, help = "Cell revision returned by cell get ID")]
        revision: u64,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        detach: bool,
        #[arg(long, help = "Return run status and output references")]
        metadata: bool,
    },
    Export {
        id: String,
        #[arg(long, default_value_t = 0)]
        output: usize,
        file: PathBuf,
    },
    Table {
        id: String,
        #[arg(long, default_value_t = 0)]
        output: usize,
    },
}

#[derive(Subcommand)]
enum RunCommand {
    List,
    Get {
        id: String,
    },
    /// Read a bounded preview of the first outputs from a run.
    Preview {
        id: String,
    },
    Wait {
        id: String,
    },
    Keep {
        id: String,
    },
    Resolve {
        pause: String,
        #[arg(value_enum)]
        choice: Choice,
        #[arg(long, help = "For current, use current_revision from the queue pause")]
        revision: Option<u64>,
    },
    Interrupt {
        id: String,
    },
    Cancel {
        id: String,
    },
    Export {
        id: String,
        #[arg(long, default_value_t = 0)]
        output: usize,
        file: PathBuf,
    },
    Table {
        id: String,
        #[arg(long, default_value_t = 0)]
        output: usize,
    },
}

#[derive(Clone, ValueEnum)]
enum Choice {
    Submitted,
    Current,
    Cancel,
}

impl From<Choice> for Resolution {
    fn from(choice: Choice) -> Self {
        match choice {
            Choice::Submitted => Self::Submitted,
            Choice::Current => Self::Current,
            Choice::Cancel => Self::Cancel,
        }
    }
}

#[derive(Subcommand)]
enum QueueCommand {
    Resume { pause: String },
}

pub fn main() -> i32 {
    match client::serve_if_requested() {
        Ok(true) => return 0,
        Ok(false) => {}
        Err(error) => {
            eprintln!("{error:#}");
            return 4;
        }
    }

    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            let _ = error.print();
            return 0;
        }
        Err(error) => {
            let _ = rejection("invalid_arguments", &error.to_string());
            return 2;
        }
    };
    let Some(command) = args.command else {
        #[cfg(feature = "terminal")]
        {
            return match crate::terminal::run(args.file.or(args.notebook), args.python) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{error:#}");
                    4
                }
            };
        }
        #[cfg(not(feature = "terminal"))]
        {
            let _ = args.file;
            eprintln!("the terminal feature is required for interactive use");
            return 2;
        }
    };
    if let Command::Mcp {
        project,
        scope_file,
    } = command
    {
        return match turbobook::mcp::serve(&project, &scope_file) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error:#}");
                4
            }
        };
    }
    match execute(
        command,
        args.notebook,
        args.session,
        args.python,
        args.actor,
    ) {
        Ok(code) => code,
        Err(error) => {
            let _ = print(
                "error",
                json!({"code": "cli_error", "message": format!("{error:#}")}),
            );
            4
        }
    }
}

fn execute(
    command: Command,
    notebook: Option<PathBuf>,
    session: Option<String>,
    python: Option<PathBuf>,
    actor: String,
) -> Result<i32> {
    let connect = || {
        Client::connect(notebook.as_deref(), session.as_deref())
            .map(|client| client.named(actor.clone()))
    };
    match command {
        Command::Mcp { .. } => unreachable!("MCP owns stdout"),
        Command::Session {
            command: SessionCommand::Start { file, metadata },
        } => {
            ensure!(
                file.is_none() || notebook.is_none(),
                "specify one notebook path"
            );
            let client = Client::open(
                file.or(notebook).as_deref(),
                Lifetime::Headless,
                python.as_deref(),
            )?;
            session_status(&client, metadata, false)
        }
        Command::Session {
            command: SessionCommand::List,
        } => {
            let mut sessions = Vec::new();
            for client in Client::list()? {
                if let Ok(Reply::Snapshot(snapshot)) = client.call(Request::Snapshot) {
                    sessions.push(snapshot);
                }
            }
            print("sessions", json!(sessions))
        }
        Command::Session {
            command: SessionCommand::Status { metadata, previews },
        } => session_status(&connect()?, metadata, previews),
        Command::Session {
            command: SessionCommand::Stop { force },
        } => request(&connect()?, Request::Stop { force }, false),
        Command::Cell { command } => {
            let client = connect()?;
            match command {
                CellCommand::List => {
                    let snapshot = get_snapshot(&client)?;
                    print(
                        "cells",
                        json!({"revision": snapshot.revision, "cells": snapshot.cells, "drafts": snapshot.drafts}),
                    )
                }
                CellCommand::Get { id, metadata } => request(
                    &client,
                    if metadata {
                        Request::GetCellRevision { id }
                    } else {
                        Request::GetCell { id }
                    },
                    false,
                ),
                CellCommand::Locate { number } => {
                    request(&client, Request::GetCellRevisionAt { number }, false)
                }
                CellCommand::Table { id, output } => {
                    export_result(&client, OutputTarget::Cell { id }, output, None)
                }
                CellCommand::Export { id, output, file } => {
                    export_result(&client, OutputTarget::Cell { id }, output, Some(file))
                }
                CellCommand::Add {
                    stdin,
                    index,
                    run,
                    request_id,
                    detach,
                } => request(
                    &client,
                    Request::Add {
                        source: read_source(stdin)?,
                        index,
                        run: request_id,
                    },
                    run && !detach,
                ),
                CellCommand::Edit {
                    id,
                    revision,
                    stdin,
                    run,
                    request_id,
                    detach,
                } => request(
                    &client,
                    Request::Edit {
                        cell: id,
                        revision,
                        source: read_source(stdin)?,
                        run: request_id,
                    },
                    run && !detach,
                ),
                CellCommand::Delete { id, revision } => {
                    request(&client, Request::Delete { cell: id, revision }, false)
                }
                CellCommand::Run {
                    id,
                    revision,
                    request_id,
                    detach,
                    metadata,
                } => request(
                    &client,
                    if metadata {
                        Request::RunMetadata {
                            cell: id,
                            revision,
                            request_id,
                        }
                    } else {
                        Request::Run {
                            cell: id,
                            revision,
                            request_id,
                        }
                    },
                    !detach,
                ),
            }
        }
        Command::Eval {
            stdin,
            request_id,
            detach,
        } => request(
            &connect()?,
            Request::Eval {
                source: read_source(stdin)?,
                request_id,
            },
            !detach,
        ),
        Command::Run { command } => {
            let client = connect()?;
            match command {
                RunCommand::List => request(&client, Request::Runs, false),
                RunCommand::Get { id } => request(&client, Request::GetRun { id }, false),
                RunCommand::Preview { id } => request(&client, Request::RunPreview { id }, false),
                RunCommand::Wait { id } => request(&client, Request::GetRun { id }, true),
                RunCommand::Keep { id } => request(&client, Request::Keep { id }, false),
                RunCommand::Resolve {
                    pause,
                    choice,
                    revision,
                } => request(
                    &client,
                    Request::Resolve {
                        pause,
                        choice: choice.into(),
                        revision,
                    },
                    false,
                ),
                RunCommand::Interrupt { id } => request(&client, Request::Interrupt { id }, false),
                RunCommand::Cancel { id } => request(&client, Request::Cancel { id }, false),
                RunCommand::Table { id, output } => {
                    export_result(&client, OutputTarget::Run { id }, output, None)
                }
                RunCommand::Export { id, output, file } => {
                    export_result(&client, OutputTarget::Run { id }, output, Some(file))
                }
            }
        }
        Command::Queue {
            command: Some(QueueCommand::Resume { pause }),
        } => request(&connect()?, Request::Resume { pause }, false),
        Command::Queue { command: None } => {
            let snapshot = get_snapshot(&connect()?)?;
            print(
                "queue",
                json!({"active": snapshot.active, "pending": snapshot.pending, "pause": snapshot.pause}),
            )
        }
        Command::Watch { mut after } => {
            let client = connect()?;
            loop {
                let events = client::wait_for_event(&client, after, Duration::from_secs(1))?;
                for event in events {
                    after = event.sequence;
                    print("event", json!(event))?;
                }
            }
        }
        Command::Save { revision, path } => {
            request(&connect()?, Request::Save { revision, path }, false)
        }
        Command::Verify { file } => {
            let chosen = if python.is_some() {
                python
            } else if let Some(client) = Client::for_notebook(&file)? {
                Some(get_snapshot(&client)?.python)
            } else {
                None
            };
            let report = turbobook::verify(&file, chosen.as_deref())?;
            let passed = report["passed"] == true;
            print("verification", report)?;
            Ok(if passed { 0 } else { 1 })
        }
        Command::Recover { choice } => request(
            &connect()?,
            Request::Recover {
                restore: matches!(choice, RecoveryChoice::Restore),
            },
            false,
        ),
    }
}

fn get_snapshot(client: &Client) -> Result<Snapshot> {
    let Reply::Snapshot(snapshot) = client.call(Request::Snapshot)?.checked()? else {
        bail!("invalid snapshot reply");
    };
    Ok(snapshot)
}

fn session_status(client: &Client, metadata: bool, previews: bool) -> Result<i32> {
    if !metadata {
        return request(client, Request::Snapshot, false);
    }
    let mut session = client.subscribe(None)?;
    let Some(StreamFrame::Projection(projection)) = session.recv()? else {
        bail!("session did not return notebook metadata");
    };
    drop(session);
    let mut previews_by_owner = HashMap::new();
    if previews && projection.cells.iter().any(|cell| cell.outputs.count > 0) {
        let Reply::NotebookPreviews(previews) =
            client.call(Request::NotebookPreviews)?.checked()?
        else {
            bail!("session did not return notebook previews");
        };
        previews_by_owner.extend(previews.into_iter().map(|item| (item.owner, item.outputs)));
    }
    #[derive(Serialize)]
    struct CellMetadata {
        #[serde(flatten)]
        state: CellState,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview: Option<Vec<OutputPreview>>,
    }
    let cells: Vec<_> = projection
        .cells
        .into_iter()
        .map(|state| CellMetadata {
            preview: previews_by_owner.remove(&state.outputs.owner),
            state,
        })
        .collect();
    print(
        "notebook_metadata",
        json!({
            "id": projection.cursor.session,
            "path": projection.state.path,
            "revision": projection.state.revision,
            "saved_revision": projection.state.saved_revision,
            "cells": cells,
        }),
    )
}

fn export_result(
    client: &Client,
    target: OutputTarget,
    index: usize,
    file: Option<PathBuf>,
) -> Result<i32> {
    let fetched = client
        .output_range(target)
        .and_then(|range| client.fetch_output(&range, index));
    let output = match fetched {
        Ok(output) => output,
        Err(error) => match error.downcast_ref::<SessionRefusal>() {
            Some(refusal) => return rejection(&refusal.code, &refusal.message),
            None => return Err(error),
        },
    };
    if let Some(file) = file {
        let Some(png) = output.data.get("image/png") else {
            return rejection("not_found", "output has no PNG representation");
        };
        let file = std::path::absolute(file)?;
        let parent = file.parent().context("output path needs a parent")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(&STANDARD.decode(png)?)?;
        temporary.persist_noclobber(&file)?;
        print("exported", json!({"path": file}))
    } else {
        let Some(table) = output.data.get("application/vnd.turbobook.table+json") else {
            return rejection("not_found", "output has no table preview");
        };
        print("table", serde_json::from_str(table)?)
    }
}

fn rejection(code: &str, message: &str) -> Result<i32> {
    print("error", json!({"code": code, "message": message}))?;
    Ok(2)
}

fn request(client: &Client, command: Request, wait: bool) -> Result<i32> {
    let reply = client.call(command)?;
    if let Reply::Error { .. } = &reply {
        let mut value = serde_json::to_value(reply)?;
        value["version"] = json!(1);
        output(&value)?;
        return Ok(2);
    }
    if wait {
        match &reply {
            Reply::Run(run) => {
                let (run, pause) = client::wait_for_run(client, &run.id)?;
                print("run", json!({"run": run, "pause": pause}))?;
                return Ok(run_exit_code(run.outcome));
            }
            Reply::RunState { run, .. } => {
                let (run, pause) = client::wait_for_run_status(client, &run.id)?;
                print("run_state", json!({"run": run, "pause": pause}))?;
                return Ok(run_exit_code(run.outcome));
            }
            _ => {}
        }
    }
    let mut value = serde_json::to_value(&reply)?;
    value["version"] = json!(1);
    output(&value)?;
    Ok(0)
}

fn run_exit_code(outcome: Option<Outcome>) -> i32 {
    match outcome {
        Some(Outcome::Succeeded) => 0,
        Some(Outcome::Unknown) => 4,
        Some(_) => 1,
        None => 3,
    }
}

fn read_source(stdin: bool) -> Result<String> {
    ensure!(
        stdin,
        "use --stdin and pass Python source on standard input"
    );
    const LIMIT: usize = 4 * 1024 * 1024;
    let mut source = String::new();
    std::io::stdin()
        .take((LIMIT + 1) as u64)
        .read_to_string(&mut source)?;
    ensure!(source.len() <= LIMIT, "Python source exceeds 4 MiB");
    Ok(source)
}

fn print(kind: &str, data: Value) -> Result<i32> {
    output(&json!({"version": 1, "type": kind, "data": data}))?;
    Ok(0)
}

fn output(value: &Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
