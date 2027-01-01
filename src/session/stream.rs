use super::{Fault, Message, Session};
use crate::{client, protocol::*, storage::StoredCell};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Condvar, Mutex, mpsc::Sender},
    thread,
};

const MAX_REPLAY_EVENTS: usize = 512;
const MAX_REPLAY_BYTES: usize = 4 * 1024 * 1024;
const MAX_BATCH_EVENTS: usize = 16;
const MAX_BATCH_BYTES: usize = 256 * 1024;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_PREVIEW_OUTPUTS: usize = 8;
const MAX_NOTEBOOK_PREVIEW_OUTPUTS: usize = 64;
const MAX_PREVIEW_BYTES: usize = 128 * 1024;
const MAX_PREVIEW_TEXT_BYTES: usize = 4096;

type Frame = Arc<[u8]>;

pub(super) enum Batch {
    Frames { sequence: u64, frames: Vec<Frame> },
    Projection(Box<Projection>),
    Resumed(Cursor),
}

impl Batch {
    fn is_empty(&self) -> bool {
        matches!(self, Self::Frames { frames, .. } if frames.is_empty())
    }

    pub(super) fn write(self, stream: &mut UnixStream) -> Result<u64> {
        match self {
            Self::Frames { sequence, frames } => {
                for frame in frames {
                    stream.write_all(&frame)?;
                }
                Ok(sequence)
            }
            Self::Projection(projection) => {
                let cursor = projection.cursor.clone();
                let mut output = ProjectionWriter::new(stream, &cursor);
                serde_json::to_writer(&mut output, &SubscriptionFrame::Projection(projection))?;
                output.finish()?;
                Ok(cursor.sequence)
            }
            Self::Resumed(cursor) => {
                let sequence = cursor.sequence;
                client::send(stream, &SubscriptionFrame::Resumed(cursor))?;
                Ok(sequence)
            }
        }
    }
}

struct ProjectionWriter<'a> {
    stream: &'a mut UnixStream,
    cursor: &'a Cursor,
    bytes: Vec<u8>,
    fragmented: bool,
}

impl<'a> ProjectionWriter<'a> {
    fn new(stream: &'a mut UnixStream, cursor: &'a Cursor) -> Self {
        Self {
            stream,
            cursor,
            bytes: Vec::new(),
            fragmented: false,
        }
    }

    fn send_chunk(&mut self) -> Result<()> {
        client::send(
            self.stream,
            &SubscriptionFrame::ProjectionChunk(STANDARD.encode(&self.bytes)),
        )?;
        self.bytes.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        if self.fragmented {
            self.send_chunk()?;
            client::send(self.stream, &SubscriptionFrame::ProjectionEnd)
        } else {
            self.bytes.push(b'\n');
            self.stream.write_all(&self.bytes)?;
            Ok(())
        }
    }
}

