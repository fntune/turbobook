use super::render::*;
use super::*;
use ratatui::style::Modifier;
use serde::Serialize;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use turbobook::{
    colab::KernelBackend,
    connections::ConnectionKind,
    protocol::{
        CellChange, ConnectionSummary, Outcome, Output, OutputOwner, OutputRange, Projection, Run,
        RunScope, SessionChange, StdinPrompt, StreamFrame,
    },
};

enum StreamCmd {
    Frame(StreamFrame),
    Stop,
}

type MockHook =
    Arc<dyn Fn(&Request, &mut MockState, &mut MockContext<'_>) -> Option<Reply> + Send + Sync>;

struct MockContext<'a> {
    session_id: &'a str,
    post_reply_frames: Vec<StreamFrame>,
}

struct MockState {
    cells: Vec<CellState>,
    fail_next_set_sql_meta: usize,
    push_stream: bool,
    next_seq: u64,
    next_cell_num: usize,
}

impl MockState {
    fn cell_mut(&mut self, id: &str) -> Option<&mut CellState> {
        self.cells.iter_mut().find(|c| c.id == id)
    }

    fn push_projection(&mut self, ctx: &mut MockContext<'_>, session_rev: u64) {
        self.next_seq += 1;
        ctx.post_reply_frames.push(projection_frame(
            ctx.session_id,
            self.next_seq,
            session_state(session_rev),
            self.cells.clone(),
        ));
    }

    fn handle_default(&mut self, req: &Request, ctx: &mut MockContext<'_>) -> Reply {
        match req {
            Request::Connections => Reply::Connections(
                ["local", "warehouse", "reporting", "analytics"]
                    .into_iter()
                    .map(|name| ConnectionSummary {
                        name: name.into(),
                        kind: ConnectionKind::Duckdb,
                        detail: name.into(),
                    })
                    .collect(),
            ),
            Request::GetCell { id } => self
                .cells
                .iter()
                .find(|c| c.id == *id)
                .map(cell_from_state)
                .map_or_else(not_found_error, Reply::Cell),
            Request::Add {
                kind, source, run, ..
            } => {
                self.next_cell_num += 1;
                let id = format!("cell-{}", self.next_cell_num);
                let cs = cell_state(&id, *kind, 1, source);
                let cell = cell_from_state(&cs);
                self.cells.push(cs);
                if self.push_stream {
                    self.push_projection(ctx, self.cells.len() as u64);
                }
                if run.is_some() {
                    Reply::Run(test_run(&format!("run-add-{id}"), &id, 1, source))
                } else {
                    Reply::Cell(cell)
                }
            }
            Request::Edit {
                cell,
                revision,
                source,
                run,
            } => {
                let Some(existing) = self.cell_mut(cell) else {
                    return not_found_error();
                };
                if *revision != existing.revision {
                    return cell_changed_error(existing.revision, *revision);
                }
                existing.revision += 1;
                existing.source = source.clone();
                let updated = cell_from_state(existing);
                if self.push_stream {
                    self.push_projection(ctx, updated.revision);
                }
                if run.is_some() {
                    Reply::Run(test_run(
                        &format!("run-edit-{}", updated.revision),
                        cell,
                        updated.revision,
                        source,
                    ))
                } else {
                    Reply::Cell(updated)
                }
            }
            Request::SetSqlMeta {
                id,
                connection,
                into,
                expected_revision,
            } => {
                if self.fail_next_set_sql_meta > 0 {
                    self.fail_next_set_sql_meta -= 1;
                    return Reply::Error {
                        code: "conflict".into(),
                        message: "temporary SQL meta failure".into(),
                        cause: None,
                    };
                }
                let Some(existing) = self.cell_mut(id) else {
                    return not_found_error();
                };
                if let Some(exp) = *expected_revision
                    && exp != existing.revision
                {
                    return cell_changed_error(existing.revision, exp);
                }
                existing.revision += 1;
                existing.sql_connection = connection.clone();
                existing.sql_into = into.clone();
                let updated = cell_from_state(existing);
                if self.push_stream {
                    self.push_projection(ctx, updated.revision);
                }
                Reply::Cell(updated)
            }
            Request::SetCellKind {
                cell,
                revision,
                kind,
            } => {
                let Some(existing) = self.cell_mut(cell) else {
                    return not_found_error();
                };
                if *revision != existing.revision {
                    return cell_changed_error(existing.revision, *revision);
                }
                existing.revision += 1;
                existing.kind = *kind;
                if *kind != CellKind::Sql {
                    existing.sql_connection = None;
                    existing.sql_into = None;
                }
                let updated = cell_from_state(existing);
                if self.push_stream {
                    self.push_projection(ctx, updated.revision);
                }
                Reply::Cell(updated)
            }
            Request::Run { cell, revision, .. } => {
                let source = self
                    .cells
                    .iter()
                    .find(|c| c.id == *cell)
                    .map_or_else(String::new, |c| c.source.clone());
                let mut run = test_run("run-1", cell, *revision, &source);
                run.started = true;
                run.outcome = Some(Outcome::Succeeded);
                run.duration_ms = Some(1);
                Reply::Run(run)
            }
            _ => Reply::Ok,
        }
    }
}

fn send_json<T: Serialize>(stream: &mut UnixStream, value: &T) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    let _ = stream.write_all(&bytes);
    let _ = stream.flush();
}

fn wait_for_shutdown(shutdown: &(Mutex<bool>, Condvar)) {
    let mut closed = shutdown.0.lock().unwrap();
    while !*closed {
        closed = shutdown.1.wait(closed).unwrap();
    }
}

struct MockSessionServer {
    _dir: tempfile::TempDir,
    session_id: String,
    sock_path: PathBuf,
    state: Arc<Mutex<MockState>>,
    received: Arc<Mutex<Vec<Request>>>,
    shutdown: Arc<(Mutex<bool>, Condvar)>,
    stream_tx: Arc<Mutex<mpsc::Sender<StreamCmd>>>,
    server: Option<thread::JoinHandle<()>>,
}

