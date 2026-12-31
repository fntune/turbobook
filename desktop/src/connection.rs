use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use turbobook::{
    branches::{BranchInfo, BranchRequest},
    client::{Attachment, Client, SessionSubscription},
    hosting::SshConnection,
    protocol::{ActorKind, Cursor, Lifetime, Reply, Request, StreamFrame},
};

static NEXT_SUBSCRIPTION_EPOCH: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_subscription_epoch() -> u64 {
    NEXT_SUBSCRIPTION_EPOCH.fetch_add(1, Ordering::AcqRel)
}

#[derive(Debug)]
pub(crate) struct ReceivedFrame {
    pub frame: StreamFrame,
    pub reconnected: bool,
    pub subscription_epoch: u64,
}

impl ReceivedFrame {
    #[cfg(test)]
    pub(crate) fn new(frame: StreamFrame) -> Self {
        Self {
            frame,
            reconnected: false,
            subscription_epoch: next_subscription_epoch(),
        }
    }

    #[cfg(test)]
    pub(crate) fn reconnected(frame: StreamFrame) -> Self {
        Self {
            frame,
            reconnected: true,
            subscription_epoch: next_subscription_epoch(),
        }
    }

    #[cfg(test)]
    pub(crate) fn reconnected_at_epoch(frame: StreamFrame, subscription_epoch: u64) -> Self {
        Self {
            frame,
            reconnected: true,
            subscription_epoch,
        }
    }
}

pub(crate) struct Connection {
    client: Client,
    actor: String,
    attachment: Arc<Mutex<Option<Attachment>>>,
    reader: Arc<Mutex<Reader>>,
}

/// Captures the existing session `Client` and `Attachment` so a background task can
/// open a fresh subscription reader WITHOUT detaching or calling `attach_as` (keeping
/// the exact same editor `actor` identity and draft ownership).
pub(crate) struct FreshSubscriptionStarter {
    client: Client,
    attachment: Arc<Mutex<Option<Attachment>>>,
}

/// Validated fresh subscription reader whose first complete `StreamFrame::Projection`
/// has already been received. Dropping it without installing cleanly shuts down the
/// background reader thread so stale recoveries never leak sockets.
pub(crate) struct FreshSubscription {
    reader: Option<Arc<Mutex<Reader>>>,
    first_frame: Option<ReceivedFrame>,
    frames: Option<async_channel::Receiver<Result<ReceivedFrame>>>,
}

impl FreshSubscription {
    #[cfg(test)]
    pub(crate) fn for_test(
        first_frame: ReceivedFrame,
        frames: async_channel::Receiver<Result<ReceivedFrame>>,
    ) -> Self {
        Self {
            reader: None,
            first_frame: Some(first_frame),
            frames: Some(frames),
        }
    }

    #[cfg(test)]
    pub(crate) fn take_first_frame_for_test(&mut self) -> ReceivedFrame {
        self.first_frame
            .take()
            .expect("fresh subscription missing first frame")
    }

    #[cfg(test)]
    pub(crate) fn take_frames_for_test(
        &mut self,
    ) -> async_channel::Receiver<Result<ReceivedFrame>> {
        self.frames
            .take()
            .expect("fresh subscription missing frame receiver")
    }
}

impl Drop for FreshSubscription {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            close_reader(&reader);
        }
    }
}

struct Reader {
    socket: Option<UnixStream>,
    closed: bool,
}

fn close_reader(reader: &Mutex<Reader>) {
    let mut guard = reader.lock().expect("subscription reader lock");
    guard.closed = true;
    if let Some(socket) = guard.socket.take() {
        let _ = socket.shutdown(Shutdown::Both);
    }
}

