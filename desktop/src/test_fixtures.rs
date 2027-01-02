//! Shared typed test fixture builders for desktop GPUI and unit tests.
//!
//! Eliminates repetitive 40-60 line `Snapshot`/`SessionState`/`Projection`/`Cell` literals
//! across `notebook/tests.rs`, `drive_ui.rs`, `widgets.rs`, `connection.rs`, `workspace.rs`,
//! and `completion.rs`.

use std::{cell::RefCell, collections::VecDeque, path::PathBuf, rc::Rc};

use gpui_kit::{Context, Window};
use turbobook::{
    drive::{DriveSyncMeta, DriveSyncState},
    protocol::{
        AcceptedCell, Actor, ActorKind, Cell, CellKind, CellState, CellSubmission, Cursor, Draft,
        Lifetime, Output, OutputOwner, OutputRange, Projection, Reply, Request, RunState,
        SessionState, Snapshot, StreamFrame,
    },
};

use crate::{
    connection::ReceivedFrame,
    notebook::{CellAction, DriveSyncServerState, Notebook, NotebookStatusProbe},
    output::PresentedOutput,
    widgets::{WidgetReplyHandler, WidgetTransport},
};

pub(crate) fn sample_actor(id: &str) -> Actor {
    Actor {
        id: id.into(),
        kind: ActorKind::Mac,
    }
}

pub(crate) fn sample_cell(id: &str, revision: u64, source: &str) -> Cell {
    Cell {
        id: id.into(),
        kind: CellKind::Code,
        source: source.into(),
        revision,
        outputs: Vec::new(),
        result_revision: None,
        result_actor: None,
        previous_session: false,
        exec_count: None,
        exec_ms: None,
        collapsed: false,
        output_collapsed: false,
        sql_connection: None,
        sql_into: None,
        cell_view: None,
    }
}

pub(crate) fn sample_cell_state(id: &str, revision: u64, source: &str) -> CellState {
    CellState {
        id: id.into(),
        kind: CellKind::Code,
        source: source.into(),
        revision,
        outputs: OutputRange {
            owner: OutputOwner::Cell {
                id: id.into(),
                generation: 0,
            },
            count: 0,
        },
        result_revision: None,
        result_actor: None,
        previous_session: false,
        exec_count: None,
        exec_ms: None,
        collapsed: false,
        output_collapsed: false,
        sql_connection: None,
        sql_into: None,
        cell_view: None,
    }
}

pub(crate) fn sample_snapshot(revision: u64, source: &str) -> Snapshot {
    sample_snapshot_cells(
        "test",
        revision,
        vec![sample_cell("cell", revision, source)],
    )
}

pub(crate) fn sample_snapshot_cells(session_id: &str, event: u64, cells: Vec<Cell>) -> Snapshot {
    let revision = cells.first().map_or(event, |c| c.revision);
    Snapshot {
        id: session_id.into(),
        path: None,
        lifetime: Lifetime::Editor,
        python: "/usr/local/bin/python3".into(),
        revision,
        saved_revision: 0,
        cells,
        active: None,
        pending: Vec::new(),
        pause: None,
        drafts: Vec::new(),
        editor_count: 1,
        recovery_available: false,
        recovered_drafts: Vec::new(),
        unknown_runs: Vec::new(),
        event,
        stdin_prompt: None,
        kernel_pid: None,
        kernel_rss_bytes: None,
        python_version: None,
        vars_generation: 0,
        backend: Default::default(),
        drive: None,
        draft_generation: 0,
        kernel_generation: 0,
        drive_sync_in_flight: false,
        drive_sync_operation_id: None,
        last_drive_pull_outcome: None,
    }
}

pub(crate) fn sample_session_state(revision: u64) -> SessionState {
    SessionState {
        path: None,
        python: PathBuf::from("/usr/local/bin/python3"),
        lifetime: Lifetime::Editor,
        revision,
        saved_revision: 0,
        drafts: Vec::new(),
        editor_count: 1,
        active: None,
        pending: Vec::new(),
        pause: None,
        unknown_runs: Vec::new(),
        recovery_available: false,
        recovered_drafts: Vec::new(),
        backend: Default::default(),
        kernel_pid: None,
        kernel_rss_bytes: None,
        python_version: None,
        vars_generation: 0,
        stdin_prompt: None,
        drive: None,
        draft_generation: 0,
        kernel_generation: 0,
        drive_sync_in_flight: false,
        drive_sync_operation_id: None,
        last_drive_pull_outcome: None,
    }
}

