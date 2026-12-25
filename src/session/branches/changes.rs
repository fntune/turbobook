//! Publish one invalidation after a catalog transaction, including on sibling sessions.
use super::*;
use crate::branches::CATALOG_CHANGED;
use std::io::Write;

pub(super) struct CatalogChange {
    peers: Vec<Peer>,
}

enum Peer {
    Notebook(PathBuf),
    Untitled(String),
}

impl Branch {
    fn family_id(&self) -> &str {
        self.dir
            .file_name()
            .unwrap()
            .to_str()
            .expect("validated family ID")
    }

    pub(super) fn catalog_changed(&mut self, family: &Family) {
        // Take the final membership while holding the transaction, but never contact
        // another process under a family or registry lock.
        let peers = family
            .nodes
            .iter()
            .filter(|node| node.info.id != self.id)
            .filter_map(|node| match &node.info.path {
                Some(path) => Some(Peer::Notebook(path.clone())),
                None => node.info.session.clone().map(Peer::Untitled),
            })
            .collect();
        self.changes = Some(CatalogChange { peers });
    }
}

impl Session {
    pub(in crate::session) fn receive_branch_change(&mut self, family: &str) -> Result<(), Fault> {
        if !self.branch.enabled || self.branch.family_id() != family {
            return Err(Fault::conflict(
                "This notebook belongs to a different branch family.",
            ));
        }
        // A peer notification is local only. Rebroadcasting it would create a loop.
        self.emit(CATALOG_CHANGED, None, None, None);
        Ok(())
    }

    pub(in crate::session) fn publish_branch_changes(&mut self) {
        let Some(change) = self.branch.changes.take() else {
            return;
        };
        self.emit(CATALOG_CHANGED, None, None, None);
        if change.peers.is_empty() {
            return;
        }
        let root = self.config.root.clone();
        let family = self.branch.family_id().to_owned();
        // Peers run on the same host, including when the desktop connects over SSH.
        // A closing peer can disappear at any time. On reconnect a full projection
        // already reloads the catalog. Keep delivery off the session's event loop.
        thread::spawn(move || {
            let message = client::encode(&Envelope {
                version: 1,
                actor: "branch-server".into(),
                request: Request::BranchCatalogChanged { family },
            })
            .expect("bounded branch notification");
            for peer in change.peers {
                let id = match peer {
                    Peer::Notebook(path) => {
                        let Ok(Some(id)) =
                            storage::read_optional::<String>(&client::binding(&root, &path))
                        else {
                            continue;
                        };
                        id
                    }
                    Peer::Untitled(id) => id,
                };
                // Keep the socket open until the peer accepts the message. Closing
                // immediately after the write can lose the notification on macOS.
                if executions::valid_id(&id)
                    && let Ok(mut socket) = UnixStream::connect(client::session_socket(&root, &id))
                    && socket
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .is_ok()
                    && socket.write_all(&message).is_ok()
                {
                    let _ = client::receive::<Reply>(&mut BufReader::new(socket));
                }
            }
        });
    }
}
