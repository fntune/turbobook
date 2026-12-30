use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use turbobook::{
    branches::{BranchInfo, BranchRequest},
    client::{Attachment, Client, SessionSubscription},
    hosting::SshConnection,
    protocol::{ActorKind, Lifetime, Reply, Request, StreamFrame},
};

pub(crate) struct Connection {
    client: Client,
    actor: String,
    reader: Arc<Mutex<Reader>>,
}

struct Reader {
    socket: Option<UnixStream>,
    closed: bool,
}

impl Connection {
    pub fn open(
        path: Option<&Path>,
        python: Option<&Path>,
    ) -> Result<(Self, async_channel::Receiver<Result<StreamFrame>>)> {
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
    ) -> Result<(Self, async_channel::Receiver<Result<StreamFrame>>)> {
        let client = match session {
            Some(id) => Client::connect_remote(connection, id)?,
            None => Client::open_remote(connection, path, python)?,
        };
        Self::from_client(client)
    }

    pub fn open_branch(
        branch: &BranchInfo,
        remote: Option<&SshConnection>,
    ) -> Result<(Self, async_channel::Receiver<Result<StreamFrame>>)> {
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
    ) -> Result<(Self, async_channel::Receiver<Result<StreamFrame>>)> {
        let attachment = client.attach_as(ActorKind::Mac)?;
        let actor = attachment.id().to_owned();
        let client = client.named(actor.clone());
        let subscription = client.subscribe(None)?;
        let reader = Arc::new(Mutex::new(Reader {
            socket: Some(subscription.shutdown_handle()?),
            closed: false,
        }));
        let (sender, receiver) = async_channel::bounded(64);
        let reader_task = reader.clone();
        let subscription_client = client.clone();
        thread::Builder::new()
            .name("notebook-subscription".into())
            .spawn(move || {
                receive(
                    subscription_client,
                    attachment,
                    subscription,
                    &reader_task,
                    &sender,
                );
            })
            .context("start the notebook subscription reader")?;
        Ok((
            Self {
                client,
                actor,
                reader,
            },
            receiver,
        ))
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
        let mut reader = self.reader.lock().expect("subscription reader lock");
        reader.closed = true;
        if let Some(socket) = reader.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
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

fn receive(
    client: Client,
    attachment: Attachment,
    mut subscription: SessionSubscription,
    reader: &Mutex<Reader>,
    sender: &async_channel::Sender<Result<StreamFrame>>,
) {
    let mut attachment = Some(attachment);
    let mut cursor = None;
    let mut resumed = false;
    let mut limiter = ReconnectLimiter::new();
    loop {
        let failure = match subscription.recv() {
            Ok(Some(frame)) => {
                match &frame {
                    StreamFrame::Projection(projection) => {
                        cursor = Some(projection.cursor.clone());
                        resumed = false;
                    }
                    StreamFrame::Change(change) => {
                        cursor = Some(change.cursor.clone());
                        resumed = false;
                    }
                    StreamFrame::Resumed(_) => {
                        resumed = false;
                    }
                }
                if sender.send_blocking(Ok(frame)).is_err() {
                    return;
                }
                continue;
            }
            Ok(None) => anyhow!("The session closed its connection."),
            Err(error) => error,
        };
        if resumed
            || reader.lock().expect("subscription reader lock").closed
            || !limiter.allow(std::time::Instant::now())
        {
            let _ = sender.send_blocking(Err(failure));
            return;
        }
        let mut reconnect = || -> Result<_> {
            if client.remote_connection().is_some() {
                drop(attachment.take());
                // Give the server time to observe EOF on the previous editor channel.
                for attempt in 0..3 {
                    match client.reattach_as(ActorKind::Mac) {
                        Ok(next) => {
                            attachment = Some(next);
                            break;
                        }
                        Err(error) if attempt == 2 => return Err(error),
                        Err(_) => thread::sleep(std::time::Duration::from_millis(100)),
                    }
                }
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
                resumed = true;
            }
            Err(error) => {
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
}
