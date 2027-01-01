mod branches;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::PathBuf,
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

#[derive(Clone, ValueEnum)]
enum Example {
    Demo,
    Checkpoints,
}

#[derive(Subcommand)]
enum Command {
    /// Save and manage selected Python and SQL values.
    Checkpoint {
        #[command(subcommand)]
        command: branches::Checkpoint,
    },
    /// Create, compare, and manage notebook branches.
    Branch {
        #[command(subcommand)]
        command: branches::Branch,
    },
    /// Create a copy of an example notebook without replacing an existing file.
    Example {
        #[arg(value_enum)]
        name: Example,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Change or inspect consent for anonymous product analytics.
    Analytics {
        #[command(subcommand)]
        command: AnalyticsCommand,
    },
    /// Serve live notebook tools over MCP standard input and output.
    Mcp {
        /// Restrict this adapter to the active managed agent turn.
        #[arg(long)]
        managed: bool,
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
    /// Inspect or decide a pending agent request.
    Review {
        id: Option<String>,
        #[arg(long, value_parser = ["allow", "add", "run", "reject"], requires = "id")]
        decision: Option<String>,
    },
    /// Run Python in a disposable environment. No live variables are copied by default.
    Eval {
        /// Copy these named values into the temporary interpreter.
        #[arg(long = "import", value_delimiter = ',')]
        names: Vec<String>,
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
        #[arg(long, help = "Overwrite an existing destination file on Save As")]
        overwrite: bool,
        #[arg(
            long,
            help = "Strip outputs and execution metadata from the saved file without clearing live outputs"
        )]
        clean: bool,
    },
    /// Import a Jupyter .ipynb notebook into a .tb file.
    Import {
        file: PathBuf,
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        #[arg(long, help = "Overwrite an existing output file")]
        force: bool,
    },
    /// Export a notebook into Jupyter (.ipynb), Python (.py), Markdown (.md), or HTML (.html).
    Export {
        file: PathBuf,
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        #[arg(long, value_enum, help = "Output format (py, md, html, or ipynb)")]
        format: Option<CliExportFormat>,
        #[arg(long, help = "Overwrite an existing output file")]
        force: bool,
    },
    /// Inspect live user variables in the running Python kernel.
    Vars,
    /// List configured SQL connections (redacted metadata only).
    Connections,
    /// Inspect cached or live table/column schema for a SQL connection.
    Schema {
        /// SQL connection name (e.g. 'local' or a section in connections.toml).
        connection: String,
        /// Bypass disk cache and force live schema introspection.
        #[arg(long)]
        refresh: bool,
    },
    /// Fetch live runtime completions for a cell at 0-based line and column.
    Complete {
        cell: String,
        line: usize,
        col: usize,
    },
    /// Run a saved notebook in a fresh interpreter.
    Verify { file: PathBuf },
    /// Restore or discard work from an interrupted session.
    Recover {
        #[arg(value_enum)]
        choice: RecoveryChoice,
    },
    /// Authenticate, provision, attach, and transfer files with Google Colab runtimes.
    Colab {
        #[command(subcommand)]
        command: ColabCommand,
    },
    /// Browse, open, push, and sync Google Drive .ipynb notebooks.
    Drive {
        #[command(subcommand)]
        command: DriveCommand,
    },
}

#[derive(Subcommand)]
enum AnalyticsCommand {
    /// Enable analytics for new sessions.
    Enable,
    /// Disable analytics.
    Disable,
    /// Show consent and build availability.
    Status,
}

const COLAB_GPU_HELP: &str =
    "New Colab GPU (G4, T4, L4, A100 or H100). V100 requires a compatible REST connection";
const COLAB_TPU_HELP: &str =
    "New Colab TPU (v5e1 or v6e1). v28 requires a compatible REST connection";