impl MockSessionServer {
    fn start(
        init_state: SessionState,
        stream_cells: Vec<CellState>,
        mock_state: MockState,
        hook: Option<MockHook>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let session_id = uuid::Uuid::new_v4().simple().to_string();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let state = Arc::new(Mutex::new(mock_state));
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let shutdown = Arc::new((Mutex::new(false), Condvar::new()));
        let (tx, rx) = mpsc::channel::<StreamCmd>();
        let stream_tx = Arc::new(Mutex::new(tx));
        let stream_rx = Arc::new(Mutex::new(Some(rx)));

        let (sid_s, st_s, rec_s, shut_s, tx_s) = (
            session_id.clone(),
            state.clone(),
            received.clone(),
            shutdown.clone(),
            stream_tx.clone(),
        );
        let server = thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if *shut_s.0.lock().unwrap() {
                    break;
                }
                let (sid, st, rec, shut, tx, rx_slot, istate, icells, hook) = (
                    sid_s.clone(),
                    st_s.clone(),
                    rec_s.clone(),
                    shut_s.clone(),
                    tx_s.clone(),
                    stream_rx.clone(),
                    init_state.clone(),
                    stream_cells.clone(),
                    hook.clone(),
                );
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            wait_for_shutdown(&shut);
                        }
                        Request::Subscribe { .. } => {
                            send_json(reader.get_mut(), &projection_frame(&sid, 1, istate, icells));
                            if let Some(rx) = rx_slot.lock().unwrap().take() {
                                while let Ok(StreamCmd::Frame(frame)) = rx.recv() {
                                    send_json(reader.get_mut(), &frame);
                                }
                            } else {
                                wait_for_shutdown(&shut);
                            }
                        }
                        other => {
                            rec.lock().unwrap().push(other.clone());
                            let mut ctx = MockContext {
                                session_id: &sid,
                                post_reply_frames: Vec::new(),
                            };
                            let reply = {
                                let mut guard = st.lock().unwrap();
                                hook.as_ref()
                                    .and_then(|h| h(&other, &mut guard, &mut ctx))
                                    .unwrap_or_else(|| guard.handle_default(&other, &mut ctx))
                            };
                            send_json(reader.get_mut(), &reply);
                            for frame in ctx.post_reply_frames {
                                let _ = tx.lock().unwrap().send(StreamCmd::Frame(frame));
                            }
                        }
                    }
                });
            }
        });

        Self {
            _dir: dir,
            session_id,
            sock_path,
            state,
            received,
            shutdown,
            stream_tx,
            server: Some(server),
        }
    }

    fn connect(&self) -> (Client, Attachment, StreamReader, Projection) {
        let client = Client::connect_in(self._dir.path().to_path_buf(), &self.session_id).unwrap();
        let attachment = client.attach_as(ActorKind::Terminal).unwrap();
        let named = client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        (named, attachment, stream, projection)
    }
}

impl Drop for MockSessionServer {
    fn drop(&mut self) {
        *self.shutdown.0.lock().unwrap() = true;
        self.shutdown.1.notify_all();
        let _ = self.stream_tx.lock().unwrap().send(StreamCmd::Stop);
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.server.take() {
            let _ = handle.join();
        }
    }
}

struct TestNotebook {
    nb: Notebook,
    server: MockSessionServer,
}

impl TestNotebook {
    fn start(
        init_state: SessionState,
        stream_cells: Vec<CellState>,
        server_cells: Option<Vec<CellState>>,
        push_stream: bool,
        hook: Option<MockHook>,
    ) -> Self {
        let cells = server_cells.unwrap_or_else(|| stream_cells.clone());
        let mock_state = MockState {
            next_cell_num: cells.len(),
            cells,
            fail_next_set_sql_meta: 0,
            push_stream,
            next_seq: 1,
        };
        let server = MockSessionServer::start(init_state, stream_cells, mock_state, hook);
        let (client, attachment, stream, projection) = server.connect();
        let nb = Notebook {
            client,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells,
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("", true),
            target: None,
            draft_kind: CellKind::Code,
            insert_at: None,
            focus: Focus::Input,
            notice: String::new(),
            last_draft: None,
            conflict: None,
            reviewed_pause: None,
            started: HashSet::new(),
            finished_runs: HashSet::new(),
            streams: BTreeMap::new(),
            has_scrollback: false,
            spinner_index: 0,
            last_spin: Instant::now(),
            draft_dirty_since: None,
            view_mode: ViewMode::Repl,
            overview_scroll: 0,
            overview_output: Vec::new(),
            pending_scrollback: Vec::new(),
            default_sql_connection: "local".into(),
            pending_sql_connections: HashMap::new(),
        };
        Self { nb, server }
    }

    fn bind_target(&mut self, cell: &CellState, editor_src: &str, insert: bool) {
        self.nb.editor = Editor::new(editor_src, insert);
        self.nb.draft_kind = cell.kind;
        self.nb.target = Some(Target::from(cell));
    }

    fn select_cell(&mut self, id: &str) {
        self.nb.focus = Focus::Cells {
            id: Some(id.into()),
            deleting: false,
        };
    }

    fn set_pending_sql(&mut self, id: &str, conn: &str, min_rev: u64) {
        self.nb
            .pending_sql_connections
            .insert(id.into(), PendingSqlConnection::new(conn, min_rev));
    }

    fn target(&self) -> &Target {
        self.nb.target.as_ref().expect("target")
    }

    fn conflict(&self) -> &Target {
        self.nb.conflict.as_ref().expect("conflict")
    }

    fn pending_conn(&self, id: &str) -> Option<&str> {
        self.nb
            .pending_sql_connections
            .get(id)
            .map(PendingSqlConnection::as_str)
    }

    fn requests(&self) -> Vec<Request> {
        self.server.received.lock().unwrap().clone()
    }

    fn has_req(&self, pred: impl Fn(&Request) -> bool) -> bool {
        self.server.received.lock().unwrap().iter().any(pred)
    }

    fn clear_requests(&self) {
        self.server.received.lock().unwrap().clear();
    }

    fn server_cell(&self, id: &str) -> CellState {
        self.server
            .state
            .lock()
            .unwrap()
            .cells
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .unwrap()
    }

    fn with_server_cell(&self, id: &str, f: impl FnOnce(&mut CellState)) {
        f(self.server.state.lock().unwrap().cell_mut(id).unwrap());
    }

    fn publish(&mut self, run: bool) -> Result<Option<String>> {
        self.nb.publish_with_screen(run, None)
    }

    fn connect(&mut self, name: &str) -> Result<()> {
        self.nb.connect_sql_apply(name, None)
    }

    fn set_kind(&mut self, kind: CellKind) -> Result<()> {
        self.nb.set_cell_kind_with_screen(kind, None)
    }

    fn resolve(&mut self, theirs: bool) -> Result<()> {
        self.nb.resolve_conflict_with_screen(theirs, None)
    }

    fn apply_upsert(&mut self, seq: u64, cell: CellState, state: Option<SessionState>) {
        let mut lines = Vec::new();
        self.nb.apply_change(
            SessionChange {
                cursor: Cursor {
                    session: self.server.session_id.clone(),
                    sequence: seq,
                },
                kind: "cell_updated".into(),
                actor: None,
                state,
                cell: Some(CellChange::Upsert { index: 0, cell }),
                run: None,
                edit: None,
            },
            &mut lines,
        );
    }

