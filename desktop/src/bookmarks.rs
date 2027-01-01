//! App-scoped security-scoped bookmarks for Mac App Store sandbox builds.
//!
//! Direct (non-Store) builds compile these hooks as lightweight no-ops (while
//! keeping the refcounted scope & relocation logic unit-testable).

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
use std::sync::{Arc, Weak};

use gpui_kit::App;
#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
use gpui_kit::Global;
#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
use serde::{Deserialize, Serialize};

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
use objc2::{rc::Retained, runtime::Bool};
#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
use objc2_foundation::{
    NSData, NSURL, NSURLBookmarkCreationOptions, NSURLBookmarkResolutionOptions,
};

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct BookmarkFile {
    /// Canonical path string -> base64-encoded security-scoped bookmark data.
    #[serde(default)]
    entries: BTreeMap<String, String>,
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
fn find_matching_key_in_map<'a>(
    entries: &'a BTreeMap<String, String>,
    target: &Path,
) -> Option<(&'a str, &'a str)> {
    let key = target.to_string_lossy();
    if let Some((stored_key, encoded)) = entries.get_key_value(key.as_ref()) {
        return Some((stored_key.as_str(), encoded.as_str()));
    }
    // Check ancestor directories (deepest first) so files inside a bookmarked project folder
    // automatically inherit security-scoped access.
    for ancestor in target.ancestors().skip(1) {
        let candidate = ancestor.to_string_lossy();
        if let Some((stored_key, encoded)) = entries.get_key_value(candidate.as_ref()) {
            return Some((stored_key.as_str(), encoded.as_str()));
        }
    }
    None
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
fn same_or_canonical_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PersistOutcome {
    /// Bookmarks replaced on disk and parent directory synced cleanly.
    Synced,
    /// Bookmark file was atomically replaced on disk (`replaced == true`), so the
    /// committed bookmark table is live on disk even though parent-dir `sync_all` failed.
    ReplacedWithoutDirSync,
    /// File replacement did NOT happen (`replaced == false`); disk still holds the
    /// previous bookmark table.
    NotReplaced,
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
impl PersistOutcome {
    pub(crate) fn committed_on_disk(self) -> bool {
        matches!(self, Self::Synced | Self::ReplacedWithoutDirSync)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BookmarkSaveFault {
    /// Fail before atomic file replacement (`replaced == false`).
    PreReplace,
    /// Atomically replace the bookmark file on disk (`replaced == true`), then fail
    /// parent-directory `sync_all()`.
    PostReplaceDirSync,
}

#[cfg(test)]
std::thread_local! {
    static BOOKMARK_SAVE_FAULT: std::cell::RefCell<Option<(PathBuf, BookmarkSaveFault)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn inject_bookmark_save_fault(path: PathBuf, fault: BookmarkSaveFault) {
    BOOKMARK_SAVE_FAULT.with(|slot| {
        *slot.borrow_mut() = Some((path, fault));
    });
}

#[cfg(test)]
fn take_bookmark_save_fault(path: &Path) -> Option<BookmarkSaveFault> {
    BOOKMARK_SAVE_FAULT.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, fault)| fault)
        } else {
            None
        }
    })
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
impl BookmarkFile {
    fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn save(&self, path: &Path) -> std::result::Result<(), turbobook::storage::AtomicWriteError> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|err| {
            turbobook::storage::AtomicWriteError {
                replaced: false,
                external_conflict: false,
                source: err.into(),
            }
        })?;
        #[cfg(test)]
        if let Some(fault) = take_bookmark_save_fault(path) {
            match fault {
                BookmarkSaveFault::PreReplace => {
                    return Err(turbobook::storage::AtomicWriteError {
                        replaced: false,
                        external_conflict: false,
                        source: anyhow::anyhow!(
                            "injected pre-replace failure writing {}",
                            path.display()
                        ),
                    });
                }
                BookmarkSaveFault::PostReplaceDirSync => {
                    turbobook::storage::write_atomic_checked(path, &bytes)?;
                    return Err(turbobook::storage::AtomicWriteError {
                        replaced: true,
                        external_conflict: false,
                        source: anyhow::anyhow!(
                            "injected post-replace parent-dir sync_all failure for {}",
                            path.display()
                        ),
                    });
                }
            }
        }
        turbobook::storage::write_atomic_checked(path, &bytes)
    }

    fn find_matching_key<'a>(&'a self, target: &Path) -> Option<(&'a str, &'a str)> {
        find_matching_key_in_map(&self.entries, target)
    }
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
fn persist_bookmark_file(
    data: &BookmarkFile,
    storage_path: &Path,
) -> (PersistOutcome, Option<String>) {
    match data.save(storage_path) {
        Ok(()) => (PersistOutcome::Synced, None),
        Err(err) if err.replaced => {
            let msg = format!(
                "saved {} on disk, but parent directory sync failed: {err:#}",
                storage_path.display()
            );
            eprintln!("Turbobook bookmarks: {msg}");
            (PersistOutcome::ReplacedWithoutDirSync, Some(msg))
        }
        Err(err) => {
            eprintln!("Turbobook bookmarks: {err:#}");
            (PersistOutcome::NotReplaced, None)
        }
    }
}

/// Platform-independent refcounted scope table + path-relocation map.
///
/// Each active security-scoped resource is held weakly here and strongly by
/// `ScopeGuard` handles owned by tabs, project folders, and in-flight opens;
/// once the last consumer drops its `ScopeGuard`, the underlying handle `H`
/// drops and stops security-scoped access immediately.
#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
struct ScopeTable<H> {
    active: BTreeMap<PathBuf, Weak<H>>,
    relocations: BTreeMap<PathBuf, PathBuf>,
    /// Paths (and newly recorded directories) where an explicit bookmark was recorded,
    /// overriding shallower historical ancestor relocations.
    retired_overrides: HashSet<PathBuf>,
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
impl<H> Default for ScopeTable<H> {
    fn default() -> Self {
        Self {
            active: BTreeMap::new(),
            relocations: BTreeMap::new(),
            retired_overrides: HashSet::new(),
        }
    }
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
impl<H> ScopeTable<H> {
    fn remap_path(&self, path: &Path) -> Option<PathBuf> {
        if let Some(target) = self.relocations.get(path) {
            return Some(target.clone());
        }
        if self.retired_overrides.contains(path) {
            return None;
        }
        // Deepest ancestor match so files inside a renamed bookmarked folder map cleanly,
        // unless a deeper explicit bookmark retired/overrode the relocation.
        for ancestor in path.ancestors().skip(1) {
            if self.retired_overrides.contains(ancestor) {
                return None;
            }
            if let Some(new_base) = self.relocations.get(ancestor)
                && let Ok(rel) = path.strip_prefix(ancestor)
            {
                return Some(new_base.join(rel));
            }
        }
        None
    }

    fn record_relocation(&mut self, old: PathBuf, new: PathBuf) {
        if old == new {
            return;
        }
        self.retired_overrides.remove(&old);
        for existing_target in self.relocations.values_mut() {
            if *existing_target == old {
                *existing_target = new.clone();
            } else if let Ok(rel) = existing_target.strip_prefix(&old) {
                *existing_target = new.join(rel);
            }
        }
        self.relocations.insert(old, new);
    }

    /// Retire obsolete relocation mappings when the user explicitly selects or
    /// records a new bookmark at `path`.
    fn retire_relocation(&mut self, path: &Path) {
        self.relocations.remove(path);
        if path.is_dir() {
            self.relocations.retain(|old, _| !old.starts_with(path));
        }
        self.retired_overrides.insert(path.to_path_buf());
    }

    /// Record a simultaneous batch of relocations resolved from one immutable
    /// bookmark snapshot without chaining entries from the same batch into each
    /// other or leaving a live resolved destination redirected elsewhere.
    fn apply_batch_relocations(&mut self, relocations: &[(PathBuf, PathBuf)]) {
        if relocations.is_empty() {
            return;
        }
        let resolved_targets: HashSet<&PathBuf> = relocations.iter().map(|(_, new)| new).collect();
        for target in &resolved_targets {
            self.relocations.remove(*target);
        }
        for (old, new) in relocations {
            if old == new {
                continue;
            }
            if !resolved_targets.contains(old) {
                self.retired_overrides.remove(old);
                self.relocations.insert(old.clone(), new.clone());
            }
        }
    }

    fn acquire_or_start<F>(&mut self, resolved_path: &Path, start: F) -> Option<Arc<H>>
    where
        F: FnOnce() -> Option<H>,
    {
        self.active.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = self.active.get(resolved_path).and_then(Weak::upgrade) {
            return Some(existing);
        }
        let handle = start()?;
        let arc = Arc::new(handle);
        self.active
            .insert(resolved_path.to_path_buf(), Arc::downgrade(&arc));
        Some(arc)
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        self.active
            .values()
            .filter(|weak| weak.strong_count() > 0)
            .count()
    }
}

/// Query item for `resolve_saved_batch`: resolves a saved path against a single
/// immutable snapshot of the persisted bookmark table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SavedBatchQuery {
    pub(crate) path: PathBuf,
    pub(crate) acquire_scope: bool,
    /// When `true` (e.g. an un-migrated `native-recent.json` entry), Phase 1 MUST NOT
    /// remove or reuse the matched persisted bookmark key until the caller durably
    /// rewrites the external reference file and calls `finalize_vacated_bookmark_keys`.
    pub(crate) defer_key_reuse: bool,
}

/// Resolution result returned by `resolve_saved_batch`.
#[derive(Clone)]
pub(crate) struct ResolvedSavedPath {
    pub(crate) resolved: PathBuf,
    pub(crate) scope: Option<ScopeGuard>,
}

/// Result of resolving an `Open Recent` entry without letting a foreign live alias
/// mask a pinned/unresolved original bookmark.
pub(crate) enum RecentBookmarkLookup {
    Ready {
        path: PathBuf,
        scope: Option<ScopeGuard>,
    },
    #[cfg_attr(
        not(any(test, all(target_os = "macos", feature = "mac-app-store"))),
        allow(dead_code)
    )]
    Unavailable(PathBuf),
}

/// Refcounted RAII lease keeping a security-scoped resource active while held
/// by an open tab, remembered project folder, or in-flight file open.
#[derive(Clone)]
pub(crate) struct ScopeGuard {
    #[cfg(all(target_os = "macos", feature = "mac-app-store", not(test)))]
    _scope: Arc<ActiveScope>,
    #[cfg(all(target_os = "macos", feature = "mac-app-store", test))]
    _scope: TestOrActiveScope,
    #[cfg(all(test, not(all(target_os = "macos", feature = "mac-app-store"))))]
    _scope: Arc<TestScopeHandle>,
}

#[cfg(all(target_os = "macos", feature = "mac-app-store", test))]
#[derive(Clone)]
enum TestOrActiveScope {
    Active(#[allow(dead_code)] Arc<ActiveScope>),
    Test(#[allow(dead_code)] Arc<TestScopeHandle>),
}

impl ScopeGuard {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    fn from_active(scope: Arc<ActiveScope>) -> Self {
        #[cfg(not(test))]
        {
            Self { _scope: scope }
        }
        #[cfg(test)]
        {
            Self {
                _scope: TestOrActiveScope::Active(scope),
            }
        }
    }

    #[cfg(test)]
    fn from_test(scope: Arc<TestScopeHandle>) -> Self {
        #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
        {
            Self {
                _scope: TestOrActiveScope::Test(scope),
            }
        }
        #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
        {
            Self { _scope: scope }
        }
    }
}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
struct ActiveScope {
    url: Retained<NSURL>,
}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
impl Drop for ActiveScope {
    fn drop(&mut self) {
        // SAFETY: `url` was successfully started with `startAccessingSecurityScopedResource`.
        unsafe {
            self.url.stopAccessingSecurityScopedResource();
        }
    }
}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
#[derive(Clone, Debug)]
struct PendingKeyVacation {
    blocking_recent_paths: HashSet<PathBuf>,
    dest_key: String,
}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
#[derive(Clone, Debug)]
struct DeferredKeyCommit {
    old_key: String,
    new_key: String,
    resolved_path: PathBuf,
    renewed_encoded: String,
    blocking_recent_paths: HashSet<PathBuf>,
}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
struct BookmarkStore {
    storage_path: PathBuf,
    data: BookmarkFile,
    /// In-memory aliases retaining working bookmark data under a resolved path when
    /// bookmark renewal or persistence fails, so subsequent lookups still succeed.
    session_aliases: BTreeMap<String, String>,
    /// Maps a resolved base path whose renewed bookmark could NOT be persisted back to
    /// its original persisted bookmark key on disk, so workspace/preferences never persist
    /// a migrated path without a matching valid bookmark on disk.
    unpersisted_reverse: BTreeMap<PathBuf, PathBuf>,
    /// Persisted bookmark keys that failed resolution and must NOT be shadowed by foreign
    /// live aliases or overwritten by ordinary Save until they can be resolved again.
    pinned_unresolved_keys: HashSet<String>,
    /// Persisted bookmark keys whose replacement bookmark has already been persisted at
    /// `dest_key`, waiting for un-migrated `native-recent.json` entries to be durably
    /// rewritten before the old key may be vacated/reused in Phase 2.
    pending_vacations: BTreeMap<String, PendingKeyVacation>,
    /// Deferred Phase-2 bookmark key reuses waiting on `pending_vacations` to vacate.
    deferred_commits: Vec<DeferredKeyCommit>,
    scopes: ScopeTable<ActiveScope>,
    #[cfg(test)]
    last_durability_error: Option<String>,
}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
impl Global for BookmarkStore {}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
impl BookmarkStore {
    fn load() -> Self {
        let storage_path = crate::preferences::data_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("bookmarks.json");
        let data = BookmarkFile::load(&storage_path);
        Self {
            storage_path,
            data,
            session_aliases: BTreeMap::new(),
            unpersisted_reverse: BTreeMap::new(),
            pinned_unresolved_keys: HashSet::new(),
            pending_vacations: BTreeMap::new(),
            deferred_commits: Vec::new(),
            scopes: ScopeTable::default(),
            #[cfg(test)]
            last_durability_error: None,
        }
    }

    fn persist(&mut self) -> PersistOutcome {
        let (outcome, durability_error) = persist_bookmark_file(&self.data, &self.storage_path);
        #[cfg(test)]
        {
            self.last_durability_error = durability_error;
        }
        #[cfg(not(test))]
        let _ = durability_error;
        outcome
    }

    fn create_bookmark_base64(path: &Path) -> Option<String> {
        objc2::rc::autoreleasepool(|_| {
            let url = NSURL::from_file_path(path)?;
            let data = url
                .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                    NSURLBookmarkCreationOptions::WithSecurityScope,
                    None,
                    None,
                )
                .ok()?;
            Some(BASE64.encode(data.to_vec()))
        })
    }

    fn find_matching_entry_in(
        entries: &BTreeMap<String, String>,
        session_aliases: &BTreeMap<String, String>,
        target: &Path,
    ) -> Option<(String, String)> {
        let persisted = find_matching_key_in_map(entries, target);
        let aliased = find_matching_key_in_map(session_aliases, target);
        match (persisted, aliased) {
            (Some((pk, pe)), Some((ak, ae))) => {
                let p_depth = Path::new(pk).components().count();
                let a_depth = Path::new(ak).components().count();
                // Prefer explicit temporary session aliases over stale persisted bookmarks
                // at equal (or deeper) path depth.
                if a_depth >= p_depth {
                    Some((ak.to_owned(), ae.to_owned()))
                } else {
                    Some((pk.to_owned(), pe.to_owned()))
                }
            }
            (Some((pk, pe)), None) => Some((pk.to_owned(), pe.to_owned())),
            (None, Some((ak, ae))) => Some((ak.to_owned(), ae.to_owned())),
            (None, None) => None,
        }
    }

    fn find_matching_entry(&self, target: &Path) -> Option<(String, String)> {
        Self::find_matching_entry_in(&self.data.entries, &self.session_aliases, target)
    }

    fn reverse_alias_conflicts(&self, old_base: &Path, candidate: &Path) -> bool {
        let old_depth = old_base.components().count();
        if self.scopes.retired_overrides.contains(old_base) {
            return true;
        }
        for ancestor in candidate.ancestors() {
            if ancestor.components().count() < old_depth {
                break;
            }
            if self.scopes.retired_overrides.contains(ancestor) {
                return true;
            }
        }
        let persisted_conflicts = match self.data.find_matching_key(candidate) {
            Some((pk, _)) => {
                let pk_path = Path::new(pk);
                pk_path.components().count() > old_depth
                    || !same_or_canonical_path(pk_path, old_base)
            }
            None => true,
        };
        persisted_conflicts
            || find_matching_key_in_map(&self.session_aliases, candidate).is_some_and(|(ak, _)| {
                let ak_path = Path::new(ak);
                ak_path.components().count() >= old_depth
                    && !self.unpersisted_reverse.contains_key(ak_path)
            })
    }

    fn has_unshadowed_persisted_at_depth(&self, target: &Path, min_depth: usize) -> bool {
        let Some((pk, _)) = self.data.find_matching_key(target) else {
            return false;
        };
        let p_depth = Path::new(pk).components().count();
        if p_depth < min_depth {
            return false;
        }
        !find_matching_key_in_map(&self.session_aliases, target)
            .is_some_and(|(ak, _)| Path::new(ak).components().count() >= p_depth)
    }

    fn matching_unpersisted_base<'a>(&'a self, target: &'a Path) -> Option<(&'a Path, &'a Path)> {
        if let Some(old_base) = self.unpersisted_reverse.get(target) {
            let depth = target.components().count();
            if !self.has_unshadowed_persisted_at_depth(target, depth) {
                return Some((target, old_base.as_path()));
            }
        }
        for ancestor in target.ancestors().skip(1) {
            if let Some(old_base) = self.unpersisted_reverse.get(ancestor) {
                let depth = ancestor.components().count();
                if !self.has_unshadowed_persisted_at_depth(target, depth) {
                    return Some((ancestor, old_base.as_path()));
                }
                return None;
            }
        }
        None
    }

