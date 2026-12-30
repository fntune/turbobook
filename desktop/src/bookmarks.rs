//! App-scoped security-scoped bookmarks for Mac App Store sandbox builds.
//!
//! Direct (non-Store) builds compile these hooks as lightweight no-ops (while
//! keeping the refcounted scope & relocation logic unit-testable).

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
use std::collections::BTreeMap;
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
impl BookmarkFile {
    fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        turbobook::write_atomic(path, &bytes)
    }

    fn find_matching_key<'a>(&'a self, target: &Path) -> Option<(&'a str, &'a str)> {
        let key = target.to_string_lossy();
        if let Some((stored_key, encoded)) = self.entries.get_key_value(key.as_ref()) {
            return Some((stored_key.as_str(), encoded.as_str()));
        }
        // Check ancestor directories (deepest first) so files inside a bookmarked project folder
        // automatically inherit security-scoped access.
        for ancestor in target.ancestors().skip(1) {
            let candidate = ancestor.to_string_lossy();
            if let Some((stored_key, encoded)) = self.entries.get_key_value(candidate.as_ref()) {
                return Some((stored_key.as_str(), encoded.as_str()));
            }
        }
        None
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
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
impl<H> Default for ScopeTable<H> {
    fn default() -> Self {
        Self {
            active: BTreeMap::new(),
            relocations: BTreeMap::new(),
        }
    }
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
impl<H> ScopeTable<H> {
    fn remap_path(&self, path: &Path) -> Option<PathBuf> {
        if let Some(target) = self.relocations.get(path) {
            return Some(target.clone());
        }
        // Deepest ancestor match so files inside a renamed bookmarked folder map cleanly.
        for ancestor in path.ancestors().skip(1) {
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
        for existing_target in self.relocations.values_mut() {
            if *existing_target == old {
                *existing_target = new.clone();
            } else if let Ok(rel) = existing_target.strip_prefix(&old) {
                *existing_target = new.join(rel);
            }
        }
        self.relocations.insert(old, new);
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

/// Refcounted RAII lease keeping a security-scoped resource active while held
/// by an open tab, remembered project folder, or in-flight file open.
#[derive(Clone)]
pub(crate) struct ScopeGuard {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    _scope: Arc<ActiveScope>,
    #[cfg(all(test, not(all(target_os = "macos", feature = "mac-app-store"))))]
    _scope: Arc<TestScopeHandle>,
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
struct BookmarkStore {
    storage_path: PathBuf,
    data: BookmarkFile,
    scopes: ScopeTable<ActiveScope>,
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
            scopes: ScopeTable::default(),
        }
    }

    fn persist(&self) {
        if let Err(err) = self.data.save(&self.storage_path) {
            eprintln!("Turbobook bookmarks: {err:#}");
        }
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

    fn record_path(&mut self, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(encoded) =
            Self::create_bookmark_base64(&canonical).or_else(|| Self::create_bookmark_base64(path))
        else {
            return;
        };
        let key = canonical.to_string_lossy().into_owned();
        if self.data.entries.get(&key).map(String::as_str) != Some(encoded.as_str()) {
            self.data.entries.insert(key, encoded);
            self.persist();
        }
    }

    fn remap_only(&self, path: &Path) -> PathBuf {
        self.scopes
            .remap_path(path)
            .unwrap_or_else(|| path.to_path_buf())
    }

    fn acquire_path(&mut self, path: &Path) -> (PathBuf, Option<ScopeGuard>) {
        let lookup_path = self.remap_only(path);
        let Some((matched_key, encoded)) = self.data.find_matching_key(&lookup_path) else {
            return (lookup_path, None);
        };
        let matched_key = matched_key.to_owned();
        let encoded = encoded.to_owned();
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
            let scope = self.scopes.acquire_or_start(&resolved_path, || {
                // SAFETY: `url` is a valid security-scoped NSURL resolved above.
                let ok = unsafe { url.startAccessingSecurityScopedResource() };
                ok.then(|| ActiveScope { url: url.clone() })
            });
            if resolved_path != Path::new(&matched_key) {
                self.scopes
                    .record_relocation(PathBuf::from(&matched_key), resolved_path.clone());
            }
            if is_stale.as_bool()
                && scope.is_some()
                && let Ok(refreshed) = url
                    .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                        NSURLBookmarkCreationOptions::WithSecurityScope,
                        None,
                        None,
                    )
            {
                let new_encoded = BASE64.encode(refreshed.to_vec());
                let new_key = resolved_path.to_string_lossy().into_owned();
                if new_key != matched_key {
                    self.data.entries.remove(&matched_key);
                }
                self.data.entries.insert(new_key, new_encoded);
                self.persist();
            }
            Some((resolved_path, scope))
        });

        match resolved {
            Some((resolved_base, scope)) if exact_match => {
                (resolved_base, scope.map(|_scope| ScopeGuard { _scope }))
            }
            Some((resolved_base, scope)) => {
                let final_path = if let Ok(rel) = lookup_path.strip_prefix(&matched_key) {
                    resolved_base.join(rel)
                } else {
                    lookup_path
                };
                (final_path, scope.map(|_scope| ScopeGuard { _scope }))
            }
            None => (lookup_path, None),
        }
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
pub(crate) struct TestBookmarkHarness {
    entries: BTreeMap<PathBuf, PathBuf>,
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
            entries: BTreeMap::new(),
            scopes: ScopeTable::default(),
            starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            stops: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// Register a simulated bookmark whose stored key `old_key` now resolves to `resolved_target`
    /// (mimicking a folder/file moved or renamed while the app was closed).
    pub(crate) fn register_bookmark(&mut self, old_key: PathBuf, resolved_target: PathBuf) {
        self.entries.insert(old_key, resolved_target);
    }

    pub(crate) fn active_scope_count(&self) -> usize {
        self.scopes.active_count()
    }

    pub(crate) fn remap_only(&self, path: &Path) -> PathBuf {
        self.scopes
            .remap_path(path)
            .unwrap_or_else(|| path.to_path_buf())
    }

    fn find_entry(&self, target: &Path) -> Option<(PathBuf, PathBuf)> {
        if let Some(resolved) = self.entries.get(target) {
            return Some((target.to_path_buf(), resolved.clone()));
        }
        for ancestor in target.ancestors().skip(1) {
            if let Some(resolved) = self.entries.get(ancestor) {
                return Some((ancestor.to_path_buf(), resolved.clone()));
            }
        }
        None
    }

    fn acquire_test(&mut self, path: &Path) -> (PathBuf, Option<Arc<TestScopeHandle>>) {
        let lookup_path = self.remap_only(path);
        let Some((matched_key, resolved_base)) = self.find_entry(&lookup_path) else {
            return (lookup_path, None);
        };
        let exact_match = matched_key == lookup_path;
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
        if resolved_base != matched_key {
            self.scopes
                .record_relocation(matched_key.clone(), resolved_base.clone());
            // Mirror real stale bookmark refresh: old key is replaced on disk by the new key.
            self.entries.remove(&matched_key);
            self.entries
                .insert(resolved_base.clone(), resolved_base.clone());
        }
        let final_path = if exact_match {
            resolved_base
        } else if let Ok(rel) = lookup_path.strip_prefix(&matched_key) {
            resolved_base.join(rel)
        } else {
            lookup_path
        };
        (final_path, scope)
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
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    {
        let _ = (path, cx);
    }
}

/// Resolve a bookmark path and acquire a refcounted security-scoped access lease.
/// Hold the returned `ScopeGuard` for as long as the consumer (tab/project) needs access.
pub(crate) fn acquire(path: &Path, cx: &mut App) -> (PathBuf, Option<ScopeGuard>) {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            return cx.global_mut::<BookmarkStore>().acquire_path(path);
        }
    }
    #[cfg(all(test, not(all(target_os = "macos", feature = "mac-app-store"))))]
    {
        if cx.has_global::<TestBookmarkHarness>() {
            let (resolved, scope) = cx.global_mut::<TestBookmarkHarness>().acquire_test(path);
            return (resolved, scope.map(|_scope| ScopeGuard { _scope }));
        }
    }
    #[cfg(not(any(test, all(target_os = "macos", feature = "mac-app-store"))))]
    {
        let _ = cx;
    }
    (path.to_path_buf(), None)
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
    #[cfg(all(test, not(all(target_os = "macos", feature = "mac-app-store"))))]
    {
        if let Some(harness) = cx.try_global::<TestBookmarkHarness>() {
            return harness.remap_only(path);
        }
    }
    #[cfg(not(any(test, all(target_os = "macos", feature = "mac-app-store"))))]
    {
        let _ = cx;
    }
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
}