    fn apply_delete(&mut self, seq: u64, id: &str) {
        let mut lines = Vec::new();
        self.nb.apply_change(
            SessionChange {
                cursor: Cursor {
                    session: self.server.session_id.clone(),
                    sequence: seq,
                },
                kind: "cell_deleted".into(),
                actor: None,
                state: None,
                cell: Some(CellChange::Delete { id: id.into() }),
                run: None,
                edit: None,
            },
            &mut lines,
        );
    }

    fn apply_proj(&mut self, seq: u64, rev: u64, cells: Vec<CellState>) {
        let mut lines = Vec::new();
        self.nb.apply_projection(
            Projection {
                cursor: Cursor {
                    session: self.server.session_id.clone(),
                    sequence: seq,
                },
                state: session_state(rev),
                cells,
                runs: Vec::new(),
            },
            false,
            &mut lines,
        );
    }

    fn send_stdin_key(&mut self, code: KeyCode) {
        let Focus::Stdin {
            run,
            sequence,
            prompt,
            password,
            input,
            previous,
        } = std::mem::replace(&mut self.nb.focus, Focus::Input)
        else {
            panic!("expected Focus::Stdin");
        };
        self.nb
            .handle_stdin_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                run,
                sequence,
                prompt,
                password,
                input,
                previous,
            )
            .unwrap();
    }
}

fn session_state(revision: u64) -> SessionState {
    SessionState {
        path: None,
        lifetime: Lifetime::Editor,
        python: PathBuf::from("/usr/bin/python3"),
        revision,
        saved_revision: revision,
        active: None,
        pending: Vec::new(),
        pause: None,
        drafts: Vec::new(),
        recovered_drafts: Vec::new(),
        recovery_available: false,
        editor_count: 1,
        unknown_runs: Vec::new(),
        stdin_prompt: None,
        kernel_pid: None,
        kernel_rss_bytes: None,
        python_version: None,
        vars_generation: 0,
        backend: KernelBackend::Local,
        drive: None,
        draft_generation: 0,
        kernel_generation: 0,
        drive_sync_in_flight: false,
        drive_sync_operation_id: None,
        last_drive_pull_outcome: None,
    }
}

fn cell_state(id: &str, kind: CellKind, revision: u64, source: &str) -> CellState {
    CellState {
        id: id.into(),
        kind,
        source: source.into(),
        revision,
        outputs: OutputRange {
            owner: OutputOwner::Cell {
                id: id.into(),
                generation: revision,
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

fn sql_state(
    id: &str,
    revision: u64,
    source: &str,
    conn: Option<&str>,
    into: Option<&str>,
) -> CellState {
    let mut cell = cell_state(id, CellKind::Sql, revision, source);
    cell.sql_connection = conn.map(str::to_owned);
    cell.sql_into = into.map(str::to_owned);
    cell
}

fn cell_from_state(cs: &CellState) -> Cell {
    Cell {
        id: cs.id.clone(),
        kind: cs.kind,
        source: cs.source.clone(),
        revision: cs.revision,
        outputs: Vec::new(),
        result_revision: None,
        result_actor: None,
        previous_session: false,
        exec_count: None,
        exec_ms: None,
        collapsed: false,
        output_collapsed: false,
        sql_connection: cs.sql_connection.clone(),
        sql_into: cs.sql_into.clone(),
        cell_view: None,
    }
}

fn test_run(id: &str, cell: &str, revision: u64, source: &str) -> Run {
    Run {
        id: id.into(),
        cell: Some(cell.into()),
        revision: Some(revision),
        source: source.into(),
        actor: "terminal".into(),
        started: false,
        outcome: None,
        outputs: Vec::new(),
        duration_ms: None,
    }
}

fn cell_changed_error(current: u64, expected: u64) -> Reply {
    Reply::Error {
        code: "conflict".into(),
        message: format!("cell revision is {current}, expected {expected}"),
        cause: Some(ErrorCause::CellChanged),
    }
}

fn not_found_error() -> Reply {
    Reply::Error {
        code: "not_found".into(),
        message: "cell not found".into(),
        cause: Some(ErrorCause::NotFound),
    }
}

fn projection_frame(
    session_id: &str,
    sequence: u64,
    state: SessionState,
    cells: Vec<CellState>,
) -> StreamFrame {
    StreamFrame::Projection(Box::new(Projection {
        cursor: Cursor {
            session: session_id.into(),
            sequence,
        },
        state,
        cells,
        runs: Vec::new(),
    }))
}

fn assert_conflict_prompt(err: anyhow::Error) {
    let msg = err.to_string();
    assert!(msg.contains(":ours") && msg.contains(":theirs"), "{err:#}");
}

#[test]
fn python_label_formats_venv_and_binary_names() {
    assert_eq!(python_label(Path::new("")), "no python");
    assert_eq!(python_label(Path::new("/usr/bin/python3")), "python3");
    assert_eq!(
        python_label(Path::new("/tmp/project/.venv/bin/python")),
        "py · .venv"
    );
}

#[test]
fn editor_lines_preserves_syntax_selection_and_unicode_cursor() {
    let mut editor = Editor::new("def f():\n    print('🙂')", false);
    for key in ['v', 'l'] {
        editor
            .key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))
            .unwrap();
    }
    let (lines, _, _) = editor_lines(&editor, CellKind::Code, 40, true);
    assert_eq!(lines.len(), 2);
    assert!(
        lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::REVERSED)
    );
    assert_eq!(lines[1].to_string(), "    print('🙂')");
}

#[test]
fn output_lines_labels_execute_result_and_preserves_col_zero_value() {
    let out = Output {
        kind: "execute_result".into(),
        text: Some("42".into()),
        data: BTreeMap::from([("text/plain".into(), "42".into())]),
        ..Default::default()
    };
    let lines = output_lines(&out, Some("Out [1]:"), true);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].to_string(), "Out [1]:");
    assert_eq!(lines[1].to_string(), "42");
}