impl FreshSubscriptionStarter {
    /// Subscribe fresh (`cursor = None`) using the EXISTING `actor` identity, read and
    /// validate the first complete `StreamFrame::Projection`, and only then spawn the
    /// steady-state reader thread. If any step fails before receiving the first complete
    /// `Projection`, the caller's existing subscription reader is NEVER retired.
    pub(crate) fn open(self) -> Result<FreshSubscription> {
        let subscription_epoch = next_subscription_epoch();
        let mut subscription = self.client.subscribe(None)?;
        let first_raw = match subscription.recv()? {
            Some(frame @ StreamFrame::Projection(_)) => frame,
            Some(_) => bail!("Fresh subscription did not start with a complete Projection."),
            None => bail!("Fresh subscription closed before delivering initial Projection."),
        };
        let mut cursor = None;
        let mut resumed = true;
        let first_frame =
            next_received_frame(first_raw, &mut cursor, &mut resumed, subscription_epoch);
        let reader = Arc::new(Mutex::new(Reader {
            socket: Some(subscription.shutdown_handle()?),
            closed: false,
        }));
        let (sender, receiver) = async_channel::bounded(64);
        let reader_task = reader.clone();
        let subscription_client = self.client;
        let attachment = self.attachment;
        thread::Builder::new()
            .name("notebook-subscription".into())
            .spawn(move || {
                receive(
                    subscription_client,
                    attachment,
                    subscription,
                    cursor,
                    resumed,
                    subscription_epoch,
                    &reader_task,
                    &sender,
                );
            })
            .context("start the fresh notebook subscription reader")?;
        Ok(FreshSubscription {
            reader: Some(reader),
            first_frame: Some(first_frame),
            frames: Some(receiver),
        })
    }
}

impl Connection {
    pub fn open(
        path: Option<&Path>,
        python: Option<&Path>,
    ) -> Result<(Self, async_channel::Receiver<Result<ReceivedFrame>>)> {
        let executable = std::env::current_exe()?;
        let helper = executable
            .parent()
            .filter(|parent| parent.ends_with("Contents/MacOS"))
            .and_then(|parent| parent.parent())
            .map(|contents| contents.join("Helpers/turbobook"));
        let client = Client::open_with_executable(
            path,
            Lifetime::Editor,
            python,
            helper.as_deref().unwrap_or(&executable),
        )?;
        Self::from_client(client)
    }

    pub fn open_remote(
        connection: &SshConnection,
        path: Option<&Path>,
        python: Option<&Path>,
        session: Option<&str>,
    ) -> Result<(Self, async_channel::Receiver<Result<ReceivedFrame>>)> {
        let client = match session {
            Some(id) => Client::connect_remote(connection, id)?,
            None => Client::open_remote(connection, path, python)?,
        };
        Self::from_client(client)
    }

    pub fn open_branch(
        branch: &BranchInfo,
        remote: Option<&SshConnection>,
    ) -> Result<(Self, async_channel::Receiver<Result<ReceivedFrame>>)> {
        let path = branch.path.as_deref().context("Missing branch path")?;
        let session = branch
            .session
            .as_deref()
            .context("Missing branch session")?;
        let client = match remote {
            Some(host) => Client::connect_remote(host, session)?,
            None => Client::for_notebook(path)?.context("No live session for this branch")?,
        };
        // Restore can replace the session without changing the private notebook path.
        // Verify a replacement before attaching the editor or forwarding a pending draft.
        if client.id() != session {
            let result = request(
                &client,
                Request::AtNotebook {
                    path: path.to_owned(),
                    expected_session: Some(client.id().to_owned()),
                    request: Box::new(Request::Branch {
                        action: BranchRequest::ListBranches,
                    }),
                },
            )?;
            ensure!(
                matches!(result, Reply::Branch(state) if state.current == branch.id),
                "The replacement session belongs to another notebook."
            );
        }
        Self::from_client(client)
    }