    fn has_persisted_bookmark(&self, target: &Path) -> bool {
        if self.matching_unpersisted_base(target).is_some() {
            return false;
        }
        let Some((pk, _)) = self.data.find_matching_key(target) else {
            return false;
        };
        let p_depth = Path::new(pk).components().count();
        !find_matching_key_in_map(&self.session_aliases, target)
            .is_some_and(|(ak, _)| Path::new(ak).components().count() >= p_depth)
    }

    fn persistable_path(&self, path: &Path) -> PathBuf {
        if let Some((new_base, old_base)) = self.matching_unpersisted_base(path) {
            let candidate = if new_base == path {
                old_base.to_path_buf()
            } else if let Ok(rel) = path.strip_prefix(new_base) {
                old_base.join(rel)
            } else {
                return path.to_path_buf();
            };
            if self.reverse_alias_conflicts(old_base, &candidate) {
                return path.to_path_buf();
            }
            return candidate;
        }
        path.to_path_buf()
    }

    fn is_key_pinned_for_other(&self, path: &Path, canonical: &Path) -> bool {
        let path_key = path.to_string_lossy();
        let canon_key = canonical.to_string_lossy();
        self.pinned_unresolved_keys.contains(path_key.as_ref())
            || self.pinned_unresolved_keys.contains(canon_key.as_ref())
            || self.pending_vacations.contains_key(path_key.as_ref())
            || self.pending_vacations.contains_key(canon_key.as_ref())
    }

    fn record_path(&mut self, path: &Path) {
        self.record_path_with_mode(path, true);
    }

    fn record_save_path(&mut self, path: &Path) {
        self.record_path_with_mode(path, false);
    }

    fn record_path_with_mode(&mut self, path: &Path, allow_replace_pinned: bool) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(encoded) =
            Self::create_bookmark_base64(&canonical).or_else(|| Self::create_bookmark_base64(path))
        else {
            return;
        };
        let key = canonical.to_string_lossy().into_owned();
        let path_key = path.to_string_lossy().into_owned();

        // Ordinary Save MUST NEVER overwrite a persisted bookmark key currently pinned for
        // another unresolved or un-migrated original file; keep live access working via
        // in-memory aliases while preserving the occupied persisted key intact.
        if !allow_replace_pinned && self.is_key_pinned_for_other(path, &canonical) {
            self.session_aliases.insert(key.clone(), encoded.clone());
            if path_key != key {
                self.session_aliases.insert(path_key, encoded);
            }
            return;
        }

        self.scopes.retire_relocation(path);
        if canonical != path {
            self.scopes.retire_relocation(&canonical);
        }

        // If replacing a previously moved path P (where P -> Q failed renewal), persist a
        // fresh working bookmark for Q before replacing P and always drop conflicting reverse
        // aliases so distinct tabs for Q and replacement P never collapse into one path.
        let conflicting_targets: Vec<PathBuf> = self
            .unpersisted_reverse
            .iter()
            .filter_map(|(new_base, old_base)| {
                let conflicts = old_base == &canonical
                    || old_base == path
                    || same_or_canonical_path(old_base, &canonical);
                conflicts.then(|| new_base.clone())
            })
            .collect();
        let mut added_target_keys: Vec<(String, Option<String>)> = Vec::new();
        for target in &conflicting_targets {
            let target_key = target.to_string_lossy().into_owned();
            if target_key == key || self.data.entries.contains_key(&target_key) {
                continue;
            }
            if let Some(target_encoded) = Self::create_bookmark_base64(target)
                .or_else(|| self.session_aliases.get(&target_key).cloned())
            {
                let prev = self.data.entries.insert(target_key.clone(), target_encoded);
                added_target_keys.push((target_key, prev));
            }
        }