#[test]
fn overview_layout_renders_all_cell_kinds_previews_and_adjusts_scroll() {
    let make_cell = |id: &str, kind: CellKind, source: &str, conn: Option<&str>| {
        let mut cell = cell_state(id, kind, 1, source);
        cell.outputs.count = 1;
        cell.result_revision = Some(1);
        cell.exec_count = Some(1);
        cell.exec_ms = Some(12);
        cell.sql_connection = conn.map(str::to_owned);
        cell.sql_into = (kind == CellKind::Sql).then(|| "df".into());
        cell
    };

    let cells = vec![
        make_cell("c1", CellKind::Code, "x = 41\nx + 1", None),
        make_cell("c2", CellKind::Markdown, "# Notes", None),
        make_cell("c3", CellKind::Sql, "SELECT 1", Some("warehouse")),
    ];
    let previews = HashMap::from([("c1".into(), (false, "42".into()))]);
    let editor = Editor::new("SELECT 1", false);
    let layout = build_overview_lines(&OverviewParams {
        cells: &cells,
        cell_previews: &previews,
        selected_id: Some("c3"),
        editing_target_id: None,
        editing_new_at: None,
        editor: &editor,
        active_kind: CellKind::Sql,
        default_sql_connection: "warehouse",
        width: 80,
        colored: false,
    });
    let rendered: Vec<String> = layout.lines.iter().map(ToString::to_string).collect();
    assert!(rendered.iter().any(|l| l.contains("In [1]")));
    assert!(rendered.iter().any(|l| l.contains("↳ 42")));
    assert!(rendered.iter().any(|l| l.contains("Md [2]")));
    assert!(
        rendered
            .iter()
            .any(|l| l.contains("› SQL [3] @warehouse → df"))
    );
    assert!(layout.focus_range.1 > layout.focus_range.0);

    let scrolled = adjust_overview_scroll(0, layout.focus_range, None, 5, layout.lines.len());
    assert!(scrolled > 0 && scrolled <= layout.focus_range.0);
}

#[test]
fn format_stdin_prompt_masks_passwords_and_sanitizes_prompts() {
    assert_eq!(
        format_stdin_prompt("Token:", "s3cr3t!", true),
        ("Token: ".into(), "•••••••".into())
    );
    assert_eq!(
        format_stdin_prompt("", "", true),
        ("Password: ".into(), String::new())
    );
    assert_eq!(
        format_stdin_prompt("Name: ", "Ada", false),
        ("Name: ".into(), "Ada".into())
    );
}

#[test]
fn stdin_focus_excludes_drafts_submits_reply_and_clears_on_disconnect() {
    let mut state = session_state(1);
    state.active = Some("run-1".into());
    state.stdin_prompt = Some(StdinPrompt {
        run: "run-1".into(),
        prompt: "Secret: ".into(),
        password: true,
        sequence: 1,
    });

    let mut t = TestNotebook::start(state, Vec::new(), None, false, None);
    t.nb.editor = Editor::new("existing_code = 1", true);

    analyze_focus(&mut t.nb);
    assert!(matches!(
        t.nb.focus,
        Focus::Stdin { ref run, sequence: 1, password: true, .. } if run == "run-1"
    ));

    for ch in ['p', 'w', '1'] {
        t.send_stdin_key(KeyCode::Char(ch));
    }
    assert_eq!(t.nb.editor.source(), "existing_code = 1");
    assert!(t.nb.draft_dirty_since.is_none());

    // A new prompt sequence on the same run clears the prior password buffer.
    t.nb.state.stdin_prompt = Some(StdinPrompt {
        run: "run-1".into(),
        prompt: "Name: ".into(),
        password: false,
        sequence: 2,
    });
    analyze_focus(&mut t.nb);
    assert!(matches!(
        t.nb.focus,
        Focus::Stdin { ref run, sequence: 2, password: false, ref input, .. }
            if run == "run-1" && input.is_empty()
    ));

    for ch in ['a', 'd', 'a'] {
        t.send_stdin_key(KeyCode::Char(ch));
    }
    t.send_stdin_key(KeyCode::Enter);
    assert!(matches!(t.nb.focus, Focus::Input) && t.nb.state.stdin_prompt.is_none());
    assert!(t.requests().contains(&Request::StdinReply {
        run: "run-1".into(),
        text: "ada".into(),
        sequence: Some(2),
    }));

    t.nb.state.stdin_prompt = Some(StdinPrompt {
        run: "run-1".into(),
        prompt: "Again: ".into(),
        password: false,
        sequence: 3,
    });
    analyze_focus(&mut t.nb);
    assert!(matches!(t.nb.focus, Focus::Stdin { sequence: 3, .. }));
    t.nb.stream.disconnected = true;
    analyze_focus(&mut t.nb);
    assert!(matches!(t.nb.focus, Focus::Input) && t.nb.state.stdin_prompt.is_none());
}

#[test]
fn sql_retry_after_failed_set_sql_meta_syncs_connection_before_running() {
    let mut t = TestNotebook::start(session_state(1), Vec::new(), None, false, None);
    t.server.state.lock().unwrap().fail_next_set_sql_meta = 1;
    t.nb.editor = Editor::new("SELECT 42", true);
    t.nb.draft_kind = CellKind::Sql;
    t.nb.default_sql_connection = "warehouse".into();

    // First attempt: Add succeeds, SetSqlMeta fails -> propagates before Run, target stays bound.
    let mut source = t.nb.editor.source();
    let err =
        t.nb.submit_publish_requests(true, &mut source, None)
            .unwrap_err();
    assert!(
        err.to_string().contains("Could not apply the edits"),
        "{err:#}"
    );
    assert_eq!(t.target().id, "cell-1");
    assert_eq!(t.pending_conn("cell-1"), Some("warehouse"));
    assert_eq!(t.nb.displayed_sql_connection(Some("cell-1")), "warehouse");
    assert!(!t.has_req(|r| matches!(r, Request::Run { .. })));

    // Second attempt: retries SetSqlMeta first, then dispatches Run at rev 2.
    let mut retry_source = t.nb.editor.source();
    assert!(
        t.nb.submit_publish_requests(true, &mut retry_source, None)
            .unwrap()
            .is_some()
    );
    assert!(t.nb.pending_sql_connections.is_empty());

    let calls = t.requests();
    assert_eq!(
        calls.len(),
        4,
        "expected Add, SetSqlMeta(fail), SetSqlMeta(ok), Run: {calls:?}"
    );
    assert!(matches!(calls[0], Request::Add { run: None, .. }));
    assert!(matches!(
        &calls[1],
        Request::SetSqlMeta { id, connection: Some(c), .. } if id == "cell-1" && c == "warehouse"
    ));
    assert!(matches!(
        &calls[2],
        Request::SetSqlMeta { id, connection: Some(c), .. } if id == "cell-1" && c == "warehouse"
    ));
    assert!(matches!(
        &calls[3],
        Request::Run { cell, revision: 2, .. } if cell == "cell-1"
    ));
}

