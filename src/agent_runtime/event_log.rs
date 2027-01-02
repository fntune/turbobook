//! Private filesystem primitives, event-log scanning, and turn socket helpers.
//!
//! Leaf module inside `agent_runtime` so `storage`, `recovery`, and `host`
//! depend strictly downward with no circular imports.

use super::{NotebookLink, TurnEvent, TurnStatus};
use crate::client;
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, ErrorKind, Read, Write as _},
    ops::ControlFlow,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt as _},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub(super) const EVENT_LOG_RECORD_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct RecoveredTurn {
    pub(super) response: String,
    pub(super) activity: Vec<String>,
    pub(super) links: Vec<NotebookLink>,
    pub(super) status: TurnStatus,
}

pub(super) fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn is_private_dir_meta(meta: &fs::Metadata) -> bool {
    meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() }
}

pub(super) fn validate_private_dir(path: &Path, err_msg: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(is_private_dir_meta(&meta), "{err_msg}");
    Ok(())
}

pub(super) fn private_dir_synced(path: &Path, err_msg: &str) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            validate_private_dir(path, err_msg)?
        }
        Err(error) => return Err(error.into()),
    }
    File::open(path.parent().context("private state parent")?)?.sync_all()?;
    Ok(())
}

pub(super) fn write_private_durable(path: &Path, bytes: &[u8]) -> Result<()> {
    write_private_durable_with_sync(path, bytes, |dir| dir.sync_all())
}

fn write_private_durable_with_sync(
    path: &Path,
    bytes: &[u8],
    sync_parent: impl FnOnce(&File) -> io::Result<()>,
) -> Result<()> {
    let parent = path.parent().context("path needs a parent")?;
    // Open the parent directory handle BEFORE publishing the target path so
    // directory-open errors fail before any marker exists on disk.
    let parent_dir = File::open(parent)?;
    let existed = path.try_exists()?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("commit {}", path.display()))?;
    if let Err(sync_error) = sync_parent(&parent_dir) {
        if !existed {
            if let Err(rollback_error) = remove_if_present(path) {
                eprintln!(
                    "Turbobook could not roll back un-synced {}: {rollback_error:#}",
                    path.display()
                );
            } else {
                let _ = parent_dir.sync_all();
            }
        }
        return Err(sync_error)
            .with_context(|| format!("sync parent directory after committing {}", path.display()));
    }
    Ok(())
}

pub(super) fn turn_socket_path(turn: Uuid) -> Result<PathBuf> {
    Ok(client::root()?.join(format!("{}.agent", turn.simple())))
}

pub(super) fn turn_socket_alive(turn: Uuid) -> bool {
    let Ok(path) = turn_socket_path(turn) else {
        return false;
    };
    UnixStream::connect(path).is_ok()
}

pub(super) fn events_dir() -> Result<PathBuf> {
    let base = crate::state_dir()?;
    fs::create_dir_all(&base)?;
    let dir = base.join("agent-events");
    crate::storage::private_dir(&dir)?;
    Ok(dir)
}

pub(super) fn events_path(turn: Uuid) -> Result<PathBuf> {
    Ok(events_dir()?.join(format!("{turn}.jsonl")))
}

pub(super) fn events_path_in(dir: &Path, turn: &str) -> Result<PathBuf> {
    let turn = Uuid::parse_str(turn).context("invalid agent turn ID")?;
    Ok(dir.join(format!("{turn}.jsonl")))
}

pub(super) fn done_marker_path_in(dir: &Path, turn: &str) -> Result<PathBuf> {
    let turn = Uuid::parse_str(turn).context("invalid agent turn ID")?;
    Ok(dir.join(format!("{turn}.done")))
}

pub(super) fn done_marker_path_for(log_path: &Path) -> Option<PathBuf> {
    let stem = log_path.file_stem()?.to_str()?;
    let parent = log_path.parent()?;
    done_marker_path_in(parent, stem).ok()
}

pub(super) fn write_done_marker(done_path: &Path, completed_at_ms: u128) -> Result<()> {
    write_private_durable(done_path, completed_at_ms.to_string().as_bytes())
}

pub(super) fn open_private_event_log(dir: &Path, path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    validate_private_event_log(dir, &file)?;
    Ok(file)
}

pub(super) fn validate_private_event_log(dir: &Path, file: &File) -> io::Result<()> {
    let dir_meta = fs::symlink_metadata(dir)?;
    if !is_private_dir_meta(&dir_meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Agent event log needs a private directory.",
        ));
    }
    let euid = unsafe { libc::geteuid() };
    let file_meta = file.metadata()?;
    if !(file_meta.is_file() && file_meta.mode() & 0o077 == 0 && file_meta.uid() == euid) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Agent event log needs a private file.",
        ));
    }
    Ok(())
}