        let needs_write = !added_target_keys.is_empty()
            || self.data.entries.get(&key).map(String::as_str) != Some(encoded.as_str());
        let persisted = if needs_write {
            let previous = self.data.entries.insert(key.clone(), encoded.clone());
            if self.persist().committed_on_disk() {
                true
            } else {
                match previous {
                    Some(prev) => {
                        self.data.entries.insert(key.clone(), prev);
                    }
                    None => {
                        self.data.entries.remove(&key);
                    }
                }
                for (target_key, prev) in added_target_keys.drain(..) {
                    match prev {
                        Some(old_val) => {
                            self.data.entries.insert(target_key, old_val);
                        }
                        None => {
                            self.data.entries.remove(&target_key);
                        }
                    }
                }
                self.session_aliases.insert(key.clone(), encoded.clone());
                if path_key != key {
                    self.session_aliases.insert(path_key.clone(), encoded);
                }
                false
            }
        } else {
            true
        };
        if persisted {
            self.pinned_unresolved_keys.remove(&key);
            self.pinned_unresolved_keys.remove(&path_key);
            self.pending_vacations.remove(&key);
            self.pending_vacations.remove(&path_key);
            self.deferred_commits
                .retain(|c| c.new_key != key && c.new_key != path_key);
            self.session_aliases.remove(&key);
            self.session_aliases.remove(&path_key);
            self.unpersisted_reverse.remove(&canonical);
            self.unpersisted_reverse.remove(path);
            for (target_key, _) in added_target_keys {
                self.session_aliases.remove(&target_key);
            }
            for target in &conflicting_targets {
                self.unpersisted_reverse.remove(target);
            }
        }
    }

    fn remap_only(&self, path: &Path) -> PathBuf {
        self.scopes
            .remap_path(path)
            .unwrap_or_else(|| path.to_path_buf())
    }

    fn acquire_path(&mut self, path: &Path, explicit: bool) -> (PathBuf, Option<ScopeGuard>) {
        let lookup_path = if explicit {
            path.to_path_buf()
        } else {
            self.remap_only(path)
        };
        let Some((matched_key, encoded)) = self.find_matching_entry(&lookup_path) else {
            return (lookup_path, None);
        };
        let exact_match = Path::new(&matched_key) == lookup_path.as_path();

        let Ok(raw_bytes) = BASE64.decode(&encoded) else {
            return (lookup_path, None);
        };
        let resolved = objc2::rc::autoreleasepool(|_| {
            let ns_data = NSData::with_bytes(&raw_bytes);
            let mut is_stale = Bool::NO;
            // SAFETY: `is_stale` is a valid stack pointer to `objc2::runtime::Bool`.
            let url = unsafe {
                NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                    &ns_data,
                    NSURLBookmarkResolutionOptions::WithSecurityScope,
                    None,
                    &mut is_stale,
                )
            }
            .ok()?;
            let resolved_path = url.to_file_path()?;
            if explicit {
                let candidate = if exact_match {
                    resolved_path.clone()
                } else if let Ok(rel) = lookup_path.strip_prefix(&matched_key) {
                    resolved_path.join(rel)
                } else {
                    lookup_path.clone()
                };
                if !same_or_canonical_path(&candidate, &lookup_path) {
                    // Never let a stale bookmark redirect an explicit user file selection.
                    return None;
                }
            }
            let scope = self.scopes.acquire_or_start(&resolved_path, || {
                // SAFETY: `url` is a valid security-scoped NSURL resolved above.
                let ok = unsafe { url.startAccessingSecurityScopedResource() };
                ok.then(|| ActiveScope { url: url.clone() })
            });
            let relocated = resolved_path != Path::new(&matched_key);
            if relocated && !explicit {
                self.scopes
                    .record_relocation(PathBuf::from(&matched_key), resolved_path.clone());
            }
            if scope.is_some() && (is_stale.as_bool() || relocated) {
                let new_key = resolved_path.to_string_lossy().into_owned();
                let dest_occupied =
                    new_key != matched_key && self.data.entries.contains_key(&new_key);
                let mut renewed_and_persisted = false;
                if !dest_occupied
                    && let Ok(refreshed) = url
                        .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                            NSURLBookmarkCreationOptions::WithSecurityScope,
                            None,
                            None,
                        )
                {
                    let new_encoded = BASE64.encode(refreshed.to_vec());
                    let prev_old = if new_key != matched_key {
                        self.data.entries.remove(&matched_key)
                    } else {
                        None
                    };
                    let prev_new = self.data.entries.insert(new_key.clone(), new_encoded);
                    if self.persist().committed_on_disk() {
                        renewed_and_persisted = true;
                        self.session_aliases.remove(&new_key);
                        self.unpersisted_reverse.remove(&resolved_path);
                        if let Ok(canon) = std::fs::canonicalize(&resolved_path) {
                            self.session_aliases
                                .remove(canon.to_string_lossy().as_ref());
                            self.unpersisted_reverse.remove(&canon);
                        }
                    } else {
                        match prev_new {
                            Some(prev) => {
                                self.data.entries.insert(new_key.clone(), prev);
                            }
                            None => {
                                self.data.entries.remove(&new_key);
                            }
                        }
                        if let Some(old_val) = prev_old {
                            self.data.entries.insert(matched_key.clone(), old_val);
                        }
                    }
                }
                if !renewed_and_persisted {
                    // Retain the working bookmark data under the resolved path in memory so
                    // subsequent lookups succeed even when renewal/persistence fails.
                    self.session_aliases.insert(new_key, encoded.clone());
                    let canon_resolved = std::fs::canonicalize(&resolved_path)
                        .ok()
                        .filter(|c| c != &resolved_path);
                    if let Some(ref canon) = canon_resolved {
                        self.session_aliases
                            .insert(canon.to_string_lossy().into_owned(), encoded.clone());
                    }
                    if relocated {
                        let orig_persisted = self
                            .unpersisted_reverse
                            .get(Path::new(&matched_key))
                            .cloned()
                            .unwrap_or_else(|| PathBuf::from(&matched_key));
                        self.unpersisted_reverse
                            .insert(resolved_path.clone(), orig_persisted.clone());
                        if let Some(canon) = canon_resolved {
                            self.unpersisted_reverse.insert(canon, orig_persisted);
                        }
                    }
                }
            }
            Some((resolved_path, scope))
        });

        match resolved {
            Some((resolved_base, scope)) if exact_match => {
                (resolved_base, scope.map(ScopeGuard::from_active))
            }
            Some((resolved_base, scope)) => {
                let final_path = if let Ok(rel) = lookup_path.strip_prefix(&matched_key) {
                    resolved_base.join(rel)
                } else {
                    lookup_path
                };
                (final_path, scope.map(ScopeGuard::from_active))
            }
            None => (lookup_path, None),
        }
    }

    fn acquire_persisted_recent_entry(
        &mut self,
        target: &Path,
        matched_key: &str,
        encoded: &str,
    ) -> RecentBookmarkLookup {
        let exact_match = Path::new(matched_key) == target;
        let Ok(raw_bytes) = BASE64.decode(encoded) else {
            self.pinned_unresolved_keys.insert(matched_key.to_owned());
            return RecentBookmarkLookup::Unavailable(target.to_path_buf());
        };
        let resolved = objc2::rc::autoreleasepool(|_| {
            let ns_data = NSData::with_bytes(&raw_bytes);
            let mut is_stale = Bool::NO;
            // SAFETY: `is_stale` is a valid stack pointer to `objc2::runtime::Bool`.
            let url = unsafe {
                NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                    &ns_data,
                    NSURLBookmarkResolutionOptions::WithSecurityScope,
                    None,
                    &mut is_stale,
                )
            }
            .ok()?;
            let resolved_path = url.to_file_path()?;
            let scope = self.scopes.acquire_or_start(&resolved_path, || {
                // SAFETY: `url` is a valid security-scoped NSURL resolved above.
                let ok = unsafe { url.startAccessingSecurityScopedResource() };
                ok.then(|| ActiveScope { url: url.clone() })
            });
            self.pinned_unresolved_keys.remove(matched_key);
            let relocated = resolved_path != Path::new(matched_key);
            if scope.is_some()
                && (is_stale.as_bool() || relocated)
                && !self.pending_vacations.contains_key(matched_key)
            {
                let new_key = resolved_path.to_string_lossy().into_owned();
                let dest_occupied =
                    new_key != matched_key && self.data.entries.contains_key(&new_key);
                if !dest_occupied
                    && let Ok(refreshed) = url
                        .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                            NSURLBookmarkCreationOptions::WithSecurityScope,
                            None,
                            None,
                        )
                {
                    let new_encoded = BASE64.encode(refreshed.to_vec());
                    let prev_old = if new_key != matched_key {
                        self.data.entries.remove(matched_key)
                    } else {
                        None
                    };
                    let prev_new = self.data.entries.insert(new_key.clone(), new_encoded);
                    if self.persist().committed_on_disk() {
                        self.session_aliases.remove(&new_key);
                        self.unpersisted_reverse.remove(&resolved_path);
                    } else {
                        match prev_new {
                            Some(prev) => {
                                self.data.entries.insert(new_key.clone(), prev);
                            }
                            None => {
                                self.data.entries.remove(&new_key);
                            }
                        }
                        if let Some(old_val) = prev_old {
                            self.data.entries.insert(matched_key.to_owned(), old_val);
                        }
                    }
                }
            }
            Some((resolved_path, scope))
        });
        match resolved {
            Some((resolved_base, scope)) => {
                let final_path = if exact_match {
                    resolved_base
                } else if let Ok(rel) = target.strip_prefix(matched_key) {
                    resolved_base.join(rel)
                } else {
                    target.to_path_buf()
                };
                RecentBookmarkLookup::Ready {
                    path: final_path,
                    scope: scope.map(ScopeGuard::from_active),
                }
            }
            None => {
                self.pinned_unresolved_keys.insert(matched_key.to_owned());
                RecentBookmarkLookup::Unavailable(target.to_path_buf())
            }
        }
    }

    fn acquire_recent(&mut self, path: &Path) -> RecentBookmarkLookup {
        if let Some((persisted_key, persisted_encoded)) = self.data.find_matching_key(path) {
            let persisted_key = persisted_key.to_owned();
            let persisted_encoded = persisted_encoded.to_owned();
            let pinned_unresolved = self.pinned_unresolved_keys.contains(&persisted_key);
            let foreign_alias_at_key = self
                .unpersisted_reverse
                .get(Path::new(&persisted_key))
                .is_some_and(|orig| !same_or_canonical_path(orig, Path::new(&persisted_key)));
            let alias_overrides = find_matching_key_in_map(&self.session_aliases, path)
                .is_some_and(|(ak, _)| {
                    Path::new(ak).components().count()
                        >= Path::new(&persisted_key).components().count()
                });
            if pinned_unresolved || foreign_alias_at_key || !alias_overrides {
                return self.acquire_persisted_recent_entry(
                    path,
                    &persisted_key,
                    &persisted_encoded,
                );
            }
        }
        let (resolved, scope) = self.acquire_path(path, false);
        RecentBookmarkLookup::Ready {
            path: resolved,
            scope,
        }
    }

    fn resolve_saved_batch(&mut self, queries: &[SavedBatchQuery]) -> Vec<ResolvedSavedPath> {
        if queries.is_empty() {
            return Vec::new();
        }
        struct CachedResolution {
            url: Retained<NSURL>,
            resolved_path: PathBuf,
            encoded: String,
            is_stale: bool,
            scope: Option<Arc<ActiveScope>>,
        }
        struct BatchRelocation {
            old_key: String,
            old_encoded: String,
            resolved_path: PathBuf,
            new_key: String,
            relocated: bool,
            needs_renewal: bool,
            renewed_encoded: Option<String>,
        }

        fn decode_bookmark_entry(encoded: &str) -> Option<CachedResolution> {
            let raw_bytes = BASE64.decode(encoded).ok()?;
            let ns_data = NSData::with_bytes(&raw_bytes);
            let mut is_stale = Bool::NO;
            // SAFETY: `is_stale` is a valid stack pointer to `objc2::runtime::Bool`.
            let url = unsafe {
                NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                    &ns_data,
                    NSURLBookmarkResolutionOptions::WithSecurityScope,
                    None,
                    &mut is_stale,
                )
            }
            .ok()?;
            let resolved_path = url.to_file_path()?;
            Some(CachedResolution {
                url,
                resolved_path,
                encoded: encoded.to_owned(),
                is_stale: is_stale.as_bool(),
                scope: None,
            })
        }

        fn create_renewed_bookmark(url: &NSURL) -> Option<String> {
            url.bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                NSURLBookmarkCreationOptions::WithSecurityScope,
                None,
                None,
            )
            .ok()
            .map(|refreshed| BASE64.encode(refreshed.to_vec()))
        }

        // Snapshot persisted entries, aliases, and reverse map immutably so
        // resolving a rename chain (e.g. B -> C, A -> B) never mutates or
        // overwrites another bookmark before every saved path and occupied
        // destination key is resolved.
        let snapshot_entries = self.data.entries.clone();
        let snapshot_aliases = self.session_aliases.clone();
        let snapshot_unpersisted_reverse = self.unpersisted_reverse.clone();

        let (
            results,
            mut relocations,
            unresolved_keys,
            resolved_keys,
            same_dest_resolved_keys,
            deferred_recent_keys,
        ) = objc2::rc::autoreleasepool(|_| {
            let mut cache: BTreeMap<String, Option<CachedResolution>> = BTreeMap::new();
            let mut results = Vec::with_capacity(queries.len());
            let mut deferred_recent_keys: BTreeMap<String, HashSet<PathBuf>> = BTreeMap::new();
            for query in queries {
                let lookup_path = self.remap_only(&query.path);
                let matched = if query.defer_key_reuse {
                    // Recent entries must resolve against persisted entries when present so
                    // a foreign alias cannot mask an unresolved/un-migrated recent key.
                    find_matching_key_in_map(&snapshot_entries, &lookup_path)
                        .map(|(k, e)| (k.to_owned(), e.to_owned()))
                        .or_else(|| {
                            Self::find_matching_entry_in(
                                &snapshot_entries,
                                &snapshot_aliases,
                                &lookup_path,
                            )
                        })
                } else {
                    Self::find_matching_entry_in(&snapshot_entries, &snapshot_aliases, &lookup_path)
                };
                let Some((matched_key, encoded)) = matched else {
                    results.push(ResolvedSavedPath {
                        resolved: lookup_path,
                        scope: None,
                    });
                    continue;
                };
                if query.defer_key_reuse {
                    deferred_recent_keys
                        .entry(matched_key.clone())
                        .or_default()
                        .insert(query.path.clone());
                }
                if !cache.contains_key(&matched_key) {
                    let resolved = decode_bookmark_entry(&encoded);
                    cache.insert(matched_key.clone(), resolved);
                }
                let exact_match = Path::new(&matched_key) == lookup_path.as_path();
                match cache.get_mut(&matched_key).and_then(Option::as_mut) {
                    Some(entry) => {
                        if query.acquire_scope && entry.scope.is_none() {
                            let url = entry.url.clone();
                            entry.scope =
                                self.scopes.acquire_or_start(&entry.resolved_path, || {
                                    // SAFETY: `url` is a valid security-scoped NSURL resolved above.
                                    let ok = unsafe { url.startAccessingSecurityScopedResource() };
                                    ok.then(|| ActiveScope { url })
                                });
                        }
                        let final_path = if exact_match {
                            entry.resolved_path.clone()
                        } else if let Ok(rel) = lookup_path.strip_prefix(&matched_key) {
                            entry.resolved_path.join(rel)
                        } else {
                            lookup_path
                        };
                        let guard = if query.acquire_scope {
                            entry.scope.clone().map(ScopeGuard::from_active)
                        } else {
                            None
                        };
                        results.push(ResolvedSavedPath {
                            resolved: final_path,
                            scope: guard,
                        });
                    }
                    None => {
                        results.push(ResolvedSavedPath {
                            resolved: lookup_path,
                            scope: None,
                        });
                    }
                }
            }

            // Also resolve every occupied destination key in `snapshot_entries` (and
            // transitive rename chains) in this SAME immutable snapshot so renewing
            // `A -> B` never silently clobbers an unqueried bookmark stored at `B`.
            let mut pending_dests: VecDeque<PathBuf> = cache
                .iter()
                .filter_map(|(matched_key, entry)| {
                    let entry = entry.as_ref()?;
                    (entry.resolved_path != Path::new(matched_key))
                        .then(|| entry.resolved_path.clone())
                })
                .collect();
            while let Some(dest_path) = pending_dests.pop_front() {
                let mut candidate_keys = vec![dest_path.to_string_lossy().into_owned()];
                if let Ok(canon) = std::fs::canonicalize(&dest_path) {
                    let canon_key = canon.to_string_lossy().into_owned();
                    if !candidate_keys.contains(&canon_key) {
                        candidate_keys.push(canon_key);
                    }
                }
                for dest_key in candidate_keys {
                    if cache.contains_key(&dest_key) {
                        continue;
                    }
                    let Some(encoded) = snapshot_entries.get(&dest_key).cloned() else {
                        continue;
                    };
                    let resolved = decode_bookmark_entry(&encoded);
                    if let Some(ref entry) = resolved
                        && entry.resolved_path != Path::new(&dest_key)
                    {
                        pending_dests.push_back(entry.resolved_path.clone());
                    }
                    cache.insert(dest_key, resolved);
                }
            }

            let mut unresolved_keys = HashSet::new();
            let mut resolved_keys = HashSet::new();
            let mut same_dest_resolved_keys = HashSet::new();
            let mut relocations = Vec::new();
            for (matched_key, maybe_entry) in cache {
                let Some(entry) = maybe_entry else {
                    if snapshot_entries.contains_key(&matched_key) {
                        unresolved_keys.insert(matched_key);
                    }
                    continue;
                };
                resolved_keys.insert(matched_key.clone());
                let relocated = entry.resolved_path != Path::new(&matched_key);
                if !relocated {
                    same_dest_resolved_keys.insert(matched_key.clone());
                }
                let needs_renewal = entry.is_stale || relocated;
                if !needs_renewal {
                    continue;
                }
                let new_key = entry.resolved_path.to_string_lossy().into_owned();
                let renewed_encoded = if entry.scope.is_some()
                    || self
                        .scopes
                        .active
                        .get(&entry.resolved_path)
                        .and_then(Weak::upgrade)
                        .is_some()
                {
                    create_renewed_bookmark(&entry.url)
                } else {
                    // Temporarily activate security-scoped access just long enough to renew an
                    // unopened recent/occupied bookmark without leaking a scope lease.
                    // SAFETY: `entry.url` is a valid security-scoped NSURL resolved above.
                    let started = unsafe { entry.url.startAccessingSecurityScopedResource() };
                    let renewed = if started {
                        create_renewed_bookmark(&entry.url)
                    } else {
                        None
                    };
                    if started {
                        // SAFETY: matched with the `startAccessingSecurityScopedResource` call above.
                        unsafe { entry.url.stopAccessingSecurityScopedResource() };
                    }
                    renewed
                };
                relocations.push(BatchRelocation {
                    old_key: matched_key,
                    old_encoded: entry.encoded,
                    resolved_path: entry.resolved_path,
                    new_key,
                    relocated,
                    needs_renewal,
                    renewed_encoded,
                });
            }
            (
                results,
                relocations,
                unresolved_keys,
                resolved_keys,
                same_dest_resolved_keys,
                deferred_recent_keys,
            )
        });

        for key in &resolved_keys {
            self.pinned_unresolved_keys.remove(key);
        }
        for key in unresolved_keys {
            self.pinned_unresolved_keys.insert(key);
        }

        // Fixed-point pass 1: never overwrite ANY persisted key in `snapshot_entries`
        // (including unresolved destination entries or non-relocating entries for a different
        // file) unless that key itself is vacating with a valid renewal or already resolves
        // to the exact same destination file (e.g. crash recovery after Phase 1).
        let mut full_vacating_keys: HashSet<String> = relocations
            .iter()
            .filter(|r| r.renewed_encoded.is_some() && r.new_key != r.old_key)
            .map(|r| r.old_key.clone())
            .collect();
        let mut hard_pinned_keys: HashSet<String> = snapshot_entries
            .keys()
            .filter(|k| {
                !full_vacating_keys.contains(k.as_str())
                    && !same_dest_resolved_keys.contains(k.as_str())
            })
            .cloned()
            .collect();
        for r in &relocations {
            if r.needs_renewal && r.renewed_encoded.is_none() {
                hard_pinned_keys.insert(r.old_key.clone());
            }
        }
        loop {
            let mut changed = false;
            for r in &mut relocations {
                if r.renewed_encoded.is_some()
                    && r.new_key != r.old_key
                    && hard_pinned_keys.contains(&r.new_key)
                {
                    r.renewed_encoded = None;
                    full_vacating_keys.remove(&r.old_key);
                    hard_pinned_keys.insert(r.old_key.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        // Fixed-point pass 2 (Two-phase durability for `native-recent.json`):
        // In Phase 1, do NOT remove or overwrite any persisted key referenced by an
        // un-migrated recent entry (or already in `self.pending_vacations`). Persist
        // non-clobbering destination entries (e.g. `C -> C`) in Phase 1 while keeping `B`
        // intact on disk and deferring `A -> B` to Phase 2 (`finalize_vacated_bookmark_keys`).
        let mut phase1_protected_old_keys: HashSet<String> =
            self.pending_vacations.keys().cloned().collect();
        for r in &relocations {
            if r.renewed_encoded.is_some()
                && r.new_key != r.old_key
                && deferred_recent_keys.contains_key(&r.old_key)
            {
                phase1_protected_old_keys.insert(r.old_key.clone());
            }
        }
        let mut phase1_commit: Vec<bool> = relocations
            .iter()
            .map(|r| r.renewed_encoded.is_some())
            .collect();
        let mut phase1_pinned_keys = hard_pinned_keys;
        phase1_pinned_keys.extend(phase1_protected_old_keys.iter().cloned());
        loop {
            let mut changed = false;
            for (idx, r) in relocations.iter().enumerate() {
                if phase1_commit[idx]
                    && r.new_key != r.old_key
                    && phase1_pinned_keys.contains(&r.new_key)
                {
                    phase1_commit[idx] = false;
                    phase1_pinned_keys.insert(r.old_key.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        // Apply Phase-1 removals (ONLY for non-protected old keys) and Phase-1 additions,
        // then persist atomically.
        let has_phase1_commits = phase1_commit.iter().any(|&ok| ok);
        let batch_persisted = if has_phase1_commits {
            let pre_commit_entries = self.data.entries.clone();
            for (idx, r) in relocations.iter().enumerate() {
                if phase1_commit[idx]
                    && r.new_key != r.old_key
                    && !phase1_protected_old_keys.contains(&r.old_key)
                {
                    self.data.entries.remove(&r.old_key);
                }
            }
            for (idx, r) in relocations.iter().enumerate() {
                if phase1_commit[idx]
                    && let Some(ref encoded) = r.renewed_encoded
                {
                    self.data.entries.insert(r.new_key.clone(), encoded.clone());
                }
            }
            if self.persist().committed_on_disk() {
                true
            } else {
                self.data.entries = pre_commit_entries;
                false
            }
        } else {
            false
        };

        let mut scope_relocations = Vec::new();
        for (idx, r) in relocations.iter().enumerate() {
            if r.relocated {
                scope_relocations.push((PathBuf::from(&r.old_key), r.resolved_path.clone()));
            }
            if !r.needs_renewal {
                continue;
            }
            if batch_persisted && phase1_commit[idx] {
                if r.new_key != r.old_key
                    && let Some(blocking) = deferred_recent_keys.get(&r.old_key)
                {
                    self.pending_vacations.insert(
                        r.old_key.clone(),
                        PendingKeyVacation {
                            blocking_recent_paths: blocking.clone(),
                            dest_key: r.new_key.clone(),
                        },
                    );
                }
                self.session_aliases.remove(&r.new_key);
                self.unpersisted_reverse.remove(&r.resolved_path);
                if let Ok(canon) = std::fs::canonicalize(&r.resolved_path) {
                    self.session_aliases
                        .remove(canon.to_string_lossy().as_ref());
                    self.unpersisted_reverse.remove(&canon);
                }
            } else {
                if batch_persisted
                    && !phase1_commit[idx]
                    && let Some(ref renewed) = r.renewed_encoded
                {
                    self.deferred_commits
                        .retain(|c| c.old_key != r.old_key || c.new_key != r.new_key);
                    self.deferred_commits.push(DeferredKeyCommit {
                        old_key: r.old_key.clone(),
                        new_key: r.new_key.clone(),
                        resolved_path: r.resolved_path.clone(),
                        renewed_encoded: renewed.clone(),
                        blocking_recent_paths: deferred_recent_keys
                            .get(&r.old_key)
                            .cloned()
                            .unwrap_or_default(),
                    });
                }
                self.session_aliases
                    .insert(r.new_key.clone(), r.old_encoded.clone());
                let canon_resolved = std::fs::canonicalize(&r.resolved_path)
                    .ok()
                    .filter(|c| c != &r.resolved_path);
                if let Some(ref canon) = canon_resolved {
                    self.session_aliases
                        .insert(canon.to_string_lossy().into_owned(), r.old_encoded.clone());
                }
                if r.relocated {
                    let orig_persisted = snapshot_unpersisted_reverse
                        .get(Path::new(&r.old_key))
                        .cloned()
                        .unwrap_or_else(|| PathBuf::from(&r.old_key));
                    self.unpersisted_reverse
                        .insert(r.resolved_path.clone(), orig_persisted.clone());
                    if let Some(canon) = canon_resolved {
                        self.unpersisted_reverse.insert(canon, orig_persisted);
                    }
                }
            }
        }
        self.scopes.apply_batch_relocations(&scope_relocations);
        results
    }

    fn finalize_vacated_bookmark_keys(&mut self, migrated_recent_paths: &[PathBuf]) -> bool {
        if migrated_recent_paths.is_empty()
            || (self.pending_vacations.is_empty() && self.deferred_commits.is_empty())
        {
            return false;
        }
        let prev_vacations = self.pending_vacations.clone();
        let prev_deferred = self.deferred_commits.clone();
        for vacation in self.pending_vacations.values_mut() {
            for migrated in migrated_recent_paths {
                vacation.blocking_recent_paths.remove(migrated);
            }
        }
        let newly_vacated: HashSet<String> = self
            .pending_vacations
            .iter()
            .filter(|(_, v)| v.blocking_recent_paths.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        if newly_vacated.is_empty() {
            return false;
        }

        let mut available_keys = newly_vacated.clone();
        let mut commit_mask = vec![false; self.deferred_commits.len()];
        loop {
            let mut changed = false;
            for (idx, commit) in self.deferred_commits.iter().enumerate() {
                if commit_mask[idx] {
                    continue;
                }
                let blocked_by_vacation = self.pending_vacations.contains_key(&commit.new_key)
                    && !newly_vacated.contains(&commit.new_key);
                let blocked_by_unresolved = self.pinned_unresolved_keys.contains(&commit.new_key);
                let dest_free = available_keys.contains(&commit.new_key)
                    || !self.data.entries.contains_key(&commit.new_key);
                if !blocked_by_vacation && !blocked_by_unresolved && dest_free {
                    commit_mask[idx] = true;
                    if commit.blocking_recent_paths.is_empty() {
                        available_keys.insert(commit.old_key.clone());
                    }
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let pre_commit_entries = self.data.entries.clone();
        for key in &newly_vacated {
            if let Some(vac) = self.pending_vacations.get(key)
                && self.data.entries.contains_key(&vac.dest_key)
            {
                self.data.entries.remove(key);
            }
        }
        for (idx, commit) in self.deferred_commits.iter().enumerate() {
            if commit_mask[idx] && commit.blocking_recent_paths.is_empty() {
                self.data.entries.remove(&commit.old_key);
            }
        }
        for (idx, commit) in self.deferred_commits.iter().enumerate() {
            if commit_mask[idx] {
                self.data
                    .entries
                    .insert(commit.new_key.clone(), commit.renewed_encoded.clone());
            }
        }

        if !self.persist().committed_on_disk() {
            self.data.entries = pre_commit_entries;
            self.pending_vacations = prev_vacations;
            self.deferred_commits = prev_deferred;
            return false;
        }

        for key in &newly_vacated {
            self.pending_vacations.remove(key);
        }
        let mut remaining_deferred = Vec::new();
        for (idx, commit) in self.deferred_commits.drain(..).enumerate() {
            if commit_mask[idx] {
                if !commit.blocking_recent_paths.is_empty() {
                    self.pending_vacations.insert(
                        commit.old_key.clone(),
                        PendingKeyVacation {
                            blocking_recent_paths: commit.blocking_recent_paths,
                            dest_key: commit.new_key.clone(),
                        },
                    );
                }
                self.session_aliases.remove(&commit.new_key);
                self.unpersisted_reverse.remove(&commit.resolved_path);
                if let Ok(canon) = std::fs::canonicalize(&commit.resolved_path) {
                    self.session_aliases
                        .remove(canon.to_string_lossy().as_ref());
                    self.unpersisted_reverse.remove(&canon);
                }
            } else {
                remaining_deferred.push(commit);
            }
        }
        self.deferred_commits = remaining_deferred;
        true
    }
}

#[cfg(test)]
pub(crate) struct TestScopeHandle {
    path: PathBuf,
    stops: Arc<std::sync::Mutex<Vec<PathBuf>>>,
}

#[cfg(test)]
impl Drop for TestScopeHandle {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.stops.lock() {
            guard.push(self.path.clone());
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
struct TestPendingKeyVacation {
    blocking_recent_paths: HashSet<PathBuf>,
    dest_key: PathBuf,
}

#[cfg(test)]
#[derive(Clone, Debug)]
struct TestDeferredKeyCommit {
    old_key: PathBuf,
    new_key: PathBuf,
    resolved_path: PathBuf,
    blocking_recent_paths: HashSet<PathBuf>,
}

#[cfg(test)]
pub(crate) struct TestBookmarkHarness {
    storage_path: Option<PathBuf>,
    entries: BTreeMap<PathBuf, PathBuf>,
    session_aliases: BTreeMap<PathBuf, PathBuf>,
    unpersisted_reverse: BTreeMap<PathBuf, PathBuf>,
    pinned_unresolved_keys: HashSet<PathBuf>,
    pending_vacations: BTreeMap<PathBuf, TestPendingKeyVacation>,
    deferred_commits: Vec<TestDeferredKeyCommit>,
    unresolved_bookmarks: HashSet<PathBuf>,
    fail_renewals: HashSet<PathBuf>,
    fail_all_renewals: bool,
    fail_persist: bool,
    last_durability_error: Option<String>,
    scopes: ScopeTable<TestScopeHandle>,
    pub(crate) starts: Arc<std::sync::Mutex<Vec<PathBuf>>>,
    pub(crate) stops: Arc<std::sync::Mutex<Vec<PathBuf>>>,
}

#[cfg(test)]
impl Global for TestBookmarkHarness {}

#[cfg(test)]
impl TestBookmarkHarness {
    pub(crate) fn new() -> Self {
        Self {
            storage_path: None,
            entries: BTreeMap::new(),
            session_aliases: BTreeMap::new(),
            unpersisted_reverse: BTreeMap::new(),
            pinned_unresolved_keys: HashSet::new(),
            pending_vacations: BTreeMap::new(),
            deferred_commits: Vec::new(),
            unresolved_bookmarks: HashSet::new(),
            fail_renewals: HashSet::new(),
            fail_all_renewals: false,
            fail_persist: false,
            last_durability_error: None,
            scopes: ScopeTable::default(),
            starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            stops: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn with_storage_path(storage_path: PathBuf) -> Self {
        let mut this = Self::new();
        this.storage_path = Some(storage_path);
        this
    }

    pub(crate) fn last_durability_error(&self) -> Option<&str> {
        self.last_durability_error.as_deref()
    }

    fn persist_entries(&mut self) -> PersistOutcome {
        if let Some(ref storage_path) = self.storage_path {
            let file = BookmarkFile {
                entries: self
                    .entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.to_string_lossy().into_owned(),
                        )
                    })
                    .collect(),
            };
            let (outcome, durability_error) = persist_bookmark_file(&file, storage_path);
            self.last_durability_error = durability_error;
            outcome
        } else if self.fail_persist {
            PersistOutcome::NotReplaced
        } else {
            self.last_durability_error = None;
            PersistOutcome::Synced
        }
    }

    /// Persist the current registered entries to the harness's backing bookmark file
    /// (for tests simulating a prior session's bookmarks on disk before restart).
    pub(crate) fn write_initial_storage(&self) {
        if let Some(ref storage_path) = self.storage_path {
            let file = BookmarkFile {
                entries: self
                    .entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.to_string_lossy().into_owned(),
                        )
                    })
                    .collect(),
            };
            file.save(storage_path).unwrap();
        }
    }

    /// Load simulated persisted bookmarks back from the backing bookmark file on disk.
    pub(crate) fn from_storage_path(storage_path: PathBuf) -> Self {
        let file = BookmarkFile::load(&storage_path);
        let mut this = Self::with_storage_path(storage_path);
        for (k, v) in file.entries {
            this.entries.insert(PathBuf::from(k), PathBuf::from(v));
        }
        this
    }

    /// Register a simulated persisted bookmark whose stored key `old_key` now resolves to
    /// `resolved_target` (mimicking a folder/file moved or renamed while the app was closed).
    pub(crate) fn register_bookmark(&mut self, old_key: PathBuf, resolved_target: PathBuf) {
        self.entries.insert(old_key, resolved_target);
    }

    /// Force bookmark renewal to fail for every renamed bookmark in this harness.
    pub(crate) fn set_fail_all_renewals(&mut self, fail: bool) {
        self.fail_all_renewals = fail;
    }

    /// Force bookmark disk persistence to fail when recording new bookmarks.
    pub(crate) fn set_fail_persist(&mut self, fail: bool) {
        self.fail_persist = fail;
    }

    /// Force bookmark renewal to fail when resolving `old_key`.
    pub(crate) fn fail_renewal_for(&mut self, old_key: PathBuf) {
        self.fail_renewals.insert(old_key);
    }

    /// Simulate a persisted bookmark whose resolution fails (e.g. unmounted volume).
    pub(crate) fn mark_unresolved(&mut self, key: PathBuf) {
        self.unresolved_bookmarks.insert(key);
    }

    /// Mirror `BookmarkStore::record_path`: retire obsolete relocations, attempt to persist
    /// any conflicting unpersisted moved target Q before replacing P, and clear conflicting
    /// reverse aliases so Q and replacement P never collapse into one path.
    pub(crate) fn record_path(&mut self, path: &Path) {
        self.record_path_with_mode(path, true);
    }

    pub(crate) fn record_save_path(&mut self, path: &Path) {
        self.record_path_with_mode(path, false);
    }

    fn is_key_pinned_for_other(&self, path: &Path, canonical: &Path) -> bool {
        self.pinned_unresolved_keys.contains(path)
            || self.pinned_unresolved_keys.contains(canonical)
            || self.pending_vacations.contains_key(path)
            || self.pending_vacations.contains_key(canonical)
    }

    fn record_path_with_mode(&mut self, path: &Path, allow_replace_pinned: bool) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !allow_replace_pinned && self.is_key_pinned_for_other(path, &canonical) {
            self.session_aliases
                .insert(path.to_path_buf(), path.to_path_buf());
            if canonical != path {
                self.session_aliases.insert(canonical.clone(), canonical);
            }
            return;
        }
        self.scopes.retire_relocation(path);
        if canonical != path {
            self.scopes.retire_relocation(&canonical);
        }
        let conflicting_targets: Vec<(PathBuf, PathBuf)> = self
            .unpersisted_reverse
            .iter()
            .filter_map(|(new_base, old_base)| {
                let conflicts = old_base == &canonical
                    || old_base == path
                    || same_or_canonical_path(old_base, &canonical);
                conflicts.then(|| (new_base.clone(), old_base.clone()))
            })
            .collect();

        let pre_commit_entries = self.entries.clone();
        let mut refreshed_targets: Vec<PathBuf> = Vec::new();
        for (target, old_base) in &conflicting_targets {
            let renewal_blocked = self.fail_all_renewals
                || self.fail_renewals.contains(old_base)
                || self.fail_renewals.contains(target);
            if !renewal_blocked && !self.entries.contains_key(target) {
                self.entries.insert(target.clone(), target.clone());
                refreshed_targets.push(target.clone());
            }
        }

        self.entries.insert(path.to_path_buf(), path.to_path_buf());
        if canonical != path {
            self.entries.insert(canonical.clone(), canonical.clone());
        }
        if !self.persist_entries().committed_on_disk() {
            self.entries = pre_commit_entries;
            self.session_aliases
                .insert(path.to_path_buf(), path.to_path_buf());
            if canonical != path {
                self.session_aliases
                    .insert(canonical.clone(), canonical.clone());
            }
            return;
        }
        self.pinned_unresolved_keys.remove(path);
        self.pinned_unresolved_keys.remove(&canonical);
        self.pending_vacations.remove(path);
        self.pending_vacations.remove(&canonical);
        self.deferred_commits
            .retain(|c| c.new_key != path && c.new_key != canonical);
        for target in &refreshed_targets {
            self.session_aliases.remove(target);
        }
        for (target, _) in &conflicting_targets {
            self.unpersisted_reverse.remove(target);
        }
        self.session_aliases.remove(path);
        self.session_aliases.remove(&canonical);
        self.unpersisted_reverse.remove(path);
        self.unpersisted_reverse.remove(&canonical);
    }

    pub(crate) fn active_scope_count(&self) -> usize {
        self.scopes.active_count()
    }

    pub(crate) fn unpersisted_reverse_for(&self, resolved: &Path) -> Option<&Path> {
        self.unpersisted_reverse.get(resolved).map(PathBuf::as_path)
    }

    pub(crate) fn remap_only(&self, path: &Path) -> PathBuf {
        self.scopes
            .remap_path(path)
            .unwrap_or_else(|| path.to_path_buf())
    }

    fn find_in_map(map: &BTreeMap<PathBuf, PathBuf>, target: &Path) -> Option<(PathBuf, PathBuf)> {
        if let Some(resolved) = map.get(target) {
            return Some((target.to_path_buf(), resolved.clone()));
        }
        for ancestor in target.ancestors().skip(1) {
            if let Some(resolved) = map.get(ancestor) {
                return Some((ancestor.to_path_buf(), resolved.clone()));
            }
        }
        None
    }

    fn find_entry_in(
        entries: &BTreeMap<PathBuf, PathBuf>,
        session_aliases: &BTreeMap<PathBuf, PathBuf>,
        target: &Path,
    ) -> Option<(PathBuf, PathBuf)> {
        let persisted = Self::find_in_map(entries, target);
        let aliased = Self::find_in_map(session_aliases, target);
        match (persisted, aliased) {
            (Some((pk, pr)), Some((ak, ar))) => {
                if ak.components().count() >= pk.components().count() {
                    Some((ak, ar))
                } else {
                    Some((pk, pr))
                }
            }
            (Some(p), None) => Some(p),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    fn find_entry(&self, target: &Path) -> Option<(PathBuf, PathBuf)> {
        Self::find_entry_in(&self.entries, &self.session_aliases, target)
    }

    fn reverse_alias_conflicts(&self, old_base: &Path, candidate: &Path) -> bool {
        let old_depth = old_base.components().count();
        if self.scopes.retired_overrides.contains(old_base) {
            return true;
        }
        for ancestor in candidate.ancestors() {
            if ancestor.components().count() < old_depth {
                break;
            }
            if self.scopes.retired_overrides.contains(ancestor) {
                return true;
            }
        }
        let persisted_conflicts = match Self::find_in_map(&self.entries, candidate) {
            Some((pk, _)) => {
                pk.components().count() > old_depth || !same_or_canonical_path(&pk, old_base)
            }
            None => true,
        };
        persisted_conflicts
            || Self::find_in_map(&self.session_aliases, candidate).is_some_and(|(ak, _)| {
                ak.components().count() >= old_depth && !self.unpersisted_reverse.contains_key(&ak)
            })
    }

    fn has_unshadowed_persisted_at_depth(&self, target: &Path, min_depth: usize) -> bool {
        let Some((pk, _)) = Self::find_in_map(&self.entries, target) else {
            return false;
        };
        let p_depth = pk.components().count();
        if p_depth < min_depth {
            return false;
        }
        !Self::find_in_map(&self.session_aliases, target)
            .is_some_and(|(ak, _)| ak.components().count() >= p_depth)
    }

    fn matching_unpersisted_base<'a>(&'a self, target: &'a Path) -> Option<(&'a Path, &'a Path)> {
        if let Some(old_base) = self.unpersisted_reverse.get(target) {
            let depth = target.components().count();
            if !self.has_unshadowed_persisted_at_depth(target, depth) {
                return Some((target, old_base.as_path()));
            }
        }
        for ancestor in target.ancestors().skip(1) {
            if let Some(old_base) = self.unpersisted_reverse.get(ancestor) {
                let depth = ancestor.components().count();
                if !self.has_unshadowed_persisted_at_depth(target, depth) {
                    return Some((ancestor, old_base.as_path()));
                }
                return None;
            }
        }
        None
    }

    pub(crate) fn has_persisted_bookmark(&self, target: &Path) -> bool {
        if self.matching_unpersisted_base(target).is_some() {
            return false;
        }
        let Some((pk, _)) = Self::find_in_map(&self.entries, target) else {
            return false;
        };
        let p_depth = pk.components().count();
        !Self::find_in_map(&self.session_aliases, target)
            .is_some_and(|(ak, _)| ak.components().count() >= p_depth)
    }

    pub(crate) fn persistable_path(&self, path: &Path) -> PathBuf {
        if let Some((new_base, old_base)) = self.matching_unpersisted_base(path) {
            let candidate = if new_base == path {
                old_base.to_path_buf()
            } else if let Ok(rel) = path.strip_prefix(new_base) {
                old_base.join(rel)
            } else {
                return path.to_path_buf();
            };
            if self.reverse_alias_conflicts(old_base, &candidate) {
                return path.to_path_buf();
            }
            return candidate;
        }
        path.to_path_buf()
    }

    pub(crate) fn acquire_test(&mut self, path: &Path) -> (PathBuf, Option<Arc<TestScopeHandle>>) {
        self.acquire_test_with_mode(path, false)
    }

    pub(crate) fn acquire_explicit_test(
        &mut self,
        path: &Path,
    ) -> (PathBuf, Option<Arc<TestScopeHandle>>) {
        self.acquire_test_with_mode(path, true)
    }

    fn acquire_test_with_mode(
        &mut self,
        path: &Path,
        explicit: bool,
    ) -> (PathBuf, Option<Arc<TestScopeHandle>>) {
        let lookup_path = if explicit {
            path.to_path_buf()
        } else {
            self.remap_only(path)
        };
        let Some((matched_key, resolved_base)) = self.find_entry(&lookup_path) else {
            return (lookup_path, None);
        };
        if self.unresolved_bookmarks.contains(&matched_key) {
            return (lookup_path, None);
        }
        let exact_match = matched_key == lookup_path;
        let final_path = if exact_match {
            resolved_base.clone()
        } else if let Ok(rel) = lookup_path.strip_prefix(&matched_key) {
            resolved_base.join(rel)
        } else {
            lookup_path.clone()
        };
        if explicit && !same_or_canonical_path(&final_path, &lookup_path) {
            return (lookup_path, None);
        }
        let starts = Arc::clone(&self.starts);
        let stops = Arc::clone(&self.stops);
        let resolved_for_handle = resolved_base.clone();
        let scope = self.scopes.acquire_or_start(&resolved_base, move || {
            if let Ok(mut guard) = starts.lock() {
                guard.push(resolved_for_handle.clone());
            }
            Some(TestScopeHandle {
                path: resolved_for_handle,
                stops,
            })
        });
        if resolved_base != matched_key && !explicit {
            self.scopes
                .record_relocation(matched_key.clone(), resolved_base.clone());
            let dest_occupied = self.entries.contains_key(&resolved_base);
            let renewal_blocked = dest_occupied
                || self.fail_all_renewals
                || self.fail_renewals.contains(&matched_key)
                || self
                    .unpersisted_reverse
                    .get(&matched_key)
                    .is_some_and(|orig| self.fail_renewals.contains(orig));
            let mut renewed_and_persisted = false;
            if !renewal_blocked {
                let pre_commit_entries = self.entries.clone();
                self.entries.remove(&matched_key);
                self.entries
                    .insert(resolved_base.clone(), resolved_base.clone());
                if self.persist_entries().committed_on_disk() {
                    renewed_and_persisted = true;
                    self.session_aliases.remove(&resolved_base);
                    self.unpersisted_reverse.remove(&resolved_base);
                    if let Ok(canon) = std::fs::canonicalize(&resolved_base) {
                        self.session_aliases.remove(&canon);
                        self.unpersisted_reverse.remove(&canon);
                    }
                } else {
                    self.entries = pre_commit_entries;
                }
            }
            if !renewed_and_persisted {
                // Keep original persisted key intact and alias working bookmark data in memory.
                self.session_aliases
                    .insert(resolved_base.clone(), resolved_base.clone());
                let orig_persisted = self
                    .unpersisted_reverse
                    .get(&matched_key)
                    .cloned()
                    .unwrap_or_else(|| matched_key.clone());
                self.unpersisted_reverse
                    .insert(resolved_base.clone(), orig_persisted.clone());
                if let Ok(canon) = std::fs::canonicalize(&resolved_base)
                    && canon != resolved_base
                {
                    self.session_aliases
                        .insert(canon.clone(), resolved_base.clone());
                    self.unpersisted_reverse.insert(canon, orig_persisted);
                }
            }
        }
        (final_path, scope)
    }

    fn acquire_persisted_recent_test(
        &mut self,
        target: &Path,
        matched_key: &Path,
        resolved_base: &Path,
    ) -> RecentBookmarkLookup {
        if self.unresolved_bookmarks.contains(matched_key) {
            self.pinned_unresolved_keys
                .insert(matched_key.to_path_buf());
            return RecentBookmarkLookup::Unavailable(target.to_path_buf());
        }
        self.pinned_unresolved_keys.remove(matched_key);
        let exact_match = matched_key == target;
        let final_path = if exact_match {
            resolved_base.to_path_buf()
        } else if let Ok(rel) = target.strip_prefix(matched_key) {
            resolved_base.join(rel)
        } else {
            target.to_path_buf()
        };
        let starts = Arc::clone(&self.starts);
        let stops = Arc::clone(&self.stops);
        let resolved_for_handle = resolved_base.to_path_buf();
        let scope = self.scopes.acquire_or_start(resolved_base, move || {
            if let Ok(mut guard) = starts.lock() {
                guard.push(resolved_for_handle.clone());
            }
            Some(TestScopeHandle {
                path: resolved_for_handle,
                stops,
            })
        });
        if resolved_base != matched_key && !self.pending_vacations.contains_key(matched_key) {
            let dest_occupied = self.entries.contains_key(resolved_base);
            let renewal_blocked =
                dest_occupied || self.fail_all_renewals || self.fail_renewals.contains(matched_key);
            if !renewal_blocked {
                let pre_commit_entries = self.entries.clone();
                self.entries.remove(matched_key);
                self.entries
                    .insert(resolved_base.to_path_buf(), resolved_base.to_path_buf());
                if self.persist_entries().committed_on_disk() {
                    self.session_aliases.remove(resolved_base);
                    self.unpersisted_reverse.remove(resolved_base);
                } else {
                    self.entries = pre_commit_entries;
                }
            }
        }
        RecentBookmarkLookup::Ready {
            path: final_path,
            scope: scope.map(ScopeGuard::from_test),
        }
    }

    pub(crate) fn acquire_recent_test(&mut self, path: &Path) -> RecentBookmarkLookup {
        if let Some((persisted_key, resolved_base)) = Self::find_in_map(&self.entries, path) {
            let pinned_unresolved = self.pinned_unresolved_keys.contains(&persisted_key);
            let foreign_alias_at_key = self
                .unpersisted_reverse
                .get(&persisted_key)
                .is_some_and(|orig| !same_or_canonical_path(orig, &persisted_key));
            let alias_overrides =
                Self::find_in_map(&self.session_aliases, path).is_some_and(|(ak, _)| {
                    ak.components().count() >= persisted_key.components().count()
                });
            if pinned_unresolved || foreign_alias_at_key || !alias_overrides {
                return self.acquire_persisted_recent_test(path, &persisted_key, &resolved_base);
            }
        }
        let (resolved, scope) = self.acquire_test(path);
        RecentBookmarkLookup::Ready {
            path: resolved,
            scope: scope.map(ScopeGuard::from_test),
        }
    }

    pub(crate) fn persisted_entries(&self) -> &BTreeMap<PathBuf, PathBuf> {
        &self.entries
    }

    pub(crate) fn resolve_saved_batch_test(
        &mut self,
        queries: &[SavedBatchQuery],
    ) -> Vec<(PathBuf, Option<Arc<TestScopeHandle>>)> {
        if queries.is_empty() {
            return Vec::new();
        }
        struct BatchRelocation {
            old_key: PathBuf,
            resolved_base: PathBuf,
            needs_renewal: bool,
            renewable: bool,
        }

        let snapshot_entries = self.entries.clone();
        let snapshot_aliases = self.session_aliases.clone();
        let snapshot_unpersisted_reverse = self.unpersisted_reverse.clone();

        let mut results = Vec::with_capacity(queries.len());
        let mut touched: BTreeMap<PathBuf, Option<PathBuf>> = BTreeMap::new();
        let mut deferred_recent_keys: BTreeMap<PathBuf, HashSet<PathBuf>> = BTreeMap::new();

        for query in queries {
            let lookup_path = self.remap_only(&query.path);
            let matched = if query.defer_key_reuse {
                Self::find_in_map(&snapshot_entries, &lookup_path).or_else(|| {
                    Self::find_entry_in(&snapshot_entries, &snapshot_aliases, &lookup_path)
                })
            } else {
                Self::find_entry_in(&snapshot_entries, &snapshot_aliases, &lookup_path)
            };
            let Some((matched_key, resolved_base)) = matched else {
                results.push((lookup_path, None));
                continue;
            };
            if query.defer_key_reuse {
                deferred_recent_keys
                    .entry(matched_key.clone())
                    .or_default()
                    .insert(query.path.clone());
            }
            if self.unresolved_bookmarks.contains(&matched_key) {
                touched.insert(matched_key, None);
                results.push((lookup_path, None));
                continue;
            }
            let exact_match = matched_key == lookup_path;
            let final_path = if exact_match {
                resolved_base.clone()
            } else if let Ok(rel) = lookup_path.strip_prefix(&matched_key) {
                resolved_base.join(rel)
            } else {
                lookup_path
            };
            let scope = if query.acquire_scope {
                let starts = Arc::clone(&self.starts);
                let stops = Arc::clone(&self.stops);
                let resolved_for_handle = resolved_base.clone();
                self.scopes.acquire_or_start(&resolved_base, move || {
                    if let Ok(mut guard) = starts.lock() {
                        guard.push(resolved_for_handle.clone());
                    }
                    Some(TestScopeHandle {
                        path: resolved_for_handle,
                        stops,
                    })
                })
            } else {
                None
            };
            touched.entry(matched_key).or_insert(Some(resolved_base));
            results.push((final_path, scope));
        }

        // Also resolve all occupied destination keys in `snapshot_entries` (and
        // transitive chains) against the same immutable snapshot.
        let mut pending_dests: VecDeque<PathBuf> = touched
            .iter()
            .filter_map(|(old_key, resolved)| {
                let dest = resolved.as_ref()?;
                (dest != old_key).then(|| dest.clone())
            })
            .collect();
        while let Some(dest_key) = pending_dests.pop_front() {
            let mut candidates = vec![dest_key.clone()];
            if let Ok(canon) = std::fs::canonicalize(&dest_key)
                && canon != dest_key
            {
                candidates.push(canon);
            }
            for cand in candidates {
                if touched.contains_key(&cand) {
                    continue;
                }
                let Some(next_resolved) = snapshot_entries.get(&cand).cloned() else {
                    continue;
                };
                if self.unresolved_bookmarks.contains(&cand) {
                    touched.insert(cand, None);
                } else {
                    if next_resolved != cand {
                        pending_dests.push_back(next_resolved.clone());
                    }
                    touched.insert(cand, Some(next_resolved));
                }
            }
        }

        let mut same_dest_resolved_keys = HashSet::new();
        for (key, maybe_resolved) in &touched {
            match maybe_resolved {
                Some(dest) => {
                    self.pinned_unresolved_keys.remove(key);
                    if dest == key {
                        same_dest_resolved_keys.insert(key.clone());
                    }
                }
                None => {
                    if snapshot_entries.contains_key(key) {
                        self.pinned_unresolved_keys.insert(key.clone());
                    }
                }
            }
        }

        let mut relocations: Vec<BatchRelocation> = touched
            .into_iter()
            .filter_map(|(old_key, resolved)| {
                let resolved_base = resolved?;
                (old_key != resolved_base).then(|| {
                    let renewal_blocked = self.fail_all_renewals
                        || self.fail_renewals.contains(&old_key)
                        || snapshot_unpersisted_reverse
                            .get(&old_key)
                            .is_some_and(|orig| self.fail_renewals.contains(orig));
                    BatchRelocation {
                        old_key,
                        resolved_base,
                        needs_renewal: true,
                        renewable: !renewal_blocked,
                    }
                })
            })
            .collect();

        // Fixed-point pass 1: pin EVERY persisted key in `snapshot_entries` that is NOT
        // vacating to a different destination with a valid renewal in this batch and NOT
        // already resolving to the exact same destination file (crash recovery after Phase 1).
        let mut full_vacating_keys: HashSet<PathBuf> = relocations
            .iter()
            .filter(|r| r.renewable && r.resolved_base != r.old_key)
            .map(|r| r.old_key.clone())
            .collect();
        let mut hard_pinned_keys: HashSet<PathBuf> = snapshot_entries
            .keys()
            .filter(|k| !full_vacating_keys.contains(*k) && !same_dest_resolved_keys.contains(*k))
            .cloned()
            .collect();
        for r in &relocations {
            if r.needs_renewal && !r.renewable {
                hard_pinned_keys.insert(r.old_key.clone());
            }
        }
        loop {
            let mut changed = false;
            for r in &mut relocations {
                if r.renewable && hard_pinned_keys.contains(&r.resolved_base) {
                    r.renewable = false;
                    full_vacating_keys.remove(&r.old_key);
                    hard_pinned_keys.insert(r.old_key.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        // Fixed-point pass 2 (Two-phase durability for `native-recent.json`).
        let mut phase1_protected_old_keys: HashSet<PathBuf> =
            self.pending_vacations.keys().cloned().collect();
        for r in &relocations {
            if r.renewable
                && r.resolved_base != r.old_key
                && deferred_recent_keys.contains_key(&r.old_key)
            {
                phase1_protected_old_keys.insert(r.old_key.clone());
            }
        }
        let mut phase1_commit: Vec<bool> = relocations.iter().map(|r| r.renewable).collect();
        let mut phase1_pinned_keys = hard_pinned_keys;
        phase1_pinned_keys.extend(phase1_protected_old_keys.iter().cloned());
        loop {
            let mut changed = false;
            for (idx, r) in relocations.iter().enumerate() {
                if phase1_commit[idx]
                    && r.resolved_base != r.old_key
                    && phase1_pinned_keys.contains(&r.resolved_base)
                {
                    phase1_commit[idx] = false;
                    phase1_pinned_keys.insert(r.old_key.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let has_phase1_commits = phase1_commit.iter().any(|&ok| ok);
        let batch_persisted = if has_phase1_commits {
            let pre_commit_entries = self.entries.clone();
            for (idx, r) in relocations.iter().enumerate() {
                if phase1_commit[idx] && !phase1_protected_old_keys.contains(&r.old_key) {
                    self.entries.remove(&r.old_key);
                }
            }
            for (idx, r) in relocations.iter().enumerate() {
                if phase1_commit[idx] {
                    self.entries
                        .insert(r.resolved_base.clone(), r.resolved_base.clone());
                }
            }
            if self.persist_entries().committed_on_disk() {
                true
            } else {
                self.entries = pre_commit_entries;
                false
            }
        } else {
            false
        };

        let mut scope_relocations = Vec::new();
        for (idx, r) in relocations.iter().enumerate() {
            scope_relocations.push((r.old_key.clone(), r.resolved_base.clone()));
            if !r.needs_renewal {
                continue;
            }
            if batch_persisted && phase1_commit[idx] {
                if r.resolved_base != r.old_key
                    && let Some(blocking) = deferred_recent_keys.get(&r.old_key)
                {
                    self.pending_vacations.insert(
                        r.old_key.clone(),
                        TestPendingKeyVacation {
                            blocking_recent_paths: blocking.clone(),
                            dest_key: r.resolved_base.clone(),
                        },
                    );
                }
                self.session_aliases.remove(&r.resolved_base);
                self.unpersisted_reverse.remove(&r.resolved_base);
                if let Ok(canon) = std::fs::canonicalize(&r.resolved_base) {
                    self.session_aliases.remove(&canon);
                    self.unpersisted_reverse.remove(&canon);
                }
            } else {
                if batch_persisted && !phase1_commit[idx] && r.renewable {
                    self.deferred_commits
                        .retain(|c| c.old_key != r.old_key || c.new_key != r.resolved_base);
                    self.deferred_commits.push(TestDeferredKeyCommit {
                        old_key: r.old_key.clone(),
                        new_key: r.resolved_base.clone(),
                        resolved_path: r.resolved_base.clone(),
                        blocking_recent_paths: deferred_recent_keys
                            .get(&r.old_key)
                            .cloned()
                            .unwrap_or_default(),
                    });
                }
                self.session_aliases
                    .insert(r.resolved_base.clone(), r.resolved_base.clone());
                let orig_persisted = snapshot_unpersisted_reverse
                    .get(&r.old_key)
                    .cloned()
                    .unwrap_or_else(|| r.old_key.clone());
                self.unpersisted_reverse
                    .insert(r.resolved_base.clone(), orig_persisted.clone());
                if let Ok(canon) = std::fs::canonicalize(&r.resolved_base)
                    && canon != r.resolved_base
                {
                    self.session_aliases
                        .insert(canon.clone(), r.resolved_base.clone());
                    self.unpersisted_reverse.insert(canon, orig_persisted);
                }
            }
        }
        self.scopes.apply_batch_relocations(&scope_relocations);
        results
    }

    pub(crate) fn finalize_vacated_bookmark_keys_test(
        &mut self,
        migrated_recent_paths: &[PathBuf],
    ) -> bool {
        if migrated_recent_paths.is_empty()
            || (self.pending_vacations.is_empty() && self.deferred_commits.is_empty())
        {
            return false;
        }
        let prev_vacations = self.pending_vacations.clone();
        let prev_deferred = self.deferred_commits.clone();
        for vacation in self.pending_vacations.values_mut() {
            for migrated in migrated_recent_paths {
                vacation.blocking_recent_paths.remove(migrated);
            }
        }
        let newly_vacated: HashSet<PathBuf> = self
            .pending_vacations
            .iter()
            .filter(|(_, v)| v.blocking_recent_paths.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        if newly_vacated.is_empty() {
            return false;
        }

        let mut available_keys = newly_vacated.clone();
        let mut commit_mask = vec![false; self.deferred_commits.len()];
        loop {
            let mut changed = false;
            for (idx, commit) in self.deferred_commits.iter().enumerate() {
                if commit_mask[idx] {
                    continue;
                }
                let blocked_by_vacation = self.pending_vacations.contains_key(&commit.new_key)
                    && !newly_vacated.contains(&commit.new_key);
                let blocked_by_unresolved = self.pinned_unresolved_keys.contains(&commit.new_key);
                let dest_free = available_keys.contains(&commit.new_key)
                    || !self.entries.contains_key(&commit.new_key);
                if !blocked_by_vacation && !blocked_by_unresolved && dest_free {
                    commit_mask[idx] = true;
                    if commit.blocking_recent_paths.is_empty() {
                        available_keys.insert(commit.old_key.clone());
                    }
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let pre_commit_entries = self.entries.clone();
        for key in &newly_vacated {
            if let Some(vac) = self.pending_vacations.get(key)
                && self.entries.contains_key(&vac.dest_key)
            {
                self.entries.remove(key);
            }
        }
        for (idx, commit) in self.deferred_commits.iter().enumerate() {
            if commit_mask[idx] && commit.blocking_recent_paths.is_empty() {
                self.entries.remove(&commit.old_key);
            }
        }
        for (idx, commit) in self.deferred_commits.iter().enumerate() {
            if commit_mask[idx] {
                self.entries
                    .insert(commit.new_key.clone(), commit.new_key.clone());
            }
        }

        if !self.persist_entries().committed_on_disk() {
            self.entries = pre_commit_entries;
            self.pending_vacations = prev_vacations;
            self.deferred_commits = prev_deferred;
            return false;
        }

        for key in &newly_vacated {
            self.pending_vacations.remove(key);
        }
        let mut remaining_deferred = Vec::new();
        for (idx, commit) in self.deferred_commits.drain(..).enumerate() {
            if commit_mask[idx] {
                if !commit.blocking_recent_paths.is_empty() {
                    self.pending_vacations.insert(
                        commit.old_key.clone(),
                        TestPendingKeyVacation {
                            blocking_recent_paths: commit.blocking_recent_paths,
                            dest_key: commit.new_key.clone(),
                        },
                    );
                }
                self.session_aliases.remove(&commit.new_key);
                self.unpersisted_reverse.remove(&commit.resolved_path);
                if let Ok(canon) = std::fs::canonicalize(&commit.resolved_path) {
                    self.session_aliases.remove(&canon);
                    self.unpersisted_reverse.remove(&canon);
                }
            } else {
                remaining_deferred.push(commit);
            }
        }
        self.deferred_commits = remaining_deferred;
        true
    }
}

pub(crate) fn init(cx: &mut App) {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.try_global::<BookmarkStore>().is_none() {
            cx.set_global(BookmarkStore::load());
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    {
        let _ = cx;
    }
}

pub(crate) fn record(path: &Path, cx: &mut App) {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            cx.global_mut::<BookmarkStore>().record_path(path);
            return;
        }
    }
    #[cfg(test)]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            cx.global_mut::<TestBookmarkHarness>().record_path(path);
            return;
        }
    }
    let _ = (path, cx);
}

/// Record a bookmark during ordinary Save without overwriting a persisted key that is
/// currently pinned for another unresolved or un-migrated original file.
pub(crate) fn record_save(path: &Path, cx: &mut App) {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            cx.global_mut::<BookmarkStore>().record_save_path(path);
            return;
        }
    }
    #[cfg(test)]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            cx.global_mut::<TestBookmarkHarness>()
                .record_save_path(path);
            return;
        }
    }
    let _ = (path, cx);
}

/// Phase-2 commit: finalize deferred bookmark key reuses and remove old keys ONLY AFTER
/// `native-recent.json` has been durably rewritten on disk to drop references to those keys.
pub(crate) fn finalize_vacated_bookmark_keys(
    migrated_recent_paths: &[PathBuf],
    cx: &mut App,
) -> bool {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            return cx
                .global_mut::<BookmarkStore>()
                .finalize_vacated_bookmark_keys(migrated_recent_paths);
        }
    }
    #[cfg(test)]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            return cx
                .global_mut::<TestBookmarkHarness>()
                .finalize_vacated_bookmark_keys_test(migrated_recent_paths);
        }
    }
    let _ = (migrated_recent_paths, cx);
    false
}

/// Resolve an `Open Recent` path without following a live alias belonging to a different
/// original file when the key holds a pinned/unresolved original bookmark.
pub(crate) fn acquire_recent(path: &Path, cx: &mut App) -> RecentBookmarkLookup {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            return cx.global_mut::<BookmarkStore>().acquire_recent(path);
        }
    }
    #[cfg(test)]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            return cx
                .global_mut::<TestBookmarkHarness>()
                .acquire_recent_test(path);
        }
    }
    let _ = cx;
    RecentBookmarkLookup::Ready {
        path: path.to_path_buf(),
        scope: None,
    }
}

/// Resolve a batch of saved paths against a single immutable snapshot of the
/// persisted bookmark table, committing renewed bookmarks atomically afterwards.
/// Prevents rename chains (e.g. B -> C, A -> B) from clobbering each other mid-loop.
pub(crate) fn resolve_saved_batch(
    queries: &[SavedBatchQuery],
    cx: &mut App,
) -> Vec<ResolvedSavedPath> {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            return cx
                .global_mut::<BookmarkStore>()
                .resolve_saved_batch(queries);
        }
    }
    #[cfg(test)]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            return cx
                .global_mut::<TestBookmarkHarness>()
                .resolve_saved_batch_test(queries)
                .into_iter()
                .map(|(resolved, scope)| ResolvedSavedPath {
                    resolved,
                    scope: scope.map(ScopeGuard::from_test),
                })
                .collect();
        }
    }
    let _ = cx;
    queries
        .iter()
        .map(|query| {
            let _ = query.acquire_scope;
            ResolvedSavedPath {
                resolved: query.path.clone(),
                scope: None,
            }
        })
        .collect()
}

/// Resolve a bookmark path and acquire a refcounted security-scoped access lease.
/// Hold the returned `ScopeGuard` for as long as the consumer (tab/project) needs access.
pub(crate) fn acquire(path: &Path, cx: &mut App) -> (PathBuf, Option<ScopeGuard>) {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            return cx.global_mut::<BookmarkStore>().acquire_path(path, false);
        }
    }
    #[cfg(test)]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            let (resolved, scope) = cx.global_mut::<TestBookmarkHarness>().acquire_test(path);
            return (resolved, scope.map(ScopeGuard::from_test));
        }
    }
    let _ = cx;
    (path.to_path_buf(), None)
}