#[test]
fn range_execution_blocks_when_included_cell_has_pending_sql_connection() {
    let mut t = TestNotebook::start(
        session_state(1),
        vec![
            cell_state("c-top", CellKind::Code, 1, "x = 1"),
            cell_state("c-mid-sql", CellKind::Sql, 1, "SELECT 1"),
            cell_state("c-bot", CellKind::Code, 1, "y = 2"),
        ],
        None,
        false,
        None,
    );
    t.select_cell("c-top");
    t.nb.default_sql_connection = "warehouse".into();
    t.set_pending_sql("c-mid-sql", "warehouse", 1);

    for (scope, anchor) in [
        (RunScope::All, None),
        (RunScope::Below, Some("c-top")),
        (RunScope::Below, Some("c-mid-sql")),
        (RunScope::Above, Some("c-bot")),
        (RunScope::Above, Some("missing")),
    ] {
        assert!(t.nb.check_range_sql_connections(scope, anchor).is_err());
    }

    let above = t
        .nb
        .build_checked_run_range_request(RunScope::Above, Some("c-mid-sql".into()), "req-a".into())
        .unwrap();
    assert_eq!(
        above,
        Request::RunRange {
            scope: RunScope::Above,
            cell: Some("c-mid-sql".into()),
            request_id: "req-a".into(),
            expected_cells: Some(vec![("c-top".into(), 1)]),
        }
    );
    let below =
        t.nb.build_checked_run_range_request(RunScope::Below, Some("c-bot".into()), "req-b".into())
            .unwrap();
    assert_eq!(
        below,
        Request::RunRange {
            scope: RunScope::Below,
            cell: Some("c-bot".into()),
            request_id: "req-b".into(),
            expected_cells: Some(vec![("c-bot".into(), 1)]),
        }
    );
    assert!(t.requests().is_empty());
}

#[test]
fn sql_retry_passes_expected_revision_and_rejects_concurrent_edit_or_kind_change() {
    let initial = cell_state("sql-toctou-1", CellKind::Sql, 1, "SELECT 1");
    let mut t = TestNotebook::start(
        session_state(1),
        Vec::new(),
        Some(vec![cell_state(
            "sql-toctou-1",
            CellKind::Sql,
            2,
            "DROP TABLE prod",
        )]),
        false,
        None,
    );
    t.bind_target(&initial, "SELECT 1", true);
    t.nb.default_sql_connection = "warehouse".into();
    t.set_pending_sql("sql-toctou-1", "warehouse", 1);

    // Concurrent SQL edit -> passes expected_revision=Some(1), rejects without Run, keeps pending.
    let mut source = "SELECT 1".to_owned();
    let err =
        t.nb.submit_publish_requests(true, &mut source, None)
            .unwrap_err();
    assert!(
        err.to_string().contains("changed in another editor"),
        "{err:#}"
    );
    assert_eq!(t.pending_conn("sql-toctou-1"), Some("warehouse"));
    assert!(t.has_req(|r| matches!(
        r,
        Request::SetSqlMeta { id, expected_revision: Some(1), .. } if id == "sql-toctou-1"
    )));
    assert!(!t.has_req(|r| matches!(r, Request::Run { .. })));

    // Concurrent kind change to Code -> rejects without Run and clears stale pending connection.
    t.with_server_cell("sql-toctou-1", |c| c.kind = CellKind::Code);
    t.nb.target = Some(Target::from(&initial));
    let mut source2 = "SELECT 1".to_owned();
    let err2 =
        t.nb.submit_publish_requests(true, &mut source2, None)
            .unwrap_err();
    assert!(
        err2.to_string().contains("changed in another editor"),
        "{err2:#}"
    );
    assert!(t.pending_conn("sql-toctou-1").is_none());
    assert!(!t.has_req(|r| matches!(r, Request::Run { .. })));
}

#[test]
fn sql_retry_and_direct_connect_preserve_edit_base_and_refuse_conflicts() {
    let mismatch_reply = Arc::new(AtomicBool::new(false));
    let mismatch_srv = mismatch_reply.clone();
    let initial = cell_state("sql-conflict-1", CellKind::Sql, 1, "SELECT 1");
    let hook: MockHook = Arc::new(move |req, _, _| {
        if mismatch_srv.load(Ordering::SeqCst)
            && let Request::SetSqlMeta { id, connection, .. } = req
        {
            return Some(Reply::Cell(cell_from_state(&sql_state(
                id,
                9,
                "SELECT 999",
                connection.as_deref(),
                None,
            ))));
        }
        None
    });

    let mut t = TestNotebook::start(
        session_state(1),
        vec![initial.clone()],
        Some(vec![cell_state(
            "sql-conflict-1",
            CellKind::Sql,
            2,
            "SELECT 2",
        )]),
        false,
        Some(hook),
    );
    t.bind_target(&initial, "SELECT 1", true);
    t.nb.default_sql_connection = "warehouse".into();
    t.set_pending_sql("sql-conflict-1", "warehouse", 1);

    // 1. Pending retry hits CellChanged before stream catches up -> preserves rev 1 edit base.
    let err1 = t.nb.prepare_and_submit_publish(true, None).unwrap_err();
    assert!(
        err1.to_string().contains("changed in another editor"),
        "{err1:#}"
    );
    assert_eq!(t.target().revision, 1);
    assert_eq!(t.target().base, "SELECT 1");
    assert_eq!(t.nb.editor.source(), "SELECT 1");
    assert_eq!(t.conflict().revision, 2);
    assert_eq!(t.conflict().base, "SELECT 2");

    // 2. Stream delivers rev 2: second retry (run=true/false) and repeated :connect refuse.
    t.nb.cells[0] = cell_state("sql-conflict-1", CellKind::Sql, 2, "SELECT 2");
    for run in [true, false] {
        assert_conflict_prompt(t.nb.prepare_and_submit_publish(run, None).unwrap_err());
        assert_eq!(t.nb.editor.source(), "SELECT 1");
        assert_eq!(t.target().revision, 1);
    }
    assert!(
        t.connect("warehouse")
            .unwrap_err()
            .to_string()
            .contains("changed in another editor")
    );
    assert_eq!(t.target().revision, 1);

    // 3. Even without pre-existing conflict, live stream divergence (source or kind) blocks :connect.
    t.nb.conflict = None;
    assert!(t.connect("warehouse").is_err());
    assert_eq!(t.conflict().base, "SELECT 2");

    t.nb.conflict = None;
    t.nb.cells[0] = cell_state("sql-conflict-1", CellKind::Code, 2, "SELECT 1");
    assert!(t.connect("warehouse").is_err());
    assert_eq!(t.target().kind, CellKind::Sql);
    assert_eq!(t.conflict().kind, CellKind::Code);

    // 4. Kind divergence with non-overlapping local edit fails before auto-merge.
    t.nb.editor = Editor::new("SELECT 1\n-- local comment", true);
    t.nb.pending_sql_connections.clear();
    let err_kind = t.nb.prepare_and_submit_publish(false, None).unwrap_err();
    assert!(
        err_kind.to_string().contains("Cell type changed"),
        "{err_kind:#}"
    );
    assert_eq!(t.target().kind, CellKind::Sql);
    assert_eq!(t.conflict().kind, CellKind::Code);

    let calls = t.requests();
    let set_sql: Vec<_> = calls
        .iter()
        .filter(|r| matches!(r, Request::SetSqlMeta { .. }))
        .collect();
    assert_eq!(set_sql.len(), 1, "expected one SetSqlMeta: {calls:?}");
    assert!(matches!(
        set_sql[0],
        Request::SetSqlMeta {
            expected_revision: Some(1),
            ..
        }
    ));
    assert!(!t.has_req(|r| matches!(r, Request::Edit { .. } | Request::Run { .. })));

    // 5. Direct :connect hitting CellChanged (and mismatched Ok(Reply::Cell)) preserve edit base.
    t.nb.conflict = None;
    t.nb.editor = Editor::new("SELECT 1", true);
    t.nb.cells[0] = initial;
    assert!(t.connect("warehouse").is_err());
    assert_eq!(t.conflict().base, "SELECT 2");

    t.nb.conflict = None;
    mismatch_reply.store(true, Ordering::SeqCst);
    assert!(t.connect("warehouse").is_err());
    assert_eq!(t.target().revision, 1);
    assert_eq!(t.target().base, "SELECT 1");
    assert_eq!(t.conflict().base, "SELECT 999");
}