#[derive(Subcommand)]
enum ColabCommand {
    /// Inspect Google Colab credentials, sign in via custom OAuth PKCE, or log out.
    Auth {
        #[arg(
            long,
            help = "Sign in using ~/.config/turbobook/google-oauth.json (PKCE browser flow)"
        )]
        login: bool,
        #[arg(long, help = "Clear stored Turbobook OAuth credentials")]
        logout: bool,
        #[arg(
            long,
            help = "Import a Google Desktop OAuth client JSON into ~/.config/turbobook/google-oauth.json"
        )]
        import_oauth: Option<PathBuf>,
    },
    /// List available Google Colab CPU/GPU/TPU runtime specifications.
    Specs,
    /// List active Google Colab runtimes on your account.
    Runtimes,
    /// Provision a new Google Colab runtime (CPU, GPU, or TPU).
    Start {
        #[arg(long, conflicts_with = "tpu", help = COLAB_GPU_HELP)]
        gpu: Option<String>,
        #[arg(long, conflicts_with = "gpu", help = COLAB_TPU_HELP)]
        tpu: Option<String>,
        #[arg(long, help = "Request a High-RAM runtime shape")]
        high_mem: bool,
    },
    /// Terminate a Google Colab runtime to stop quota usage.
    Stop {
        /// Runtime resource name or short ID (e.g. runtimes/abc123 or abc123).
        runtime: String,
    },
    /// Switch the live notebook session to an existing Colab runtime (or 'local' for local Python).
    Attach {
        /// Runtime name/ID, or 'local' to switch back to the local Python kernel.
        runtime: String,
    },
    /// Upload a local file to the attached Google Colab runtime filesystem.
    Upload { local: PathBuf, remote: String },
    /// Download a file from the attached Google Colab runtime filesystem.
    Download { remote: String, local: PathBuf },
}

#[derive(Subcommand)]
enum DriveCommand {
    /// List Google Drive / Colab .ipynb notebooks.
    List {
        #[arg(long, help = "Filter notebooks whose name contains TEXT")]
        query: Option<String>,
        #[arg(long, default_value_t = 30, help = "Maximum files to return (1-100)")]
        limit: usize,
    },
    /// Download a Google Drive / Colab notebook to local shadow cache with sync metadata.
    Open {
        /// Google Colab URL, Drive URL, gdrive://<id>, or raw Drive file ID.
        target: String,
        #[arg(
            long,
            help = "Optional destination directory instead of ~/.cache/turbobook/drive/<id>"
        )]
        dir: Option<PathBuf>,
    },
    /// Upload a local .tb or .ipynb notebook to Google Drive and bind sync metadata.
    Push {
        file: PathBuf,
        #[arg(long, help = "Remote filename in Google Drive")]
        name: Option<String>,
        #[arg(long, help = "Optional Google Drive parent folder ID")]
        folder: Option<String>,
    },
    /// Sync the live session's notebook with its linked Google Drive file.
    Sync {
        #[arg(long, help = "Overwrite remote Google Drive changes on conflict")]
        force: bool,
        #[arg(
            long,
            help = "Pull remote Google Drive changes into the local notebook"
        )]
        pull: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CliExportFormat {
    Py,
    Md,
    Html,
    Ipynb,
}

