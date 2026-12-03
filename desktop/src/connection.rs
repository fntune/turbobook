use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

use anyhow::{Context as _, Result, anyhow};
use turbobook::{
    client::{Client, SessionSubscription},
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
                receive(subscription_client, subscription, &reader_task, &sender);
                drop(attachment);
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

fn receive(
    client: Client,
    mut subscription: SessionSubscription,
    reader: &Mutex<Reader>,
    sender: &async_channel::Sender<Result<StreamFrame>>,
) {
    let mut cursor = None;
    let mut resumed = false;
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
                    StreamFrame::Resumed(_) => {}
                }
                if sender.send_blocking(Ok(frame)).is_err() {
                    return;
                }
                continue;
            }
            Ok(None) => anyhow!("The session closed its connection."),
            Err(error) => error,
        };
        if resumed || reader.lock().expect("subscription reader lock").closed {
            let _ = sender.send_blocking(Err(failure));
            return;
        }
        match client
            .subscribe(cursor.clone())
            .and_then(|next| Ok((next.shutdown_handle()?, next)))
        {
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