/// Scan complete newline-delimited `TurnEvent` records from a private event log.
/// Returns `Ok(false)` only when the log file is absent (`ErrorKind::NotFound`);
/// all other I/O, permission, size-limit, or parse errors propagate to callers.
fn scan_event_log(
    dir: &Path,
    path: &Path,
    record_limit: usize,
    mut on_event: impl FnMut(TurnEvent) -> ControlFlow<()>,
) -> io::Result<bool> {
    let file = match open_private_event_log(dir, path) {
        Ok(file) => file,
        // ONLY ErrorKind::NotFound proves the event log is absent. ErrorKind::NotADirectory
        // and all other I/O errors must propagate so callers never treat an unreadable
        // event log as an abandoned turn.
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let take_limit = (record_limit as u64).saturating_add(1);
    loop {
        line.clear();
        let count = reader
            .by_ref()
            .take(take_limit)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if line.len() > record_limit {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "agent event log record exceeds size limit",
            ));
        }
        if line.last() != Some(&b'\n') {
            // An incomplete trailing partial line at EOF (within the size limit)
            // indicates an in-progress or interrupted append.
            break;
        }
        let event = serde_json::from_slice::<TurnEvent>(&line).map_err(|error| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed agent event log record: {error}"),
            )
        })?;
        if on_event(event).is_break() {
            break;
        }
    }
    Ok(true)
}

pub(super) fn recover_turn_from_log(
    dir: &Path,
    turn_id: &str,
) -> io::Result<Option<RecoveredTurn>> {
    recover_turn_from_log_with_limit(dir, turn_id, EVENT_LOG_RECORD_LIMIT)
}

pub(super) fn recover_turn_from_log_with_limit(
    dir: &Path,
    turn_id: &str,
    record_limit: usize,
) -> io::Result<Option<RecoveredTurn>> {
    if dir.as_os_str().is_empty() {
        return Ok(None);
    }
    let Ok(path) = events_path_in(dir, turn_id) else {
        return Ok(None);
    };
    let mut response = String::new();
    let mut activity = Vec::new();
    let mut links = Vec::new();
    let mut status = None;
    let found = scan_event_log(dir, &path, record_limit, |event| match event {
        TurnEvent::Text(text) => {
            response.push_str(&text);
            ControlFlow::Continue(())
        }
        TurnEvent::Activity(text) => {
            activity.push(text);
            ControlFlow::Continue(())
        }
        TurnEvent::Link(link) => {
            if !links.contains(&link) {
                links.push(link);
            }
            ControlFlow::Continue(())
        }
        TurnEvent::Finished(done) | TurnEvent::FinishedUnsaved { status: done, .. } => {
            status = Some(done);
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    })?;
    if !found {
        return Ok(None);
    }
    Ok(status.map(|status| RecoveredTurn {
        response,
        activity,
        links,
        status,
    }))
}

pub(super) fn log_finished_for_at_least(dir: &Path, turn_id: &str, grace: Duration) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    let Ok(done_path) = done_marker_path_in(dir, turn_id) else {
        return false;
    };
    // Never treat an event log without a durable post-fsync `.done` completion proof
    // as eligible for grace expiry. Base the grace window strictly on the timestamp
    // recorded AFTER `sync_all()` + parent dir sync succeeded.
    let Ok(done_file) = open_private_event_log(dir, &done_path) else {
        return false;
    };
    let mut marker = String::new();
    if done_file.take(64).read_to_string(&mut marker).is_err() {
        return false;
    }
    let Ok(completed_ms) = marker.trim().parse::<u128>() else {
        return false;
    };
    let completed_secs = u64::try_from(completed_ms / 1000).ok();
    let completed_nanos = ((completed_ms % 1000) * 1_000_000) as u32;
    let Some(completed_at) = completed_secs
        .and_then(|secs| UNIX_EPOCH.checked_add(Duration::new(secs, completed_nanos)))
    else {
        return false;
    };
    if !SystemTime::now()
        .duration_since(completed_at)
        .is_ok_and(|age| age >= grace)
    {
        return false;
    }
    let Ok(path) = events_path_in(dir, turn_id) else {
        return false;
    };
    let mut has_terminal = false;
    scan_event_log(dir, &path, EVENT_LOG_RECORD_LIMIT, |event| {
        if event.is_terminal() {
            has_terminal = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_ok_and(|found| found && has_terminal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_private_durable_enforces_0600_and_rolls_back_on_parent_sync_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ok_path = dir.path().join("marker.done");
        write_private_durable(&ok_path, b"12345")?;
        assert_eq!(fs::read(&ok_path)?, b"12345");
        assert_eq!(fs::symlink_metadata(&ok_path)?.mode() & 0o777, 0o600);

        let rolled_back = dir.path().join("tombstone.deleted");
        let mut existed_before_rollback = false;
        let err = write_private_durable_with_sync(&rolled_back, b"row", |_parent| {
            existed_before_rollback = rolled_back.exists();
            Err(io::Error::other("injected parent dir sync failure"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("sync parent directory"));
        assert!(existed_before_rollback);
        assert!(
            !rolled_back.exists(),
            "un-synced file must be rolled back when parent dir sync fails"
        );
        Ok(())
    }
}