    pub(crate) fn from_client(
        client: Client,
    ) -> Result<(Self, async_channel::Receiver<Result<ReceivedFrame>>)> {
        let attachment = client.attach_as(ActorKind::Mac)?;
        let actor = attachment.id().to_owned();
        let client = client.named(actor.clone());
        let attachment = Arc::new(Mutex::new(Some(attachment)));
        let subscription_epoch = next_subscription_epoch();
        let subscription = client.subscribe(None)?;
        let reader = Arc::new(Mutex::new(Reader {
            socket: Some(subscription.shutdown_handle()?),
            closed: false,
        }));
        let (sender, receiver) = async_channel::bounded(64);
        let reader_task = reader.clone();
        let subscription_client = client.clone();
        let attachment_task = attachment.clone();
        thread::Builder::new()
            .name("notebook-subscription".into())
            .spawn(move || {
                receive(
                    subscription_client,
                    attachment_task,
                    subscription,
                    None,
                    false,
                    subscription_epoch,
                    &reader_task,
                    &sender,
                );
            })
            .context("start the notebook subscription reader")?;
        Ok((
            Self {
                client,
                actor,
                attachment,
                reader,
            },
            receiver,
        ))
    }

    pub(crate) fn fresh_subscription_starter(&self) -> FreshSubscriptionStarter {
        FreshSubscriptionStarter {
            client: self.client.clone(),
            attachment: Arc::clone(&self.attachment),
        }
    }

    #[cfg(test)]
    pub(crate) fn open_fresh_subscription(&self) -> Result<FreshSubscription> {
        self.fresh_subscription_starter().open()
    }

    /// Replace ONLY the subscription reader handle on this connection, cleanly retiring
    /// the previous subscription socket while keeping the existing `Attachment`, `actor`
    /// identity, and `Client` completely intact.
    pub(crate) fn install_fresh_subscription(
        &mut self,
        mut fresh: FreshSubscription,
    ) -> (
        ReceivedFrame,
        async_channel::Receiver<Result<ReceivedFrame>>,
    ) {
        if let Some(next_reader) = fresh.reader.take() {
            let old_reader = std::mem::replace(&mut self.reader, next_reader);
            close_reader(&old_reader);
        }
        (
            fresh
                .first_frame
                .take()
                .expect("fresh subscription missing first Projection"),
            fresh
                .frames
                .take()
                .expect("fresh subscription missing frame receiver"),
        )
    }

    pub fn client(&self) -> Client {
        self.client.clone()
    }

    pub fn session_id(&self) -> &str {
        self.client.id()
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        close_reader(&self.reader);
        if let Ok(mut guard) = self.attachment.lock() {
            drop(guard.take());
        }
    }
}

const RECONNECT_BURST_LIMIT: usize = 3;
const RECONNECT_BURST_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

struct ReconnectLimiter {
    recent: std::collections::VecDeque<std::time::Instant>,
}

impl ReconnectLimiter {
    fn new() -> Self {
        Self {
            recent: std::collections::VecDeque::new(),
        }
    }