impl From<CliExportFormat> for turbobook::export::ExportFormat {
    fn from(format: CliExportFormat) -> Self {
        match format {
            CliExportFormat::Py => Self::Py,
            CliExportFormat::Md => Self::Md,
            CliExportFormat::Html => Self::Html,
            CliExportFormat::Ipynb => Self::Ipynb,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliCellKind {
    Code,
    Markdown,
    Sql,
}

impl From<CliCellKind> for CellKind {
    fn from(kind: CliCellKind) -> Self {
        match kind {
            CliCellKind::Code => Self::Code,
            CliCellKind::Markdown => Self::Markdown,
            CliCellKind::Sql => Self::Sql,
        }
    }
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
        /// Run Python in the local Docker image without network or host mounts.
        #[arg(long,conflicts_with_all=["colab","runtime","gpu","tpu","high_mem","python"])]
        sandbox: bool,
        #[arg(long, help = "Return session metadata and output references")]
        metadata: bool,
        #[arg(
            long,
            help = "Start the session attached to a new Google Colab runtime"
        )]
        colab: bool,
        #[arg(long, conflicts_with = "tpu", help = COLAB_GPU_HELP)]
        gpu: Option<String>,
        #[arg(long, conflicts_with = "gpu", help = COLAB_TPU_HELP)]
        tpu: Option<String>,
        #[arg(long, help = "Request a High-RAM Google Colab runtime")]
        high_mem: bool,
        #[arg(long, conflicts_with_all = ["gpu", "tpu"], help = "Attach to an existing Colab runtime ID")]
        runtime: Option<String>,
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
    /// Restart the Python kernel (optionally switching interpreter via --python or running all cells).
    Restart {
        #[arg(long, help = "Queue all executable cells after restarting")]
        run_all: bool,
        #[arg(long, requires = "run_all")]
        detach: bool,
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
        #[arg(long = "type", value_enum, default_value_t = CliCellKind::Code)]
        kind: CliCellKind,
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
    /// Change a cell's type between code, markdown, and sql.
    SetType {
        id: String,
        #[arg(long, help = "Cell revision returned by cell get ID")]
        revision: u64,
        #[arg(value_enum)]
        kind: CliCellKind,
    },
    Delete {
        id: String,
        #[arg(long, help = "Cell revision returned by cell get ID")]
        revision: u64,
    },
    /// Clear outputs on one cell or all cells.
    Clear {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Move a cell up, down, or to a 0-based index.
    #[command(group(clap::ArgGroup::new("move_target").required(true).args(["to", "up", "down"])))]
    Move {
        id: String,
        #[arg(long, help = "Cell revision returned by cell get ID")]
        revision: u64,
        #[arg(long)]
        to: Option<usize>,
        #[arg(long)]
        up: bool,
        #[arg(long)]
        down: bool,
    },
    /// Duplicate a cell below its current position.
    Duplicate {
        id: String,
        #[arg(long, help = "Cell revision returned by cell get ID")]
        revision: u64,
    },
    /// Split a cell at a UTF-8 byte offset, inserting the lower half below.
    Split {
        id: String,
        #[arg(long)]
        offset: usize,
        #[arg(long, help = "Expected cell revision")]
        revision: Option<u64>,
    },
    /// Merge a cell with the next cell below.
    Merge {
        id: String,
        #[arg(long, help = "Expected cell revision")]
        revision: Option<u64>,
    },
    /// Collapse or expand a cell's source or output.
    Collapse {
        id: String,
        #[arg(long)]
        collapsed: Option<bool>,
        #[arg(long)]
        output_collapsed: Option<bool>,
    },
    /// Set SQL connection and target DataFrame variable metadata on a cell.
    SqlMeta {
        id: String,
        #[arg(long)]
        connection: Option<String>,
        #[arg(long)]
        into: Option<String>,
    },
    /// Undo the most recent structural cell change.
    Undo,
    /// Redo the most recently undone structural cell change.
    Redo,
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
    /// Queue all code cells in order.
    RunAll {
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        detach: bool,
    },
    /// Queue all code cells above the specified cell.
    RunAbove {
        id: String,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        detach: bool,
    },
    /// Queue the specified cell and all code cells below it.
    RunBelow {
        id: String,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        detach: bool,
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
    /// Read private live execution history or the exact source of one run.
    History {
        id: Option<String>,
        #[arg(long, conflicts_with = "id")]
        cell: Option<String>,
        /// Page backwards using next_before from the previous response.
        #[arg(long, conflicts_with = "id")]
        before: Option<String>,
    },
    Get {
        id: String,
    },
    /// Read a bounded preview of the first outputs from a run.
    Preview {
        id: String,
    },
    Wait {
        id: String,
        #[arg(long)]
        metadata: bool,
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
    #[value(hide = true)]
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
        managed,
        project,
        scope_file,
    } = command
    {
        return match turbobook::mcp::serve(&project, &scope_file, managed) {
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
        Command::Checkpoint { command } => request(
            &connect()?,
            Request::Branch {
                action: command.into(),
            },
            false,
        ),
        Command::Branch { command } => request(
            &connect()?,
            Request::Branch {
                action: command.into(),
            },
            false,
        ),
        Command::Example { name, output } => {
            let (filename, source) = match name {
                Example::Demo => ("demo.tb", include_bytes!("../examples/demo.tb").as_slice()),
                Example::Checkpoints => (
                    "checkpoints.tb",
                    include_bytes!("../examples/checkpoints.tb").as_slice(),
                ),
            };
            let path = output.unwrap_or_else(|| PathBuf::from(filename));
            let mut file = std::fs::File::create_new(&path)
                .with_context(|| format!("Create example {}", path.display()))?;
            file.write_all(source)?;
            print("example", json!({"path":path}))
        }
        Command::Mcp { .. } => unreachable!("MCP owns stdout"),
        Command::Analytics { command } => {
            let status = match command {
                AnalyticsCommand::Enable => turbobook::analytics::set_enabled(true)?,
                AnalyticsCommand::Disable => turbobook::analytics::set_enabled(false)?,
                AnalyticsCommand::Status => turbobook::analytics::status()?,
            };
            print("analytics", json!(status))
        }
        Command::Session {
            command:
                SessionCommand::Start {
                    file,
                    sandbox,
                    metadata,
                    colab,
                    gpu,
                    tpu,
                    high_mem,
                    runtime,
                },
        } => {
            ensure!(
                file.is_none() || notebook.is_none(),
                "specify one notebook path"
            );
            let kernel_target =
                build_start_kernel_target(sandbox, runtime, gpu, tpu, colab, high_mem)?;
            let client = Client::open(
                file.or(notebook).as_deref(),
                Lifetime::Headless,
                python.as_deref(),
            )?;
            if let Some(target) = kernel_target {
                client.switch_backend(target).with_context(|| {
                    let active_backend = get_snapshot(&client)
                        .map(|snapshot| snapshot.backend.kind_name())
                        .unwrap_or("unknown");
                    format!(
                        "session {} remains active on backend '{active_backend}'",
                        client.id()
                    )
                })?;
            }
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
            command: SessionCommand::Restart { run_all, detach },
        } => {
            let client = connect()?;
            if run_all {
                if let Some(python) = python.as_deref() {
                    let python = Some(std::path::absolute(python)?);
                    client.call(Request::RestartKernel { python })?.checked()?;
                }
                request(&client, Request::RestartAndRunAll, !detach)
            } else {
                let python = python.as_deref().map(std::path::absolute).transpose()?;
                request(&client, Request::RestartKernel { python }, false)
            }
        }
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
                    kind,
                    index,
                    run,
                    request_id,
                    detach,
                } => request(
                    &client,
                    Request::Add {
                        kind: kind.into(),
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
                CellCommand::SetType { id, revision, kind } => request(
                    &client,
                    Request::SetCellKind {
                        cell: id,
                        revision,
                        kind: kind.into(),
                    },
                    false,
                ),
                CellCommand::Delete { id, revision } => {
                    request(&client, Request::Delete { cell: id, revision }, false)
                }
                CellCommand::Clear { id, all } => request(
                    &client,
                    Request::ClearOutputs {
                        cell: if all { None } else { id },
                    },
                    false,
                ),
                CellCommand::Move {
                    id,
                    revision,
                    to,
                    up,
                    down,
                } => {
                    let target = if let Some(index) = to {
                        MoveTarget::Index { index }
                    } else if up {
                        MoveTarget::Up
                    } else if down {
                        MoveTarget::Down
                    } else {
                        unreachable!("clap requires one of --to, --up, --down")
                    };
                    request(
                        &client,
                        Request::MoveCell {
                            cell: id,
                            revision,
                            target,
                        },
                        false,
                    )
                }
                CellCommand::Duplicate { id, revision } => request(
                    &client,
                    Request::DuplicateCell { cell: id, revision },
                    false,
                ),
                CellCommand::Split {
                    id,
                    offset,
                    revision,
                } => request(
                    &client,
                    Request::SplitCell {
                        id,
                        offset,
                        expected_revision: revision,
                    },
                    false,
                ),
                CellCommand::Merge { id, revision } => request(
                    &client,
                    Request::MergeCells {
                        id,
                        expected_revision: revision,
                    },
                    false,
                ),
                CellCommand::Collapse {
                    id,
                    collapsed,
                    output_collapsed,
                } => request(
                    &client,
                    Request::SetCellCollapsed {
                        id,
                        collapsed,
                        output_collapsed,
                    },
                    false,
                ),
                CellCommand::SqlMeta {
                    id,
                    connection,
                    into,
                } => request(
                    &client,
                    Request::SetSqlMeta {
                        id,
                        connection,
                        into,
                        expected_revision: None,
                    },
                    false,
                ),
                CellCommand::Undo => request(&client, Request::UndoStructure, false),
                CellCommand::Redo => request(&client, Request::RedoStructure, false),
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
                CellCommand::RunAll { request_id, detach } => request(
                    &client,
                    Request::RunRange {
                        scope: RunScope::All,
                        cell: None,
                        request_id,
                        expected_cells: None,
                    },
                    !detach,
                ),
                CellCommand::RunAbove {
                    id,
                    request_id,
                    detach,
                } => request(
                    &client,
                    Request::RunRange {
                        scope: RunScope::Above,
                        cell: Some(id),
                        request_id,
                        expected_cells: None,
                    },
                    !detach,
                ),
                CellCommand::RunBelow {
                    id,
                    request_id,
                    detach,
                } => request(
                    &client,
                    Request::RunRange {
                        scope: RunScope::Below,
                        cell: Some(id),
                        request_id,
                        expected_cells: None,
                    },
                    !detach,
                ),
            }
        }
        Command::Review { id, decision } => {
            use turbobook::guided::Decision;
            let req = match (id, decision.as_deref()) {
                (None, _) => Request::PendingReviews,
                (Some(id), None) => Request::ReviewStatus { id },
                (Some(id), Some(value)) => Request::ResolveReview {
                    id,
                    decision: match value {
                        "allow" => Decision::Allow,
                        "add" => Decision::Add,
                        "run" => Decision::Run,
                        "reject" => Decision::Reject,
                        _ => unreachable!("clap validates review decisions"),
                    },
                },
            };
            request(&connect()?, req, false)
        }
        Command::Eval {
            stdin,
            request_id,
            detach,
            names,
        } => {
            let source = read_source(stdin)?;
            let req = if names.is_empty() {
                Request::Eval { source, request_id }
            } else {
                Request::EvalWithImports {
                    names,
                    source,
                    request_id,
                }
            };
            request(&connect()?, req, !detach)
        }
        Command::Run { command } => {
            let client = connect()?;
            match command {
                RunCommand::List => request(&client, Request::Runs, false),
                RunCommand::History { id, cell, before } => {
                    let query = match id {
                        Some(id) => Request::GetExecution { id },
                        None => Request::ExecutionHistory { cell, before },
                    };
                    request(&client, query, false)
                }
                RunCommand::Get { id } => request(&client, Request::GetRun { id }, false),
                RunCommand::Preview { id } => request(&client, Request::RunPreview { id }, false),
                RunCommand::Wait { id, metadata } => request(
                    &client,
                    if metadata {
                        Request::GetRunState { id }
                    } else {
                        Request::GetRun { id }
                    },
                    true,
                ),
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
            drain_events(&client, &mut after)?;
            let mut subscription = client.subscribe(Some(Cursor {
                session: client.id().into(),
                sequence: after,
            }))?;
            while let Some(frame) = subscription.recv()? {
                match frame {
                    StreamFrame::Resumed(_) => continue,
                    StreamFrame::Projection(projection) if projection.cursor.sequence <= after => {
                        continue;
                    }
                    StreamFrame::Projection(_) | StreamFrame::Change(_) => {
                        drain_events(&client, &mut after)?;
                    }
                }
            }
            Ok(0)
        }
        Command::Save {
            revision,
            path,
            overwrite,
            clean,
        } => {
            let path = path.as_deref().map(std::path::absolute).transpose()?;
            request(
                &connect()?,
                Request::Save {
                    revision,
                    path,
                    overwrite,
                    strip_outputs: clean,
                },
                false,
            )
        }
        Command::Import {
            file,
            output,
            force,
        } => {
            let report = turbobook::ipynb::import_ipynb(&file, output.as_deref(), force)?;
            print("imported", json!(report))
        }
        Command::Export {
            file,
            output,
            format,
            force,
        } => {
            let report = turbobook::export::export_file(
                &file,
                output.as_deref(),
                format.map(Into::into),
                force,
            )?;
            print("exported", json!(report))
        }
        Command::Vars => request(&connect()?, Request::Variables, false),
        Command::Connections => {
            if notebook.is_some() || session.is_some() {
                request(&connect()?, Request::Connections, false)
            } else if let Ok(client) = connect() {
                request(&client, Request::Connections, false)
            } else {
                let configs = turbobook::connections::list_effective_connections()?;
                let summaries: Vec<ConnectionSummary> =
                    configs.iter().map(ConnectionSummary::from).collect();
                print("connections", json!(summaries))
            }
        }
        Command::Schema {
            connection,
            refresh,
        } => request(
            &connect()?,
            Request::IntrospectSchema {
                connection,
                refresh,
            },
            false,
        ),
        Command::Complete { cell, line, col } => request(
            &connect()?,
            Request::Complete {
                cell,
                line,
                col,
                source: None,
            },
            false,
        ),
        Command::Verify { file } => {
            let chosen = if python.is_some() {
                python
            } else if let Some(client) = Client::for_notebook(&file)? {
                let candidate = get_snapshot(&client)?.python;
                (!candidate.as_os_str().is_empty()).then_some(candidate)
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
        Command::Colab { command } => match command {
            ColabCommand::Auth {
                login,
                logout,
                import_oauth,
            } => {
                if let Some(src) = import_oauth {
                    let dest = turbobook::colab::import_oauth_client_json(&src)?;
                    print("colab_oauth_imported", json!({"path": dest}))
                } else if logout {
                    let res = turbobook::colab::auth_logout(python.as_deref())?;
                    print("colab_auth", res)
                } else if login {
                    let res = turbobook::colab::auth_oauth_login(python.as_deref())?;
                    print("colab_auth", res)
                } else {
                    let status = turbobook::colab::auth_status(python.as_deref())?;
                    print("colab_auth", json!(status))
                }
            }
            ColabCommand::Specs => {
                let specs = turbobook::colab::list_specs(python.as_deref())?;
                print("colab_specs", json!(specs))
            }
            ColabCommand::Runtimes => {
                let runtimes = turbobook::colab::list_runtimes(python.as_deref())?;
                print("colab_runtimes", json!(runtimes))
            }
            ColabCommand::Start { gpu, tpu, high_mem } => {
                let spec = if let Some(accel) = gpu {
                    turbobook::colab::parse_gpu_accelerator_spec(&accel, high_mem)?
                } else if let Some(accel) = tpu {
                    turbobook::colab::parse_tpu_accelerator_spec(&accel, high_mem)?
                } else {
                    turbobook::colab::ColabRuntimeSpec::cpu(high_mem)
                };
                let rt = turbobook::colab::create_runtime(python.as_deref(), &spec)?;
                print("colab_runtime", json!(rt))
            }
            ColabCommand::Stop { runtime } => {
                let deleted = turbobook::colab::delete_runtime(python.as_deref(), &runtime)?;
                print("colab_stopped", json!({"deleted": deleted}))
            }
            ColabCommand::Attach { runtime } => {
                let target = if runtime.eq_ignore_ascii_case("local") {
                    let python = python.as_deref().map(std::path::absolute).transpose()?;
                    turbobook::colab::KernelTarget::Local { python }
                } else {
                    turbobook::colab::KernelTarget::ColabExisting {
                        runtime_name: runtime,
                    }
                };
                request(&connect()?, Request::SwitchBackend { target }, false)
            }
            ColabCommand::Upload { local, remote } => {
                let local_path = std::path::absolute(&local)?;
                request(
                    &connect()?,
                    Request::ColabUpload {
                        local_path,
                        remote_path: remote,
                    },
                    false,
                )
            }
            ColabCommand::Download { remote, local } => {
                let local_path = std::path::absolute(&local)?;
                request(
                    &connect()?,
                    Request::ColabDownload {
                        remote_path: remote,
                        local_path,
                    },
                    false,
                )
            }
        },
        Command::Drive { command } => match command {
            DriveCommand::List { query, limit } => {
                let files = turbobook::drive::list_drive_notebooks(
                    python.as_deref(),
                    query.as_deref(),
                    limit,
                )?;
                print("drive_files", json!(files))
            }
            DriveCommand::Open { target, dir } => {
                match turbobook::drive::open_drive_notebook(
                    python.as_deref(),
                    &target,
                    dir.as_deref(),
                ) {
                    Ok(report) => print("drive_opened", json!(report)),
                    Err(error) => match error.downcast_ref::<SessionRefusal>() {
                        Some(refusal) => refusal_error(refusal),
                        None => Err(error),
                    },
                }
            }
            DriveCommand::Push { file, name, folder } => {
                match turbobook::drive::push_local_notebook(
                    python.as_deref(),
                    &file,
                    name.as_deref(),
                    folder.as_deref(),
                ) {
                    Ok(report) => print("drive_pushed", json!(report)),
                    Err(error) => match error.downcast_ref::<SessionRefusal>() {
                        Some(refusal) => refusal_error(refusal),
                        None => Err(error),
                    },
                }
            }
            DriveCommand::Sync { force, pull } => {
                request(&connect()?, build_drive_sync_request(force, pull), false)
            }
        },
    }
}

fn build_drive_sync_request(force: bool, pull: bool) -> Request {
    Request::DriveSync {
        force,
        pull,
        discard_local: false,
        expected_revision: None,
        expected_draft_generation: None,
        expected_file_id: None,
        operation_id: Some(uuid::Uuid::new_v4().simple().to_string()),
    }
}

fn build_start_kernel_target(
    sandbox: bool,
    runtime: Option<String>,
    gpu: Option<String>,
    tpu: Option<String>,
    colab: bool,
    high_mem: bool,
) -> Result<Option<turbobook::colab::KernelTarget>> {
    if sandbox {
        Ok(Some(turbobook::colab::KernelTarget::Sandbox))
    } else if let Some(runtime_name) = runtime {
        Ok(Some(turbobook::colab::KernelTarget::ColabExisting {
            runtime_name,
        }))
    } else if let Some(accel) = gpu {
        let spec = turbobook::colab::parse_gpu_accelerator_spec(&accel, high_mem)?;
        Ok(Some(turbobook::colab::KernelTarget::ColabNew {
            variant: spec.variant,
            accelerator: spec.accelerator,
            shape: spec.shape,
        }))
    } else if let Some(accel) = tpu {
        let spec = turbobook::colab::parse_tpu_accelerator_spec(&accel, high_mem)?;
        Ok(Some(turbobook::colab::KernelTarget::ColabNew {
            variant: spec.variant,
            accelerator: spec.accelerator,
            shape: spec.shape,
        }))
    } else if colab {
        let spec = turbobook::colab::ColabRuntimeSpec::cpu(high_mem);
        Ok(Some(turbobook::colab::KernelTarget::ColabNew {
            variant: spec.variant,
            accelerator: spec.accelerator,
            shape: spec.shape,
        }))
    } else {
        Ok(None)
    }
}

fn drain_events(client: &Client, after: &mut u64) -> Result<()> {
    loop {
        let Reply::Events(events) = client.call(Request::Events { after: *after })?.checked()?
        else {
            bail!("invalid events reply");
        };
        if events.is_empty() {
            return Ok(());
        }
        let count = events.len();
        for event in events {
            *after = event.sequence;
            print("event", json!(event))?;
        }
        if count < 64 {
            return Ok(());
        }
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

fn refusal_error(refusal: &SessionRefusal) -> Result<i32> {
    let mut data = json!({
        "code": refusal.code,
        "message": refusal.message,
    });
    if let Some(cause) = refusal.cause {
        data["cause"] = json!(cause);
    }
    print("error", data)?;
    Ok(2)
}

fn format_reply_output(reply: Reply) -> Result<(Value, i32)> {
    match reply {
        Reply::Error { .. } => {
            let mut value = serde_json::to_value(reply)?;
            value["version"] = json!(1);
            Ok((value, 2))
        }
        Reply::DriveSyncCommittedWithError { outcome, message } => Ok((
            json!({
                "version": 1,
                "type": "error",
                "data": {
                    "code": "drive_sync_incomplete",
                    "message": message,
                    "outcome": outcome,
                },
            }),
            2,
        )),
        reply => {
            let mut value = serde_json::to_value(&reply)?;
            value["version"] = json!(1);
            Ok((value, 0))
        }
    }
}

fn request(client: &Client, command: Request, wait: bool) -> Result<i32> {
    let reply = client.call(command)?;
    if matches!(
        reply,
        Reply::Error { .. } | Reply::DriveSyncCommittedWithError { .. }
    ) {
        let (value, code) = format_reply_output(reply)?;
        output(&value)?;
        return Ok(code);
    }
    if wait {
        match &reply {
            Reply::Run(run) => match client::wait_for_run(client, &run.id) {
                Ok((run, pause)) => {
                    print("run", json!({"run": run, "pause": pause}))?;
                    return Ok(run_exit_code(run.outcome));
                }
                Err(error) => {
                    if let Some(refusal) = error.downcast_ref::<SessionRefusal>() {
                        return refusal_error(refusal);
                    }
                    return Err(error);
                }
            },
            Reply::RunState { run, pause } => {
                let (run, pause) = if run.outcome.is_some() || pause.is_some() {
                    (run.clone(), pause.clone())
                } else {
                    match client::wait_for_run_status(client, &run.id) {
                        Ok(result) => result,
                        Err(error) => {
                            if let Some(refusal) = error.downcast_ref::<SessionRefusal>() {
                                return refusal_error(refusal);
                            }
                            return Err(error);
                        }
                    }
                };
                print("run_state", json!({"run": run, "pause": pause}))?;
                return Ok(run_exit_code(run.outcome));
            }
            Reply::Runs(runs) => {
                let ids: Vec<String> = runs.iter().map(|run| run.id.clone()).collect();
                match client::wait_for_runs(client, &ids) {
                    Ok((runs, pause)) => {
                        print("runs", json!({"runs": runs, "pause": pause}))?;
                        return Ok(runs_exit_code(&runs));
                    }
                    Err(error) => {
                        if let Some(refusal) = error.downcast_ref::<SessionRefusal>() {
                            return refusal_error(refusal);
                        }
                        return Err(error);
                    }
                }
            }
            _ => {}
        }
    }
    let (value, code) = format_reply_output(reply)?;
    output(&value)?;
    Ok(code)
}

fn runs_exit_code(runs: &[Run]) -> i32 {
    if runs.iter().any(|run| run.outcome == Some(Outcome::Unknown)) {
        4
    } else if runs.iter().any(|run| {
        matches!(
            run.outcome,
            Some(Outcome::Failed | Outcome::Interrupted | Outcome::Canceled)
        )
    }) {
        1
    } else if runs.iter().any(|run| run.outcome.is_none()) {
        3
    } else {
        0
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use turbobook::branches::BranchRequest;

    #[test]
    fn start_kernel_target_rejects_invalid_accelerator_before_opening_session() {
        let err = build_start_kernel_target(
            false,
            None,
            Some("invalid-accel-xyz".into()),
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unsupported Colab accelerator"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn cell_set_type_help_documents_sql() {
        let mut cmd = Args::command();
        let cell_cmd = cmd
            .find_subcommand_mut("cell")
            .expect("cell subcommand exists");
        let set_type_cmd = cell_cmd
            .find_subcommand_mut("set-type")
            .expect("set-type subcommand exists");
        let help = set_type_cmd.render_long_help().to_string();
        assert!(
            help.contains("sql"),
            "cell set-type help must mention sql: {help}"
        );
    }

    #[test]
    fn checkpoint_delete_prune_and_local_only_map_to_prune_request() {
        let args = Args::try_parse_from(["turbobook", "checkpoint", "delete", "cp-1", "--prune"])
            .expect("parse --prune");
        let Some(Command::Checkpoint { command }) = args.command else {
            panic!("expected checkpoint command");
        };
        assert_eq!(
            BranchRequest::from(command),
            BranchRequest::PruneCheckpoint {
                checkpoint: "cp-1".into()
            }
        );

        let args =
            Args::try_parse_from(["turbobook", "checkpoint", "delete", "cp-2", "--local-only"])
                .expect("parse --local-only");
        let Some(Command::Checkpoint { command }) = args.command else {
            panic!("expected checkpoint command");
        };
        assert_eq!(
            BranchRequest::from(command),
            BranchRequest::PruneCheckpoint {
                checkpoint: "cp-2".into()
            }
        );

        let args = Args::try_parse_from(["turbobook", "checkpoint", "delete", "cp-3"])
            .expect("parse normal delete");
        let Some(Command::Checkpoint { command }) = args.command else {
            panic!("expected checkpoint command");
        };
        assert_eq!(
            BranchRequest::from(command),
            BranchRequest::DeleteCheckpoint {
                checkpoint: "cp-3".into()
            }
        );
    }

    #[test]
    fn cli_drive_sync_reply_exits_two_on_committed_with_error_and_zero_on_synced() {
        let outcome = turbobook::drive::DriveSyncOutcome {
            action: "pulled".into(),
            conflict: false,
            local_path: PathBuf::from("/tmp/demo.ipynb"),
            drive: turbobook::drive::DriveSyncMeta {
                file_id: "file-123".into(),
                name: "demo.ipynb".into(),
                web_view_link: None,
                last_synced_at: None,
                remote_modified_time: None,
                head_revision_id: None,
                state: turbobook::drive::DriveSyncState::Dirty,
                message: Some("manifest write failed".into()),
            },
            remote: None,
        };

        let (err_value, err_code) = format_reply_output(Reply::DriveSyncCommittedWithError {
            outcome: outcome.clone(),
            message: "notebook replaced, but manifest write failed".into(),
        })
        .unwrap();
        assert_eq!(err_code, 2);
        assert_eq!(err_value["version"], 1);
        assert_eq!(err_value["type"], "error");
        assert_eq!(err_value["data"]["code"], "drive_sync_incomplete");
        assert_eq!(
            err_value["data"]["message"],
            "notebook replaced, but manifest write failed"
        );
        assert_eq!(err_value["data"]["outcome"]["action"], "pulled");
        assert_eq!(err_value["data"]["outcome"]["drive"]["file_id"], "file-123");

        let (ok_value, ok_code) = format_reply_output(Reply::DriveSynced(outcome)).unwrap();
        assert_eq!(ok_code, 0);
        assert_eq!(ok_value["version"], 1);
        assert_eq!(ok_value["type"], "drive_synced");
        assert_eq!(ok_value["data"]["action"], "pulled");
    }

    #[test]
    fn cli_drive_sync_request_populates_unique_bounded_operation_id() {
        let req1 = build_drive_sync_request(false, true);
        let req2 = build_drive_sync_request(true, false);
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
    }
}
