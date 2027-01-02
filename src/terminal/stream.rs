use std::{
    collections::HashSet,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use turbobook::{
    client::{Client, SessionSubscription},
    protocol::{
        CellChange, CellKind, Cursor, Outcome, Output, OutputRange, PauseReason, Projection, Reply,
        Request, RunChange, SessionChange, StreamFrame,
    },
};

use super::{
    InlineScreen, Notebook, ViewMode, analyze_focus, color_enabled, highlight, output,
    output_lines, source_choice, stream_style, style_action, style_code_header, style_error,
    style_markdown_header, style_muted, style_warning, visible_text,
};

struct StreamHandle {
    socket: Option<UnixStream>,
    closed: bool,
}

/// Persistent Subscribe delta stream reader with automatic cursor-based reconnect and resync.
pub(super) struct StreamReader {
    handle: Arc<(Mutex<StreamHandle>, Condvar)>,
    frames: Receiver<Result<StreamFrame>>,
    pub(super) disconnected: bool,
}

impl StreamReader {
    pub(super) fn open(client: Client) -> Result<(Self, Projection)> {
        let mut subscription = client.subscribe(None)?;
        let initial = loop {
            match subscription.recv()? {
                Some(StreamFrame::Projection(projection)) => break *projection,
                Some(StreamFrame::Resumed(_)) => continue,
                Some(StreamFrame::Change(_)) => {
                    bail!("Session sent a delta before initial projection.");
                }
                None => bail!("The notebook connection closed before sending initial state."),
            }
        };
        let initial_cursor = initial.cursor.clone();
        let handle = Arc::new((
            Mutex::new(StreamHandle {
                socket: Some(subscription.shutdown_handle()?),
                closed: false,
            }),
            Condvar::new(),
        ));
        let (sender, frames) = mpsc::channel();
        let reader_handle = handle.clone();
        thread::Builder::new()
            .name("terminal-stream".into())
            .spawn(move || {
                stream_reader_loop(
                    client,
                    subscription,
                    initial_cursor,
                    &reader_handle,
                    &sender,
                );
            })?;
        Ok((
            Self {
                handle,
                frames,
                disconnected: false,
            },
            initial,
        ))
    }

    pub(super) fn try_recv(&mut self) -> Result<Option<StreamFrame>> {
        if self.disconnected {
            return Ok(None);
        }
        match self.frames.try_recv() {
            Ok(Ok(frame)) => Ok(Some(frame)),
            Ok(Err(error)) => {
                self.disconnected = true;
                Err(error)
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                self.disconnected = true;
                bail!("The notebook connection closed. Reopen the notebook to reconnect.");
            }
        }
    }

    pub(super) fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<StreamFrame>> {
        if self.disconnected {
            return Ok(None);
        }
        match self.frames.recv_timeout(timeout) {
            Ok(Ok(frame)) => Ok(Some(frame)),
            Ok(Err(error)) => {
                self.disconnected = true;
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                self.disconnected = true;
                bail!("The notebook connection closed. Reopen the notebook to reconnect.");
            }
        }
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        let (lock, notify) = &*self.handle;
        let mut handle = lock.lock().expect("stream handle lock");
        handle.closed = true;
        if let Some(socket) = handle.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        notify.notify_all();
    }
}

fn stream_reader_loop(
    client: Client,
    mut subscription: SessionSubscription,
    initial_cursor: Cursor,
    handle: &(Mutex<StreamHandle>, Condvar),
    sender: &mpsc::Sender<Result<StreamFrame>>,
) {
    let mut cursor = Some(initial_cursor);
    let mut reconnect_attempts = 0usize;
    loop {
        let failure = match subscription.recv() {
            Ok(Some(frame)) => {
                match &frame {
                    StreamFrame::Projection(projection) => {
                        cursor = Some(projection.cursor.clone());
                        reconnect_attempts = 0;
                    }
                    StreamFrame::Change(change) => {
                        cursor = Some(change.cursor.clone());
                        reconnect_attempts = 0;
                    }
                    StreamFrame::Resumed(_) => {
                        reconnect_attempts = 0;
                    }
                }
                if sender.send(Ok(frame)).is_err() {
                    return;
                }
                continue;
            }
            Ok(None) => {
                anyhow!("The notebook connection closed. Reopen the notebook to reconnect.")
            }
            Err(error) => error,
        };
        let (lock, notify) = handle;
        if lock.lock().expect("stream handle lock").closed {
            return;
        }
        if reconnect_attempts >= 3 {
            let _ = sender.send(Err(failure));
            return;
        }
        reconnect_attempts += 1;
        if reconnect_attempts > 1 {
            let backoff = Duration::from_millis(50 * reconnect_attempts as u64);
            let guard = lock.lock().expect("stream handle lock");
            if guard.closed {
                return;
            }
            let (guard, _) = notify
                .wait_timeout(guard, backoff)
                .expect("stream handle lock");
            if guard.closed {
                return;
            }
        }
        if lock.lock().expect("stream handle lock").closed {
            return;
        }
        match client
            .subscribe(cursor.clone())
            .and_then(|next| Ok((next.shutdown_handle()?, next)))
        {
            Ok((socket, next)) => {
                let mut state = lock.lock().expect("stream handle lock");
                if state.closed {
                    return;
                }
                state.socket = Some(socket);
                subscription = next;
            }
            Err(_) if reconnect_attempts < 3 => continue,
            Err(_) => {
                let _ = sender.send(Err(failure));
                return;
            }
        }
    }
}

impl Notebook {
    pub(super) fn apply_frame(
        &mut self,
        frame: StreamFrame,
        lines: &mut Vec<Line<'static>>,
    ) -> bool {
        match frame {
            StreamFrame::Projection(projection) => {
                self.apply_projection(*projection, false, lines);
                true
            }
            StreamFrame::Change(change) => self.apply_change(*change, lines),
            StreamFrame::Resumed(_) => false,
        }
    }

    pub(super) fn apply_projection(
        &mut self,
        projection: Projection,
        is_initial: bool,
        lines: &mut Vec<Line<'static>>,
    ) {
        let new_session = is_initial || projection.cursor.session != self.cursor.session;
        self.cursor = projection.cursor;
        self.state = projection.state;
        self.cells = projection.cells;

        let valid_cells: HashSet<&str> = self
            .cells
            .iter()
            .filter(|cell| cell.outputs.count > 0)
            .map(|cell| cell.id.as_str())
            .collect();
        self.cell_previews
            .retain(|id, _| valid_cells.contains(id.as_str()));
        let live_cell_ids: HashSet<String> = self.cells.iter().map(|c| c.id.clone()).collect();
        if new_session {
            self.pending_sql_connections
                .retain(|id, _| live_cell_ids.contains(id));
        } else {
            let missing_pending: Vec<String> = self
                .pending_sql_connections
                .keys()
                .filter(|id| !live_cell_ids.contains(*id))
                .cloned()
                .collect();
            for id in missing_pending {
                self.verify_and_prune_missing_pending_sql_connection(&id);
            }
        }
        let cells_snapshot = self.cells.clone();
        for cell in &cells_snapshot {
            self.sync_pending_sql_connection_for_cell(cell);
        }

        if new_session {
            self.runs.clear();
            self.run_order.clear();
            self.fetched_run_outputs.clear();
            self.started.clear();
            self.finished_runs.clear();
            self.streams.clear();
            for run in projection.runs {
                let id = run.id.clone();
                let count = run.outputs.count;
                let started = run.started;
                let finished = run.outcome.is_some();
                self.run_order.push(id.clone());
                self.runs.insert(id.clone(), run);
                self.fetched_run_outputs.insert(id.clone(), count);
                if started || finished {
                    self.started.insert(id.clone());
                }
                if finished {
                    self.finished_runs.insert(id);
                }
            }
            return;
        }

        // Mid-session Projection (replay invalidation or reconnect resync).
        let mut live_ids = HashSet::with_capacity(projection.runs.len());
        self.run_order.clear();
        self.runs.clear();
        for run in projection.runs {
            let id = run.id.clone();
            live_ids.insert(id.clone());
            self.run_order.push(id.clone());
            self.runs.insert(id, run);
        }
        self.fetched_run_outputs
            .retain(|id, _| live_ids.contains(id));
        self.started.retain(|id| live_ids.contains(id));
        self.finished_runs.retain(|id| live_ids.contains(id));

        let ordered_ids = self.run_order.clone();
        for id in ordered_ids {
            let Some(run) = self.runs.get(&id).cloned() else {
                continue;
            };
            let fetched = self.fetched_run_outputs.get(&id).copied().unwrap_or(0);
            let needs_outputs = run.outputs.count > fetched;
            let newly_started = run.started && !self.started.contains(&id);
            let newly_finished = run.outcome.is_some()
                && self.started.contains(&id)
                && !self.finished_runs.contains(&id);
            if newly_started || needs_outputs {
                self.ensure_run_header(&id, lines);
            }
            if needs_outputs {
                self.fetch_new_run_outputs(&id, &run.outputs, lines);
            }
            if newly_finished
                || (run.outcome.is_some() && needs_outputs && !self.finished_runs.contains(&id))
            {
                self.finish_run_display(&id, lines);
            }
        }
        self.flush_idle_streams(lines);
    }

    pub(super) fn apply_change(
        &mut self,
        change: SessionChange,
        lines: &mut Vec<Line<'static>>,
    ) -> bool {
        if change.cursor.session == self.cursor.session
            && change.cursor.sequence <= self.cursor.sequence
        {
            return false;
        }
        self.cursor = change.cursor;
        if let Some(state) = change.state {
            self.state = state;
        }
        if let Some(cell_change) = change.cell {
            match cell_change {
                CellChange::Upsert { index, cell } => {
                    if cell.outputs.count == 0 {
                        self.cell_previews.remove(&cell.id);
                    }
                    self.sync_pending_sql_connection_for_cell(&cell);
                    if let Some(current) = self
                        .cells
                        .get_mut(index)
                        .filter(|existing| existing.id == cell.id)
                    {
                        *current = cell;
                    } else if let Some(pos) = self.cells.iter().position(|c| c.id == cell.id) {
                        self.cells.remove(pos);
                        let target_index = index.min(self.cells.len());
                        self.cells.insert(target_index, cell);
                    } else {
                        let target_index = index.min(self.cells.len());
                        self.cells.insert(target_index, cell);
                    }
                }
                CellChange::Delete { id } => {
                    self.cells.retain(|cell| cell.id != id);
                    self.cell_previews.remove(&id);
                    if self.pending_sql_connections.contains_key(&id) {
                        self.verify_and_prune_missing_pending_sql_connection(&id);
                    }
                }
                CellChange::Move { id, index } => {
                    if let Some(pos) = self.cells.iter().position(|cell| cell.id == id) {
                        let cell = self.cells.remove(pos);
                        let target_index = index.min(self.cells.len());
                        self.cells.insert(target_index, cell);
                    }
                }
            }
        }
        if let Some(run_change) = change.run {
            match run_change {
                RunChange::Upsert { run } => {
                    let id = run.id.clone();
                    let outputs = run.outputs.clone();
                    let outcome = run.outcome;
                    if !self.runs.contains_key(&id) {
                        self.run_order.push(id.clone());
                    }
                    self.runs.insert(id.clone(), run);
                    if change.kind == "run_started" {
                        self.ensure_run_header(&id, lines);
                    }
                    let fetched = self.fetched_run_outputs.get(&id).copied().unwrap_or(0);
                    if outputs.count > fetched {
                        self.ensure_run_header(&id, lines);
                        self.fetch_new_run_outputs(&id, &outputs, lines);
                    }
                    if change.kind == "run_finished"
                        || (outcome.is_some()
                            && self.started.contains(&id)
                            && !self.finished_runs.contains(&id))
                    {
                        self.finish_run_display(&id, lines);
                    } else if change.kind == "worker_lost" && self.state.active.is_none() {
                        lines.push(Line::styled(
                            "Python process ended. Queue paused.",
                            style_warning(),
                        ));
                    }
                }
                RunChange::Output { id, outputs } => {
                    if let Some(run) = self.runs.get_mut(&id) {
                        run.outputs = outputs.clone();
                    }
                    self.ensure_run_header(&id, lines);
                    self.fetch_new_run_outputs(&id, &outputs, lines);
                }
            }
        }
        self.flush_idle_streams(lines);
        true
    }

    pub(super) fn flush_idle_streams(&mut self, lines: &mut Vec<Line<'static>>) {
        if self.state.active.is_none() {
            let colored = color_enabled();
            let streams = std::mem::take(&mut self.streams);
            for (_, (name, mut buffer, mut style)) in streams {
                if let Some(tail) = buffer.finish() {
                    lines.push(output::styled_line_colored(
                        &tail,
                        stream_style(name.as_deref()),
                        &mut style,
                        colored,
                    ));
                }
            }
        }
    }

    pub(super) fn active_progress_line(&self) -> Option<String> {
        let active = self.state.active.as_deref()?;
        let (_, buffer, _) = self.streams.get(active)?;
        let partial = buffer.partial();
        if partial.trim().is_empty() {
            return None;
        }
        let mut style = Style::default();
        let line = output::styled_line_colored(partial, Style::default(), &mut style, false);
        let text = line.to_string();
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    pub(super) fn drain_stream(&mut self, screen: &mut InlineScreen) -> Result<bool> {
        self.drain_stream_opt(Some(screen))
    }

    pub(super) fn drain_stream_opt(&mut self, screen: Option<&mut InlineScreen>) -> Result<bool> {
        let mut lines = Vec::new();
        let mut changed = false;
        while let Some(frame) = self.stream.try_recv()? {
            changed |= self.apply_frame(frame, &mut lines);
        }
        if changed {
            analyze_focus(self);
            if let Some(screen) = screen {
                self.emit_lines(screen, lines)?;
                self.review_pause(screen)?;
            }
        }
        Ok(changed)
    }

    pub(super) fn sync_stream_until<F>(
        &mut self,
        screen: &mut InlineScreen,
        timeout: Duration,
        ready: F,
    ) -> Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        self.sync_stream_until_opt(Some(screen), timeout, ready)
    }

    pub(super) fn sync_stream_until_opt<F>(
        &mut self,
        screen: Option<&mut InlineScreen>,
        timeout: Duration,
        mut ready: F,
    ) -> Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut lines = Vec::new();
        let mut changed = false;
        while !ready(self) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self.stream.recv_timeout(remaining)? {
                Some(frame) => {
                    changed |= self.apply_frame(frame, &mut lines);
                }
                None => break,
            }
        }
        if changed {
            analyze_focus(self);
            if let Some(screen) = screen {
                self.emit_lines(screen, lines)?;
                self.review_pause(screen)?;
            }
        }
        Ok(())
    }

    pub(super) fn emit_lines(
        &mut self,
        screen: &mut InlineScreen,
        lines: Vec<Line<'static>>,
    ) -> Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        if self.view_mode == ViewMode::Overview {
            self.pending_scrollback.extend(lines);
            return Ok(());
        }
        screen.insert_before(lines)?;
        self.has_scrollback = true;
        Ok(())
    }

    pub(super) fn emit_command_lines(
        &mut self,
        screen: &mut InlineScreen,
        lines: Vec<Line<'static>>,
    ) -> Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        if self.view_mode == ViewMode::Overview {
            self.overview_output = lines;
            return Ok(());
        }
        screen.insert_before(lines)?;
        self.has_scrollback = true;
        Ok(())
    }

    pub(super) fn push_cell_separator(&mut self, lines: &mut Vec<Line<'static>>) {
        if self.has_scrollback || !lines.is_empty() {
            lines.push(Line::raw(""));
        }
    }

    pub(super) fn show_existing(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let colored = color_enabled();
        let cells = self.cells.clone();
        let mut lines = Vec::new();
        for (index, cell) in cells.iter().enumerate() {
            self.push_cell_separator(&mut lines);
            match cell.kind {
                CellKind::Markdown => {
                    lines.push(Line::styled(
                        format!("Md [{}]", index + 1),
                        style_markdown_header(),
                    ));
                    lines.extend(highlight::render_markdown_lines(&cell.source, colored));
                }
                CellKind::Code | CellKind::Sql => {
                    let prefix = if cell.kind == CellKind::Sql {
                        format!("SQL [{}]:", index + 1)
                    } else {
                        format!("In [{}]:", index + 1)
                    };
                    let mut header = vec![Span::styled(prefix, style_code_header())];
                    if cell.previous_session {
                        header.push(Span::styled(" · saved result", style_muted()));
                    }
                    if let Some(ms) = cell.exec_ms {
                        header.push(Span::styled(
                            format!(" · {}", output::format_duration(ms)),
                            style_muted(),
                        ));
                    }
                    lines.push(Line::from(header));
                    lines.extend(highlight::highlight_python_lines(&cell.source, colored));
                    let out_label = format!("Out [{}]:", index + 1);
                    let mut last_preview = None;
                    for output_idx in 0..cell.outputs.count {
                        if let Ok(item) = self.client.fetch_output(&cell.outputs, output_idx) {
                            if let Some(summary) = output::summarize_output(&item) {
                                last_preview = Some(summary);
                            }
                            lines.extend(output_lines(&item, Some(&out_label), colored));
                        }
                    }
                    if let Some(summary) = last_preview {
                        self.cell_previews.insert(cell.id.clone(), summary);
                    }
                }
            }
        }
        self.emit_lines(screen, lines)
    }

    pub(super) fn review_pause(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let pause = self
            .state
            .pause
            .clone()
            .filter(|pause| pause.reason == PauseReason::SourceChanged);
        if pause == self.reviewed_pause {
            return Ok(());
        }
        if let Some(ref pause) = pause {
            let (run_source, run_cell) = if let Some(run) = self.runs.get(&pause.run) {
                (run.source.clone(), run.cell.clone())
            } else {
                let Reply::Run(run) = self.request(Request::GetRun {
                    id: pause.run.clone(),
                })?
                else {
                    bail!("Could not read the queued code.");
                };
                (run.source, run.cell)
            };
            let current_source = self
                .cells
                .iter()
                .find(|cell| Some(&cell.id) == run_cell.as_ref())
                .map_or_else(|| "(cell deleted)".to_owned(), |cell| cell.source.clone());
            let mut lines = Vec::new();
            self.push_cell_separator(&mut lines);
            lines.extend(source_choice(
                "Original code",
                &run_source,
                "Updated code",
                &current_source,
            ));
            lines.push(Line::styled(
                "Choose :resolve current or :resolve cancel.",
                style_action(),
            ));
            self.emit_lines(screen, lines)?;
        }
        self.reviewed_pause = pause;
        Ok(())
    }

    pub(super) fn resolve_run(&self, value: &str) -> Result<String> {
        let Some(number) = value.strip_prefix('#') else {
            return Ok(value.to_owned());
        };
        let entry = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        entry
            .and_then(|n| self.run_order.get(n))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Choose a run number from :history."))
    }

    pub(super) fn ensure_run_header(&mut self, id: &str, lines: &mut Vec<Line<'static>>) {
        if !self.started.insert(id.into()) {
            return;
        }
        let Some(run) = self.runs.get(id).cloned() else {
            return;
        };
        let colored = color_enabled();
        self.push_cell_separator(lines);
        let (title, header_style) = if let Some(index) = run
            .cell
            .as_ref()
            .and_then(|cell_id| self.cells.iter().position(|c| c.id == *cell_id))
        {
            let cell = &self.cells[index];
            if cell.kind == CellKind::Sql {
                let conn = visible_text(
                    cell.sql_connection
                        .as_deref()
                        .filter(|c| !c.is_empty())
                        .unwrap_or("local"),
                );
                let suffix = cell
                    .sql_into
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(|v| format!(" → {}", visible_text(v)))
                    .unwrap_or_default();
                (
                    format!("SQL [{}] @{conn}{suffix}:", index + 1),
                    style_code_header(),
                )
            } else {
                (format!("In [{}]:", index + 1), style_code_header())
            }
        } else if run.cell.is_some() {
            ("In [deleted cell]:".into(), style_warning())
        } else {
            ("Scratch run:".into(), style_code_header())
        };
        lines.push(Line::styled(title, header_style));
        lines.extend(highlight::highlight_python_lines(&run.source, colored));
    }

    pub(super) fn run_out_label(&self, id: &str) -> String {
        self.runs
            .get(id)
            .and_then(|run| run.cell.as_ref())
            .and_then(|cell_id| self.cells.iter().position(|c| c.id == *cell_id))
            .map_or_else(|| "Out:".into(), |index| format!("Out [{}]:", index + 1))
    }

    pub(super) fn fetch_new_run_outputs(
        &mut self,
        id: &str,
        outputs: &OutputRange,
        lines: &mut Vec<Line<'static>>,
    ) {
        let fetched = self.fetched_run_outputs.get(id).copied().unwrap_or(0);
        if outputs.count <= fetched {
            return;
        }
        let cell_id = self.runs.get(id).and_then(|run| run.cell.clone());
        let out_label = self.run_out_label(id);
        for index in fetched..outputs.count {
            match self.client.fetch_output(outputs, index) {
                Ok(item) => {
                    if let (Some(cid), Some(summary)) = (&cell_id, output::summarize_output(&item))
                    {
                        self.cell_previews.insert(cid.clone(), summary);
                    }
                    self.stream_output(id, &item, &out_label, lines);
                }
                Err(_) => {
                    // Output may have been pruned or cell cleared; stop fetching stale indices.
                    break;
                }
            }
        }
        self.fetched_run_outputs.insert(id.into(), outputs.count);
    }

    pub(super) fn finish_run_display(&mut self, id: &str, lines: &mut Vec<Line<'static>>) {
        if !self.finished_runs.insert(id.into()) {
            return;
        }
        self.flush_stream(id, lines);
        let Some(run) = self.runs.get(id) else {
            return;
        };
        let duration = run.duration_ms.map(output::format_duration);
        match (run.outcome, duration) {
            (Some(Outcome::Succeeded), Some(dur)) => {
                lines.push(Line::styled(format!("✓ {dur}"), style_muted()));
            }
            (Some(Outcome::Failed), Some(dur)) => {
                lines.push(Line::styled(format!("✗ failed · {dur}"), style_error()));
            }
            (Some(Outcome::Failed), None) => {
                lines.push(Line::styled("✗ failed", style_error()));
            }
            (Some(Outcome::Interrupted), Some(dur)) => {
                lines.push(Line::styled(
                    format!("⊘ interrupted · {dur}"),
                    style_warning(),
                ));
            }
            (Some(Outcome::Interrupted), None) => {
                lines.push(Line::styled("⊘ interrupted", style_warning()));
            }
            (Some(Outcome::Canceled), _) => {
                lines.push(Line::styled("⊘ canceled", style_muted()));
            }
            (Some(Outcome::Unknown), _) => {
                lines.push(Line::styled("? unknown outcome", style_warning()));
            }
            _ => {}
        }
    }

    pub(super) fn stream_output(
        &mut self,
        id: &str,
        output: &Output,
        out_label: &str,
        lines: &mut Vec<Line<'static>>,
    ) {
        let colored = color_enabled();
        let is_stream = matches!(output.kind.as_str(), "stream" | "stdout" | "stderr");
        if !is_stream {
            self.flush_stream(id, lines);
            lines.extend(output_lines(output, Some(out_label), colored));
            return;
        }
        let name = output.name.clone().or_else(|| Some(output.kind.clone()));
        if self.streams.get(id).is_some_and(|(old, _, _)| *old != name) {
            self.flush_stream(id, lines);
        }
        let (_, buffer, style) = self.streams.entry(id.into()).or_insert_with(|| {
            (
                name.clone(),
                output::StreamBuffer::default(),
                stream_style(name.as_deref()),
            )
        });
        let base = stream_style(name.as_deref());
        if let Some(text) = &output.text {
            for completed in buffer.push(text) {
                lines.push(output::styled_line_colored(
                    &completed, base, style, colored,
                ));
            }
        }
    }

    pub(super) fn flush_stream(&mut self, id: &str, lines: &mut Vec<Line<'static>>) {
        if let Some((name, mut buffer, mut style)) = self.streams.remove(id)
            && let Some(tail) = buffer.finish()
        {
            lines.push(output::styled_line_colored(
                &tail,
                stream_style(name.as_deref()),
                &mut style,
                color_enabled(),
            ));
        }
    }

    pub(super) fn refresh_missing_cell_previews(&mut self) {
        let missing: Vec<(String, OutputRange)> = self
            .cells
            .iter()
            .filter(|cell| cell.outputs.count > 0 && !self.cell_previews.contains_key(&cell.id))
            .map(|cell| (cell.id.clone(), cell.outputs.clone()))
            .collect();
        for (cell_id, range) in missing {
            let mut last_preview = None;
            for idx in 0..range.count {
                if let Ok(item) = self.client.fetch_output(&range, idx)
                    && let Some(summary) = output::summarize_output(&item)
                {
                    last_preview = Some(summary);
                }
            }
            if let Some(summary) = last_preview {
                self.cell_previews.insert(cell_id, summary);
            }
        }
    }
}