impl Write for ProjectionWriter<'_> {
    fn write(&mut self, source: &[u8]) -> io::Result<usize> {
        if self.bytes.len() == PROJECTION_CHUNK_BYTES && !source.is_empty() {
            if !self.fragmented {
                client::send(
                    self.stream,
                    &SubscriptionFrame::ProjectionStart(self.cursor.clone()),
                )
                .map_err(io::Error::other)?;
                self.fragmented = true;
            }
            self.send_chunk().map_err(io::Error::other)?;
        }
        let count = source.len().min(PROJECTION_CHUNK_BYTES - self.bytes.len());
        self.bytes.extend_from_slice(&source[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[derive(Default)]
pub(super) struct Replay {
    frames: VecDeque<(u64, Frame)>,
    bytes: usize,
    subscribers: HashMap<String, Arc<Subscriber>>,
}

impl Replay {
    pub(super) fn record(&mut self, change: SessionChange) {
        let sequence = change.cursor.sequence;
        match client::encode_with_limit(
            &SubscriptionFrame::Change(Box::new(change)),
            MAX_REPLAY_BYTES,
        ) {
            Ok(frame) => {
                self.bytes += frame.len();
                self.frames.push_back((sequence, frame.into()));
                while self.bytes > MAX_REPLAY_BYTES || self.frames.len() > MAX_REPLAY_EVENTS {
                    let (_, frame) = self.frames.pop_front().expect("replay exceeds a limit");
                    self.bytes -= frame.len();
                }
                self.wake();
            }
            _ => self.invalidate(),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.frames.clear();
        self.bytes = 0;
        self.wake();
    }

    fn wake(&mut self) {
        self.subscribers
            .retain(|_, subscriber| subscriber.changed());
    }

    pub(super) fn remove(&mut self, id: &str) {
        self.subscribers.remove(id);
    }

    pub(super) fn close(&mut self) {
        for (_, subscriber) in self.subscribers.drain() {
            subscriber.close();
        }
    }

    fn contains(&self, after: u64, current: u64) -> bool {
        after == current
            || (after < current
                && self
                    .frames
                    .front()
                    .is_some_and(|(first, _)| after.saturating_add(1) >= *first))
    }

    fn batch(&self, after: u64) -> Batch {
        let mut bytes = 0;
        let mut sequence = after;
        let mut frames = Vec::new();
        for (next, frame) in self.frames.iter().filter(|(sequence, _)| *sequence > after) {
            if !frames.is_empty()
                && (bytes + frame.len() > MAX_BATCH_BYTES || frames.len() == MAX_BATCH_EVENTS)
            {
                break;
            }
            bytes += frame.len();
            sequence = *next;
            frames.push(frame.clone());
        }
        Batch::Frames { sequence, frames }
    }
}

#[derive(Default)]
pub(super) struct Subscriber {
    state: Mutex<SubscriberState>,
    ready: Condvar,
}

#[derive(Default)]
struct SubscriberState {
    update_ready: bool,
    closed: bool,
    response: Option<Batch>,
}

impl Subscriber {
    pub(super) fn is_closed(&self) -> bool {
        self.state.lock().expect("subscriber lock").closed
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("subscriber lock");
        state.closed = true;
        let response = state.response.take();
        self.ready.notify_one();
        drop(state);
        drop(response);
    }

    fn changed(&self) -> bool {
        let mut state = self.state.lock().expect("subscriber lock");
        if state.closed {
            return false;
        }
        if !state.update_ready {
            state.update_ready = true;
            self.ready.notify_one();
        }
        true
    }

    pub(super) fn respond(&self, batch: Batch) {
        let mut state = self.state.lock().expect("subscriber lock");
        if !state.closed {
            state.response = Some(batch);
            state.update_ready = false;
            self.ready.notify_one();
        }
    }

    fn receive(&self) -> Result<Option<Batch>> {
        let state = self.state.lock().expect("subscriber lock");
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, super::CHECKPOINT_TIMEOUT, |state| {
                !state.closed && state.response.is_none()
            })
            .expect("subscriber lock");
        if state.closed {
            return Ok(None);
        }
        let batch = state
            .response
            .take()
            .ok_or_else(|| anyhow::anyhow!("session did not respond to the subscription"))?;
        Ok(Some(batch))
    }

    fn wait_for_change(&self) -> bool {
        let state = self.state.lock().expect("subscriber lock");
        let state = self
            .ready
            .wait_while(state, |state| !state.closed && !state.update_ready)
            .expect("subscriber lock");
        !state.closed
    }
}

pub(super) fn serve_subscription(
    mut reader: BufReader<UnixStream>,
    incoming: &Sender<Message>,
    after: Option<Cursor>,
) -> Result<()> {
    let id = super::new_id();
    let mut writer = reader.get_ref().try_clone()?;
    let close = writer.try_clone()?;
    reader.get_ref().set_read_timeout(None)?;
    let subscriber = Arc::new(Subscriber::default());
    incoming
        .send(Message::Subscribe {
            id: id.clone(),
            after,
            subscriber: subscriber.clone(),
        })
        .map_err(|_| anyhow::anyhow!("session is closed"))?;
    let observer = incoming.clone();
    let watched = subscriber.clone();
    thread::spawn(move || {
        let _ = reader.read(&mut [0]);
        watched.close();
        let _ = close.shutdown(Shutdown::Both);
        let _ = observer.send(Message::Unsubscribe(id));
    });
    let result = (|| {
        while let Some(batch) = subscriber.receive()? {
            if batch.is_empty() && !subscriber.wait_for_change() {
                break;
            }
            let after = batch.write(&mut writer)?;
            incoming
                .send(Message::ReadStream {
                    after,
                    subscriber: subscriber.clone(),
                })
                .map_err(|_| anyhow::anyhow!("session is closed"))?;
        }
        Ok(())
    })();
    let _ = writer.shutdown(Shutdown::Both);
    result
}

type OutputKey = (OutputOwner, usize);

#[derive(Default)]
pub(super) struct OutputCache {
    entries: VecDeque<(OutputKey, Vec<u8>)>,
    bytes: usize,
    spill: Option<(OutputKey, SpilledOutput)>,
}

impl OutputCache {
    fn chunk(&mut self, key: &OutputKey, offset: usize) -> Option<Result<OutputChunk, Fault>> {
        if let Some((_, entry)) = self.spill.as_mut().filter(|(entry, _)| entry == key) {
            return Some(entry.chunk(offset));
        }
        let index = self.entries.iter().position(|(entry, _)| entry == key)?;
        let entry = self.entries.remove(index).expect("known cache entry");
        let chunk = output_chunk(&entry.1, offset);
        self.entries.push_back(entry);
        Some(chunk)
    }

    fn add(
        &mut self,
        key: OutputKey,
        output: &Output,
        offset: usize,
    ) -> Result<OutputChunk, Fault> {
        let mut encoded = EncodedOutput::Memory(Vec::new());
        serde_json::to_writer(&mut encoded, output).map_err(anyhow::Error::from)?;
        let bytes = match encoded {
            EncodedOutput::Memory(bytes) => bytes,
            EncodedOutput::Spill(mut entry) => {
                let chunk = entry.chunk(offset);
                self.spill = Some((key, entry));
                return chunk;
            }
        };
        while self.bytes + bytes.len() > MAX_CACHE_BYTES || self.entries.len() >= MAX_CACHE_ENTRIES
        {
            let (_, entry) = self
                .entries
                .pop_front()
                .expect("output cache exceeds a limit");
            self.bytes -= entry.len();
        }
        self.bytes += bytes.len();
        let chunk = output_chunk(&bytes, offset);
        self.entries.push_back((key, bytes));
        chunk
    }
}

enum EncodedOutput {
    Memory(Vec<u8>),
    Spill(SpilledOutput),
}

struct SpilledOutput {
    file: File,
    total: usize,
}

impl SpilledOutput {
    fn chunk(&mut self, offset: usize) -> Result<OutputChunk, Fault> {
        let count = chunk_size(self.total, offset)?;
        let mut piece = vec![0; count];
        self.file
            .seek(SeekFrom::Start(offset as u64))
            .map_err(anyhow::Error::from)?;
        self.file
            .read_exact(&mut piece)
            .map_err(anyhow::Error::from)?;
        Ok(OutputChunk {
            offset,
            total: self.total,
            data: STANDARD.encode(piece),
        })
    }
}

impl Write for EncodedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Memory(buffer) if bytes.len() <= MAX_CACHE_BYTES - buffer.len() => {
                buffer.write(bytes)
            }
            Self::Memory(buffer) => {
                let mut file = tempfile::tempfile()?;
                file.write_all(buffer)?;
                let count = file.write(bytes)?;
                *self = Self::Spill(SpilledOutput {
                    file,
                    total: buffer.len() + count,
                });
                Ok(count)
            }
            Self::Spill(entry) => {
                let count = entry.file.write(bytes)?;
                entry.total += count;
                Ok(count)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Memory(_) => Ok(()),
            Self::Spill(entry) => entry.file.flush(),
        }
    }
}

fn chunk_size(total: usize, offset: usize) -> Result<usize, Fault> {
    let count = total.saturating_sub(offset).min(OUTPUT_CHUNK_BYTES);
    if count == 0 {
        return Err(Fault::invalid("output offset is out of range"));
    }
    Ok(count)
}

fn output_chunk(bytes: &[u8], offset: usize) -> Result<OutputChunk, Fault> {
    let end = offset + chunk_size(bytes.len(), offset)?;
    let piece = &bytes[offset..end];
    Ok(OutputChunk {
        offset,
        total: bytes.len(),
        data: STANDARD.encode(piece),
    })
}

impl Session {
    pub(super) fn subscribe(
        &mut self,
        id: String,
        after: Option<Cursor>,
        subscriber: Arc<Subscriber>,
    ) -> Batch {
        let initial = match after {
            Some(after)
                if after.session == self.config.id
                    && self.replay.contains(after.sequence, self.sequence) =>
            {
                Batch::Resumed(after)
            }
            _ => self.projection_batch(),
        };
        self.replay.subscribers.insert(id, subscriber);
        initial
    }

    pub(super) fn read_stream(&self, after: u64) -> Batch {
        if self.replay.contains(after, self.sequence) {
            self.replay.batch(after)
        } else {
            self.projection_batch()
        }
    }

    fn projection_batch(&self) -> Batch {
        Batch::Projection(Box::new(Projection {
            cursor: self.cursor(),
            state: self.state(),
            cells: self
                .notebook
                .cells
                .iter()
                .map(|cell| self.cell_state(cell))
                .collect(),
            runs: self
                .order
                .iter()
                .map(|id| self.run_state(&self.runs[id]))
                .collect(),
        }))
    }

    pub(super) fn cursor(&self) -> Cursor {
        Cursor {
            session: self.config.id.clone(),
            sequence: self.sequence,
        }
    }

    pub(super) fn state(&self) -> SessionState {
        let session_dirty = self.revision != self.saved;
        let mut drive = self.drive.clone().map(|mut meta| {
            if meta.state == crate::drive::DriveSyncState::Synced && session_dirty {
                meta.state = crate::drive::DriveSyncState::Dirty;
            }
            meta
        });
        if let Some(path) = self.config.path.as_deref()
            && let Ok(Some(manifest)) = crate::drive::load_manifest(path)
            && drive
                .as_ref()
                .is_none_or(|cached| cached.file_id != manifest.file_id)
        {
            drive = Some(crate::drive::status_for_manifest_with_hash(
                &manifest,
                self.file_hash.as_deref(),
                session_dirty,
            ));
        }
        SessionState {
            path: self.config.path.clone(),
            lifetime: self.config.lifetime,
            python: self.config.python.clone(),
            revision: self.revision,
            saved_revision: self.saved,
            active: self.active.clone(),
            pending: self.pending.iter().cloned().collect(),
            pause: self.current_pause(),
            drafts: self.draft_ids(),
            editor_count: self.editors.len(),
            recovery_available: self.recovery.is_some(),
            recovered_drafts: self.recovered_drafts.clone(),
            unknown_runs: self.unknown_runs.clone(),
            stdin_prompt: self.stdin_prompt.clone(),
            kernel_pid: self.kernel_pid,
            kernel_rss_bytes: self.kernel_rss_bytes,
            python_version: self.python_version.clone(),
            vars_generation: self.vars_generation,
            backend: self.backend.clone(),
            drive,
            draft_generation: self.draft_generation,
            kernel_generation: self.kernel_generation,
            drive_sync_in_flight: self.drive_sync_in_flight,
            drive_sync_operation_id: self.drive_sync_operation_id.clone(),
            last_drive_pull_outcome: self.last_drive_pull_outcome.clone(),
        }
    }

    pub(super) fn cell_generation(&self, id: &str) -> u64 {
        self.cell_output_generations
            .get(id)
            .copied()
            .unwrap_or(self.loaded_output_generation)
    }

    pub(super) fn cell_state(&self, cell: &StoredCell) -> CellState {
        let result = self.results.get(&cell.id).copied();
        CellState {
            id: cell.id.clone(),
            kind: cell.kind,
            source: cell.source.clone(),
            revision: self.revisions[&cell.id],
            outputs: self.cell_output_range(cell),
            result_revision: result.or_else(|| cell.result_revision()),
            result_actor: cell.result_actor(),
            previous_session: result.is_none()
                && (!cell.outputs.is_empty() || cell.result_revision().is_some()),
            exec_count: cell.exec_count(),
            exec_ms: cell.exec_ms(),
            collapsed: cell.collapsed(),
            output_collapsed: cell.output_collapsed(),
            sql_connection: cell.sql_connection(),
            sql_into: cell.sql_into(),
            cell_view: cell.cell_view(),
        }
    }

    fn cell_output_range(&self, cell: &StoredCell) -> OutputRange {
        OutputRange {
            owner: OutputOwner::Cell {
                id: cell.id.clone(),
                generation: self.cell_generation(&cell.id),
            },
            count: cell.outputs.len(),
        }
    }

    pub(super) fn run_state(&self, run: &Run) -> RunState {
        RunState {
            id: run.id.clone(),
            cell: run.cell.clone(),
            revision: run.revision,
            source: run.source.clone(),
            actor: Actor {
                id: run.actor.clone(),
                kind: self.run_actor_kinds[&run.id],
            },
            started: run.started,
            outcome: run.outcome,
            outputs: Self::run_output_range(run),
            duration_ms: run.duration_ms,
            kernel_generation: self.run_kernel_generations.get(&run.id).copied(),
        }
    }

    pub(super) fn run_reply(&self, id: &str) -> Result<Reply, Fault> {
        let run = self.get_run(id)?;
        let pause = self.pause_for_run(run);
        Ok(Reply::RunState {
            run: RunStatus {
                id: run.id.clone(),
                cell: run.cell.clone(),
                revision: run.revision,
                actor: run.actor.clone(),
                started: run.started,
                outcome: run.outcome,
                outputs: Self::run_output_range(run),
            },
            pause,
        })
    }

    pub(super) fn pause_for_run(&self, run: &Run) -> Option<Pause> {
        self.current_pause()
            .filter(|pause| run.outcome.is_none() || pause.run == run.id)
    }

    pub(super) fn run_preview(&self, id: &str) -> Result<Reply, Fault> {
        let run = self.get_run(id)?;
        Ok(Reply::RunPreview {
            count: run.outputs.len(),
            outputs: run_output_previews(&run.outputs),
        })
    }

    pub(super) fn notebook_previews(&self) -> Vec<CellPreview> {
        let mut remaining = MAX_NOTEBOOK_PREVIEW_OUTPUTS;
        let mut previews = Vec::new();
        for cell in &self.notebook.cells {
            if remaining == 0 {
                break;
            }
            if cell.outputs.is_empty() {
                continue;
            }
            let outputs = preview_outputs(&cell.outputs, remaining.min(MAX_PREVIEW_OUTPUTS));
            remaining -= outputs.len();
            previews.push(CellPreview {
                owner: self.cell_output_range(cell).owner,
                outputs,
            });
        }
        previews
    }

    pub(super) fn run_output_range(run: &Run) -> OutputRange {
        OutputRange {
            owner: OutputOwner::Run { id: run.id.clone() },
            count: run.outputs.len(),
        }
    }

    pub(super) fn output_range(&self, target: &OutputTarget) -> Result<OutputRange, Fault> {
        match target {
            OutputTarget::Cell { id } => self
                .notebook
                .cells
                .iter()
                .find(|cell| &cell.id == id)
                .map(|cell| self.cell_output_range(cell))
                .ok_or_else(|| Fault::missing("cell not found")),
            OutputTarget::Run { id } => self.get_run(id).map(Self::run_output_range),
        }
    }

    pub(super) fn fetch_output(
        &mut self,
        owner: OutputOwner,
        index: usize,
        offset: usize,
    ) -> Result<OutputChunk, Fault> {
        if let OutputOwner::Cell { id, generation } = &owner
            && (*generation != self.cell_generation(id) || !self.revisions.contains_key(id))
        {
            return Err(Fault::missing("output reference is no longer available"));
        }
        let key = (owner, index);
        if let Some(chunk) = self.output_cache.chunk(&key, offset) {
            return chunk;
        }
        let outputs = match &key.0 {
            OutputOwner::Run { id } => self.runs.get(id).map(|run| &run.outputs),
            OutputOwner::Cell { id, .. } => self
                .notebook
                .cells
                .iter()
                .find(|cell| &cell.id == id)
                .map(|cell| &cell.outputs),
        };
        let output = outputs
            .and_then(|outputs| outputs.get(index))
            .ok_or_else(|| Fault::missing("output reference is no longer available"))?;
        self.output_cache.add(key, output, offset)
    }
}

pub(super) fn run_output_previews(outputs: &[Output]) -> Vec<OutputPreview> {
    preview_outputs(outputs, MAX_PREVIEW_OUTPUTS)
}

fn preview_outputs(outputs: &[Output], limit: usize) -> Vec<OutputPreview> {
    outputs
        .iter()
        .take(limit)
        .map(|output| {
            let oversized = output
                .text
                .as_ref()
                .is_some_and(|text| text.len() >= MAX_PREVIEW_BYTES)
                || output
                    .data
                    .values()
                    .any(|text| text.len() >= MAX_PREVIEW_BYTES);
            if !oversized && client::encoded_size(output, MAX_PREVIEW_BYTES).is_ok() {
                return OutputPreview::Complete {
                    output: output.clone(),
                };
            }
            let text = output
                .text
                .as_deref()
                .or_else(|| output.data.get("text/plain").map(String::as_str))
                .unwrap_or_default();
            let end = text.floor_char_boundary(MAX_PREVIEW_TEXT_BYTES);
            OutputPreview::Reference {
                text: text[..end].into(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn disconnect_cancels_a_subscription_waiting_for_the_actor() -> Result<()> {
        let (client, server) = UnixStream::pair()?;
        let (actor, requests) = mpsc::channel();
        let (finished, completion) = mpsc::channel();
        thread::spawn(move || {
            let _ = finished.send(serve_subscription(BufReader::new(server), &actor, None));
        });
        let deadline = Duration::from_secs(2);
        let Message::Subscribe { id, .. } = requests.recv_timeout(deadline)? else {
            anyhow::bail!("expected subscription registration");
        };
        drop(client);
        assert!(
            matches!(requests.recv_timeout(deadline)?, Message::Unsubscribe(closed) if closed == id)
        );
        completion.recv_timeout(deadline)??;
        Ok(())
    }

    #[test]
    fn projection_can_exceed_the_single_message_limit() -> Result<()> {
        let cursor = Cursor {
            session: "session".into(),
            sequence: 17,
        };
        let source_bytes = 64 * 1024 * 1024 + 4;
        let projection = Projection {
            cursor: cursor.clone(),
            state: SessionState {
                path: None,
                lifetime: Lifetime::Editor,
                python: "/usr/bin/python3".into(),
                revision: 1,
                saved_revision: 1,
                active: None,
                pending: vec![],
                pause: None,
                drafts: vec![],
                editor_count: 1,
                recovery_available: false,
                recovered_drafts: vec![],
                unknown_runs: vec![],
                stdin_prompt: None,
                kernel_pid: None,
                kernel_rss_bytes: None,
                python_version: None,
                vars_generation: 0,
                backend: crate::colab::KernelBackend::Local,
                drive: None,
                draft_generation: 0,
                kernel_generation: 0,
                drive_sync_in_flight: false,
                drive_sync_operation_id: None,
                last_drive_pull_outcome: None,
            },
            cells: vec![CellState {
                id: "cell".into(),
                kind: CellKind::Code,
                source: "🐈".repeat(source_bytes / 4),
                revision: 1,
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "cell".into(),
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
            }],
            runs: vec![],
        };
        let (reader, mut writer) = UnixStream::pair()?;
        let writing = thread::spawn(move || {
            let next = projection.cursor.clone();
            assert_eq!(
                Batch::Projection(Box::new(projection)).write(&mut writer)?,
                next.sequence
            );
            Batch::Resumed(next).write(&mut writer)
        });
        let mut reading = client::SessionSubscription::from_stream(reader);
        let Some(StreamFrame::Projection(projection)) = reading.recv()? else {
            anyhow::bail!("expected a complete projection");
        };
        assert_eq!(projection.cursor, cursor);
        assert_eq!(projection.cells[0].source.len(), source_bytes);
        assert_eq!(projection.cells[0].source.chars().next_back(), Some('🐈'));
        assert_eq!(reading.recv()?, Some(StreamFrame::Resumed(cursor.clone())));
        assert_eq!(
            writing.join().expect("projection writer thread")?,
            cursor.sequence
        );
        Ok(())
    }
}
