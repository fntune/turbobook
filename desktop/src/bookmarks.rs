//! App-scoped security-scoped bookmarks for Mac App Store sandbox builds.
//!
//! Direct (non-Store) builds compile these hooks as lightweight no-ops.

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui_kit::App;
#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
use serde::{Deserialize, Serialize};

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
use gpui_kit::Global;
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
    active: BTreeMap<PathBuf, ActiveScope>,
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
            active: BTreeMap::new(),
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

    fn resolve_path(&mut self, path: &Path) -> PathBuf {
        let Some((matched_key, encoded)) = self.data.find_matching_key(path) else {
            return path.to_path_buf();
        };
        let matched_key = matched_key.to_owned();
        let encoded = encoded.to_owned();
        let exact_match = Path::new(&matched_key) == path;

        let Ok(raw_bytes) = BASE64.decode(&encoded) else {
            return path.to_path_buf();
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
            let started = if self.active.contains_key(&resolved_path) {
                true
            } else {
                // SAFETY: `url` is a valid security-scoped NSURL resolved above.
                let ok = unsafe { url.startAccessingSecurityScopedResource() };
                if ok {
                    self.active
                        .insert(resolved_path.clone(), ActiveScope { url: url.clone() });
                }
                ok
            };
            if is_stale.as_bool()
                && started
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
            Some(resolved_path)
        });

        match resolved {
            Some(resolved_base) if exact_match => resolved_base,
            Some(resolved_base) => {
                if let Ok(rel) = path.strip_prefix(&matched_key) {
                    resolved_base.join(rel)
                } else {
                    path.to_path_buf()
                }
            }
            None => path.to_path_buf(),
        }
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

pub(crate) fn resolve(path: &Path, cx: &mut App) -> PathBuf {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    {
        if cx.has_global::<BookmarkStore>() {
            return cx.global_mut::<BookmarkStore>().resolve_path(path);
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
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
}