    fn allow(&mut self, now: std::time::Instant) -> bool {
        while let Some(&oldest) = self.recent.front() {
            if now.saturating_duration_since(oldest) >= RECONNECT_BURST_WINDOW {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        if self.recent.len() >= RECONNECT_BURST_LIMIT {
            return false;
        }
        self.recent.push_back(now);
        true
    }
}

fn next_received_frame(
    frame: StreamFrame,
    cursor: &mut Option<Cursor>,
    resumed: &mut bool,
    subscription_epoch: u64,
) -> ReceivedFrame {
    let reconnected = *resumed;
    match &frame {
        StreamFrame::Projection(projection) => {
            *cursor = Some(projection.cursor.clone());
            *resumed = false;
        }
        StreamFrame::Change(change) => {
            *cursor = Some(change.cursor.clone());
            *resumed = false;
        }
        StreamFrame::Resumed(_) => {
            *resumed = false;
        }
    }
    ReceivedFrame {
        frame,
        reconnected,
        subscription_epoch,
    }
}

#[allow(clippy::too_many_arguments)]
fn receive(
    client: Client,
    attachment: Arc<Mutex<Option<Attachment>>>,
    mut subscription: SessionSubscription,
    mut cursor: Option<Cursor>,
    mut resumed: bool,
    mut subscription_epoch: u64,
    reader: &Mutex<Reader>,
    sender: &async_channel::Sender<Result<ReceivedFrame>>,
) {
    let mut limiter = ReconnectLimiter::new();
    loop {
        let failure = match subscription.recv() {
            Ok(Some(frame)) => {
                if reader.lock().expect("subscription reader lock").closed {
                    return;
                }
                let received =
                    next_received_frame(frame, &mut cursor, &mut resumed, subscription_epoch);
                if sender.send_blocking(Ok(received)).is_err() {
                    return;
                }
                continue;
            }
            Ok(None) => anyhow!("The session closed its connection."),
            Err(error) => error,
        };
        if reader.lock().expect("subscription reader lock").closed {
            return;
        }
        if resumed || !limiter.allow(std::time::Instant::now()) {
            let _ = sender.send_blocking(Err(failure));
            return;
        }
        let reconnect_epoch = next_subscription_epoch();
        let reconnect = || -> Result<_> {
            if client.remote_connection().is_some() {
                if reader.lock().expect("subscription reader lock").closed {
                    bail!("subscription reader closed");
                }
                let mut attach_guard = attachment.lock().expect("attachment lock");
                drop(attach_guard.take());
                // Give the server time to observe EOF on the previous editor channel.
                for attempt in 0..3 {
                    if reader.lock().expect("subscription reader lock").closed {
                        bail!("subscription reader closed");
                    }
                    match client.reattach_as(ActorKind::Mac) {
                        Ok(next) => {
                            if reader.lock().expect("subscription reader lock").closed {
                                return Err(anyhow!("subscription reader closed"));
                            }
                            *attach_guard = Some(next);
                            break;
                        }
                        Err(error) if attempt == 2 => return Err(error),
                        Err(_) => thread::sleep(std::time::Duration::from_millis(100)),
                    }
                }
            }
            if reader.lock().expect("subscription reader lock").closed {
                bail!("subscription reader closed");
            }
            let next = client.subscribe(cursor.clone())?;
            Ok((next.shutdown_handle()?, next))
        };
        match reconnect() {
            Ok((socket, next)) => {
                let mut reader = reader.lock().expect("subscription reader lock");
                if reader.closed {
                    return;
                }
                reader.socket = Some(socket);
                subscription = next;
                subscription_epoch = reconnect_epoch;
                resumed = true;
            }
            Err(error) => {
                if reader.lock().expect("subscription reader lock").closed {
                    return;
                }
                let _ = sender.send_blocking(Err(error.context(failure)));
                return;
            }
        }
    }
}

pub(crate) fn request(client: &Client, request: Request) -> Result<Reply> {
    client.call(request)?.checked()
}

pub(crate) fn explain(action: turbobook::feedback::Action, error: &anyhow::Error) -> String {
    eprintln!("Turbobook: {error:#}");
    action.message(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_limiter_blocks_rapid_loops_but_allows_spaced_recoveries() {
        let mut limiter = ReconnectLimiter::new();
        let t0 = std::time::Instant::now();
        assert!(limiter.allow(t0));
        assert!(limiter.allow(t0 + std::time::Duration::from_millis(100)));
        assert!(limiter.allow(t0 + std::time::Duration::from_millis(200)));
        assert!(!limiter.allow(t0 + std::time::Duration::from_millis(300)));
        assert!(limiter.allow(t0 + RECONNECT_BURST_WINDOW + std::time::Duration::from_millis(10)));
    }

    #[test]
    fn next_received_frame_tags_only_first_frame_after_reconnect() {
        use std::path::PathBuf;
        use turbobook::protocol::{Projection, SessionState};

        let make_projection = |seq: u64| {
            StreamFrame::Projection(Box::new(Projection {
                cursor: Cursor {
                    session: "sess-1".into(),
                    sequence: seq,
                },
                state: SessionState {
                    path: None,
                    python: PathBuf::from("python3"),
                    lifetime: Lifetime::Editor,
                    revision: 1,
                    saved_revision: 1,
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
                },
                cells: Vec::new(),
                runs: Vec::new(),
            }))
        };

        let mut cursor = None;
        let mut resumed = false;

        // 1. Initial connect snapshot is NOT marked reconnected.
        let initial = next_received_frame(make_projection(1), &mut cursor, &mut resumed, 10);
        assert!(!initial.reconnected);
        assert_eq!(initial.subscription_epoch, 10);
        assert_eq!(cursor.as_ref().map(|c| c.sequence), Some(1));

        // 2. Ordinary mid-stream snapshot is NOT marked reconnected.
        let ordinary = next_received_frame(make_projection(2), &mut cursor, &mut resumed, 10);
        assert!(!ordinary.reconnected);
        assert_eq!(ordinary.subscription_epoch, 10);
        assert_eq!(cursor.as_ref().map(|c| c.sequence), Some(2));

        // 3. Automatic subscription reconnect delivering a full snapshot IS tagged
        //    `reconnected = true` on that first frame, carries the new epoch, and clears `resumed`.
        resumed = true;
        let after_reconnect =
            next_received_frame(make_projection(5), &mut cursor, &mut resumed, 11);
        assert!(after_reconnect.reconnected);
        assert_eq!(after_reconnect.subscription_epoch, 11);
        assert!(!resumed);
        assert_eq!(cursor.as_ref().map(|c| c.sequence), Some(5));

        let subsequent = next_received_frame(make_projection(6), &mut cursor, &mut resumed, 11);
        assert!(!subsequent.reconnected);
        assert_eq!(subsequent.subscription_epoch, 11);
        assert_eq!(cursor.as_ref().map(|c| c.sequence), Some(6));
    }

    #[test]
    fn open_fresh_subscription_keeps_actor_attachment_and_leaves_old_reader_intact_on_failure() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::sync::atomic::AtomicUsize;
        use turbobook::protocol::{Projection, SessionState};

        let dir = tempfile::tempdir().unwrap();
        let session_id = "0123456789abcdef0123456789abcdef";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();

        let attach_count = Arc::new(AtomicUsize::new(0));
        let subscribe_count = Arc::new(AtomicUsize::new(0));
        let subscribe_actors = Arc::new(Mutex::new(Vec::<String>::new()));
        let (old_stream_tx, old_stream_rx) = std::sync::mpsc::channel::<String>();
        let old_stream_rx = Arc::new(Mutex::new(Some(old_stream_rx)));

        let attach_count_srv = Arc::clone(&attach_count);
        let subscribe_count_srv = Arc::clone(&subscribe_count);
        let subscribe_actors_srv = Arc::clone(&subscribe_actors);
        let old_stream_rx_srv = Arc::clone(&old_stream_rx);

        let make_projection = |seq: u64| {
            StreamFrame::Projection(Box::new(Projection {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: seq,
                },
                state: SessionState {
                    path: None,
                    python: PathBuf::from("python3"),
                    lifetime: Lifetime::Editor,
                    revision: seq,
                    saved_revision: 1,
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
                },
                cells: Vec::new(),
                runs: Vec::new(),
            }))
        };

        let server = thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { break };
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let env: serde_json::Value = serde_json::from_str(&line).unwrap();
                let actor = env["actor"].as_str().unwrap_or_default().to_owned();
                let req_kind = env["request"]["command"]
                    .as_str()
                    .or_else(|| env["request"].as_str())
                    .unwrap_or_default();
                let mut stream = reader.into_inner();
                match req_kind {
                    "attach_as" => {
                        attach_count_srv.fetch_add(1, Ordering::SeqCst);
                        let reply = serde_json::to_string(&Reply::Ok).unwrap();
                        writeln!(stream, "{reply}").unwrap();
                        stream.flush().unwrap();
                        // Hold attachment socket open until server thread ends.
                        keep_alive.push(stream);
                    }
                    "subscribe" => {
                        let n = subscribe_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        subscribe_actors_srv.lock().unwrap().push(actor);
                        match n {
                            1 => {
                                // Initial subscription: send Projection(seq=1), then wait on channel
                                // to send a Change(seq=2) AFTER a failed fresh-subscription attempt.
                                let proj = serde_json::to_string(&make_projection(1)).unwrap();
                                writeln!(stream, "{proj}").unwrap();
                                stream.flush().unwrap();
                                let rx = old_stream_rx_srv.lock().unwrap().take().unwrap();
                                thread::spawn(move || {
                                    while let Ok(msg) = rx.recv() {
                                        if writeln!(stream, "{msg}").is_err() {
                                            break;
                                        }
                                        let _ = stream.flush();
                                    }
                                });
                            }
                            2 => {
                                // Second subscribe (attempt #1 of open_fresh_subscription):
                                // close immediately BEFORE sending a Projection -> MUST fail
                                // without retiring reader #1!
                                drop(stream);
                            }
                            3 => {
                                // Third subscribe (attempt #2 of open_fresh_subscription):
                                // send a complete Projection(seq=5), then stay open!
                                let proj = serde_json::to_string(&make_projection(5)).unwrap();
                                writeln!(stream, "{proj}").unwrap();
                                stream.flush().unwrap();
                                keep_alive.push(stream);
                            }
                            _ => break,
                        }
                    }
                    "stop" => {
                        let reply = serde_json::to_string(&Reply::Ok).unwrap();
                        let _ = writeln!(stream, "{reply}");
                        let _ = stream.flush();
                        break;
                    }
                    _ => {
                        let reply = serde_json::to_string(&Reply::Ok).unwrap();
                        let _ = writeln!(stream, "{reply}");
                        let _ = stream.flush();
                    }
                }
            }
            drop(keep_alive);
        });

        let client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let (mut conn, old_frames) = Connection::from_client(client).unwrap();
        let original_actor = conn.actor().to_owned();
        assert_eq!(attach_count.load(Ordering::SeqCst), 1);

        // Initial projection arrives on reader #1.
        let first = old_frames.recv_blocking().unwrap().unwrap();
        assert!(!first.reconnected);
        assert!(matches!(first.frame, StreamFrame::Projection(ref p) if p.cursor.sequence == 1));

        // Failed fresh subscription MUST NOT call attach_as and MUST leave reader #1 alive!
        let failed = conn.open_fresh_subscription();
        assert!(failed.is_err());
        assert_eq!(attach_count.load(Ordering::SeqCst), 1);
        assert_eq!(conn.actor(), original_actor);

        // Reader #1 MUST STILL deliver subsequent frames undisturbed!
        let change_json = serde_json::to_string(&StreamFrame::Change(Box::new(
            turbobook::protocol::SessionChange {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 2,
                },
                kind: "noop".into(),
                actor: None,
                state: None,
                cell: None,
                run: None,
                edit: None,
            },
        )))
        .unwrap();
        old_stream_tx.send(change_json).unwrap();
        let still_alive = old_frames.recv_blocking().unwrap().unwrap();
        assert!(matches!(still_alive.frame, StreamFrame::Change(ref c) if c.cursor.sequence == 2));

        // Successful fresh subscription validates first Projection(seq=5), keeps EXACT same actor
        // with ZERO additional AttachAs calls, and swaps ONLY the reader!
        let fresh = conn.open_fresh_subscription().unwrap();
        assert_eq!(attach_count.load(Ordering::SeqCst), 1);
        assert_eq!(conn.actor(), original_actor);
        let (first_fresh, _new_frames) = conn.install_fresh_subscription(fresh);
        assert!(first_fresh.reconnected);
        assert!(first_fresh.subscription_epoch > first.subscription_epoch);
        assert!(
            matches!(first_fresh.frame, StreamFrame::Projection(ref p) if p.cursor.sequence == 5)
        );
        assert_eq!(conn.actor(), original_actor);

        // Every subscribe call used the exact same actor ID.
        let actors = subscribe_actors.lock().unwrap().clone();
        assert_eq!(
            actors,
            vec![
                original_actor.clone(),
                original_actor.clone(),
                original_actor
            ]
        );

        let _ = conn.client().call(Request::Stop { force: true });
        drop(old_stream_tx);
        drop(conn);
        let _ = server.join();
    }
}
