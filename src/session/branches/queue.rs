//! Serialize runs across the live server processes in a family.
use super::*;

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub(super) struct Ticket {
    session: String,
    pub(super) branch: String,
}

impl Branch {
    pub(super) fn queue(&self) -> Result<Vec<Ticket>> {
        let queue: Vec<Ticket> =
            storage::read_optional(&self.dir.join("queue.json"))?.unwrap_or_default();
        let mut live = Vec::with_capacity(queue.len());
        for ticket in queue {
            ensure!(
                executions::valid_id(&ticket.session),
                "Invalid queue owner."
            );
            let path = self.dir.join(format!("{}.lease", ticket.session));
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            // A process exit releases the lock even if its socket is still on disk.
            match file.try_lock_shared() {
                Err(std::fs::TryLockError::WouldBlock) => live.push(ticket),
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
                Ok(()) => (),
            }
        }
        Ok(live)
    }

    pub(in crate::session) fn slot(&mut self, config: &Config, reserve: bool) -> Result<bool> {
        if !self.enabled || (!reserve && self.lease.is_none()) {
            return Ok(true);
        }
        let path = self.dir.join(format!("{}.lease", config.id));
        if !reserve {
            self.waiting = false;
            // Release on every exit, including queue I/O errors.
            drop(self.lease.take());
        }
        let _lock = storage::lock(&self.dir.join("queue.lock"))?;
        let mut queue = self.queue()?;
        let ticket = Ticket {
            session: config.id.clone(),
            branch: self.id.clone(),
        };
        if reserve {
            if self.lease.is_none() {
                let lease = storage::lock(&path)?;
                queue.push(ticket.clone());
                storage::write_json(&self.dir.join("queue.json"), &queue)?;
                self.lease = Some(lease);
            }
            self.waiting = queue.first() != Some(&ticket);
        } else {
            storage::remove(&path)?;
            storage::write_json(&self.dir.join("queue.json"), &queue)?;
        }
        Ok(!self.waiting)
    }
}
