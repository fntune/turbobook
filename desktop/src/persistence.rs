//! Shared atomic-file persistence, durability classification, and canonical path comparison.

use std::path::Path;

use anyhow::Result;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PersistOutcome {
    /// File was atomically replaced on disk and the parent directory was fsynced cleanly.
    Synced,
    /// File was atomically replaced on disk (`replaced == true`), so the newly saved
    /// contents are committed on disk even though parent-directory `sync_all` failed.
    ReplacedWithoutDirSync(String),
}

impl PersistOutcome {
    pub(crate) fn durability_warning(&self) -> Option<&str> {
        match self {
            Self::Synced => None,
            Self::ReplacedWithoutDirSync(warning) => Some(warning.as_str()),
        }
    }

    pub(crate) fn into_durability_warning(self) -> Option<String> {
        match self {
            Self::Synced => None,
            Self::ReplacedWithoutDirSync(warning) => Some(warning),
        }
    }
}

/// Atomically persist `bytes` to `path`, classifying `AtomicWriteError` in one place:
/// - `Ok(PersistOutcome::Synced)` when file replacement and parent-dir fsync succeed,
/// - `Ok(PersistOutcome::ReplacedWithoutDirSync(warning))` when `err.was_replaced()` is `true`
///   (caller MUST NOT roll back in-memory state because disk already holds the new file),
/// - `Err(err)` when replacement did NOT happen (`!err.was_replaced()`).
pub(crate) fn write_atomic_persisted(
    path: &Path,
    bytes: &[u8],
    label: &str,
) -> Result<PersistOutcome> {
    #[cfg(test)]
    let write_res = fault::write_atomic_checked(path, bytes);
    #[cfg(not(test))]
    let write_res = turbobook::storage::write_atomic_checked(path, bytes);
    match write_res {
        Ok(()) => Ok(PersistOutcome::Synced),
        Err(err) if err.was_replaced() => {
            let warning = format!(
                "Saved {label} to {}, but parent directory sync failed: {:#}",
                path.display(),
                err.source_error()
            );
            eprintln!("Turbobook {label}: {warning}");
            Ok(PersistOutcome::ReplacedWithoutDirSync(warning))
        }
        Err(err) => Err(err.into_source()),
    }
}

pub(crate) fn same_canonical_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
pub(crate) use fault::{SaveFault, inject_save_fault};

#[cfg(test)]
mod fault {
    use std::path::{Path, PathBuf};

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum SaveFault {
        /// Fail before atomic file replacement (`replaced == false`).
        PreReplace,
        /// Atomically replace the file on disk (`replaced == true`), then fail
        /// parent-directory `sync_all()`.
        PostReplaceDirSync,
    }

    std::thread_local! {
        static SAVE_FAULT: std::cell::RefCell<Option<(PathBuf, SaveFault)>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(crate) fn inject_save_fault(path: PathBuf, fault: SaveFault) {
        SAVE_FAULT.with(|slot| {
            *slot.borrow_mut() = Some((path, fault));
        });
    }

    pub(super) fn write_atomic_checked(
        path: &Path,
        bytes: &[u8],
    ) -> std::result::Result<(), turbobook::storage::AtomicWriteError> {
        let fault = SAVE_FAULT.with(|slot| {
            let matches = slot
                .borrow()
                .as_ref()
                .is_some_and(|(target, _)| target == path);
            if matches {
                slot.borrow_mut().take().map(|(_, fault)| fault)
            } else {
                None
            }
        });
        if let Some(fault) = fault {
            return match fault {
                SaveFault::PreReplace => Err(turbobook::storage::AtomicWriteError::pre_replace(
                    anyhow::anyhow!("injected pre-replace failure writing {}", path.display()),
                )),
                SaveFault::PostReplaceDirSync => {
                    turbobook::storage::write_atomic_checked(path, bytes)?;
                    Err(
                        turbobook::storage::AtomicWriteError::post_replace_durability(
                            anyhow::anyhow!(
                                "injected post-replace parent-dir sync_all failure for {}",
                                path.display()
                            ),
                        ),
                    )
                }
            };
        }
        turbobook::storage::write_atomic_checked(path, bytes)
    }
}