pub(crate) fn sample_projection(
    session_id: &str,
    sequence: u64,
    cells: Vec<CellState>,
) -> Projection {
    sample_projection_with_state(session_id, sequence, sample_session_state(sequence), cells)
}

pub(crate) fn sample_projection_with_state(
    session_id: &str,
    sequence: u64,
    state: SessionState,
    cells: Vec<CellState>,
) -> Projection {
    Projection {
        cursor: Cursor {
            session: session_id.into(),
            sequence,
        },
        state,
        cells,
        runs: Vec::new(),
    }
}

pub(crate) fn sample_run_state(
    run_id: &str,
    cell_id: &str,
    revision: u64,
    kernel_generation: Option<u64>,
) -> RunState {
    RunState {
        id: run_id.into(),
        cell: Some(cell_id.into()),
        revision: Some(revision),
        source: String::new(),
        actor: sample_actor("test-actor"),
        started: true,
        outcome: Some(turbobook::protocol::Outcome::Succeeded),
        outputs: OutputRange {
            owner: OutputOwner::Run { id: run_id.into() },
            count: 1,
        },
        duration_ms: Some(1),
        kernel_generation,
    }
}

pub(crate) fn sample_status_probe(
    session_id: &str,
    event: u64,
    path: Option<PathBuf>,
    kernel_generation: u64,
    drive_state: DriveSyncServerState,
) -> NotebookStatusProbe {
    NotebookStatusProbe {
        id: session_id.into(),
        path,
        path_digest: None,
        event,
        kernel_generation,
        drive_state,
    }
}

pub(crate) fn sample_accepted_cell(id: &str, revision: u64, sequence: u64, source: &str) -> Reply {
    Reply::AcceptedCell(AcceptedCell {
        cursor: Cursor {
            session: "test".into(),
            sequence,
        },
        id: id.into(),
        revision,
        source: source.into(),
    })
}

pub(crate) fn sample_widget_output(widget_id: &str, label: &str, value: i64) -> Output {
    let spec = serde_json::json!({
        "widget_id": widget_id,
        "kind": "slider",
        "label": label,
        "value": value,
        "min": 0,
        "max": 100,
        "step": 1
    });
    Output {
        data: [(
            "application/vnd.turbobook.widget+json".into(),
            spec.to_string(),
        )]
        .into(),
        ..Output::default()
    }
}

pub(crate) fn sample_widget_presented(widget_id: &str, label: &str, value: i64) -> PresentedOutput {
    PresentedOutput::prepare(sample_widget_output(widget_id, label, value))
}

pub(crate) fn sample_drive_meta(file_id: &str, state: DriveSyncState) -> DriveSyncMeta {
    DriveSyncMeta {
        file_id: file_id.into(),
        name: "demo.ipynb".into(),
        web_view_link: Some(format!("https://drive.google.com/file/d/{file_id}/view")),
        last_synced_at: Some("2026-04-01T12:00:00Z".into()),
        remote_modified_time: None,
        head_revision_id: None,
        state,
        message: None,
    }
}

pub(crate) fn sample_drive_status(
    in_flight: bool,
    operation_id: Option<&str>,
    last_pull_outcome: Option<(&str, bool, bool)>,
) -> DriveSyncServerState {
    DriveSyncServerState {
        in_flight,
        operation_id: operation_id.map(str::to_owned),
        last_pull_outcome: last_pull_outcome.map(|(op, c, d)| (op.to_owned(), c, d)),
    }
}

pub(crate) fn received_frame(
    frame: StreamFrame,
    reconnected: bool,
    subscription_epoch: u64,
) -> ReceivedFrame {
    ReceivedFrame {
        frame,
        reconnected,
        subscription_epoch,
    }
}

pub(crate) fn broken_pipe_error() -> anyhow::Error {
    anyhow::Error::new(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "pipe closed",
    ))
}