/// Acquire security-scoped access for an explicit user file selection without
/// redirecting it through historical relocation mappings.
pub(crate) fn acquire_explicit(path: &Path, cx: &mut App) -> (PathBuf, Option<ScopeGuard>) {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            return cx.global_mut::<BookmarkStore>().acquire_path(path, true);
        }
    }
    #[cfg(test)]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            let (resolved, scope) = cx
                .global_mut::<TestBookmarkHarness>()
                .acquire_explicit_test(path);
            return (resolved, scope.map(ScopeGuard::from_test));
        }
    }
    let _ = cx;
    (path.to_path_buf(), None)
}

/// Return true when a matching persisted bookmark exists for `path` (or in non-Store builds
/// where bookmarks are not required). Used to gate migrating saved paths on disk.
pub(crate) fn has_persisted_bookmark(path: &Path, cx: &App) -> bool {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if let Some(store) = cx.try_global::<BookmarkStore>() {
            return store.has_persisted_bookmark(path);
        }
    }
    #[cfg(test)]
    {
        if let Some(harness) = cx.try_global::<TestBookmarkHarness>() {
            return harness.has_persisted_bookmark(path);
        }
    }
    let _ = (path, cx);
    true
}

/// Map `path` to the path that should be persisted in workspace/preferences files:
/// preserves the original persisted bookmark key if a renamed bookmark's renewal failed.
pub(crate) fn persistable_path(path: &Path, cx: &App) -> PathBuf {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if let Some(store) = cx.try_global::<BookmarkStore>() {
            return store.persistable_path(path);
        }
    }
    #[cfg(test)]
    {
        if let Some(harness) = cx.try_global::<TestBookmarkHarness>() {
            return harness.persistable_path(path);
        }
    }
    let _ = cx;
    path.to_path_buf()
}

