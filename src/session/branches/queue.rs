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

    /// Release the in-memory OS lease file immediately WITHOUT acquiring `queue.lock` so
    /// `Request::Stop` never blocks on queue maintenance before replying `Reply::Ok`.
    pub(in crate::session) fn release_lease_nonblocking(&mut self) {
        if !self.enabled {
            return;
        }
        let had_lease = self.lease.take().is_some();
        let was_waiting = std::mem::replace(&mut self.waiting, false);
        if had_lease || was_waiting {
            self.queue_cleanup_pending = true;
        }
    }

    /// Perform blocking `queue.lock` maintenance AFTER `Request::Stop` has replied (inside
    /// `finish_shutdown()`).
    pub(in crate::session) fn cleanup_queue_for_shutdown(&mut self, config: &Config) -> Result<()> {
        if !self.enabled || (!self.queue_cleanup_pending && self.lease.is_none()) {
            return Ok(());
        }
        self.waiting = false;
        drop(self.lease.take());
        let path = self.dir.join(format!("{}.lease", config.id));
        let _lock = storage::lock_guard(&self.dir.join("queue.lock"))?;
        let queue = self.queue()?;
        storage::remove(&path)?;
        storage::write_json(&self.dir.join("queue.json"), &queue)?;
        self.queue_cleanup_pending = false;
        Ok(())
    }

    pub(in crate::session) fn slot(&mut self, config: &Config, reserve: bool) -> Result<bool> {
        self.slot_with_deadline(config, reserve, None)
    }

    pub(in crate::session) fn slot_release_with_deadline(
        &mut self,
        config: &Config,
        deadline: Option<Instant>,
    ) -> Result<()> {
        self.slot_with_deadline(config, false, deadline).map(|_| ())
    }

    fn slot_with_deadline(
        &mut self,
        config: &Config,
        reserve: bool,
        deadline: Option<Instant>,
    ) -> Result<bool> {
        if !self.enabled || (!reserve && self.lease.is_none()) {
            return Ok(true);
        }
        let path = self.dir.join(format!("{}.lease", config.id));
        if !reserve {
            self.waiting = false;
            // Release on every exit, including queue I/O errors.
            drop(self.lease.take());
        }
        let lock_path = self.dir.join("queue.lock");
        let _lock = match deadline {
            Some(d) if !reserve => match storage::lock_guard_with_deadline(&lock_path, d) {
                Ok(lock) => lock,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::TimedOut) =>
                {
                    self.queue_cleanup_pending = true;
                    return Ok(true);
                }
                Err(error) => return Err(error),
            },
            Some(d) => storage::lock_guard_with_deadline(&lock_path, d)?,
            None => storage::lock_guard(&lock_path)?,
        };
        let mut queue = self.queue()?;
        let ticket = Ticket {
            session: config.id.clone(),
            branch: self.id.clone(),
        };
        if reserve {
            if self.lease.is_none() {
                let lease = storage::lock_guard(&path)?;
                queue.push(ticket.clone());
                storage::write_json(&self.dir.join("queue.json"), &queue)?;
                self.lease = Some(lease);
                self.queue_cleanup_pending = false;
            }
            self.waiting = queue.first() != Some(&ticket);
        } else {
            storage::remove(&path)?;
            storage::write_json(&self.dir.join("queue.json"), &queue)?;
            self.queue_cleanup_pending = false;
        }
        Ok(!self.waiting)
    }
}