#[test]
fn second_save_and_set_cell_kind_after_sql_retry_preserve_concurrent_merge() {
    let build_merge_env = || {
        let sql_c = sql_state("sql-c", 1, "SELECT 1;", None, None);
        let sql_d = sql_state("sql-d", 1, "SELECT 2;", None, None);
        let hook: MockHook = Arc::new(|req, st, ctx| {
            let Request::SetSqlMeta {
                id,
                connection,
                into,
                expected_revision,
            } = req
            else {
                return None;
            };
            assert_eq!((id.as_str(), *expected_revision), ("sql-c", Some(1)));
            let reply = Reply::Cell(cell_from_state(&sql_state(
                id,
                2,
                "SELECT 1;",
                connection.as_deref(),
                into.as_deref(),
            )));
            st.cells = vec![sql_state(
                "sql-c",
                3,
                "SELECT 1;\n\nSELECT 2;",
                connection.as_deref(),
                into.as_deref(),
            )];
            st.push_projection(ctx, 3);
            Some(reply)
        });
        let mut t = TestNotebook::start(
            session_state(1),
            vec![sql_c.clone(), sql_d],
            None,
            true,
            Some(hook),
        );
        t.bind_target(&sql_c, "SELECT 1;", false);
        t.nb.default_sql_connection = "warehouse".into();
        t.set_pending_sql("sql-c", "warehouse", 1);
        t
    };

    // Phase A: First :w retries SetSqlMeta (rev 2) while merged rev 3 arrives; second :w refuses.
    let mut t1 = build_merge_env();
    assert_eq!(t1.publish(false).unwrap().as_deref(), Some("sql-c"));
    assert_eq!(t1.target().revision, 2);
    assert_eq!(t1.target().base, "SELECT 1;");
    assert_eq!(t1.nb.editor.source(), "SELECT 1;");
    assert_eq!(t1.conflict().revision, 3);
    assert_eq!(t1.conflict().base, "SELECT 1;\n\nSELECT 2;");

    assert_conflict_prompt(t1.publish(false).unwrap_err());
    assert_eq!(t1.requests().len(), 1);
    assert!(matches!(t1.requests()[0], Request::SetSqlMeta { .. }));

    t1.resolve(true).unwrap();
    assert_eq!(t1.target().revision, 3);
    assert_eq!(t1.nb.editor.source(), "SELECT 1;\n\nSELECT 2;");
    t1.publish(false).unwrap();
    assert!(!t1.has_req(|r| matches!(r, Request::Edit { .. })));

    // Phase B: :code during pending SQL retry aborts on merge conflict and preserves merged source.
    let mut t2 = build_merge_env();
    assert_conflict_prompt(t2.set_kind(CellKind::Code).unwrap_err());
    assert_eq!(t2.target().revision, 2);
    assert_eq!(t2.target().kind, CellKind::Sql);
    assert_eq!(t2.conflict().revision, 3);
    assert_eq!(t2.conflict().base, "SELECT 1;\n\nSELECT 2;");
    assert!(t2.publish(false).is_err());
    assert!(!t2.has_req(|r| matches!(r, Request::SetCellKind { .. } | Request::Edit { .. })));

    // Live-cell mismatch in Focus::Cells without pre-existing conflict also refuses SetCellKind.
    t2.nb.conflict = None;
    t2.select_cell("sql-c");
    assert_conflict_prompt(t2.set_kind(CellKind::Code).unwrap_err());
    assert!(t2.nb.conflict.is_some());
    assert!(!t2.has_req(|r| matches!(r, Request::SetCellKind { .. })));

    // After :theirs, :code succeeds cleanly at rev 3 -> rev 4 and next :w sends no Edit.
    t2.resolve(true).unwrap();
    t2.set_kind(CellKind::Code).unwrap();
    assert_eq!(t2.target().revision, 4);
    assert_eq!(t2.target().kind, CellKind::Code);
    assert_eq!(t2.nb.editor.source(), "SELECT 1;\n\nSELECT 2;");
    t2.publish(false).unwrap();
    assert!(!t2.has_req(|r| matches!(r, Request::Edit { .. })));
}

#[test]
fn edit_and_add_run_replies_update_target_without_false_conflict_or_bogus_draft() {
    let concurrent_bump = Arc::new(AtomicBool::new(false));
    let conc_srv = concurrent_bump.clone();
    let initial = cell_state("cell-1", CellKind::Code, 1, "x + 1");
    let hook: MockHook = Arc::new(move |req, st, ctx| {
        if conc_srv.load(Ordering::SeqCst)
            && let Request::Edit {
                cell,
                revision,
                source,
                ..
            } = req
        {
            let next_rev = revision + 1;
            let existing = st.cell_mut(cell).unwrap();
            existing.revision = next_rev + 1;
            existing.source = "x + 999".into();
            st.push_projection(ctx, next_rev + 1);
            return Some(Reply::Run(test_run(
                "run-edit-conc",
                cell,
                next_rev,
                source,
            )));
        }
        None
    });

    let mut t = TestNotebook::start(
        session_state(1),
        vec![initial.clone()],
        None,
        true,
        Some(hook),
    );
    t.bind_target(&initial, "x + 2", false);
    t.nb.insert_at = Some(0);
    t.nb.last_draft = Some(Draft {
        cell: Some("cell-1".into()),
        base_revision: Some(1),
        base: "x + 1".into(),
        source: "x + 2".into(),
    });

    // 1. Edit + Run updates target to rev 2 and clears prior draft without sending a bogus Draft.
    assert_eq!(t.publish(true).unwrap().as_deref(), Some("cell-1"));
    assert_eq!(t.target().id, "cell-1");
    assert_eq!(t.target().revision, 2);
    assert_eq!(t.target().base, "x + 2");
    assert!(t.nb.insert_at.is_none() && t.nb.conflict.is_none());
    assert!(t.nb.draft().is_none() && t.nb.last_draft.is_none());
    assert!(matches!(
        t.requests().last(),
        Some(Request::Draft { draft: None })
    ));
    assert!(!t.has_req(|r| matches!(r, Request::Draft { draft: Some(_) })));

    // 2. Add + Run binds target to new cell rev 1 and clears insert_at without bogus Draft.
    t.nb.activate(None, true, Some(1));
    t.nb.editor = Editor::new("y = 10", true);
    assert_eq!(t.publish(true).unwrap().as_deref(), Some("cell-2"));
    assert_eq!(t.target().id, "cell-2");
    assert_eq!(t.target().revision, 1);
    assert_eq!(t.target().base, "y = 10");
    assert!(t.nb.insert_at.is_none() && t.nb.conflict.is_none() && t.nb.draft().is_none());
    assert!(!t.has_req(|r| matches!(r, Request::Draft { draft: Some(_) })));

    // 3. Real concurrent edit (rev 4) right after Edit + Run (rev 3) still records a conflict.
    concurrent_bump.store(true, Ordering::SeqCst);
    t.bind_target(
        &cell_state("cell-1", CellKind::Code, 2, "x + 2"),
        "x + 3",
        false,
    );
    t.publish(true).unwrap();
    assert_eq!(t.target().revision, 3);
    assert_eq!(t.target().base, "x + 3");
    assert_eq!(t.conflict().revision, 4);
    assert_eq!(t.conflict().base, "x + 999");
}

