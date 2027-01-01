//! Deterministic OS-race fault injection hooks for storage unit tests.

use std::{
    cell::RefCell,
    io::ErrorKind,
    path::{Path, PathBuf},
};

std::thread_local! {
    static PRE_PERSIST_WRITE_FAULT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    #[allow(clippy::type_complexity)]
    static POST_PERSIST_SYNC_FAULT: RefCell<Option<(PathBuf, bool, Option<Box<dyn FnOnce()>>)>> =
        const { RefCell::new(None) };
    #[allow(clippy::type_complexity)]
    static DURING_PREPARE_ATOMIC_WRITE_HOOK: RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
        const { RefCell::new(None) };
    #[allow(clippy::type_complexity)]
    static POST_BACKUP_BEFORE_RENAME_HOOK: RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
        const { RefCell::new(None) };
    #[allow(clippy::type_complexity)]
    static BEFORE_RESTORE_EXCHANGE_HOOK: RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
        const { RefCell::new(None) };
    static ATOMIC_EXCHANGE_UNSUPPORTED_FAULT: RefCell<Option<PathBuf>> =
        const { RefCell::new(None) };
    static ATOMIC_EXCHANGE_RESTORE_FAULT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

pub(crate) fn set_during_prepare_atomic_write_hook(path: PathBuf, hook: impl FnOnce() + 'static) {
    DURING_PREPARE_ATOMIC_WRITE_HOOK.with(|slot| {
        *slot.borrow_mut() = Some((path, Box::new(hook)));
    });
}

pub(super) fn run_during_prepare_atomic_write_hook(path: &Path) {
    let hook = DURING_PREPARE_ATOMIC_WRITE_HOOK.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

pub(crate) fn set_post_backup_before_rename_hook(path: PathBuf, hook: impl FnOnce() + 'static) {
    POST_BACKUP_BEFORE_RENAME_HOOK.with(|slot| {
        *slot.borrow_mut() = Some((path, Box::new(hook)));
    });
}

pub(super) fn run_post_backup_before_rename_hook(path: &Path) {
    let hook = POST_BACKUP_BEFORE_RENAME_HOOK.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

pub(crate) fn set_before_restore_exchange_hook(path: PathBuf, hook: impl FnOnce() + 'static) {
    BEFORE_RESTORE_EXCHANGE_HOOK.with(|slot| {
        *slot.borrow_mut() = Some((path, Box::new(hook)));
    });
}

pub(super) fn run_before_restore_exchange_hook(path: &Path) {
    let hook = BEFORE_RESTORE_EXCHANGE_HOOK.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

pub(crate) fn inject_atomic_exchange_unsupported_fault(path: PathBuf) {
    ATOMIC_EXCHANGE_UNSUPPORTED_FAULT.with(|slot| {
        *slot.borrow_mut() = Some(path);
    });
}

pub(super) fn take_atomic_exchange_unsupported_fault(path: &Path) -> Option<std::io::Error> {
    ATOMIC_EXCHANGE_UNSUPPORTED_FAULT.with(|slot| {
        if slot.borrow().as_deref() == Some(path) {
            slot.borrow_mut().take();
            Some(std::io::Error::from_raw_os_error(libc::ENOTSUP))
        } else {
            None
        }
    })
}

pub(crate) fn inject_atomic_exchange_restore_fault(path: PathBuf) {
    ATOMIC_EXCHANGE_RESTORE_FAULT.with(|slot| {
        *slot.borrow_mut() = Some(path);
    });
}

pub(super) fn take_atomic_exchange_restore_fault(path: &Path) -> Option<std::io::Error> {
    ATOMIC_EXCHANGE_RESTORE_FAULT.with(|slot| {
        if slot.borrow().as_deref() == Some(path) {
            slot.borrow_mut().take();
            Some(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "simulated swap-back restore failure",
            ))
        } else {
            None
        }
    })
}

pub(crate) fn inject_pre_persist_write_fault(path: PathBuf) {
    PRE_PERSIST_WRITE_FAULT.with(|slot| {
        *slot.borrow_mut() = Some(path);
    });
}

pub(super) fn take_pre_persist_write_fault(path: &Path) -> Option<anyhow::Error> {
    PRE_PERSIST_WRITE_FAULT.with(|slot| {
        let matches = slot.borrow().as_deref() == Some(path);
        if matches {
            slot.borrow_mut().take();
            Some(anyhow::anyhow!(
                "simulated pre-persist atomic write failure for {}",
                path.display()
            ))
        } else {
            None
        }
    })
}

pub(crate) fn inject_post_persist_sync_fault(path: PathBuf) {
    POST_PERSIST_SYNC_FAULT.with(|slot| {
        *slot.borrow_mut() = Some((path, false, None));
    });
}

pub(crate) fn inject_post_persist_sync_fault_with_hook(
    path: PathBuf,
    hook: impl FnOnce() + 'static,
) {
    POST_PERSIST_SYNC_FAULT.with(|slot| {
        *slot.borrow_mut() = Some((path, false, Some(Box::new(hook))));
    });
}

pub(crate) fn inject_post_persist_sync_fault_then_pre_fault(path: PathBuf) {
    POST_PERSIST_SYNC_FAULT.with(|slot| {
        *slot.borrow_mut() = Some((path, true, None));
    });
}

pub(super) fn take_post_persist_sync_fault(path: &Path) -> Option<anyhow::Error> {
    let triggered = POST_PERSIST_SYNC_FAULT.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _, _)| target == path);
        if matches {
            slot.borrow_mut()
                .take()
                .map(|(_, followup, hook)| (followup, hook))
        } else {
            None
        }
    });
    if let Some((followup, hook)) = triggered {
        if let Some(hook) = hook {
            hook();
        }
        if followup {
            inject_pre_persist_write_fault(path.to_path_buf());
        }
        Some(anyhow::anyhow!(
            "simulated parent directory sync_all failure after atomic persist of {}",
            path.display()
        ))
    } else {
        None
    }
}