/// Translate `path` through any in-memory bookmark relocations recorded during
/// the current session without starting a new security-scoped lease.
pub(crate) fn remap(path: &Path, cx: &App) -> PathBuf {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if let Some(store) = cx.try_global::<BookmarkStore>() {
            return store.remap_only(path);
        }
    }
    #[cfg(test)]
    {
        if let Some(harness) = cx.try_global::<TestBookmarkHarness>() {
            return harness.remap_only(path);
        }
    }
    let _ = cx;
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_file_roundtrip_and_ancestor_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("bookmarks.json");
        let project = dir.path().join("workspace");
        let nested = project.join("sub").join("demo.tb");
        let mut file = BookmarkFile::default();
        file.entries.insert(
            project.to_string_lossy().into_owned(),
            "Ym9va21hcms=".into(),
        );
        file.save(&store_path).unwrap();

        let loaded = BookmarkFile::load(&store_path);
        assert_eq!(loaded, file);
        let (matched_key, encoded) = loaded.find_matching_key(&nested).unwrap();
        assert_eq!(matched_key, project.to_string_lossy());
        assert_eq!(encoded, "Ym9va21hcms=");
    }

    #[test]
    fn scope_table_refcounts_consumers_and_retains_relocations_across_migration() {
        let mut harness = TestBookmarkHarness::new();
        let old_root = PathBuf::from("/tmp/old-project");
        let new_root = PathBuf::from("/tmp/new-project");
        harness.register_bookmark(old_root.clone(), new_root.clone());

        // First tab resolves old_root/a.tb -> replaces stale bookmark entry on disk,
        // yet retains old_root -> new_root relocation for subsequent lookups.
        let (tab_a, guard_a) = harness.acquire_test(&old_root.join("a.tb"));
        assert_eq!(tab_a, new_root.join("a.tb"));
        assert!(guard_a.is_some());
        assert_eq!(harness.active_scope_count(), 1);
        assert_eq!(harness.starts.lock().unwrap().len(), 1);

        // Second tab and project root still resolve via retained relocation and share the same active scope.
        let (tab_b, guard_b) = harness.acquire_test(&old_root.join("b.tb"));
        assert_eq!(tab_b, new_root.join("b.tb"));
        assert!(guard_b.is_some());
        let (proj, guard_proj) = harness.acquire_test(&old_root);
        assert_eq!(proj, new_root);
        assert!(guard_proj.is_some());
        assert_eq!(
            harness.starts.lock().unwrap().len(),
            1,
            "shared security-scoped resource must be started once and refcounted"
        );
        assert_eq!(harness.stops.lock().unwrap().len(), 0);

        // Dropping individual consumers keeps the scope active until the final consumer drops.
        drop(guard_a);
        assert_eq!(harness.stops.lock().unwrap().len(), 0);
        assert_eq!(harness.active_scope_count(), 1);

        drop(guard_b);
        assert_eq!(harness.stops.lock().unwrap().len(), 0);
        assert_eq!(harness.active_scope_count(), 1);

        drop(guard_proj);
        assert_eq!(harness.stops.lock().unwrap().as_slice(), &[new_root]);
        assert_eq!(harness.active_scope_count(), 0);
    }

    #[test]
    fn explicit_selection_overrides_historical_relocation_and_record_retires_it() {
        let mut harness = TestBookmarkHarness::new();
        let old_dir = PathBuf::from("/tmp/old-folder");
        let new_dir = PathBuf::from("/tmp/new-folder");
        let reused_file = old_dir.join("fresh.tb");
        let sibling_file = old_dir.join("other.tb");
        harness.register_bookmark(old_dir.clone(), new_dir.clone());

        // Historical relocation resolves old_dir -> new_dir.
        let (resolved, _guard) = harness.acquire_test(&sibling_file);
        assert_eq!(resolved, new_dir.join("other.tb"));

        // Explicit user selection at the old path must NOT redirect to new_dir, even before record.
        let (explicit_path, _) = harness.acquire_explicit_test(&reused_file);
        assert_eq!(explicit_path, reused_file);

        // Recording a new bookmark at old_dir/fresh.tb retires relocation for that file while
        // preserving sibling remapping for old_dir/other.tb.
        harness.record_path(&reused_file);
        let (after_record, guard_fresh) = harness.acquire_test(&reused_file);
        assert_eq!(after_record, reused_file);
        assert!(guard_fresh.is_some());
        assert_eq!(harness.remap_only(&reused_file), reused_file);
        assert_eq!(harness.remap_only(&sibling_file), new_dir.join("other.tb"));

        // Recording a new bookmark at old_dir itself retires the directory relocation completely.
        harness.record_path(&old_dir);
        assert_eq!(harness.remap_only(&old_dir), old_dir);
        assert_eq!(harness.remap_only(&sibling_file), sibling_file);
    }

    #[test]
    fn renewal_failure_aliases_working_bookmark_and_blocks_persisting_unbookmarked_path() {
        let mut harness = TestBookmarkHarness::new();
        let old_root = PathBuf::from("/tmp/renamed-old");
        let new_root = PathBuf::from("/tmp/renamed-new");
        harness.register_bookmark(old_root.clone(), new_root.clone());
        harness.fail_renewal_for(old_root.clone());

        // First lookup resolves old_root/a.tb -> new_root/a.tb even though renewal fails.
        let (first, guard_a) = harness.acquire_test(&old_root.join("a.tb"));
        assert_eq!(first, new_root.join("a.tb"));
        assert!(guard_a.is_some());

        // Subsequent lookups (both via old path and directly via resolved new path) MUST still
        // succeed via the retained session alias!
        let (second_via_old, guard_b) = harness.acquire_test(&old_root.join("b.tb"));
        assert_eq!(second_via_old, new_root.join("b.tb"));
        assert!(guard_b.is_some());
        let (third_via_new, guard_c) = harness.acquire_test(&new_root.join("c.tb"));
        assert_eq!(third_via_new, new_root.join("c.tb"));
        assert!(guard_c.is_some());

        // Because renewal failed, no persisted bookmark exists at new_root, so callers must NOT
        // persist migrated paths under new_root and persistable_path preserves old_root.
        assert!(!harness.has_persisted_bookmark(&new_root));
        assert!(!harness.has_persisted_bookmark(&new_root.join("a.tb")));
        assert_eq!(harness.persistable_path(&new_root), old_root);
        assert_eq!(
            harness.persistable_path(&new_root.join("a.tb")),
            old_root.join("a.tb")
        );

        // Once a valid bookmark IS recorded at new_root, persisted bookmark checks succeed.
        harness.record_path(&new_root);
        assert!(harness.has_persisted_bookmark(&new_root));
        assert!(harness.has_persisted_bookmark(&new_root.join("a.tb")));
        assert_eq!(harness.persistable_path(&new_root), new_root);

        // Global renewal-failure toggle also preserves aliases without persisting unbookmarked paths.
        let mut global_fail = TestBookmarkHarness::new();
        let old_dir = PathBuf::from("/tmp/global-fail-old");
        let new_dir = PathBuf::from("/tmp/global-fail-new");
        global_fail.register_bookmark(old_dir.clone(), new_dir.clone());
        global_fail.set_fail_all_renewals(true);
        let (resolved, guard) = global_fail.acquire_test(&old_dir.join("n.tb"));
        assert_eq!(resolved, new_dir.join("n.tb"));
        assert!(guard.is_some());
        assert!(!global_fail.has_persisted_bookmark(&new_dir));
        assert_eq!(global_fail.persistable_path(&new_dir), old_dir);
    }

    #[test]
    fn session_alias_beats_stale_persisted_bookmark_at_equal_depth_and_prevents_tab_collapse() {
        // 1. Equal-depth session_alias MUST win over stale persisted bookmark when record_path
        // fails disk persistence.
        let mut harness = TestBookmarkHarness::new();
        let path_p = PathBuf::from("/tmp/equal-depth/demo.tb");
        let path_q = PathBuf::from("/tmp/equal-depth/moved.tb");
        harness.register_bookmark(path_p.clone(), path_q.clone());
        harness.set_fail_persist(true);

        // User records replacement file at P, but disk persistence fails -> session_alias[P] = P.
        harness.record_path(&path_p);
        let (resolved, guard) = harness.acquire_explicit_test(&path_p);
        assert_eq!(resolved, path_p);
        assert!(
            guard.is_some(),
            "explicit session alias at equal depth must win over stale persisted P -> Q"
        );
        let (resolved_non_explicit, guard2) = harness.acquire_test(&path_p);
        assert_eq!(resolved_non_explicit, path_p);
        assert!(guard2.is_some());

        // 2. P -> Q failed renewal, then replacement file at P is bookmarked -> Q MUST NOT save as P!
        let mut replace_harness = TestBookmarkHarness::new();
        replace_harness.register_bookmark(path_p.clone(), path_q.clone());
        replace_harness.set_fail_all_renewals(true);
        let (resolved_q, guard_q) = replace_harness.acquire_test(&path_p);
        assert_eq!(resolved_q, path_q);
        assert!(guard_q.is_some());
        assert_eq!(replace_harness.persistable_path(&path_q), path_p);

        // Now bookmark a replacement file at P (while Q's renewal is still blocked).
        replace_harness.record_path(&path_p);
        assert_eq!(replace_harness.persistable_path(&path_p), path_p);
        assert_eq!(
            replace_harness.persistable_path(&path_q),
            path_q,
            "Q must NEVER keep saving as P after replacement P is bookmarked"
        );
        assert_ne!(
            replace_harness.persistable_path(&path_p),
            replace_harness.persistable_path(&path_q)
        );
        assert!(!replace_harness.has_persisted_bookmark(&path_q));

        // 3. When Q CAN be refreshed as P is replaced, Q gets its own persisted bookmark!
        let mut refresh_harness = TestBookmarkHarness::new();
        refresh_harness.register_bookmark(path_p.clone(), path_q.clone());
        refresh_harness.fail_renewal_for(path_p.clone());
        let (resolved_q2, _guard_q2) = refresh_harness.acquire_test(&path_p);
        assert_eq!(resolved_q2, path_q);
        assert_eq!(refresh_harness.persistable_path(&path_q), path_p);
        // Clear transient failure for P, then replace P -> Q gets refreshed & persisted!
        refresh_harness.fail_renewals.clear();
        refresh_harness.record_path(&path_p);
        assert!(refresh_harness.has_persisted_bookmark(&path_q));
        assert!(refresh_harness.has_persisted_bookmark(&path_p));
        assert_eq!(refresh_harness.persistable_path(&path_q), path_q);
        assert_eq!(refresh_harness.persistable_path(&path_p), path_p);

        // 4. Directory old_dir -> new_dir failed renewal, then replacement file old_dir/a.tb is
        // bookmarked: new_dir/a.tb must NOT collapse onto old_dir/a.tb, while untouched sibling
        // new_dir/b.tb still preserves old_dir/b.tb!
        let mut dir_harness = TestBookmarkHarness::new();
        let old_dir = PathBuf::from("/tmp/dir-collapse/old");
        let new_dir = PathBuf::from("/tmp/dir-collapse/new");
        dir_harness.register_bookmark(old_dir.clone(), new_dir.clone());
        dir_harness.set_fail_all_renewals(true);
        let (resolved_a, _) = dir_harness.acquire_test(&old_dir.join("a.tb"));
        assert_eq!(resolved_a, new_dir.join("a.tb"));
        dir_harness.record_path(&old_dir.join("a.tb"));
        assert_eq!(
            dir_harness.persistable_path(&old_dir.join("a.tb")),
            old_dir.join("a.tb")
        );
        assert_eq!(
            dir_harness.persistable_path(&new_dir.join("a.tb")),
            new_dir.join("a.tb"),
            "replacement file old_dir/a.tb must suppress colliding reverse alias for new_dir/a.tb"
        );
        assert_eq!(
            dir_harness.persistable_path(&new_dir.join("b.tb")),
            old_dir.join("b.tb"),
            "non-colliding sibling new_dir/b.tb still maps to old_dir/b.tb"
        );
    }

    #[test]
    fn record_path_retains_reverse_relocation_when_persistence_fails() {
        let mut harness = TestBookmarkHarness::new();
        let path_p = PathBuf::from("/tmp/persist-fail/demo.tb");
        let path_q = PathBuf::from("/tmp/persist-fail/moved.tb");
        harness.register_bookmark(path_p.clone(), path_q.clone());
        harness.set_fail_persist(true);

        // Saved tab P resolves to Q while persistence fails -> unpersisted_reverse[Q] = P.
        let (resolved_q, guard_q) = harness.acquire_test(&path_p);
        assert_eq!(resolved_q, path_q);
        assert!(guard_q.is_some());
        assert_eq!(
            harness.unpersisted_reverse_for(&path_q),
            Some(path_p.as_path())
        );

        // Recording replacement P while persistence STILL fails must NOT drop Q -> P!
        harness.record_path(&path_p);
        assert_eq!(
            harness.unpersisted_reverse_for(&path_q),
            Some(path_p.as_path()),
            "reverse relocation Q -> P must be retained when bookmark persistence fails"
        );
        assert!(!harness.has_persisted_bookmark(&path_q));
        assert!(!harness.has_persisted_bookmark(&path_p));
        let (resolved_p, guard_p) = harness.acquire_explicit_test(&path_p);
        assert_eq!(resolved_p, path_p);
        assert!(guard_p.is_some());

        // Once persistence works again and P is recorded, BOTH Q and P get persisted together!
        harness.set_fail_persist(false);
        harness.record_path(&path_p);
        assert!(harness.has_persisted_bookmark(&path_q));
        assert!(harness.has_persisted_bookmark(&path_p));
        assert_eq!(harness.unpersisted_reverse_for(&path_q), None);
    }

    #[test]
    fn batch_resolve_handles_rename_chain_and_rolls_back_atomically_on_persist_failure() {
        let a = PathBuf::from("/tmp/chain/A.tb");
        let b = PathBuf::from("/tmp/chain/B.tb");
        let c = PathBuf::from("/tmp/chain/C.tb");

        // 1. Happy path: [A.tb, B.tb] with B -> C and A -> B resolves BOTH to [B.tb, C.tb]
        // against one immutable snapshot and atomically commits { B -> B, C -> C }.
        let mut harness = TestBookmarkHarness::new();
        harness.register_bookmark(a.clone(), b.clone());
        harness.register_bookmark(b.clone(), c.clone());
        let resolved = harness.resolve_saved_batch_test(&[
            SavedBatchQuery {
                path: a.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
            SavedBatchQuery {
                path: b.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
            SavedBatchQuery {
                path: b.clone(),
                acquire_scope: false,
                defer_key_reuse: false,
            },
        ]);
        assert_eq!(resolved[0].0, b);
        assert!(resolved[0].1.is_some());
        assert_eq!(resolved[1].0, c);
        assert!(resolved[1].1.is_some());
        assert_eq!(resolved[2].0, c);
        assert!(resolved[2].1.is_none());
        assert_eq!(harness.active_scope_count(), 2);
        assert_eq!(harness.persisted_entries().len(), 2);
        assert_eq!(harness.persisted_entries().get(&b), Some(&b));
        assert_eq!(harness.persisted_entries().get(&c), Some(&c));
        assert!(!harness.persisted_entries().contains_key(&a));
        // Subsequent lookups of live resolved destination B must NOT redirect to C!
        assert_eq!(harness.remap_only(&b), b);
        assert_eq!(harness.acquire_test(&b).0, b);
        assert_eq!(harness.acquire_test(&c).0, c);

        // 2. Persist failure preserves original persisted table { A -> B, B -> C } intact
        // while keeping both tabs distinct and persistable as [A, B]!
        let mut fail_persist = TestBookmarkHarness::new();
        fail_persist.register_bookmark(a.clone(), b.clone());
        fail_persist.register_bookmark(b.clone(), c.clone());
        fail_persist.set_fail_persist(true);
        let res_fail = fail_persist.resolve_saved_batch_test(&[
            SavedBatchQuery {
                path: a.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
            SavedBatchQuery {
                path: b.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
        ]);
        assert_eq!(res_fail[0].0, b);
        assert_eq!(res_fail[1].0, c);
        assert_eq!(fail_persist.persisted_entries().get(&a), Some(&b));
        assert_eq!(fail_persist.persisted_entries().get(&b), Some(&c));
        assert!(!fail_persist.has_persisted_bookmark(&b));
        assert!(!fail_persist.has_persisted_bookmark(&c));
        assert_eq!(fail_persist.persistable_path(&b), a);
        assert_eq!(fail_persist.persistable_path(&c), b);

        // 3. Partial renewal failure on B -> C prevents A -> B from overwriting B's original
        // persisted bookmark entry!
        let mut partial = TestBookmarkHarness::new();
        partial.register_bookmark(a.clone(), b.clone());
        partial.register_bookmark(b.clone(), c.clone());
        partial.fail_renewal_for(b.clone());
        let res_partial = partial.resolve_saved_batch_test(&[
            SavedBatchQuery {
                path: a.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
            SavedBatchQuery {
                path: b.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
        ]);
        assert_eq!(res_partial[0].0, b);
        assert_eq!(res_partial[1].0, c);
        assert_eq!(partial.persisted_entries().get(&a), Some(&b));
        assert_eq!(partial.persisted_entries().get(&b), Some(&c));
        assert_eq!(partial.persistable_path(&b), a);
        assert_eq!(partial.persistable_path(&c), b);
    }

    #[test]
    fn batch_rename_post_replace_dir_fsync_failure_retains_committed_table_and_reports_durability_error()
     {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("bookmarks.json");
        let a = dir.path().join("A.tb");
        let b = dir.path().join("B.tb");
        let c = dir.path().join("C.tb");

        // 1. Post-replace parent-dir `sync_all()` failure (`replaced == true`) during batch
        // rename B -> C, A -> B MUST retain the newly committed table `{ B, C }` (no rollback!)
        // and report the durability error separately.
        let mut post_fail = TestBookmarkHarness::with_storage_path(store_path.clone());
        post_fail.register_bookmark(a.clone(), b.clone());
        post_fail.register_bookmark(b.clone(), c.clone());
        post_fail.write_initial_storage();

        inject_bookmark_save_fault(store_path.clone(), BookmarkSaveFault::PostReplaceDirSync);
        let res = post_fail.resolve_saved_batch_test(&[
            SavedBatchQuery {
                path: a.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
            SavedBatchQuery {
                path: b.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
        ]);
        assert_eq!(res[0].0, b);
        assert_eq!(res[1].0, c);
        assert!(
            post_fail
                .last_durability_error()
                .is_some_and(|e| e.contains("parent directory sync failed")),
            "post-replace dir-fsync failure must be reported separately"
        );
        // In-memory table MUST NOT roll back when `err.replaced == true`.
        assert_eq!(post_fail.persisted_entries().get(&b), Some(&b));
        assert_eq!(post_fail.persisted_entries().get(&c), Some(&c));
        assert!(!post_fail.persisted_entries().contains_key(&a));
        assert!(post_fail.has_persisted_bookmark(&b));
        assert!(post_fail.has_persisted_bookmark(&c));
        assert_eq!(post_fail.persistable_path(&b), b);
        assert_eq!(post_fail.persistable_path(&c), c);

        // Disk bookmark file matches the retained in-memory table `{ B, C }`.
        let reloaded = TestBookmarkHarness::from_storage_path(store_path.clone());
        assert_eq!(reloaded.persisted_entries().get(&b), Some(&b));
        assert_eq!(reloaded.persisted_entries().get(&c), Some(&c));
        assert!(!reloaded.persisted_entries().contains_key(&a));

        // 2. Contrast: pre-replace failure (`replaced == false`) MUST roll back in-memory table
        // so it continues to match the untouched disk bookmark file `{ A -> B, B -> C }`.
        let store_path_pre = dir.path().join("bookmarks-pre.json");
        let mut pre_fail = TestBookmarkHarness::with_storage_path(store_path_pre.clone());
        pre_fail.register_bookmark(a.clone(), b.clone());
        pre_fail.register_bookmark(b.clone(), c.clone());
        pre_fail.write_initial_storage();

        inject_bookmark_save_fault(store_path_pre.clone(), BookmarkSaveFault::PreReplace);
        let res_pre = pre_fail.resolve_saved_batch_test(&[
            SavedBatchQuery {
                path: a.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
            SavedBatchQuery {
                path: b.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            },
        ]);
        assert_eq!(res_pre[0].0, b);
        assert_eq!(res_pre[1].0, c);
        assert_eq!(pre_fail.last_durability_error(), None);
        assert_eq!(pre_fail.persisted_entries().get(&a), Some(&b));
        assert_eq!(pre_fail.persisted_entries().get(&b), Some(&c));
        assert!(!pre_fail.has_persisted_bookmark(&b));
        assert!(!pre_fail.has_persisted_bookmark(&c));
        assert_eq!(pre_fail.persistable_path(&b), a);
        assert_eq!(pre_fail.persistable_path(&c), b);
        let reloaded_pre = TestBookmarkHarness::from_storage_path(store_path_pre);
        assert_eq!(reloaded_pre.persisted_entries().get(&a), Some(&b));
        assert_eq!(reloaded_pre.persisted_entries().get(&b), Some(&c));
    }

    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    #[test]
    fn bookmark_store_persist_distinguishes_post_replace_dir_sync_from_pre_replace_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store-bookmarks.json");
        let mut store = BookmarkStore {
            storage_path: store_path.clone(),
            data: BookmarkFile::default(),
            session_aliases: BTreeMap::new(),
            unpersisted_reverse: BTreeMap::new(),
            pinned_unresolved_keys: HashSet::new(),
            pending_vacations: BTreeMap::new(),
            deferred_commits: Vec::new(),
            scopes: ScopeTable::default(),
            last_durability_error: None,
        };
        store.data.entries.insert("/tmp/old".into(), "b2xk".into());
        assert_eq!(store.persist(), PersistOutcome::Synced);
        assert_eq!(store.last_durability_error, None);

        // Pre-replace failure leaves disk unchanged and reports `NotReplaced`.
        store.data.entries.insert("/tmp/new".into(), "bmV3".into());
        inject_bookmark_save_fault(store_path.clone(), BookmarkSaveFault::PreReplace);
        assert_eq!(store.persist(), PersistOutcome::NotReplaced);
        assert!(!PersistOutcome::NotReplaced.committed_on_disk());
        assert!(
            !BookmarkFile::load(&store_path)
                .entries
                .contains_key("/tmp/new")
        );

        // Post-replace dir-fsync failure replaces disk, reports `ReplacedWithoutDirSync`
        // (`committed_on_disk() == true`), and records the durability error separately.
        inject_bookmark_save_fault(store_path.clone(), BookmarkSaveFault::PostReplaceDirSync);
        let outcome = store.persist();
        assert_eq!(outcome, PersistOutcome::ReplacedWithoutDirSync);
        assert!(outcome.committed_on_disk());
        assert!(
            store
                .last_durability_error
                .as_deref()
                .is_some_and(|e| e.contains("parent directory sync failed"))
        );
        assert!(
            BookmarkFile::load(&store_path)
                .entries
                .contains_key("/tmp/new")
        );
    }

    #[test]
    fn batch_resolve_chases_occupied_destination_keys_and_preserves_unresolved_destinations() {
        let a = PathBuf::from("/tmp/occupied/A.tb");
        let b = PathBuf::from("/tmp/occupied/B.tb");
        let c = PathBuf::from("/tmp/occupied/C.tb");

        // 1. Even if only A is queried while B is an unqueried persisted bookmark (B -> C),
        //    `resolve_saved_batch_test` chases occupied destination key B in the same immutable
        //    snapshot, renews BOTH B -> C and A -> B without leaking a scope for unopened B!
        let mut harness = TestBookmarkHarness::new();
        harness.register_bookmark(a.clone(), b.clone());
        harness.register_bookmark(b.clone(), c.clone());
        let resolved = harness.resolve_saved_batch_test(&[SavedBatchQuery {
            path: a.clone(),
            acquire_scope: true,
            defer_key_reuse: false,
        }]);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].0, b);
        assert!(resolved[0].1.is_some());
        assert_eq!(
            harness.active_scope_count(),
            1,
            "unopened occupied destination B must not leak an active scope"
        );
        assert_eq!(harness.persisted_entries().get(&b), Some(&b));
        assert_eq!(harness.persisted_entries().get(&c), Some(&c));
        assert!(!harness.persisted_entries().contains_key(&a));

        // 2. If occupied destination key B CANNOT be resolved (e.g. unmounted volume),
        //    A -> B MUST NOT overwrite B's persisted bookmark on disk!
        let mut unresolved = TestBookmarkHarness::new();
        unresolved.register_bookmark(a.clone(), b.clone());
        unresolved.register_bookmark(b.clone(), c.clone());
        unresolved.mark_unresolved(b.clone());
        let res_unres = unresolved.resolve_saved_batch_test(&[SavedBatchQuery {
            path: a.clone(),
            acquire_scope: true,
            defer_key_reuse: false,
        }]);
        assert_eq!(res_unres[0].0, b);
        assert!(res_unres[0].1.is_some());
        assert_eq!(
            unresolved.persisted_entries().get(&b),
            Some(&c),
            "unresolved occupied destination bookmark at B MUST be preserved untouched"
        );
        assert_eq!(
            unresolved.persisted_entries().get(&a),
            Some(&b),
            "A's original bookmark must stay untouched when destination B is pinned"
        );
        assert_eq!(unresolved.persistable_path(&b), a);
    }

    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    #[test]
    fn bookmark_store_batch_preserves_unresolved_occupied_destination_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store-occupied.json");
        let mut store = BookmarkStore {
            storage_path: store_path.clone(),
            data: BookmarkFile::default(),
            session_aliases: BTreeMap::new(),
            unpersisted_reverse: BTreeMap::new(),
            pinned_unresolved_keys: HashSet::new(),
            pending_vacations: BTreeMap::new(),
            deferred_commits: Vec::new(),
            scopes: ScopeTable::default(),
            last_durability_error: None,
        };
        let b_key = dir.path().join("B.tb").to_string_lossy().into_owned();
        store
            .data
            .entries
            .insert(b_key.clone(), "dW5yZXNvbHZlZC1ib29rbWFyaw==".into());
        assert!(store.persist().committed_on_disk());

        let res = store.resolve_saved_batch(&[SavedBatchQuery {
            path: dir.path().join("B.tb"),
            acquire_scope: false,
            defer_key_reuse: false,
        }]);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].resolved, dir.path().join("B.tb"));
        assert_eq!(
            store.data.entries.get(&b_key).map(String::as_str),
            Some("dW5yZXNvbHZlZC1ib29rbWFyaw=="),
            "unresolved persisted bookmark must remain preserved intact"
        );
        // F6: Even when a foreign live alias exists at B (e.g. from A -> B), `acquire_recent`
        // for B MUST report Unavailable instead of following A's alias, AND ordinary Save
        // (`record_save_path`) at B MUST NOT overwrite B's unresolved persisted bookmark!
        let a_path = dir.path().join("A.tb");
        let b_path = dir.path().join("B.tb");
        std::fs::write(&b_path, "{}").unwrap();
        store
            .session_aliases
            .insert(b_key.clone(), "YWxpYXMtZm9yLWE=".into());
        store.unpersisted_reverse.insert(b_path.clone(), a_path);
        assert!(
            matches!(
                store.acquire_recent(&b_path),
                RecentBookmarkLookup::Unavailable(p) if p == b_path
            ),
            "Open Recent for pinned unresolved B must return Unavailable instead of following foreign alias"
        );
        store.record_save_path(&b_path);
        assert_eq!(
            store.data.entries.get(&b_key).map(String::as_str),
            Some("dW5yZXNvbHZlZC1ib29rbWFyaw=="),
            "ordinary Save at B must NOT overwrite pinned unresolved bookmark B"
        );
    }
}