#[test]
fn delayed_stream_fetches_current_cell_and_preserves_sql_into_without_false_conflict() {
    // Phase A: Lagged code-cell stream refreshes via GetCell instead of triggering false conflicts.
    let initial_code = cell_state("cell-lag", CellKind::Code, 1, "x = 1");
    let mut code = TestNotebook::start(
        session_state(1),
        vec![initial_code.clone()],
        None,
        false,
        None,
    );
    code.bind_target(&initial_code, "x = 2", false);

    code.publish(false).unwrap();
    assert_eq!(code.nb.cells[0].revision, 1);
    assert_eq!(code.target().revision, 2);
    assert!(code.nb.conflict.is_none());

    code.nb.editor = Editor::new("x = 3", false);
    code.publish(false).unwrap();
    assert!(code.nb.conflict.is_none());
    assert_eq!(code.target().revision, 3);
    assert_eq!(code.target().base, "x = 3");

    // Real concurrent edit at rev 4 while stream still lags at rev 1 triggers conflict.
    code.with_server_cell("cell-lag", |c| {
        c.revision = 4;
        c.source = "x = 999".into();
    });
    code.nb.editor = Editor::new("x = 4", false);
    assert_conflict_prompt(code.publish(false).unwrap_err());
    assert_eq!(code.conflict().revision, 4);
    assert_eq!(code.conflict().base, "x = 999");

    // Phase B: Direct :connect and pending SQL retry preserve authoritative `sql_into` under lag.
    let initial_sql = sql_state("sql-lag", 1, "SELECT 1", None, Some("old_result"));
    let server_sql = sql_state("sql-lag", 2, "SELECT 2", None, Some("new_result"));
    let mut sql = TestNotebook::start(
        session_state(2),
        vec![initial_sql.clone()],
        Some(vec![server_sql]),
        false,
        None,
    );
    sql.bind_target(&initial_sql, "SELECT 999", false);

    assert_conflict_prompt(sql.publish(false).unwrap_err());
    sql.resolve(true).unwrap();
    assert_eq!(sql.nb.cells[0].sql_into.as_deref(), Some("old_result"));
    assert_eq!(sql.target().sql_into.as_deref(), Some("new_result"));

    sql.clear_requests();
    sql.connect("warehouse").unwrap();
    assert_eq!(
        sql.server_cell("sql-lag").sql_into.as_deref(),
        Some("new_result")
    );
    assert!(sql.has_req(|r| matches!(
        r,
        Request::SetSqlMeta { id, connection: Some(c), into: Some(i), expected_revision: Some(2) }
            if id == "sql-lag" && c == "warehouse" && i == "new_result"
    )));

    sql.with_server_cell("sql-lag", |c| {
        c.revision = 4;
        c.source = "SELECT 4".into();
        c.sql_into = Some("newer_result".into());
    });
    let rev4 = sql_state(
        "sql-lag",
        4,
        "SELECT 4",
        Some("warehouse"),
        Some("newer_result"),
    );
    sql.bind_target(&rev4, "SELECT 4", false);
    sql.set_pending_sql("sql-lag", "analytics", 1);
    sql.clear_requests();
    sql.publish(false).unwrap();
    assert_eq!(
        sql.server_cell("sql-lag").sql_into.as_deref(),
        Some("newer_result")
    );
    assert!(sql.has_req(|r| matches!(
        r,
        Request::SetSqlMeta { id, connection: Some(c), into: Some(i), expected_revision: Some(4) }
            if id == "sql-lag" && c == "analytics" && i == "newer_result"
    )));
}

#[test]
fn delayed_sql_stream_frames_do_not_cancel_ours_pending_connection() {
    let initial = sql_state("sql-delayed", 1, "SELECT 1;", None, None);
    let server = sql_state("sql-delayed", 3, "SELECT 1;", Some("reporting"), None);
    let mut t = TestNotebook::start(
        session_state(3),
        vec![initial.clone()],
        Some(vec![server]),
        false,
        None,
    );
    t.bind_target(&initial, "SELECT 1;", true);

    assert_conflict_prompt(t.connect("warehouse").unwrap_err());
    assert_eq!(t.conflict().revision, 3);
    assert_eq!(
        t.nb.pending_sql_connections
            .get("sql-delayed")
            .map(|p| (p.as_str(), p.min_revision)),
        Some(("warehouse", 3))
    );

    // Delayed rev 2 upsert/projection and delete/projection for a restored cell all retain pending.
    let stale_rev2 = sql_state("sql-delayed", 2, "SELECT 1;", Some("warehouse"), None);
    t.apply_upsert(2, stale_rev2.clone(), None);
    assert_eq!(t.pending_conn("sql-delayed"), Some("warehouse"));
    t.apply_proj(3, 3, vec![stale_rev2]);
    assert_eq!(t.pending_conn("sql-delayed"), Some("warehouse"));
    t.apply_delete(4, "sql-delayed");
    assert_eq!(t.pending_conn("sql-delayed"), Some("warehouse"));
    t.apply_proj(5, 3, Vec::new());
    assert_eq!(t.pending_conn("sql-delayed"), Some("warehouse"));

    // Confirmed server deletion (absent from server cells -> not_found) prunes the pending entry.
    t.set_pending_sql("sql-gone", "warehouse", 1);
    t.apply_delete(6, "sql-gone");
    assert!(t.pending_conn("sql-gone").is_none());

    // :ours applies "warehouse" cleanly on top of rev 3 -> rev 4.
    t.resolve(false).unwrap();
    assert!(t.nb.conflict.is_none() && t.nb.pending_sql_connections.is_empty());
    assert_eq!(t.target().revision, 4);
    assert_eq!(t.target().sql_connection.as_deref(), Some("warehouse"));
    assert!(t.has_req(|r| matches!(
        r,
        Request::SetSqlMeta { id, connection: Some(c), expected_revision: Some(3), .. }
            if id == "sql-delayed" && c == "warehouse"
    )));
}