/// Captures outgoing `Notebook` requests in offline GPUI tests without spawning a server.
#[derive(Default)]
pub(crate) struct TestNotebookTransport {
    pub(crate) hold_submitted_cells: bool,
    pub(crate) pending_submit_finish: Option<CellAction>,
    pub(crate) submitted_cells: Vec<CellSubmission>,
    pub(crate) sent_drafts: Vec<Option<Draft>>,
    pub(crate) drive_sync_requests: Vec<Request>,
    pub(crate) push_new_copy_paths: Vec<PathBuf>,
    pub(crate) commands: Vec<Request>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DispatchedWidgetRequest {
    pub(crate) widget_id: String,
    pub(crate) value: serde_json::Value,
    pub(crate) client_id: Option<String>,
    pub(crate) sequence: Option<u64>,
    pub(crate) kernel_generation: Option<u64>,
}

struct DeferredWidgetReply {
    widget_id: String,
    value: serde_json::Value,
    result: anyhow::Result<Reply>,
    on_reply: WidgetReplyHandler,
}

#[derive(Default)]
struct FakeWidgetTransportState {
    connected: bool,
    delivered: Vec<(String, serde_json::Value)>,
    dispatched: Vec<DispatchedWidgetRequest>,
    next_errors: VecDeque<anyhow::Error>,
    defer_ok: bool,
    defer_errors: bool,
    deferred: VecDeque<DeferredWidgetReply>,
}

/// Clean in-memory `WidgetTransport` implementation for GPUI widget tests.
#[derive(Clone)]
pub(crate) struct FakeWidgetTransport {
    state: Rc<RefCell<FakeWidgetTransportState>>,
}

impl FakeWidgetTransport {
    pub(crate) fn connected() -> Rc<Self> {
        Rc::new(Self {
            state: Rc::new(RefCell::new(FakeWidgetTransportState {
                connected: true,
                ..Default::default()
            })),
        })
    }

    pub(crate) fn set_connected(&self, connected: bool) {
        self.state.borrow_mut().connected = connected;
    }

    pub(crate) fn set_defer_ok(&self, defer: bool) {
        self.state.borrow_mut().defer_ok = defer;
    }

    pub(crate) fn set_defer_errors(&self, defer: bool) {
        self.state.borrow_mut().defer_errors = defer;
    }

    pub(crate) fn push_error(&self, err: anyhow::Error) {
        self.state.borrow_mut().next_errors.push_back(err);
    }

    pub(crate) fn clear_errors(&self) {
        self.state.borrow_mut().next_errors.clear();
    }

    pub(crate) fn delivered(&self) -> Vec<(String, serde_json::Value)> {
        self.state.borrow().delivered.clone()
    }

    pub(crate) fn dispatched(&self) -> Vec<DispatchedWidgetRequest> {
        self.state.borrow().dispatched.clone()
    }

    pub(crate) fn clear_delivered(&self) {
        self.state.borrow_mut().delivered.clear();
    }

    pub(crate) fn clear_dispatched(&self) {
        self.state.borrow_mut().dispatched.clear();
    }

    pub(crate) fn deliver_next(
        &self,
        notebook: &mut Notebook,
        window: &Window,
        cx: &mut Context<Notebook>,
    ) -> bool {
        let Some(reply) = self.state.borrow_mut().deferred.pop_front() else {
            return false;
        };
        if reply.result.is_ok() {
            self.state
                .borrow_mut()
                .delivered
                .push((reply.widget_id, reply.value));
        }
        (reply.on_reply)(notebook, reply.result, window, cx);
        true
    }
}

impl WidgetTransport for FakeWidgetTransport {
    fn is_connected(&self, notebook: &Notebook) -> bool {
        notebook.connected() || self.state.borrow().connected
    }

    fn send(
        &self,
        notebook: &mut Notebook,
        request: Request,
        on_reply: WidgetReplyHandler,
        window: &Window,
        cx: &mut Context<Notebook>,
    ) {
        let Request::WidgetUpdate {
            widget_id,
            value,
            client_id,
            sequence,
            kernel_generation,
        } = request
        else {
            unreachable!("FakeWidgetTransport only handles Request::WidgetUpdate");
        };

        let immediate = {
            let mut st = self.state.borrow_mut();
            st.dispatched.push(DispatchedWidgetRequest {
                widget_id: widget_id.clone(),
                value: value.clone(),
                client_id,
                sequence,
                kernel_generation,
            });
            if let Some(err) = st.next_errors.pop_front() {
                if st.defer_errors {
                    st.deferred.push_back(DeferredWidgetReply {
                        widget_id,
                        value,
                        result: Err(err),
                        on_reply,
                    });
                    None
                } else {
                    Some((Err(err), on_reply))
                }
            } else if st.defer_ok {
                st.deferred.push_back(DeferredWidgetReply {
                    widget_id,
                    value,
                    result: Ok(Reply::Ok),
                    on_reply,
                });
                None
            } else {
                st.delivered.push((widget_id, value));
                Some((Ok(Reply::Ok), on_reply))
            }
        };

        if let Some((result, cb)) = immediate {
            cb(notebook, result, window, cx);
        }
        cx.notify();
    }
}