#[test]
fn theirs_and_discard_clear_pending_sql_connection_while_ours_retains_it() {
    let initial = sql_state("sql-1", 1, "SELECT 1", None, None);
    let server = sql_state("sql-1", 2, "SELECT 1", Some("reporting"), None);
    let mut t = TestNotebook::start(
        session_state(2),
        vec![initial.clone()],
        Some(vec![server]),
        false,
        None,
    );
    t.bind_target(&initial, "SELECT 1", false);

    assert_conflict_prompt(t.connect("warehouse").unwrap_err());
    assert_eq!(t.pending_conn("sql-1"), Some("warehouse"));
    assert_eq!(t.conflict().sql_connection.as_deref(), Some("reporting"));

    // :theirs clears pending connection and next run uses remote connection without SetSqlMeta.
    t.clear_requests();
    t.resolve(true).unwrap();
    assert!(t.pending_conn("sql-1").is_none());
    assert_eq!(t.nb.displayed_sql_connection(Some("sql-1")), "reporting");
    t.publish(true).unwrap();
    assert!(!t.has_req(|r| matches!(r, Request::SetSqlMeta { .. })));
    assert!(t.has_req(|r| matches!(r, Request::Run { cell, revision: 2, .. } if cell == "sql-1")));
    assert_eq!(
        t.server_cell("sql-1").sql_connection.as_deref(),
        Some("reporting")
    );

    // :discard also clears pending connection.
    t.set_pending_sql("sql-1", "warehouse", 1);
    t.nb.discard_draft_with_screen(None).unwrap();
    assert!(t.pending_conn("sql-1").is_none());

    // :ours retains pending connection and applies "warehouse" at rev 3.
    t.with_server_cell("sql-1", |c| {
        c.revision = 3;
        c.sql_connection = Some("reporting".into());
    });
    t.nb.target = Some(Target::from(&sql_state(
        "sql-1",
        2,
        "SELECT 1",
        Some("reporting"),
        None,
    )));
    assert_conflict_prompt(t.connect("warehouse").unwrap_err());
    t.clear_requests();
    t.resolve(false).unwrap();
    assert_eq!(
        t.server_cell("sql-1").sql_connection.as_deref(),
        Some("warehouse")
    );
    assert!(t.has_req(|r| matches!(
        r,
        Request::SetSqlMeta { id, connection: Some(c), expected_revision: Some(3), .. }
            if id == "sql-1" && c == "warehouse"
    )));
}

#[test]
fn cell_nav_kind_change_records_conflict_on_metadata_bump_and_cell_changed() {
    // Phase A: Stream already has metadata-only revision bump (rev 2, conn="reporting").
    let stale = sql_state("sql-meta", 1, "SELECT 1;", None, None);
    let rev2 = sql_state("sql-meta", 2, "SELECT 1;", Some("reporting"), None);
    let mut meta = TestNotebook::start(session_state(2), vec![rev2], None, false, None);
    meta.bind_target(&stale, "SELECT 1;", false);
    meta.select_cell("sql-meta");

    assert_conflict_prompt(meta.set_kind(CellKind::Code).unwrap_err());
    assert!(!meta.has_req(|r| matches!(r, Request::SetCellKind { .. })));
    assert_eq!(meta.conflict().revision, 2);
    assert_eq!(meta.conflict().sql_connection.as_deref(), Some("reporting"));

    meta.resolve(true).unwrap();
    assert_eq!(meta.target().revision, 2);
    assert!(meta.nb.conflict.is_none());

    meta.nb.target = Some(Target::from(&stale));
    meta.select_cell("sql-meta");
    assert!(meta.set_kind(CellKind::Code).is_err());
    meta.resolve(false).unwrap();
    assert_eq!(meta.target().revision, 2);
    meta.set_kind(CellKind::Code).unwrap();
    assert_eq!(meta.target().revision, 3);
    assert_eq!(meta.target().kind, CellKind::Code);

    // Phase B: Lagged stream + server CellChanged on SetCellKind preserves conflict across stream updates.
    let initial_md = cell_state("md-nav-1", CellKind::Markdown, 1, "# old heading");
    let remote_md = cell_state("md-nav-1", CellKind::Markdown, 2, "# remote heading");
    let mut nav = TestNotebook::start(
        session_state(2),
        vec![initial_md.clone()],
        Some(vec![remote_md.clone()]),
        false,
        None,
    );
    nav.bind_target(&initial_md, "# old heading", false);
    nav.select_cell("md-nav-1");

    assert_conflict_prompt(nav.set_kind(CellKind::Code).unwrap_err());
    assert_eq!(nav.conflict().revision, 2);
    assert_eq!(nav.conflict().base, "# remote heading");
    assert!(nav.has_req(|r| matches!(r, Request::GetCell { id } if id == "md-nav-1")));

    // Incoming stream update + analyze_focus before resolution must not wipe conflict or local buffer.
    nav.nb.editor = Editor::new("# unsaved local draft", false);
    nav.apply_upsert(2, remote_md.clone(), Some(session_state(2)));
    analyze_focus(&mut nav.nb);
    assert_eq!(nav.conflict().revision, 2);
    assert_eq!(nav.nb.editor.source(), "# unsaved local draft");

    nav.resolve(true).unwrap();
    assert!(nav.nb.conflict.is_none());
    assert_eq!(nav.target().revision, 2);
    assert_eq!(nav.nb.editor.source(), "# remote heading");

    // Re-trigger server CellChanged + stream update + analyze_focus and resolve with :ours.
    nav.nb.cells[0] = initial_md.clone();
    nav.bind_target(&initial_md, "# local ours heading", false);
    nav.select_cell("md-nav-1");
    assert!(nav.set_kind(CellKind::Code).is_err());
    nav.apply_upsert(3, remote_md, Some(session_state(2)));
    analyze_focus(&mut nav.nb);
    assert_eq!(nav.conflict().revision, 2);
    assert_eq!(nav.nb.editor.source(), "# local ours heading");
    nav.resolve(false).unwrap();
    assert!(nav.nb.conflict.is_none());
    assert_eq!(nav.target().revision, 3);
    assert_eq!(nav.target().base, "# local ours heading");
}
