//! Google Drive `.ipynb` URL parsing, shadow-cache management, and conflict-checked sync.

use crate::{colab, ipc, storage};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct DriveFileMeta {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(
        default,
        rename = "modifiedTime",
        skip_serializing_if = "Option::is_none"
    )]
    pub modified_time: Option<String>,
    #[serde(
        default,
        rename = "headRevisionId",
        skip_serializing_if = "Option::is_none"
    )]
    pub head_revision_id: Option<String>,
    #[serde(
        default,
        rename = "webViewLink",
        skip_serializing_if = "Option::is_none"
    )]
    pub web_view_link: Option<String>,
    #[serde(default, rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveSyncState {
    #[default]
    Synced,
    Dirty,
    Conflict,
    LocalOnly,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DriveSyncManifest {
    pub file_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_view_link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_revision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_modified_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_sha256: Option<String>,
    #[serde(default)]
    pub conflict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_message: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DriveSyncMeta {
    pub file_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_view_link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_modified_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_revision_id: Option<String>,
    pub state: DriveSyncState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DriveOpenReport {
    pub file: DriveFileMeta,
    pub local_path: PathBuf,
    pub drive: DriveSyncMeta,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveSyncAction {
    Pushed,
    Pulled,
    Conflict,
}

impl DriveSyncAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pushed => "pushed",
            Self::Pulled => "pulled",
            Self::Conflict => "conflict",
        }
    }
}

impl std::fmt::Display for DriveSyncAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<&str> for DriveSyncAction {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<str> for DriveSyncAction {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl From<&str> for DriveSyncAction {
    fn from(value: &str) -> Self {
        match value {
            "pushed" => Self::Pushed,
            "pulled" => Self::Pulled,
            "conflict" => Self::Conflict,
            other => panic!("unknown DriveSyncAction: {other:?}"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DriveSyncOutcome {
    pub action: DriveSyncAction,
    pub conflict: bool,
    pub local_path: PathBuf,
    pub drive: DriveSyncMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<DriveFileMeta>,
}

/// Extract a Google Drive file ID from a Colab URL, Drive URL, `gdrive://` URI, or raw ID.
pub fn parse_drive_file_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix("gdrive://") {
        let id = rest.split(['/', '?', '#']).next().unwrap_or("");
        return valid_drive_id(id).then(|| id.to_owned());
    }

    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
        let (path_part, query_part) = without_fragment
            .split_once('?')
            .map_or((without_fragment, ""), |(p, q)| (p, q));

        // 1. https://colab.research.google.com/drive/<fileId>
        if let Some(idx) = path_part.find("colab.research.google.com/drive/") {
            let after = &path_part[idx + "colab.research.google.com/drive/".len()..];
            let id = after.split('/').next().unwrap_or("");
            if valid_drive_id(id) {
                return Some(id.to_owned());
            }
        }

        // 2. https://drive.google.com/file/d/<fileId>/...
        if let Some(idx) = path_part.find("drive.google.com/file/d/") {
            let after = &path_part[idx + "drive.google.com/file/d/".len()..];
            let id = after.split('/').next().unwrap_or("");
            if valid_drive_id(id) {
                return Some(id.to_owned());
            }
        }

        // 3. https://drive.google.com/open?id=<fileId> or /uc?id=<fileId>
        if path_part.contains("drive.google.com/")
            || path_part.contains("colab.research.google.com/")
        {
            for pair in query_part.split('&') {
                if let Some((k, v)) = pair.split_once('=')
                    && k == "id"
                    && valid_drive_id(v)
                {
                    return Some(v.to_owned());
                }
            }
        }

        return None;
    }

    valid_drive_id(trimmed).then(|| trimmed.to_owned())
}

fn valid_drive_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn sanitize_notebook_filename(name: &str, fallback_id: &str) -> String {
    let raw = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    let mut cleaned: String = raw
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        cleaned = format!("{fallback_id}.ipynb");
    }
    if !cleaned.to_ascii_lowercase().ends_with(".ipynb") {
        cleaned.push_str(".ipynb");
    }
    cleaned
}

pub fn drive_cache_dir_from(
    state_override: Option<OsString>,
    cache_override: Option<OsString>,
    home: Option<PathBuf>,
) -> Result<PathBuf> {
    if let Some(dir) = cache_override
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    if let Some(state) = state_override
        && !state.is_empty()
    {
        return Ok(PathBuf::from(state).join("drive"));
    }
    let home = home.context("cannot find home directory")?;
    Ok(home.join(".cache").join("turbobook").join("drive"))
}

pub fn drive_cache_dir() -> Result<PathBuf> {
    drive_cache_dir_from(
        std::env::var_os("TURBOBOOK_STATE_DIR"),
        std::env::var_os("TURBOBOOK_DRIVE_CACHE_DIR"),
        std::env::home_dir(),
    )
}

pub fn manifest_path_for(local_path: &Path) -> Option<PathBuf> {
    let parent = local_path.parent()?;
    let file_name = local_path.file_name()?.to_str()?;
    Some(parent.join(format!(".{file_name}.drive.json")))
}

pub fn manifest_lock_path_for(local_path: &Path) -> Option<PathBuf> {
    let parent = local_path.parent()?;
    let file_name = local_path.file_name()?.to_str()?;
    Some(parent.join(format!(".{file_name}.drive.lock")))
}

const ALLOWED_WEB_VIEW_HOSTS: &[&str] = &[
    "colab.research.google.com",
    "drive.google.com",
    "docs.google.com",
];

/// Validate and canonicalize a Google Drive/Colab `web_view_link` before persisting or opening.
/// Accepts only `https://` URLs on allowed Google hosts with no control characters, whitespace,
/// userinfo, backslashes, or non-default ports.
pub fn sanitize_web_view_link(raw: &str) -> Option<String> {
    if raw.len() < 8
        || !raw.as_bytes()[..8].eq_ignore_ascii_case(b"https://")
        || raw.contains('\\')
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    let authority = raw[8..].split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    if !ALLOWED_WEB_VIEW_HOSTS.contains(&host) {
        return None;
    }
    Some(parsed.into())
}

impl DriveFileMeta {
    fn sanitized(mut self) -> Self {
        self.web_view_link = self
            .web_view_link
            .as_deref()
            .and_then(sanitize_web_view_link);
        self
    }
}

pub fn load_manifest(local_path: &Path) -> Result<Option<DriveSyncManifest>> {
    let Some(path) = manifest_path_for(local_path) else {
        return Ok(None);
    };
    let Some(mut manifest): Option<DriveSyncManifest> = storage::read_optional(&path)? else {
        return Ok(None);
    };
    manifest.web_view_link = manifest
        .web_view_link
        .as_deref()
        .and_then(sanitize_web_view_link);
    Ok(Some(manifest))
}

fn lock_manifest(local_path: &Path) -> Result<(PathBuf, fs::File)> {
    let path = manifest_path_for(local_path).with_context(|| {
        format!(
            "cannot derive Drive manifest path for {}",
            local_path.display()
        )
    })?;
    let lock_path = manifest_lock_path_for(local_path).with_context(|| {
        format!(
            "cannot derive Drive manifest lock path for {}",
            local_path.display()
        )
    })?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = storage::lock(&lock_path)?;
    Ok((path, lock))
}

fn write_manifest_with_guard(
    manifest_path: &Path,
    manifest: &DriveSyncManifest,
    _lock: &fs::File,
) -> Result<()> {
    let mut sanitized = manifest.clone();
    sanitized.web_view_link = sanitized
        .web_view_link
        .as_deref()
        .and_then(sanitize_web_view_link);
    storage::write_json(manifest_path, &sanitized)
}

fn read_manifest_with_guard(
    manifest_path: &Path,
    _lock: &fs::File,
) -> Result<Option<DriveSyncManifest>> {
    let Some(mut manifest): Option<DriveSyncManifest> = storage::read_optional(manifest_path)?
    else {
        return Ok(None);
    };
    manifest.web_view_link = manifest
        .web_view_link
        .as_deref()
        .and_then(sanitize_web_view_link);
    Ok(Some(manifest))
}

fn load_manifest_locked(local_path: &Path) -> Result<Option<DriveSyncManifest>> {
    let (manifest_path, lock) = lock_manifest(local_path)?;
    read_manifest_with_guard(&manifest_path, &lock)
}

pub fn save_manifest(local_path: &Path, manifest: &DriveSyncManifest) -> Result<()> {
    let (path, lock) = lock_manifest(local_path)?;
    write_manifest_with_guard(&path, manifest, &lock)
}

fn manifest_link_mismatch_error(
    local_path: &Path,
    expected_file_id: &str,
    current_file_id: Option<&str>,
) -> anyhow::Error {
    let message = match current_file_id {
        Some(actual) => format!(
            "Google Drive link for '{}' changed from '{}' to '{}' while syncing; refusing to overwrite newer Drive metadata",
            local_path.display(),
            expected_file_id,
            actual
        ),
        None => format!(
            "Google Drive link for '{}' was removed while syncing; refusing to restore stale Drive metadata",
            local_path.display()
        ),
    };
    crate::protocol::SessionRefusal {
        cause: None,
        code: "conflict".into(),
        message,
    }
    .into()
}

fn describe_manifest(manifest: Option<&DriveSyncManifest>) -> String {
    match manifest {
        Some(m) => {
            let rev = m.head_revision_id.as_deref().unwrap_or("unknown");
            if m.conflict {
                format!("file '{}' (revision {rev}, conflict)", m.file_id)
            } else {
                format!("file '{}' (revision {rev})", m.file_id)
            }
        }
        None => "unlinked".into(),
    }
}

fn manifest_conflict_error(
    local_path: &Path,
    expected: Option<&DriveSyncManifest>,
    current: Option<&DriveSyncManifest>,
    created: &DriveFileMeta,
) -> anyhow::Error {
    let prior_desc = describe_manifest(expected);
    let current_desc = describe_manifest(current);
    let copy_desc = match created.web_view_link.as_deref() {
        Some(url) => format!("'{}' ({url})", created.id),
        None => format!("'{}'", created.id),
    };
    crate::protocol::SessionRefusal {
        cause: None,
        code: "conflict".into(),
        message: format!(
            "Google Drive link for '{}' changed from {} to {} while uploading a new Drive copy; preserved the newer Drive link untouched. The newly created remote copy is still available in Google Drive as {}.",
            local_path.display(),
            prior_desc,
            current_desc,
            copy_desc
        ),
    }
    .into()
}

fn verify_manifest_linked_with_guard(
    manifest_path: &Path,
    local_path: &Path,
    expected_file_id: &str,
    allow_missing: bool,
    _lock: &fs::File,
) -> Result<()> {
    match storage::read_optional::<DriveSyncManifest>(manifest_path) {
        Ok(Some(current)) if current.file_id == expected_file_id => Ok(()),
        Ok(Some(current)) => Err(manifest_link_mismatch_error(
            local_path,
            expected_file_id,
            Some(&current.file_id),
        )),
        Ok(None) if allow_missing => Ok(()),
        Ok(None) => Err(manifest_link_mismatch_error(
            local_path,
            expected_file_id,
            None,
        )),
        Err(_) if allow_missing => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn verify_expected_file_id(local_path: &Path, expected_file_id: &str) -> Result<()> {
    let abs_path = storage::absolute(local_path)?;
    let (manifest_path, lock) = lock_manifest(&abs_path)?;
    verify_manifest_linked_with_guard(&manifest_path, &abs_path, expected_file_id, false, &lock)
}

fn save_manifest_if_linked(
    local_path: &Path,
    expected_file_id: &str,
    allow_missing: bool,
    manifest: &DriveSyncManifest,
) -> Result<()> {
    let (path, lock) = lock_manifest(local_path)?;
    verify_manifest_linked_with_guard(&path, local_path, expected_file_id, allow_missing, &lock)?;
    write_manifest_with_guard(&path, manifest, &lock)
}

pub(crate) fn status_for_manifest_with_hash(
    manifest: &DriveSyncManifest,
    disk_sha256: Option<&str>,
    session_dirty: bool,
) -> DriveSyncMeta {
    let file_changed = manifest
        .last_synced_sha256
        .as_deref()
        .zip(disk_sha256)
        .is_some_and(|(saved, current)| current != saved);
    let state = if manifest.conflict {
        DriveSyncState::Conflict
    } else if session_dirty || file_changed {
        DriveSyncState::Dirty
    } else {
        DriveSyncState::Synced
    };
    DriveSyncMeta {
        file_id: manifest.file_id.clone(),
        name: manifest.name.clone(),
        web_view_link: manifest
            .web_view_link
            .as_deref()
            .and_then(sanitize_web_view_link),
        last_synced_at: manifest.last_synced_at.clone(),
        remote_modified_time: manifest.remote_modified_time.clone(),
        head_revision_id: manifest.head_revision_id.clone(),
        state,
        message: manifest.conflict_message.clone(),
    }
}

fn manifest_to_meta(
    manifest: &DriveSyncManifest,
    local_path: &Path,
    session_dirty: bool,
) -> DriveSyncMeta {
    let disk_sha = manifest.last_synced_sha256.as_ref().and_then(|_| {
        fs::read(local_path)
            .ok()
            .map(|bytes| storage::digest(&bytes))
    });
    status_for_manifest_with_hash(manifest, disk_sha.as_deref(), session_dirty)
}

pub fn status_for_path(local_path: &Path, session_dirty: bool) -> Option<DriveSyncMeta> {
    let manifest = load_manifest(local_path).ok()??;
    Some(manifest_to_meta(&manifest, local_path, session_dirty))
}

pub fn list_drive_notebooks(
    python: Option<&Path>,
    query: Option<&str>,
    limit: usize,
) -> Result<Vec<DriveFileMeta>> {
    let data = colab::call_colab_api(
        python,
        "drive_list",
        json!({
            "query": query.unwrap_or(""),
            "limit": limit.clamp(1, 100),
        }),
    )?;
    let files = data.get("files").cloned().unwrap_or_else(|| json!([]));
    let parsed: Vec<DriveFileMeta> = serde_json::from_value(files)?;
    Ok(parsed.into_iter().map(DriveFileMeta::sanitized).collect())
}

fn open_destination_file_changed_error(local_path: &Path) -> anyhow::Error {
    crate::protocol::SessionRefusal {
        cause: Some(crate::protocol::ErrorCause::FileChanged),
        code: "file_changed".into(),
        message: format!(
            "refusing to overwrite '{}' because it already exists on disk with unsynced local changes or missing/mismatched Google Drive sync metadata; push, save a copy, or choose a different destination directory",
            local_path.display()
        ),
    }
    .into()
}

fn open_destination_open_error(local_path: &Path) -> anyhow::Error {
    crate::protocol::SessionRefusal {
        cause: Some(crate::protocol::ErrorCause::DestinationOpen),
        code: "conflict".into(),
        message: format!(
            "refusing to overwrite '{}' because it is currently open in an active Turbobook session; use session-aware Google Drive pull (`turbobook drive sync --pull`) or choose a different destination directory",
            local_path.display()
        ),
    }
    .into()
}

fn open_destination_recovery_error(local_path: &Path) -> anyhow::Error {
    crate::protocol::SessionRefusal {
        cause: Some(crate::protocol::ErrorCause::DestinationRecovery),
        code: "conflict".into(),
        message: format!(
            "refusing to overwrite '{}' because it has unsaved recovery work; open it and resolve recovery first, or choose a different destination directory",
            local_path.display()
        ),
    }
    .into()
}

/// Returns `Ok(Some(disk_sha))` if `abs_path` already exists AND matches a verified Google Drive
/// manifest for `expected_file_id` with zero local edits (and no active session or pending
/// recovery), `Ok(None)` if `abs_path` does not exist yet (and has no active session or pending
/// recovery), or an explicit `SessionRefusal` (`DestinationOpen`, `DestinationRecovery`, or
/// `FileChanged`).
/// Caller must hold `crate::ipc::registry_lock(runtime_root)` AND `manifest_lock` (acquired
/// in that order) continuously across verification, replacement, and manifest write.
fn ensure_open_destination_safe_locked(
    runtime_root: &Path,
    recovery_root: &Path,
    abs_path: &Path,
    manifest_path: &Path,
    expected_file_id: &str,
    manifest_lock: &fs::File,
) -> Result<Option<String>> {
    if ipc::lookup_live_session_id(runtime_root, abs_path)?.is_some() {
        return Err(open_destination_open_error(abs_path));
    }
    let recovery_file = storage::recovery_path_for_notebook_in(recovery_root, abs_path);
    if recovery_file
        .try_exists()
        .context("inspect destination recovery")?
    {
        return Err(open_destination_recovery_error(abs_path));
    }
    match fs::symlink_metadata(abs_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect existing destination {}", abs_path.display()));
        }
        Ok(_) => {}
    }
    let disk_bytes = fs::read(abs_path)
        .with_context(|| format!("read existing local notebook {}", abs_path.display()))?;
    let disk_sha = storage::digest(&disk_bytes);
    let Some(manifest) = read_manifest_with_guard(manifest_path, manifest_lock)? else {
        return Err(open_destination_file_changed_error(abs_path));
    };
    if manifest.file_id != expected_file_id
        || manifest.last_synced_sha256.as_deref() != Some(disk_sha.as_str())
    {
        return Err(open_destination_file_changed_error(abs_path));
    }
    Ok(Some(disk_sha))
}

fn finalize_open_drive_download_in(
    runtime_root: &Path,
    recovery_root: &Path,
    local_path: &Path,
    staged_path: &Path,
    file_id: &str,
    downloaded_meta: DriveFileMeta,
) -> Result<DriveOpenReport> {
    // Prepare replacement bytes and staged synced temp file before acquiring locks or inspecting
    // destination state.
    let downloaded_bytes = fs::read(staged_path).with_context(|| {
        format!(
            "read downloaded Drive notebook from {}",
            staged_path.display()
        )
    })?;
    let sha = storage::digest(&downloaded_bytes);
    let abs_path = storage::absolute(local_path)?;
    let prepared_write = storage::PreparedAtomicWrite::prepare(&abs_path, &downloaded_bytes)?;

    // Consistent lock order: session registry lock first, then Drive manifest lock.
    // Hold both locks continuously through final verification, replacement, and manifest write.
    let _registry = ipc::registry_lock(runtime_root)?;
    let (manifest_path, manifest_lock) = lock_manifest(&abs_path)?;
    let existing_sha = ensure_open_destination_safe_locked(
        runtime_root,
        recovery_root,
        &abs_path,
        &manifest_path,
        file_id,
        &manifest_lock,
    )?;
    #[cfg(test)]
    faults::run_post_verify_before_replace_hook(&abs_path);
    if let Some(expected_sha) = existing_sha {
        prepared_write
            .commit_replacing_expected_digest(&abs_path, &expected_sha, &sha)
            .map_err(storage::AtomicWriteError::into_source)?;
    } else if let Err(err) = prepared_write.commit_exclusive(&abs_path) {
        if err
            .source_error()
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .is_some_and(|refusal| refusal.cause == Some(crate::protocol::ErrorCause::FileChanged))
        {
            return Err(open_destination_file_changed_error(&abs_path));
        }
        return Err(err.into_source());
    }
    let now = chrono::Utc::now().to_rfc3339();
    let manifest = DriveSyncManifest {
        file_id: downloaded_meta.id.clone(),
        name: downloaded_meta.name.clone(),
        web_view_link: downloaded_meta.web_view_link.clone(),
        head_revision_id: downloaded_meta.head_revision_id.clone(),
        remote_modified_time: downloaded_meta.modified_time.clone(),
        last_synced_at: Some(now),
        last_synced_sha256: Some(sha),
        conflict: false,
        conflict_message: None,
    };
    write_manifest_with_guard(&manifest_path, &manifest, &manifest_lock)?;
    let drive = manifest_to_meta(&manifest, &abs_path, false);
    Ok(DriveOpenReport {
        file: downloaded_meta,
        local_path: abs_path,
        drive,
    })
}

pub fn open_drive_notebook(
    python: Option<&Path>,
    id_or_url: &str,
    dest_dir: Option<&Path>,
) -> Result<DriveOpenReport> {
    let file_id = parse_drive_file_id(id_or_url).with_context(|| {
        format!(
            "cannot parse Google Drive file ID from '{id_or_url}' (expected a Colab URL, Drive URL, gdrive://<id>, or file ID)"
        )
    })?;
    let meta_data = colab::call_colab_api(python, "drive_get_meta", json!({ "file_id": file_id }))?;
    let meta: DriveFileMeta = serde_json::from_value::<DriveFileMeta>(
        meta_data
            .get("file")
            .cloned()
            .context("drive_get_meta missing file")?,
    )?
    .sanitized();
    let base_dir = match dest_dir {
        Some(dir) => storage::absolute(dir)?,
        None => drive_cache_dir()?.join(&file_id),
    };
    fs::create_dir_all(&base_dir)?;
    let filename = sanitize_notebook_filename(&meta.name, &file_id);
    let local_path = base_dir.join(&filename);
    let abs_local = storage::absolute(&local_path)?;
    let runtime_root = ipc::root()?;
    let recovery_root = storage::recovery_dir()?;
    // Fail fast if an active session, pending recovery journal, or unsynced file already owns
    // this destination; re-verified under the same lock pair immediately before replacement.
    {
        let _registry = ipc::registry_lock(&runtime_root)?;
        let (manifest_path, manifest_lock) = lock_manifest(&abs_local)?;
        ensure_open_destination_safe_locked(
            &runtime_root,
            &recovery_root,
            &abs_local,
            &manifest_path,
            &file_id,
            &manifest_lock,
        )?;
    }

    // Always download into a temporary staging directory first so failed downloads or
    // concurrent local edits never overwrite `local_path`.
    let staging_dir = tempfile::Builder::new()
        .prefix("turbobook-drive-open-")
        .tempdir_in(&base_dir)?;
    let staged_path = staging_dir.path().join(&filename);

    let dl = colab::call_colab_api(
        python,
        "drive_download",
        json!({
            "file_id": file_id,
            "local_path": staged_path.to_string_lossy(),
        }),
    )?;
    let downloaded_meta: DriveFileMeta = dl
        .get("file")
        .cloned()
        .and_then(|v| serde_json::from_value::<DriveFileMeta>(v).ok())
        .map(DriveFileMeta::sanitized)
        .unwrap_or(meta);
    finalize_open_drive_download_in(
        &runtime_root,
        &recovery_root,
        &abs_local,
        &staged_path,
        &file_id,
        downloaded_meta,
    )
}

/// Upload a local `.ipynb` or `.tb` notebook as a new file in Google Drive and bind sync metadata.
pub fn push_local_notebook(
    python: Option<&Path>,
    local_path: &Path,
    name: Option<&str>,
    folder_id: Option<&str>,
) -> Result<DriveOpenReport> {
    let abs_path = storage::absolute(local_path)?;
    let expected_manifest = load_manifest_locked(&abs_path)?;
    let prepared = prepare_ipynb_for_upload(&abs_path)?;
    let upload_name = name.map(str::to_owned).unwrap_or_else(|| {
        let stem = abs_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("notebook");
        format!("{stem}.ipynb")
    });

    let res = colab::call_colab_api(
        python,
        "drive_create",
        json!({
            "local_path": prepared.upload_path.to_string_lossy(),
            "name": upload_name,
            "folder_id": folder_id,
        }),
    )?;
    finalize_push_local_notebook(abs_path, prepared.source_sha256, expected_manifest, res)
}

fn finalize_push_local_notebook(
    abs_path: PathBuf,
    source_sha256: String,
    expected_manifest: Option<DriveSyncManifest>,
    res: Value,
) -> Result<DriveOpenReport> {
    let created: DriveFileMeta = serde_json::from_value::<DriveFileMeta>(
        res.get("file")
            .cloned()
            .context("drive_create missing file")?,
    )?
    .sanitized();
    let now = chrono::Utc::now().to_rfc3339();
    let manifest = DriveSyncManifest {
        file_id: created.id.clone(),
        name: created.name.clone(),
        web_view_link: created.web_view_link.clone(),
        head_revision_id: created.head_revision_id.clone(),
        remote_modified_time: created.modified_time.clone(),
        last_synced_at: Some(now),
        last_synced_sha256: Some(source_sha256),
        conflict: false,
        conflict_message: None,
    };
    {
        let (manifest_path, lock) = lock_manifest(&abs_path)?;
        let current_manifest = read_manifest_with_guard(&manifest_path, &lock)?;
        if current_manifest != expected_manifest {
            return Err(manifest_conflict_error(
                &abs_path,
                expected_manifest.as_ref(),
                current_manifest.as_ref(),
                &created,
            ));
        }
        write_manifest_with_guard(&manifest_path, &manifest, &lock)?;
    }
    let drive = manifest_to_meta(&manifest, &abs_path, false);
    Ok(DriveOpenReport {
        file: created,
        local_path: abs_path,
        drive,
    })
}

pub(crate) struct StagedDrivePush {
    pub(crate) abs_path: PathBuf,
    manifest: DriveSyncManifest,
    prepared: PreparedUpload,
}

impl StagedDrivePush {
    #[cfg(test)]
    pub(crate) fn source_sha256(&self) -> &str {
        &self.prepared.source_sha256
    }
}

pub(crate) fn stage_drive_push(local_path: &Path) -> Result<StagedDrivePush> {
    stage_drive_push_with_expected_file_id(local_path, None)
}

pub(crate) fn stage_drive_push_with_expected_file_id(
    local_path: &Path,
    expected_file_id: Option<&str>,
) -> Result<StagedDrivePush> {
    let abs_path = storage::absolute(local_path)?;
    let manifest = {
        let (manifest_path, lock) = lock_manifest(&abs_path)?;
        let current = read_manifest_with_guard(&manifest_path, &lock)?;
        match (current, expected_file_id) {
            (Some(manifest), Some(expected)) if manifest.file_id != expected => {
                return Err(manifest_link_mismatch_error(
                    &abs_path,
                    expected,
                    Some(&manifest.file_id),
                ));
            }
            (None, Some(expected)) => {
                return Err(manifest_link_mismatch_error(&abs_path, expected, None));
            }
            (Some(manifest), _) => manifest,
            (None, None) => {
                bail!(
                    "{} is not linked to Google Drive (use `turbobook drive push` first)",
                    abs_path.display()
                );
            }
        }
    };
    let prepared = prepare_ipynb_for_upload(&abs_path)?;
    Ok(StagedDrivePush {
        abs_path,
        manifest,
        prepared,
    })
}

pub(crate) fn execute_drive_push(
    python: Option<&Path>,
    staged: StagedDrivePush,
    force: bool,
) -> Result<DriveSyncOutcome> {
    let res = colab::call_colab_api(
        python,
        "drive_upload_update",
        json!({
            "file_id": staged.manifest.file_id,
            "local_path": staged.prepared.upload_path.to_string_lossy(),
            "expected_revision_id": staged.manifest.head_revision_id,
            "expected_modified_time": staged.manifest.remote_modified_time,
            "force": force,
        }),
    )?;
    finalize_drive_push(staged, res)
}

pub(crate) fn finalize_drive_push(
    mut staged: StagedDrivePush,
    res: serde_json::Value,
) -> Result<DriveSyncOutcome> {
    if res.get("conflict").and_then(|v| v.as_bool()) == Some(true) {
        let remote: Option<DriveFileMeta> = res
            .get("remote")
            .cloned()
            .and_then(|v| serde_json::from_value::<DriveFileMeta>(v).ok())
            .map(DriveFileMeta::sanitized);
        staged.manifest.conflict = true;
        staged.manifest.conflict_message = Some(
            "Remote Google Drive notebook changed since last sync. Pull remote changes or force push to overwrite."
                .into(),
        );
        save_manifest_if_linked(
            &staged.abs_path,
            &staged.manifest.file_id,
            false,
            &staged.manifest,
        )?;
        let drive = manifest_to_meta(&staged.manifest, &staged.abs_path, true);
        return Ok(DriveSyncOutcome {
            action: DriveSyncAction::Conflict,
            conflict: true,
            local_path: staged.abs_path,
            drive,
            remote,
        });
    }

    let updated: DriveFileMeta = serde_json::from_value::<DriveFileMeta>(
        res.get("file")
            .cloned()
            .context("drive_upload_update missing file")?,
    )?
    .sanitized();
    // Record the immutable uploaded snapshot's SHA-256 (never re-reading disk) so any local
    // save that happened mid-upload stays marked unsynchronized.
    staged.manifest.name = updated.name.clone();
    staged.manifest.web_view_link = updated.web_view_link.clone();
    staged.manifest.head_revision_id = updated.head_revision_id.clone();
    staged.manifest.remote_modified_time = updated.modified_time.clone();
    staged.manifest.last_synced_at = Some(chrono::Utc::now().to_rfc3339());
    staged.manifest.last_synced_sha256 = Some(staged.prepared.source_sha256);
    staged.manifest.conflict = false;
    staged.manifest.conflict_message = None;
    save_manifest_if_linked(
        &staged.abs_path,
        &staged.manifest.file_id,
        false,
        &staged.manifest,
    )?;
    let drive = manifest_to_meta(&staged.manifest, &staged.abs_path, false);
    Ok(DriveSyncOutcome {
        action: DriveSyncAction::Pushed,
        conflict: false,
        local_path: staged.abs_path,
        drive,
        remote: Some(updated),
    })
}

pub(crate) struct StagedDrivePull {
    pub(crate) abs_path: PathBuf,
    manifest: DriveSyncManifest,
    had_manifest: bool,
    expected_local: ExpectedLocalFile,
    remote: DriveFileMeta,
    _staging_dir: tempfile::TempDir,
    staged_ipynb: PathBuf,
    parsed_notebook: storage::Notebook,
}

impl StagedDrivePull {
    pub(crate) fn parsed_notebook(&self) -> &storage::Notebook {
        &self.parsed_notebook
    }
}

fn capture_expected_local_file(abs_path: &Path) -> Result<ExpectedLocalFile> {
    match fs::read(abs_path) {
        Ok(bytes) => Ok(ExpectedLocalFile::Digest(storage::digest(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(abs_path) {
                Ok(_) => Err(error).with_context(|| {
                    format!(
                        "verify existing local notebook {} before pulling from Google Drive",
                        abs_path.display()
                    )
                }),
                Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                    Ok(ExpectedLocalFile::MustBeAbsent)
                }
                Err(meta_err) => Err(meta_err).with_context(|| {
                    format!(
                        "inspect local notebook {} before pulling from Google Drive",
                        abs_path.display()
                    )
                }),
            }
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "read local notebook {} before pulling from Google Drive",
                abs_path.display()
            )
        }),
    }
}

pub(crate) fn ensure_pull_safe_on_disk(
    abs_path: &Path,
    manifest: &DriveSyncManifest,
) -> Result<()> {
    if let Some(saved_sha) = manifest.last_synced_sha256.as_deref() {
        match fs::read(abs_path) {
            Ok(bytes) if storage::digest(&bytes) != saved_sha => {
                bail!(
                    "local notebook has unpushed changes since the last Google Drive sync; push or save a copy before pulling"
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "read local notebook {} before pulling from Google Drive",
                        abs_path.display()
                    )
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn stage_drive_pull(
    python: Option<&Path>,
    local_path: &Path,
    discard_local: bool,
) -> Result<StagedDrivePull> {
    stage_drive_pull_with_expected_file_id(python, local_path, discard_local, None)
}

pub(crate) fn stage_drive_pull_with_expected_file_id(
    python: Option<&Path>,
    local_path: &Path,
    discard_local: bool,
    expected_file_id: Option<&str>,
) -> Result<StagedDrivePull> {
    let abs_path = storage::absolute(local_path)?;
    let (manifest, expected_local) = {
        let (manifest_path, lock) = lock_manifest(&abs_path)?;
        let manifest = read_manifest_with_guard(&manifest_path, &lock)?.with_context(|| {
            format!(
                "{} is not linked to Google Drive (use `turbobook drive push` first)",
                abs_path.display()
            )
        })?;
        if let Some(expected) = expected_file_id
            && manifest.file_id != expected
        {
            return Err(manifest_link_mismatch_error(
                &abs_path,
                expected,
                Some(&manifest.file_id),
            ));
        }
        let expected_local = capture_expected_local_file(&abs_path)?;
        if !discard_local {
            ensure_pull_safe_on_disk(&abs_path, &manifest)?;
        }
        (manifest, expected_local)
    };

    // Stage into a dedicated TempDir with an `.ipynb` filename so `storage::read_notebook`
    // parses nbformat 4 and TempDir::drop always cleans up even after atomic `os.replace`.
    let staging_dir = tempfile::Builder::new()
        .prefix("turbobook-drive-pull-")
        .tempdir()?;
    let staged_ipynb = staging_dir.path().join("pulled.ipynb");
    let dl = colab::call_colab_api(
        python,
        "drive_download",
        json!({
            "file_id": manifest.file_id,
            "local_path": staged_ipynb.to_string_lossy(),
        }),
    )?;
    let (parsed_notebook, _) = storage::read_notebook(&staged_ipynb)
        .context("validate pulled Google Drive notebook before replacing local file")?;
    let remote: DriveFileMeta = serde_json::from_value::<DriveFileMeta>(
        dl.get("file")
            .cloned()
            .context("drive_download missing file")?,
    )?
    .sanitized();
    Ok(StagedDrivePull {
        abs_path,
        manifest,
        had_manifest: true,
        expected_local,
        remote,
        _staging_dir: staging_dir,
        staged_ipynb,
        parsed_notebook,
    })
}

pub(crate) enum DrivePullCommitStatus {
    Clean,
    ManifestWriteFailed(anyhow::Error),
    DurabilitySyncFailed {
        error: anyhow::Error,
        external_conflict: bool,
    },
    ExternalRestoreFailed {
        error: anyhow::Error,
        #[allow(dead_code)]
        backup_path: PathBuf,
    },
}

pub(crate) struct CommittedDrivePull {
    pub(crate) outcome: DriveSyncOutcome,
    pub(crate) written_sha256: String,
    pub(crate) notebook: storage::Notebook,
    pub(crate) status: DrivePullCommitStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DrivePullCellPatch {
    source_revision: u64,
    result_revision: Option<u64>,
}

fn unsynced_drive_meta(
    abs_path: &Path,
    previous_manifest: &DriveSyncManifest,
    reason: String,
) -> DriveSyncMeta {
    let mut meta = status_for_path(abs_path, true).unwrap_or_else(|| DriveSyncMeta {
        file_id: previous_manifest.file_id.clone(),
        name: previous_manifest.name.clone(),
        web_view_link: previous_manifest
            .web_view_link
            .as_deref()
            .and_then(sanitize_web_view_link),
        last_synced_at: previous_manifest.last_synced_at.clone(),
        remote_modified_time: previous_manifest.remote_modified_time.clone(),
        head_revision_id: previous_manifest.head_revision_id.clone(),
        state: DriveSyncState::Dirty,
        message: None,
    });
    if meta.state == DriveSyncState::Synced {
        meta.state = DriveSyncState::Dirty;
    }
    meta.message = Some(reason);
    meta
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExpectedLocalFile {
    MustBeAbsent,
    Digest(String),
}

pub(crate) fn commit_drive_pull_checked(
    staged: StagedDrivePull,
    discard_local: bool,
) -> Result<CommittedDrivePull> {
    let expected_local = staged.expected_local.clone();
    commit_drive_pull_checked_with_revisions(
        staged,
        discard_local,
        &HashMap::new(),
        &expected_local,
    )
}

pub(crate) fn commit_drive_pull_checked_with_revisions(
    mut staged: StagedDrivePull,
    discard_local: bool,
    bumped_revisions: &HashMap<String, u64>,
    expected_local: &ExpectedLocalFile,
) -> Result<CommittedDrivePull> {
    let previous_manifest = staged.manifest.clone();
    let mut patches = Vec::with_capacity(staged.parsed_notebook.cells.len());
    for cell in &mut staged.parsed_notebook.cells {
        if let Some(&final_rev) = bumped_revisions.get(&cell.id) {
            let incoming_source_rev = cell.source_revision();
            // Translate fresh result_revision (`result_revision == incoming_source_revision`)
            // alongside the preserved/bumped source_revision; leave genuinely stale results untouched.
            let translated_result_rev = cell
                .result_revision()
                .filter(|&res_rev| res_rev == incoming_source_rev)
                .map(|_| final_rev);
            cell.set_source_revision(final_rev);
            if let Some(res_rev) = translated_result_rev {
                cell.set_result_revision(res_rev);
            }
            patches.push(Some(DrivePullCellPatch {
                source_revision: final_rev,
                result_revision: translated_result_rev,
            }));
        } else {
            patches.push(None);
        }
    }
    // Prepare replacement bytes and write + `sync_all()` the replacement temporary file first
    // before acquiring the manifest lock and running final destination verification.
    let (prepared_bytes, expected_sha) = prepare_staged_pull_bytes(
        &staged.staged_ipynb,
        &mut staged.parsed_notebook,
        &staged.abs_path,
        &patches,
    )?;
    let prepared_write = storage::PreparedAtomicWrite::prepare(&staged.abs_path, &prepared_bytes)?;

    let (written_sha256, status) = {
        let (manifest_path, manifest_lock) = lock_manifest(&staged.abs_path)?;
        verify_manifest_linked_with_guard(
            &manifest_path,
            &staged.abs_path,
            &staged.manifest.file_id,
            !staged.had_manifest,
            &manifest_lock,
        )?;
        match expected_local {
            ExpectedLocalFile::MustBeAbsent => match fs::symlink_metadata(&staged.abs_path) {
                Ok(_) => {
                    return Err(crate::protocol::SessionRefusal {
                        cause: Some(crate::protocol::ErrorCause::FileChanged),
                        code: "changed".into(),
                        message: "local notebook was created on disk; save a copy or reopen before pulling from Google Drive".into(),
                    }
                    .into());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .context("check local notebook before pulling from Google Drive");
                }
            },
            ExpectedLocalFile::Digest(expected_hash) => {
                let disk_bytes = match fs::read(&staged.abs_path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Err(crate::protocol::SessionRefusal {
                            cause: Some(crate::protocol::ErrorCause::FileChanged),
                            code: "changed".into(),
                            message: "local notebook was removed on disk; save a copy or reopen before pulling from Google Drive".into(),
                        }
                        .into());
                    }
                    Err(error) => {
                        return Err(error)
                            .context("read local notebook before pulling from Google Drive");
                    }
                };
                if storage::digest(&disk_bytes) != *expected_hash {
                    return Err(crate::protocol::SessionRefusal {
                        cause: Some(crate::protocol::ErrorCause::FileChanged),
                        code: "changed".into(),
                        message: "local notebook changed on disk; save a copy or reopen before pulling from Google Drive".into(),
                    }
                    .into());
                }
            }
        }
        if !discard_local {
            ensure_pull_safe_on_disk(&staged.abs_path, &staged.manifest)?;
        }
        #[cfg(test)]
        faults::run_post_verify_before_replace_hook(&staged.abs_path);
        let replaced = replace_local_notebook_from_prepared(
            &staged.abs_path,
            prepared_write,
            &expected_sha,
            expected_local,
            &mut staged.parsed_notebook,
        )?;
        let status = match replaced.status {
            DrivePullCommitStatus::Clean => {
                staged.manifest.name = staged.remote.name.clone();
                staged.manifest.web_view_link = staged
                    .remote
                    .web_view_link
                    .as_deref()
                    .and_then(sanitize_web_view_link);
                staged.manifest.head_revision_id = staged.remote.head_revision_id.clone();
                staged.manifest.remote_modified_time = staged.remote.modified_time.clone();
                staged.manifest.last_synced_at = Some(chrono::Utc::now().to_rfc3339());
                staged.manifest.last_synced_sha256 = Some(replaced.written_sha256.clone());
                staged.manifest.conflict = false;
                staged.manifest.conflict_message = None;
                match write_manifest_with_guard(&manifest_path, &staged.manifest, &manifest_lock) {
                    Ok(()) => DrivePullCommitStatus::Clean,
                    Err(err) => DrivePullCommitStatus::ManifestWriteFailed(err),
                }
            }
            other => other,
        };
        (replaced.written_sha256, status)
    };

    let (drive, conflict) = match &status {
        DrivePullCommitStatus::Clean => (
            manifest_to_meta(&staged.manifest, &staged.abs_path, false),
            false,
        ),
        DrivePullCommitStatus::ManifestWriteFailed(err) => (
            unsynced_drive_meta(
                &staged.abs_path,
                &previous_manifest,
                format!("Saving local Drive sync manifest failed: {err:#}"),
            ),
            false,
        ),
        DrivePullCommitStatus::DurabilitySyncFailed {
            error,
            external_conflict,
        } => {
            let mut drive = unsynced_drive_meta(
                &staged.abs_path,
                &previous_manifest,
                if *external_conflict {
                    format!(
                        "Drive pull replaced the file before directory sync failed, and an external concurrent write modified it: {error:#}"
                    )
                } else {
                    format!("Drive pull committed to disk, but directory sync failed: {error:#}")
                },
            );
            if *external_conflict {
                drive.state = DriveSyncState::Conflict;
            }
            (drive, *external_conflict)
        }
        DrivePullCommitStatus::ExternalRestoreFailed { error, .. } => {
            let mut drive = unsynced_drive_meta(
                &staged.abs_path,
                &previous_manifest,
                format!(
                    "Drive pull replaced the file during a concurrent external write and restoring the displaced file failed: {error:#}"
                ),
            );
            drive.state = DriveSyncState::Conflict;
            (drive, true)
        }
    };
    Ok(CommittedDrivePull {
        outcome: DriveSyncOutcome {
            action: DriveSyncAction::Pulled,
            conflict,
            local_path: staged.abs_path,
            drive,
            remote: Some(staged.remote),
        },
        written_sha256,
        notebook: staged.parsed_notebook,
        status,
    })
}

pub(crate) fn commit_drive_pull(
    staged: StagedDrivePull,
    discard_local: bool,
) -> Result<DriveSyncOutcome> {
    let committed = commit_drive_pull_checked(staged, discard_local)?;
    match committed.status {
        DrivePullCommitStatus::Clean => Ok(committed.outcome),
        DrivePullCommitStatus::ManifestWriteFailed(error)
        | DrivePullCommitStatus::DurabilitySyncFailed { error, .. }
        | DrivePullCommitStatus::ExternalRestoreFailed { error, .. } => Err(error),
    }
}

fn patch_ipynb_cells(
    raw_ipynb: &[u8],
    parsed_notebook: &storage::Notebook,
    patches: &[Option<DrivePullCellPatch>],
) -> Result<Option<Vec<u8>>> {
    let mut doc: Value = serde_json::from_slice(raw_ipynb)?;
    let cells = doc
        .get_mut("cells")
        .and_then(Value::as_array_mut)
        .context("missing or invalid cells array in staged .ipynb")?;
    anyhow::ensure!(
        cells.len() == parsed_notebook.cells.len() && cells.len() == patches.len(),
        "staged .ipynb cell count ({}) does not match parsed notebook ({})",
        cells.len(),
        parsed_notebook.cells.len()
    );
    let ids_need_normalization =
        cells
            .iter()
            .zip(&parsed_notebook.cells)
            .any(|(raw_cell, parsed_cell)| {
                raw_cell.get("id").and_then(Value::as_str) != Some(parsed_cell.id.as_str())
            });
    if !ids_need_normalization && patches.iter().all(Option::is_none) {
        return Ok(None);
    }
    for (idx, (raw_cell, parsed_cell)) in cells.iter_mut().zip(&parsed_notebook.cells).enumerate() {
        let obj = raw_cell
            .as_object_mut()
            .context("expected cell object in staged .ipynb")?;
        // Persist normalized unique cell IDs so reopening preserves exact cell identities.
        obj.insert("id".into(), Value::String(parsed_cell.id.clone()));
        let Some(patch) = patches[idx] else {
            continue;
        };
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(Default::default()));
        if !meta.is_object() {
            *meta = Value::Object(Default::default());
        }
        let tb = meta
            .as_object_mut()
            .expect("object")
            .entry("turbobook")
            .or_insert_with(|| Value::Object(Default::default()));
        if !tb.is_object() {
            *tb = Value::Object(Default::default());
        }
        let tb_obj = tb.as_object_mut().expect("object");
        tb_obj.insert("source_revision".into(), Value::from(patch.source_revision));
        if let Some(res_rev) = patch.result_revision {
            tb_obj.insert("result_revision".into(), Value::from(res_rev));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&doc)?;
    bytes.push(b'\n');
    Ok(Some(bytes))
}

#[cfg(test)]
mod faults {
    use super::*;
    use std::cell::RefCell;

    std::thread_local! {
        static POST_REPLACE_VERIFY_READ_FAULT: RefCell<Option<PathBuf>> =
            const { RefCell::new(None) };
        static POST_REPLACE_EXTERNAL_WRITE: RefCell<Option<(PathBuf, Vec<u8>)>> =
            const { RefCell::new(None) };
        #[allow(clippy::type_complexity)]
        static POST_VERIFY_BEFORE_REPLACE_HOOK: RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
            const { RefCell::new(None) };
    }

    pub(super) fn set_post_verify_before_replace_hook(
        path: PathBuf,
        hook: impl FnOnce() + 'static,
    ) {
        POST_VERIFY_BEFORE_REPLACE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some((path, Box::new(hook)));
        });
    }

    pub(super) fn run_post_verify_before_replace_hook(path: &Path) {
        let hook = POST_VERIFY_BEFORE_REPLACE_HOOK.with(|slot| {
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

    pub(crate) fn inject_post_replace_verify_read_fault(path: PathBuf) {
        POST_REPLACE_VERIFY_READ_FAULT.with(|slot| {
            *slot.borrow_mut() = Some(path);
        });
    }

    pub(crate) fn inject_post_replace_external_write(path: PathBuf, bytes: Vec<u8>) {
        POST_REPLACE_EXTERNAL_WRITE.with(|slot| {
            *slot.borrow_mut() = Some((path, bytes));
        });
    }

    pub(super) fn take_post_replace_verify_read_fault(path: &Path) -> Option<anyhow::Error> {
        POST_REPLACE_VERIFY_READ_FAULT.with(|slot| {
            if slot.borrow().as_deref() == Some(path) {
                slot.borrow_mut().take();
                Some(anyhow::anyhow!(
                    "simulated verification read I/O failure for {}",
                    path.display()
                ))
            } else {
                None
            }
        })
    }

    pub(super) fn apply_post_replace_external_write_if_injected(path: &Path) {
        POST_REPLACE_EXTERNAL_WRITE.with(|slot| {
            let matches = slot
                .borrow()
                .as_ref()
                .is_some_and(|(target, _)| target == path);
            if matches && let Some((_, bytes)) = slot.borrow_mut().take() {
                let _ = fs::write(path, bytes);
            }
        });
    }

    pub(crate) fn test_stage_drive_pull(
        local_path: &Path,
        remote_nb: &storage::Notebook,
        head_revision_id: &str,
    ) -> Result<StagedDrivePull> {
        let abs_path = storage::absolute(local_path)?;
        let expected_local = capture_expected_local_file(&abs_path)?;
        let existing_manifest = load_manifest(&abs_path)?;
        let had_manifest = existing_manifest.is_some();
        let manifest = existing_manifest.unwrap_or_else(|| DriveSyncManifest {
            file_id: "1TestFileId12345".into(),
            name: "test.ipynb".into(),
            web_view_link: None,
            head_revision_id: Some("rev-0".into()),
            remote_modified_time: None,
            last_synced_at: None,
            last_synced_sha256: match &expected_local {
                ExpectedLocalFile::Digest(hash) => Some(hash.clone()),
                ExpectedLocalFile::MustBeAbsent => None,
            },
            conflict: false,
            conflict_message: None,
        });
        let staging_dir = tempfile::Builder::new()
            .prefix("turbobook-drive-pull-test-")
            .tempdir()?;
        let staged_ipynb = staging_dir.path().join("pulled.ipynb");
        let remote_bytes = crate::ipynb::build_ipynb_bytes(remote_nb)?;
        fs::write(&staged_ipynb, &remote_bytes)?;
        let (parsed_notebook, _) = storage::read_notebook(&staged_ipynb)?;
        Ok(StagedDrivePull {
            abs_path,
            manifest,
            had_manifest,
            expected_local,
            remote: DriveFileMeta {
                id: "1TestFileId12345".into(),
                name: "test.ipynb".into(),
                head_revision_id: Some(head_revision_id.to_owned()),
                ..DriveFileMeta::default()
            },
            _staging_dir: staging_dir,
            staged_ipynb,
            parsed_notebook,
        })
    }
}

#[cfg(test)]
pub(crate) use faults::{
    inject_post_replace_external_write, inject_post_replace_verify_read_fault,
    test_stage_drive_pull,
};

fn read_post_replace_verification_bytes(path: &Path) -> Result<Vec<u8>> {
    #[cfg(test)]
    {
        if let Some(err) = faults::take_post_replace_verify_read_fault(path) {
            return Err(err);
        }
        faults::apply_post_replace_external_write_if_injected(path);
    }
    fs::read(path).with_context(|| format!("verify replaced notebook {}", path.display()))
}

fn prepare_staged_pull_bytes(
    staged_ipynb: &Path,
    parsed_notebook: &mut storage::Notebook,
    abs_path: &Path,
    patches: &[Option<DrivePullCellPatch>],
) -> Result<(Vec<u8>, String)> {
    let bytes = if storage::is_ipynb_path(abs_path) {
        let raw = fs::read(staged_ipynb)
            .with_context(|| format!("read staged notebook {}", staged_ipynb.display()))?;
        match patch_ipynb_cells(&raw, parsed_notebook, patches)? {
            Some(patched) => patched,
            None => raw,
        }
    } else {
        storage::notebook_bytes_for_path(abs_path, parsed_notebook)?
    };
    let expected_sha = storage::digest(&bytes);
    Ok((bytes, expected_sha))
}

struct ReplacedLocalNotebook {
    written_sha256: String,
    status: DrivePullCommitStatus,
}

fn replace_local_notebook_from_prepared(
    abs_path: &Path,
    prepared: storage::PreparedAtomicWrite,
    expected_sha: &str,
    expected_local: &ExpectedLocalFile,
    parsed_notebook: &mut storage::Notebook,
) -> Result<ReplacedLocalNotebook> {
    let commit_result = match expected_local {
        ExpectedLocalFile::MustBeAbsent => prepared.commit_exclusive(abs_path),
        ExpectedLocalFile::Digest(expected_hash) => {
            prepared.commit_replacing_expected_digest(abs_path, expected_hash, expected_sha)
        }
    };
    let (write_err, external_conflict, restore_backup) = match commit_result {
        Ok(()) => {
            return Ok(ReplacedLocalNotebook {
                written_sha256: expected_sha.to_owned(),
                status: DrivePullCommitStatus::Clean,
            });
        }
        Err(storage::AtomicWriteError::PreReplace(source))
        | Err(storage::AtomicWriteError::ExternalConflictRestored { source, .. }) => {
            return Err(source);
        }
        Err(storage::AtomicWriteError::PostReplaceDurability(source)) => (source, false, None),
        Err(storage::AtomicWriteError::PostReplaceExternalConflict {
            source,
            backup_path,
        }) => (source, true, Some(backup_path)),
    };
    let make_status = |error: anyhow::Error, conflict: bool| match restore_backup {
        Some(backup_path) => DrivePullCommitStatus::ExternalRestoreFailed { error, backup_path },
        None => DrivePullCommitStatus::DurabilitySyncFailed {
            error,
            external_conflict: conflict,
        },
    };
    match read_post_replace_verification_bytes(abs_path) {
        Ok(disk_bytes) => {
            let actual_sha = storage::digest(&disk_bytes);
            if actual_sha == expected_sha {
                Ok(ReplacedLocalNotebook {
                    written_sha256: expected_sha.to_owned(),
                    status: make_status(write_err, external_conflict),
                })
            } else {
                match storage::decode_notebook_bytes_for_path(abs_path, &disk_bytes) {
                    Ok(disk_notebook) => {
                        *parsed_notebook = disk_notebook;
                        let conflict_err = anyhow::anyhow!(
                            "{write_err:#}; external concurrent write modified {} after atomic replace; resynchronized session to latest on-disk notebook",
                            abs_path.display()
                        );
                        Ok(ReplacedLocalNotebook {
                            written_sha256: actual_sha,
                            status: make_status(conflict_err, true),
                        })
                    }
                    Err(parse_err) => {
                        let conflict_err = anyhow::anyhow!(
                            "{write_err:#}; external concurrent write modified {} after atomic replace (latest on-disk bytes could not be parsed: {parse_err:#})",
                            abs_path.display()
                        );
                        Ok(ReplacedLocalNotebook {
                            written_sha256: expected_sha.to_owned(),
                            status: make_status(conflict_err, true),
                        })
                    }
                }
            }
        }
        Err(read_err) => {
            let combined = anyhow::anyhow!(
                "{write_err:#}; verification read after atomic replace also failed: {read_err:#}"
            );
            Ok(ReplacedLocalNotebook {
                written_sha256: expected_sha.to_owned(),
                status: make_status(combined, external_conflict),
            })
        }
    }
}

/// Push local changes to Google Drive (with conflict checking) or pull remote changes from Drive.
pub fn sync_notebook(
    python: Option<&Path>,
    local_path: &Path,
    force: bool,
    pull: bool,
) -> Result<DriveSyncOutcome> {
    if pull {
        let staged = stage_drive_pull(python, local_path, false)?;
        return commit_drive_pull(staged, false);
    }

    let staged = stage_drive_push(local_path)?;
    execute_drive_push(python, staged, force)
}

struct PreparedUpload {
    upload_path: PathBuf,
    _temp_guard: tempfile::NamedTempFile,
    source_sha256: String,
}

fn prepare_ipynb_for_upload(local_path: &Path) -> Result<PreparedUpload> {
    if !local_path.is_file() {
        bail!("notebook file does not exist: {}", local_path.display());
    }
    let raw_bytes =
        fs::read(local_path).with_context(|| format!("read notebook {}", local_path.display()))?;
    let source_sha256 = storage::digest(&raw_bytes);
    let upload_bytes = if storage::is_ipynb_path(local_path) {
        raw_bytes
    } else {
        let notebook = storage::decode_tb_bytes(&raw_bytes)
            .with_context(|| format!("parse {}", local_path.display()))?;
        crate::ipynb::build_ipynb_bytes(&notebook)?
    };
    let mut tmp = tempfile::Builder::new()
        .prefix("turbobook-drive-")
        .suffix(".ipynb")
        .tempfile()?;
    std::io::Write::write_all(&mut tmp, &upload_bytes)?;
    tmp.as_file().sync_all()?;
    let upload_path = tmp.path().to_owned();
    Ok(PreparedUpload {
        upload_path,
        _temp_guard: tmp,
        source_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ErrorCause, SessionRefusal};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    struct DriveTestFixture {
        dir: tempfile::TempDir,
    }

    impl DriveTestFixture {
        fn new() -> Result<Self> {
            Ok(Self {
                dir: tempfile::tempdir()?,
            })
        }

        fn new_in_tmp(prefix: &str) -> Result<Self> {
            Ok(Self {
                dir: tempfile::Builder::new().prefix(prefix).tempdir_in("/tmp")?,
            })
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn abs(&self, rel: &str) -> Result<PathBuf> {
            storage::absolute(&self.path(rel))
        }

        fn write_code_nb(&self, rel: &str, code: &str) -> Result<(PathBuf, String)> {
            let nb_path = self.abs(rel)?;
            let sha = write_code_notebook(&nb_path, code)?;
            Ok((nb_path, sha))
        }

        fn linked_nb(
            &self,
            rel: &str,
            code: &str,
            file_id: &str,
            rev: &str,
        ) -> Result<(PathBuf, String, DriveSyncManifest)> {
            let (nb_path, sha) = self.write_code_nb(rel, code)?;
            let manifest = test_manifest(file_id, rel, Some(rev), Some(&sha));
            save_manifest(&nb_path, &manifest)?;
            Ok((nb_path, sha, manifest))
        }

        fn linked_raw(
            &self,
            rel: &str,
            bytes: &[u8],
            file_id: &str,
            manifest_bytes: &[u8],
        ) -> Result<PathBuf> {
            let nb_path = self.abs(rel)?;
            fs::write(&nb_path, bytes)?;
            let sha = storage::digest(manifest_bytes);
            save_manifest(
                &nb_path,
                &test_manifest(file_id, rel, Some("rev-1"), Some(&sha)),
            )?;
            Ok(nb_path)
        }

        fn runtime_and_recovery(&self) -> Result<(PathBuf, PathBuf)> {
            let rt = self.path("rt");
            let rec = self.path("rec");
            storage::private_dir(&rt)?;
            storage::private_dir(&rec)?;
            Ok((rt, rec))
        }
    }

    fn code_nb(source: &str) -> storage::Notebook {
        storage::Notebook {
            cells: vec![storage::StoredCell::new(source.into())],
            ..storage::Notebook::default()
        }
    }

    fn write_code_notebook(path: &Path, source: &str) -> Result<String> {
        storage::write_notebook(path, &mut code_nb(source))
    }

    fn read_first_cell(path: &Path) -> Result<(String, String)> {
        let (nb, sha) = storage::read_notebook(path)?;
        Ok((nb.cells[0].source.clone(), sha))
    }

    fn test_manifest(
        file_id: &str,
        name: &str,
        head_rev: Option<&str>,
        last_synced_sha256: Option<&str>,
    ) -> DriveSyncManifest {
        DriveSyncManifest {
            file_id: file_id.into(),
            name: name.into(),
            web_view_link: None,
            head_revision_id: head_rev.map(str::to_owned),
            remote_modified_time: None,
            last_synced_at: None,
            last_synced_sha256: last_synced_sha256.map(str::to_owned),
            conflict: false,
            conflict_message: None,
        }
    }

    fn test_remote_meta(id: &str, name: &str, head_rev: Option<&str>) -> DriveFileMeta {
        DriveFileMeta {
            id: id.into(),
            name: name.into(),
            head_revision_id: head_rev.map(str::to_owned),
            ..DriveFileMeta::default()
        }
    }

    fn stage_pull_bytes(
        abs_path: &Path,
        manifest: DriveSyncManifest,
        had_manifest: bool,
        remote: DriveFileMeta,
        ipynb_bytes: &[u8],
    ) -> Result<(StagedDrivePull, PathBuf)> {
        let staging_dir = tempfile::Builder::new().prefix("tb-pull-test-").tempdir()?;
        let staging_path = staging_dir.path().to_path_buf();
        let staged_ipynb = staging_dir.path().join("pulled.ipynb");
        fs::write(&staged_ipynb, ipynb_bytes)?;
        let (parsed_notebook, _) = storage::read_notebook(&staged_ipynb)?;
        Ok((
            StagedDrivePull {
                abs_path: abs_path.to_path_buf(),
                manifest,
                had_manifest,
                expected_local: capture_expected_local_file(abs_path)?,
                remote,
                _staging_dir: staging_dir,
                staged_ipynb,
                parsed_notebook,
            },
            staging_path,
        ))
    }

    fn finalize_open_drive_download(
        local_path: &Path,
        staged_path: &Path,
        file_id: &str,
        downloaded_meta: DriveFileMeta,
    ) -> Result<DriveOpenReport> {
        finalize_open_drive_download_in(
            &ipc::root()?,
            &storage::recovery_dir()?,
            local_path,
            staged_path,
            file_id,
            downloaded_meta,
        )
    }

    fn assert_refusal_cause(err: &anyhow::Error, expected: ErrorCause) {
        let refusal = err
            .downcast_ref::<SessionRefusal>()
            .unwrap_or_else(|| panic!("expected SessionRefusal, got {err:#}"));
        assert_eq!(refusal.cause, Some(expected), "{refusal:?}");
    }

    fn assert_refusal_code<'a>(err: &'a anyhow::Error, code: &str) -> &'a SessionRefusal {
        let refusal = err
            .downcast_ref::<SessionRefusal>()
            .unwrap_or_else(|| panic!("expected SessionRefusal, got {err:#}"));
        assert_eq!(refusal.code, code, "{refusal:?}");
        refusal
    }

    fn pull_expect_file_changed(
        nb_path: &Path,
        remote_nb: &storage::Notebook,
        rev: &str,
        expected: ExpectedLocalFile,
        expected_source: &str,
    ) -> Result<String> {
        let staged = test_stage_drive_pull(nb_path, remote_nb, rev)?;
        let err =
            commit_drive_pull_checked_with_revisions(staged, true, &HashMap::new(), &expected)
                .err()
                .expect("pull must refuse after external race");
        assert_refusal_cause(&err, ErrorCause::FileChanged);
        let (src, sha) = read_first_cell(nb_path)?;
        assert_eq!(src, expected_source);
        Ok(sha)
    }

    #[test]
    fn parses_all_colab_and_drive_url_formats() {
        for (input, expected) in [
            (
                "https://colab.research.google.com/drive/1AbCdEfGhIjKlMnOpQrStUvWxYz?usp=sharing#scrollTo=abc",
                Some("1AbCdEfGhIjKlMnOpQrStUvWxYz"),
            ),
            (
                "https://drive.google.com/file/d/1XyZ_0987654321-abc/view?usp=drive_link",
                Some("1XyZ_0987654321-abc"),
            ),
            (
                "https://drive.google.com/open?id=1OpenQueryId12345",
                Some("1OpenQueryId12345"),
            ),
            (
                "gdrive://1DirectUriId98765/ignored",
                Some("1DirectUriId98765"),
            ),
            ("1BareFileId_123456", Some("1BareFileId_123456")),
            (
                "https://colab.research.google.com/github/org/repo/blob/main/nb.ipynb",
                None,
            ),
            ("short", None),
            ("https://example.com/file/1234567890", None),
        ] {
            assert_eq!(parse_drive_file_id(input).as_deref(), expected, "{input}");
        }
    }

    #[test]
    fn sanitizes_filenames_and_round_trips_sync_manifest() -> Result<()> {
        assert_eq!(
            sanitize_notebook_filename("My Experiment", "id12345678"),
            "My Experiment.ipynb"
        );
        assert_eq!(
            sanitize_notebook_filename("../evil:name.ipynb", "id12345678"),
            "evil_name.ipynb"
        );
        assert_eq!(
            sanitize_notebook_filename("   ", "id12345678"),
            "id12345678.ipynb"
        );

        let fx = DriveTestFixture::new()?;
        let nb_path = fx.path("demo.ipynb");
        fs::write(&nb_path, b"{}")?;
        let sha = storage::digest(b"{}");
        let mut manifest = test_manifest("1AbCdEfGhIjK", "demo.ipynb", Some("rev-1"), Some(&sha));
        manifest.web_view_link =
            Some("https://colab.research.google.com/drive/1AbCdEfGhIjK".into());
        manifest.remote_modified_time = Some("2026-12-05T10:00:00Z".into());
        manifest.last_synced_at = Some("2026-12-05T10:01:00Z".into());
        save_manifest(&nb_path, &manifest)?;
        assert_eq!(load_manifest(&nb_path)?.expect("manifest"), manifest);
        assert_eq!(
            status_for_path(&nb_path, false).unwrap().state,
            DriveSyncState::Synced
        );

        // Editing local file marks status Dirty even when session_dirty=false.
        fs::write(&nb_path, b"{\"cells\":[]}")?;
        assert_eq!(
            status_for_path(&nb_path, false).unwrap().state,
            DriveSyncState::Dirty
        );
        Ok(())
    }

    #[test]
    fn drive_cache_dir_precedence() {
        let home = Some(PathBuf::from("/Users/alice"));
        let state = Some(OsString::from("/tmp/state"));
        assert_eq!(
            drive_cache_dir_from(
                state.clone(),
                Some(OsString::from("/tmp/drive-cache")),
                home.clone()
            )
            .unwrap(),
            PathBuf::from("/tmp/drive-cache")
        );
        assert_eq!(
            drive_cache_dir_from(state, None, home.clone()).unwrap(),
            PathBuf::from("/tmp/state/drive")
        );
        assert_eq!(
            drive_cache_dir_from(None, None, home).unwrap(),
            PathBuf::from("/Users/alice/.cache/turbobook/drive")
        );
    }

    #[test]
    fn staged_pull_converts_ipynb_to_tb_protects_dirty_local_and_cleans_up_tempdir() -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (tb_path, _, manifest) =
            fx.linked_nb("analysis.tb", "x = 1", "1AbCdEfGhIjK", "rev-1")?;

        let mut sql =
            storage::StoredCell::new_with_kind(crate::protocol::CellKind::Sql, "SELECT 42".into());
        sql.set_sql_connection(Some("warehouse".into()));
        sql.set_sql_into(Some("out_df".into()));
        let remote_bytes = crate::ipynb::build_ipynb_bytes(&storage::Notebook {
            cells: vec![sql],
            ..storage::Notebook::default()
        })?;

        let (staged, staging_path) = stage_pull_bytes(
            &tb_path,
            manifest,
            true,
            test_remote_meta("1AbCdEfGhIjK", "analysis.ipynb", Some("rev-2")),
            &remote_bytes,
        )?;
        let outcome = commit_drive_pull(staged, false)?;
        assert_eq!(outcome.action, "pulled");
        assert!(!outcome.conflict);
        assert!(
            !staging_path.exists(),
            "staging temp dir must be cleaned up on commit"
        );

        let (mut loaded, _) = storage::read_notebook(&tb_path)?;
        assert_eq!(loaded.cells.len(), 1);
        assert_eq!(loaded.cells[0].kind, crate::protocol::CellKind::Sql);
        assert_eq!(loaded.cells[0].source, "SELECT 42");
        assert_eq!(
            loaded.cells[0].sql_connection().as_deref(),
            Some("warehouse")
        );

        // Local edits block subsequent pulls when discard_local=false.
        let updated_manifest = load_manifest(&tb_path)?.expect("updated manifest");
        loaded.cells[0].source = "SELECT 99".into();
        storage::write_notebook(&tb_path, &mut loaded)?;
        assert!(
            ensure_pull_safe_on_disk(&tb_path, &updated_manifest)
                .unwrap_err()
                .to_string()
                .contains("unpushed changes")
        );

        // Explicit discard_local=true overwrites unpushed local changes on pull.
        let (staged_discard, _) = stage_pull_bytes(
            &tb_path,
            updated_manifest,
            true,
            test_remote_meta("1AbCdEfGhIjK", "analysis.ipynb", Some("rev-3")),
            &remote_bytes,
        )?;
        assert_eq!(commit_drive_pull(staged_discard, true)?.action, "pulled");
        assert_eq!(read_first_cell(&tb_path)?.0, "SELECT 42");
        Ok(())
    }

    #[test]
    fn staged_push_snapshots_bytes_and_leaves_mid_upload_save_b_unsynced() -> Result<()> {
        let fx = DriveTestFixture::new()?;
        for filename in ["work.tb", "work.ipynb"] {
            let (path, sha_a) = fx.write_code_nb(filename, "version = 'A'")?;
            save_manifest(
                &path,
                &test_manifest("1AbCdEfGhIjK", "work.ipynb", Some("rev-1"), Some("old-sha")),
            )?;

            // Stage snapshot A before save B occurs.
            let staged = stage_drive_push(&path)?;
            assert_eq!(staged.source_sha256(), sha_a);
            assert_ne!(staged.prepared.upload_path.as_path(), path.as_path());
            assert!(fs::read_to_string(&staged.prepared.upload_path)?.contains("version = 'A'"));

            // Save newer edit B while upload A is in flight; staged snapshot stays immutable A.
            assert_ne!(sha_a, write_code_notebook(&path, "version = 'B'")?);
            assert!(fs::read_to_string(&staged.prepared.upload_path)?.contains("version = 'A'"));

            let outcome = finalize_drive_push(
                staged,
                json!({ "file": { "id": "1AbCdEfGhIjK", "name": "work.ipynb", "headRevisionId": "rev-2" } }),
            )?;
            assert_eq!(outcome.action, "pushed");
            assert_eq!(outcome.drive.state, DriveSyncState::Dirty);
            let saved = load_manifest(&path)?.expect("manifest persisted");
            assert_eq!(saved.last_synced_sha256.as_deref(), Some(sha_a.as_str()));
            assert!(
                ensure_pull_safe_on_disk(&path, &saved)
                    .unwrap_err()
                    .to_string()
                    .contains("unpushed changes")
            );
        }
        Ok(())
    }

    #[test]
    fn commit_drive_pull_checked_reports_manifest_error_after_disk_replacement() -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (tb_path, initial_sha) = fx.write_code_nb("manifest_fail.tb", "x = 'old'")?;
        fs::create_dir_all(manifest_path_for(&tb_path).expect("manifest path"))?;

        let remote_bytes = crate::ipynb::build_ipynb_bytes(&code_nb("x = 'pulled'"))?;
        let (staged, _) = stage_pull_bytes(
            &tb_path,
            test_manifest(
                "1AbCdEfGhIjK",
                "manifest_fail.ipynb",
                Some("rev-1"),
                Some(&initial_sha),
            ),
            false,
            test_remote_meta("1AbCdEfGhIjK", "manifest_fail.ipynb", Some("rev-2")),
            &remote_bytes,
        )?;
        let committed = commit_drive_pull_checked(staged, false)?;
        assert!(matches!(
            committed.status,
            DrivePullCommitStatus::ManifestWriteFailed(_)
        ));
        assert_eq!(read_first_cell(&tb_path)?.0, "x = 'pulled'");
        Ok(())
    }

    #[test]
    fn sanitize_web_view_link_accepts_allowed_google_https_and_rejects_unsafe_urls() -> Result<()> {
        for allowed in [
            "https://colab.research.google.com/drive/1AbCdEfGhIjK",
            "https://drive.google.com/file/d/1AbCdEfGhIjK/view?usp=drivesdk&authuser=a@b.com",
            "https://docs.google.com/document/d/1AbCdEfGhIjK/edit",
        ] {
            assert_eq!(sanitize_web_view_link(allowed).as_deref(), Some(allowed));
        }

        for evil in [
            "file:///tmp/evil.command",
            "file:///Applications/Calculator.app",
            "javascript:alert(1)",
            "smb://attacker.example/share/evil.app",
            "ssh://attacker.example/",
            "http://colab.research.google.com/drive/1AbCdEfGhIjK",
            "http://drive.google.com/file/d/1AbCdEfGhIjK/view",
            "https://evil.example/colab.research.google.com/drive/123",
            "https://colab.research.google.com.evil.example/drive/123",
            "https://user:pass@drive.google.com/file/d/123",
            "https://@drive.google.com/file/d/123",
            "https://drive.google.com:8443/file/d/123",
            "https://drive.google.com/file/d/123\n",
            " https://drive.google.com/file/d/123",
            "https://drive.google.com/file/d/123\t",
            "https://drive.google.com\\evil",
            "https:drive.google.com/file/d/123",
            "",
        ] {
            assert_eq!(sanitize_web_view_link(evil), None, "unsafe link: {evil:?}");
        }

        // Tampered sidecar `.drive.json` strips unsafe `web_view_link` on load and status.
        let fx = DriveTestFixture::new()?;
        let nb_path = fx.path("tampered.ipynb");
        fs::write(&nb_path, b"{}")?;
        let sidecar = manifest_path_for(&nb_path).expect("manifest path");
        fs::write(
            &sidecar,
            serde_json::to_vec(&json!({
                "file_id": "1AbCdEfGhIjK",
                "name": "tampered.ipynb",
                "web_view_link": "file:///tmp/evil.command",
                "conflict": false
            }))?,
        )?;
        assert_eq!(load_manifest(&nb_path)?.unwrap().web_view_link, None);
        assert_eq!(
            status_for_path(&nb_path, false).unwrap().web_view_link,
            None
        );

        // `save_manifest` strips unsafe `web_view_link` before persisting.
        let mut unsafe_manifest = test_manifest("1AbCdEfGhIjK", "tampered.ipynb", None, None);
        unsafe_manifest.web_view_link = Some("javascript:alert(1)".into());
        save_manifest(&nb_path, &unsafe_manifest)?;
        let persisted_raw: Value = serde_json::from_slice(&fs::read(&sidecar)?)?;
        assert!(persisted_raw.get("web_view_link").is_none());

        // `finalize_drive_push` strips unsafe `webViewLink` from API response.
        let (nb_tb, _, _) = fx.linked_nb("api_link.tb", "x = 1", "1AbCdEfGhIjK", "rev-1")?;
        let outcome = finalize_drive_push(
            stage_drive_push(&nb_tb)?,
            json!({
                "file": {
                    "id": "1AbCdEfGhIjK",
                    "name": "api_link.ipynb",
                    "webViewLink": "https://evil.example/phish",
                    "headRevisionId": "rev-2"
                }
            }),
        )?;
        assert_eq!(outcome.drive.web_view_link, None);
        assert_eq!(
            outcome
                .remote
                .as_ref()
                .and_then(|r| r.web_view_link.as_deref()),
            None
        );
        Ok(())
    }

    #[test]
    fn open_drive_download_refuses_to_overwrite_unsynced_or_untracked_local_files() -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let staged = fx.path("remote.ipynb");
        let remote_bytes = b"{\"nbformat\":4,\"nbformat_minor\":5,\"metadata\":{},\"cells\":[]}\n";
        fs::write(&staged, remote_bytes)?;
        let meta = test_remote_meta("1DriveFileAbcdef", "demo.ipynb", Some("rev-2"));

        // 1. Untracked local file without manifest -> refused.
        let untracked = fx.path("untracked.tb");
        fs::write(&untracked, b"LOCAL_UNTRACKED_EDITS")?;
        let err =
            finalize_open_drive_download(&untracked, &staged, "1DriveFileAbcdef", meta.clone())
                .unwrap_err();
        assert_refusal_cause(&err, ErrorCause::FileChanged);
        assert_eq!(fs::read(&untracked)?, b"LOCAL_UNTRACKED_EDITS");

        // 2. Dirty local file (SHA mismatch) -> refused.
        let dirty = fx.linked_raw(
            "dirty.tb",
            b"UNSYNCED_LOCAL_CHANGES",
            "1DriveFileAbcdef",
            b"OLDER_SYNCED_VERSION",
        )?;
        let err = finalize_open_drive_download(&dirty, &staged, "1DriveFileAbcdef", meta.clone())
            .unwrap_err();
        assert_refusal_cause(&err, ErrorCause::FileChanged);
        assert_eq!(fs::read(&dirty)?, b"UNSYNCED_LOCAL_CHANGES");

        // 3. Local file linked to a different Drive file ID -> refused.
        let wrong_id = fx.linked_raw(
            "wrong_id.tb",
            b"OTHER_NOTEBOOK",
            "1OtherDriveFile99",
            b"OTHER_NOTEBOOK",
        )?;
        let err =
            finalize_open_drive_download(&wrong_id, &staged, "1DriveFileAbcdef", meta.clone())
                .unwrap_err();
        assert_refusal_cause(&err, ErrorCause::FileChanged);
        assert_eq!(fs::read(&wrong_id)?, b"OTHER_NOTEBOOK");

        // 4. Clean file matching file_id and SHA updates cleanly; brand-new destination succeeds.
        let clean = fx.linked_raw(
            "clean.ipynb",
            b"CLEAN_SYNCED_BASE",
            "1DriveFileAbcdef",
            b"CLEAN_SYNCED_BASE",
        )?;
        for dest in [clean, fx.path("fresh.ipynb")] {
            let report =
                finalize_open_drive_download(&dest, &staged, "1DriveFileAbcdef", meta.clone())?;
            assert_eq!(fs::read(&dest)?, remote_bytes);
            assert_eq!(report.drive.state, DriveSyncState::Synced);
        }
        Ok(())
    }

    #[test]
    fn stage_drive_push_rejects_duplicate_and_empty_tb_cell_ids() -> Result<()> {
        let fx = DriveTestFixture::new()?;
        for (name, cells) in [
            (
                "dup.tb",
                json!([
                    {"id": "dup-id", "type": "code", "source": "a = 1", "outputs": []},
                    {"id": "dup-id", "type": "code", "source": "b = 2", "outputs": []}
                ]),
            ),
            (
                "empty.tb",
                json!([{"id": "", "type": "code", "source": "a = 1", "outputs": []}]),
            ),
        ] {
            let path = fx.path(name);
            fs::write(
                &path,
                serde_json::to_vec(&json!({ "version": 1, "metadata": {}, "cells": cells }))?,
            )?;
            save_manifest(
                &path,
                &test_manifest("1PushValidateId1", "val.ipynb", Some("rev-1"), None),
            )?;
            let err = stage_drive_push(&path).err().expect("reject invalid IDs");
            assert!(
                format!("{err:#}").contains("invalid or duplicate cell ID"),
                "{name}: {err:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn commit_drive_pull_with_revisions_writes_final_bytes_once_with_exact_manifest_sha()
    -> Result<()> {
        let fx = DriveTestFixture::new()?;
        for filename in ["single_write.tb", "single_write.ipynb"] {
            let path = fx.abs(filename)?;
            let mut local = storage::StoredCell::new("x = 1".into());
            local.id = "cell-sw-1".into();
            local.set_source_revision(1);
            let sha = storage::write_notebook(
                &path,
                &mut storage::Notebook {
                    cells: vec![local],
                    ..Default::default()
                },
            )?;
            save_manifest(
                &path,
                &test_manifest(
                    "1SingleWriteTest",
                    "single_write.ipynb",
                    Some("rev-1"),
                    Some(&sha),
                ),
            )?;

            let mut remote = storage::StoredCell::new("x = 2".into());
            remote.id = "cell-sw-1".into();
            remote.set_source_revision(1);
            let staged = test_stage_drive_pull(
                &path,
                &storage::Notebook {
                    cells: vec![remote],
                    ..Default::default()
                },
                "rev-2",
            )?;
            let expected_local = staged.expected_local.clone();
            let committed = commit_drive_pull_checked_with_revisions(
                staged,
                false,
                &HashMap::from([("cell-sw-1".to_owned(), 7u64)]),
                &expected_local,
            )?;
            assert!(matches!(committed.status, DrivePullCommitStatus::Clean));

            let disk_sha = storage::digest(&fs::read(&path)?);
            assert_eq!(committed.written_sha256, disk_sha);
            assert_eq!(
                load_manifest(&path)?.unwrap().last_synced_sha256.as_deref(),
                Some(disk_sha.as_str())
            );
            assert_eq!(
                storage::read_notebook(&path)?.0.cells[0].source_revision(),
                7
            );
            assert_eq!(committed.outcome.drive.state, DriveSyncState::Synced);
        }
        Ok(())
    }

    #[test]
    fn open_drive_download_refuses_active_session_pending_recovery_and_concurrent_local_save()
    -> Result<()> {
        let fx = DriveTestFixture::new_in_tmp("tb-drv-open-")?;
        let (rt, rec) = fx.runtime_and_recovery()?;
        let staged = fx.path("remote.ipynb");
        fs::write(
            &staged,
            b"{\"nbformat\":4,\"nbformat_minor\":5,\"metadata\":{},\"cells\":[]}\n",
        )?;
        let meta = test_remote_meta("1DriveLockTest99", "demo.ipynb", Some("rev-2"));

        // 1. Pending recovery journal refuses replacement even when on-disk SHA matches manifest.
        let rec_nb = fx.linked_raw(
            "with_recovery.ipynb",
            b"SYNCED_BASE",
            "1DriveLockTest99",
            b"SYNCED_BASE",
        )?;
        let rec_file = storage::recovery_path_for_notebook_in(&rec, &rec_nb);
        fs::write(&rec_file, b"{\"recovery\":true}")?;
        let err = finalize_open_drive_download_in(
            &rt,
            &rec,
            &rec_nb,
            &staged,
            "1DriveLockTest99",
            meta.clone(),
        )
        .unwrap_err();
        assert_refusal_cause(&err, ErrorCause::DestinationRecovery);
        assert_eq!(fs::read(&rec_nb)?, b"SYNCED_BASE");
        assert!(rec_file.is_file());

        // 2. Active session bound to destination refuses and directs to session-aware Drive pull.
        let open_nb = fx.linked_raw(
            "open_in_session.ipynb",
            b"OPEN_BASE",
            "1DriveLockTest99",
            b"OPEN_BASE",
        )?;
        let session_id = "0123456789abcdef0123456789abcdef";
        let _listener = UnixListener::bind(ipc::session_socket(&rt, session_id))?;
        ipc::write_binding(&rt, &open_nb, session_id)?;
        let err = finalize_open_drive_download_in(
            &rt,
            &rec,
            &open_nb,
            &staged,
            "1DriveLockTest99",
            meta.clone(),
        )
        .unwrap_err();
        assert_refusal_cause(&err, ErrorCause::DestinationOpen);
        assert!(
            err.downcast_ref::<SessionRefusal>()
                .unwrap()
                .message
                .contains("drive sync --pull")
        );
        assert_eq!(fs::read(&open_nb)?, b"OPEN_BASE");

        // 3. Concurrent local save under registry lock changes digest before replacement.
        let race_nb = fx.linked_raw(
            "concurrent_save.ipynb",
            b"SYNCED_BEFORE_SAVE",
            "1DriveLockTest99",
            b"SYNCED_BEFORE_SAVE",
        )?;
        let lock_guard = ipc::registry_lock(&rt)?;
        let started = Arc::new(AtomicBool::new(false));
        let (started_t, rt_c, rec_c, nb_c, st_c) = (
            started.clone(),
            rt.clone(),
            rec.clone(),
            race_nb.clone(),
            staged.clone(),
        );
        let opener = std::thread::spawn(move || {
            started_t.store(true, Ordering::SeqCst);
            finalize_open_drive_download_in(&rt_c, &rec_c, &nb_c, &st_c, "1DriveLockTest99", meta)
        });
        while !started.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        storage::write_atomic(&race_nb, b"CONCURRENT_LOCAL_SAVE_BYTES")?;
        drop(lock_guard);

        assert_refusal_cause(
            &opener.join().unwrap().unwrap_err(),
            ErrorCause::FileChanged,
        );
        assert_eq!(fs::read(&race_nb)?, b"CONCURRENT_LOCAL_SAVE_BYTES");
        Ok(())
    }

    #[test]
    fn ipynb_drive_pull_duplicate_cell_ids_patches_by_position_and_persists_unique_ids()
    -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let nb_path = fx.abs("dup_cells.ipynb")?;
        let mut local_cell = storage::StoredCell::new("x = 1".into());
        local_cell.id = "dup-id-1".into();
        local_cell.set_source_revision(2);
        let local_sha = storage::write_notebook(
            &nb_path,
            &mut storage::Notebook {
                cells: vec![local_cell],
                ..Default::default()
            },
        )?;
        let manifest = test_manifest(
            "1DupIpynbFile123",
            "dup_cells.ipynb",
            Some("rev-1"),
            Some(&local_sha),
        );
        save_manifest(&nb_path, &manifest)?;

        // Craft raw `.ipynb` containing two cells with identical `"id": "dup-id-1"`.
        let raw_dup_ipynb = serde_json::to_vec_pretty(&json!({
            "nbformat": 4, "nbformat_minor": 5, "metadata": {},
            "cells": [
                {
                    "id": "dup-id-1", "cell_type": "code", "execution_count": 1,
                    "metadata": { "turbobook": { "source_revision": 1, "result_revision": 1, "result_actor": { "id": "colab", "kind": "cli" } } },
                    "source": ["x = 1"], "outputs": []
                },
                {
                    "id": "dup-id-1", "cell_type": "code", "execution_count": null,
                    "metadata": { "turbobook": { "source_revision": 1 } },
                    "source": ["y = 2"], "outputs": []
                }
            ]
        }))?;
        let (staged, _) = stage_pull_bytes(
            &nb_path,
            manifest,
            true,
            test_remote_meta("1DupIpynbFile123", "dup_cells.ipynb", Some("rev-2")),
            &raw_dup_ipynb,
        )?;
        assert_eq!(staged.parsed_notebook.cells.len(), 2);
        assert_eq!(staged.parsed_notebook.cells[0].id, "dup-id-1");
        assert_ne!(staged.parsed_notebook.cells[1].id, "dup-id-1");
        let second_unique_id = staged.parsed_notebook.cells[1].id.clone();

        let expected_local = staged.expected_local.clone();
        let committed = commit_drive_pull_checked_with_revisions(
            staged,
            false,
            &HashMap::from([("dup-id-1".to_owned(), 3u64)]),
            &expected_local,
        )?;
        assert!(matches!(committed.status, DrivePullCommitStatus::Clean));

        // Cell 0 gets bumped source_revision=3 and translated fresh result_revision=3;
        // cell 1 keeps source_revision=1 and persists its normalized unique ID.
        let (reopened, disk_sha) = storage::read_notebook(&nb_path)?;
        assert_eq!(disk_sha, committed.written_sha256);
        for nb in [&committed.notebook, &reopened] {
            assert_eq!(nb.cells.len(), 2);
            assert_eq!(nb.cells[0].id, "dup-id-1");
            assert_eq!(nb.cells[0].source_revision(), 3);
            assert_eq!(nb.cells[0].result_revision(), Some(3));
            assert_eq!(nb.cells[1].id, second_unique_id);
            assert_eq!(nb.cells[1].source_revision(), 1);
        }
        Ok(())
    }

    #[test]
    fn stale_drive_push_and_pull_cannot_overwrite_relinked_manifest_and_manifest_writes_are_locked()
    -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (nb_path, initial_sha, _) = fx.linked_nb(
            "relink_guard.ipynb",
            "x = 'local'",
            "1FileAlpha000001",
            "rev-a1",
        )?;

        let staged_push_ok = stage_drive_push(&nb_path)?;
        let staged_push_conflict = stage_drive_push(&nb_path)?;
        let staged_pull =
            test_stage_drive_pull(&nb_path, &code_nb("x = 'stale_remote_a'"), "rev-a2")?;

        let manifest_b = test_manifest(
            "1FileBravo000002",
            "bravo.ipynb",
            Some("rev-b1"),
            Some(&initial_sha),
        );
        save_manifest(&nb_path, &manifest_b)?;

        // Stale push (success and conflict) and stale pull for file A all refuse and preserve file B.
        let err_ok = finalize_drive_push(
            staged_push_ok,
            json!({ "file": { "id": "1FileAlpha000001", "name": "alpha.ipynb", "headRevisionId": "rev-a2" } }),
        )
        .unwrap_err();
        assert_refusal_code(&err_ok, "conflict");
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1FileBravo000002"
        );

        let err_conflict = finalize_drive_push(
            staged_push_conflict,
            json!({ "conflict": true, "remote": { "id": "1FileAlpha000001", "name": "alpha.ipynb", "headRevisionId": "rev-a2" } }),
        )
        .unwrap_err();
        assert_refusal_code(&err_conflict, "conflict");
        let preserved = load_manifest(&nb_path)?.unwrap();
        assert_eq!(preserved.file_id, "1FileBravo000002");
        assert!(!preserved.conflict);

        let err_pull = commit_drive_pull_checked(staged_pull, true)
            .err()
            .expect("stale pull must refuse");
        assert_refusal_code(&err_pull, "conflict");
        assert_eq!(read_first_cell(&nb_path)?.0, "x = 'local'");
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1FileBravo000002"
        );

        // `save_manifest` serializes through `manifest_lock_path_for`.
        let held_lock = storage::lock(&manifest_lock_path_for(&nb_path).expect("lock path"))?;
        let nb_for_thread = nb_path.clone();
        let updated_b = DriveSyncManifest {
            head_revision_id: Some("rev-b2".into()),
            ..manifest_b
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            save_manifest(&nb_for_thread, &updated_b).unwrap();
            let _ = done_tx.send(());
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(80))
                .is_err()
        );
        drop(held_lock);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("completed after unlock");
        writer.join().unwrap();
        assert_eq!(
            load_manifest(&nb_path)?
                .unwrap()
                .head_revision_id
                .as_deref(),
            Some("rev-b2")
        );
        Ok(())
    }

    #[test]
    fn commit_drive_pull_holds_single_manifest_lock_across_verify_replace_and_manifest_write()
    -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (nb_path, initial_sha, manifest_a) = fx.linked_nb(
            "single_lock_pull.ipynb",
            "x = 'local-a'",
            "1FileAlphaLock01",
            "rev-a1",
        )?;
        let remote_bytes = crate::ipynb::build_ipynb_bytes(&code_nb("x = 'remote-a-v2'"))?;
        let (staged, _) = stage_pull_bytes(
            &nb_path,
            manifest_a,
            true,
            test_remote_meta("1FileAlphaLock01", "alpha.ipynb", Some("rev-a2")),
            &remote_bytes,
        )?;

        // Concurrent relink A -> B between verify and replace stays blocked under the single lock.
        let relink_finished = Arc::new(AtomicBool::new(false));
        let relink_finished_hook = relink_finished.clone();
        let relink_handle_slot = Arc::new(Mutex::new(None));
        let relink_handle_hook = relink_handle_slot.clone();
        let nb_for_hook = nb_path.clone();
        faults::set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let (nb_thread, flag) = (nb_for_hook.clone(), relink_finished_hook.clone());
            let handle = std::thread::spawn(move || {
                save_manifest(
                    &nb_thread,
                    &test_manifest(
                        "1FileBravoLock02",
                        "bravo.ipynb",
                        Some("rev-b1"),
                        Some(&initial_sha),
                    ),
                )
                .unwrap();
                flag.store(true, Ordering::SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(80));
            assert!(!relink_finished_hook.load(Ordering::SeqCst));
            *relink_handle_hook.lock().unwrap() = Some(handle);
        });

        let committed = commit_drive_pull_checked(staged, true)?;
        assert!(matches!(committed.status, DrivePullCommitStatus::Clean));
        assert_eq!(committed.outcome.drive.file_id, "1FileAlphaLock01");
        assert_eq!(
            committed.outcome.drive.head_revision_id.as_deref(),
            Some("rev-a2")
        );

        relink_handle_slot
            .lock()
            .unwrap()
            .take()
            .expect("hook ran")
            .join()
            .unwrap();
        assert!(relink_finished.load(Ordering::SeqCst));
        assert_eq!(read_first_cell(&nb_path)?.0, "x = 'remote-a-v2'");
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1FileBravoLock02"
        );
        Ok(())
    }

    #[test]
    fn push_local_notebook_cas_preserves_concurrent_manifest_and_reports_created_copy() -> Result<()>
    {
        let fx = DriveTestFixture::new()?;
        let (nb_path, sha) = fx.write_code_nb("cas_push.ipynb", "x = 1")?;

        let assert_cas_conflict = |expected: Option<DriveSyncManifest>, id: &str, url: &str| {
            let err = finalize_push_local_notebook(
                nb_path.clone(),
                sha.clone(),
                expected,
                json!({ "file": { "id": id, "name": "copy.ipynb", "webViewLink": url, "headRevisionId": "rev-1" } }),
            )
            .unwrap_err();
            let r = assert_refusal_code(&err, "conflict");
            assert!(
                r.message.contains(id) && r.message.contains(url),
                "{}",
                r.message
            );
        };

        // 1. Unlinked -> concurrent link to B refuses, preserves B, and reports created copy.
        let expected_unlinked = load_manifest_locked(&nb_path)?;
        assert!(expected_unlinked.is_none());
        let concurrent_b = test_manifest(
            "1ConcurrentBravo01",
            "bravo.ipynb",
            Some("rev-b1"),
            Some(&sha),
        );
        save_manifest(&nb_path, &concurrent_b)?;
        assert_cas_conflict(
            expected_unlinked,
            "1CreatedCopyC001",
            "https://drive.google.com/file/d/1CreatedCopyC001/view",
        );
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1ConcurrentBravo01"
        );

        // 2. Linked to B@rev-b1 -> concurrent bump to B@rev-b2 refuses and preserves rev-b2.
        let expected_b1 = load_manifest_locked(&nb_path)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                head_revision_id: Some("rev-b2".into()),
                ..concurrent_b
            },
        )?;
        assert_cas_conflict(
            expected_b1,
            "1CreatedCopyD002",
            "https://drive.google.com/file/d/1CreatedCopyD002/view",
        );
        assert_eq!(
            load_manifest(&nb_path)?
                .unwrap()
                .head_revision_id
                .as_deref(),
            Some("rev-b2")
        );

        // 3. Same file_id & rev-b2 -> concurrent sync records conflict flag/message; CAS refuses.
        let expected_b2 = load_manifest_locked(&nb_path)?;
        assert!(
            finalize_drive_push(
                stage_drive_push(&nb_path)?,
                json!({ "conflict": true, "remote": { "id": "1ConcurrentBravo01", "name": "bravo.ipynb", "headRevisionId": "rev-b3" } }),
            )?
            .conflict
        );
        let on_disk_conflict = load_manifest(&nb_path)?.unwrap();
        assert!(on_disk_conflict.conflict && on_disk_conflict.conflict_message.is_some());
        assert_cas_conflict(
            expected_b2,
            "1NewCopyConflict99",
            "https://colab.research.google.com/drive/1NewCopyConflict99",
        );
        assert_eq!(load_manifest(&nb_path)?.unwrap(), on_disk_conflict);

        // 4. Matching manifest commits the new link cleanly.
        let report = finalize_push_local_notebook(
            nb_path.clone(),
            sha,
            load_manifest_locked(&nb_path)?,
            json!({ "file": { "id": "1CreatedCopyE003", "name": "copy_e.ipynb", "headRevisionId": "rev-e1" } }),
        )?;
        assert_eq!(report.file.id, "1CreatedCopyE003");
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1CreatedCopyE003"
        );
        Ok(())
    }

    #[test]
    fn stage_drive_push_validates_expected_file_id_before_upload() -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (nb_path, _, _) = fx.linked_nb(
            "push_expected_id.ipynb",
            "x = 1",
            "1FileAuthoritativeB",
            "rev-b1",
        )?;

        let err = stage_drive_push_with_expected_file_id(&nb_path, Some("1FileStaleA0000001"))
            .err()
            .expect("expected mismatch refusal");
        let refusal = assert_refusal_code(&err, "conflict");
        assert!(
            refusal.message.contains("1FileStaleA0000001")
                && refusal.message.contains("1FileAuthoritativeB")
        );
        assert_eq!(
            stage_drive_push_with_expected_file_id(&nb_path, Some("1FileAuthoritativeB"))?
                .manifest
                .file_id,
            "1FileAuthoritativeB"
        );
        Ok(())
    }

    #[test]
    fn drive_open_holds_registry_and_manifest_locks_preventing_concurrent_link_overwrite()
    -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (rt, rec) = fx.runtime_and_recovery()?;
        let (nb_path, sha_v1, _) =
            fx.linked_nb("open_race.ipynb", "x = 'v1'", "1OpenFileOld00001", "rev-1")?;
        let (staged_path, _) = fx.write_code_nb("staged_open.ipynb", "x = 'from-old-file'")?;

        // Part A: concurrent publisher changes Drive link while Drive Open waits on manifest_lock.
        let (manifest_path, manifest_lock) = lock_manifest(&nb_path)?;
        let (rt_a, rec_a, nb_a, st_a) = (
            rt.clone(),
            rec.clone(),
            nb_path.clone(),
            staged_path.clone(),
        );
        let open_thread = std::thread::spawn(move || {
            finalize_open_drive_download_in(
                &rt_a,
                &rec_a,
                &nb_a,
                &st_a,
                "1OpenFileOld00001",
                test_remote_meta("1OpenFileOld00001", "open_race.ipynb", Some("rev-2")),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        write_manifest_with_guard(
            &manifest_path,
            &test_manifest(
                "1OpenFileNew00002",
                "open_race.ipynb",
                Some("rev-new-1"),
                Some(&sha_v1),
            ),
            &manifest_lock,
        )?;
        drop(manifest_lock);

        assert_refusal_cause(
            &open_thread.join().unwrap().unwrap_err(),
            ErrorCause::FileChanged,
        );
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1OpenFileNew00002"
        );
        assert_eq!(read_first_cell(&nb_path)?.0, "x = 'v1'");

        // Part B: `manifest_lock` remains continuously held across verify, replace, and manifest write.
        let lock_path = manifest_lock_path_for(&nb_path).unwrap();
        faults::set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let probe = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            assert!(matches!(
                probe.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
        });
        let report = finalize_open_drive_download_in(
            &rt,
            &rec,
            &nb_path,
            &staged_path,
            "1OpenFileNew00002",
            test_remote_meta("1OpenFileNew00002", "open_race.ipynb", Some("rev-new-2")),
        )?;
        assert_eq!(report.drive.file_id, "1OpenFileNew00002");
        assert_eq!(
            load_manifest(&nb_path)?
                .unwrap()
                .head_revision_id
                .as_deref(),
            Some("rev-new-2")
        );
        Ok(())
    }

    #[test]
    fn confirmed_drive_pull_must_be_absent_refuses_concurrent_file_creation_even_after_verify()
    -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let nb_path = fx.abs("missing_until_race.ipynb")?;
        save_manifest(
            &nb_path,
            &test_manifest(
                "1TestFileId12345",
                "missing_until_race.ipynb",
                Some("rev-1"),
                None,
            ),
        )?;
        let remote_nb = code_nb("x = 'remote-pull'");

        // 1. Created during temp-file prepare/fsync -> refused under lock.
        let nb_1 = nb_path.clone();
        storage::set_during_prepare_atomic_write_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_1, "x = 'created-during-prepare'").unwrap();
        });
        pull_expect_file_changed(
            &nb_path,
            &remote_nb,
            "rev-2",
            ExpectedLocalFile::MustBeAbsent,
            "x = 'created-during-prepare'",
        )?;

        // 2. Created after absence verification right before exclusive hard_link -> refused.
        fs::remove_file(&nb_path)?;
        let nb_2 = nb_path.clone();
        faults::set_post_verify_before_replace_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_2, "x = 'created-before-hardlink'").unwrap();
        });
        pull_expect_file_changed(
            &nb_path,
            &remote_nb,
            "rev-3",
            ExpectedLocalFile::MustBeAbsent,
            "x = 'created-before-hardlink'",
        )?;

        // 3. When destination stays absent, MustBeAbsent exclusive hard_link commits cleanly.
        fs::remove_file(&nb_path)?;
        let staged_3 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-4")?;
        let committed = commit_drive_pull_checked_with_revisions(
            staged_3,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::MustBeAbsent,
        )?;
        assert!(matches!(committed.status, DrivePullCommitStatus::Clean));
        assert_eq!(read_first_cell(&nb_path)?.0, "x = 'remote-pull'");
        Ok(())
    }

    #[test]
    fn confirmed_drive_pull_digest_preserves_external_edit_across_races() -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (nb_path, initial_sha, _) = fx.linked_nb(
            "digest_race.ipynb",
            "x = 'initial'",
            "1TestFileId12345",
            "rev-1",
        )?;
        let remote_nb = code_nb("x = 'remote-pull'");

        // 1. Concurrent thread writes an external edit while manifest_lock is held.
        let staged_0 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-2")?;
        let (_, manifest_lock) = lock_manifest(&nb_path)?;
        let expected_0 = initial_sha.clone();
        let pull_thread = std::thread::spawn(move || {
            commit_drive_pull_checked_with_revisions(
                staged_0,
                true,
                &HashMap::new(),
                &ExpectedLocalFile::Digest(expected_0),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        let sha_0 = write_code_notebook(&nb_path, "x = 'external-save-after-confirm'")?;
        assert_ne!(sha_0, initial_sha);
        drop(manifest_lock);
        assert_refusal_cause(
            &pull_thread.join().unwrap().err().unwrap(),
            ErrorCause::FileChanged,
        );
        assert_eq!(
            read_first_cell(&nb_path)?.0,
            "x = 'external-save-after-confirm'"
        );

        // 2. External edit during temp-file prepare/sync -> caught by lock-protected re-verify.
        let nb_1 = nb_path.clone();
        storage::set_during_prepare_atomic_write_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_1, "x = 'edit-during-prepare'").unwrap();
        });
        let sha_1 = pull_expect_file_changed(
            &nb_path,
            &remote_nb,
            "rev-3",
            ExpectedLocalFile::Digest(sha_0),
            "x = 'edit-during-prepare'",
        )?;

        // 3. External edit after initial lock digest verification (before swap).
        let nb_2 = nb_path.clone();
        faults::set_post_verify_before_replace_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_2, "x = 'edit-after-verify'").unwrap();
        });
        let sha_2 = pull_expect_file_changed(
            &nb_path,
            &remote_nb,
            "rev-4",
            ExpectedLocalFile::Digest(sha_1),
            "x = 'edit-after-verify'",
        )?;

        // 4. In-place external edit right before swap -> post-swap check restores external bytes.
        let ext_inplace_bytes =
            storage::notebook_bytes_for_path(&nb_path, &mut code_nb("x = 'inplace-race-rename'"))?;
        let ext_inplace_sha = storage::digest(&ext_inplace_bytes);
        let nb_3 = nb_path.clone();
        storage::set_post_backup_before_rename_hook(nb_path.clone(), move || {
            fs::write(&nb_3, &ext_inplace_bytes).unwrap();
        });
        let sha_3 = pull_expect_file_changed(
            &nb_path,
            &remote_nb,
            "rev-5",
            ExpectedLocalFile::Digest(sha_2),
            "x = 'inplace-race-rename'",
        )?;
        assert_eq!(sha_3, ext_inplace_sha);

        // 5. External atomic temp+rename save right before swap -> atomic exchange restores new inode.
        let nb_4 = nb_path.clone();
        storage::set_post_backup_before_rename_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_4, "x = 'atomic-rename-race'").unwrap();
        });
        let sha_4 = pull_expect_file_changed(
            &nb_path,
            &remote_nb,
            "rev-6",
            ExpectedLocalFile::Digest(sha_3),
            "x = 'atomic-rename-race'",
        )?;

        // 6. Simulated unsupported filesystem (ENOTSUP) refuses cleanly without overwriting.
        let staged_5 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-7")?;
        storage::inject_atomic_exchange_unsupported_fault(nb_path.clone());
        let err_5 = commit_drive_pull_checked_with_revisions(
            staged_5,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::Digest(sha_4.clone()),
        )
        .err()
        .expect("refuse when filesystem lacks atomic exchange");
        assert!(
            format!("{err_5:#}").contains("atomic file exchange"),
            "{err_5:#}"
        );
        assert_eq!(
            read_first_cell(&nb_path)?,
            ("x = 'atomic-rename-race'".into(), sha_4)
        );
        Ok(())
    }

    #[test]
    fn drive_open_atomic_exchange_catches_external_write_notebook_and_refuses_unsupported_fs()
    -> Result<()> {
        let fx = DriveTestFixture::new()?;
        let (rt, rec) = fx.runtime_and_recovery()?;
        let (nb_path, _, _) = fx.linked_nb(
            "open_atomic_race.ipynb",
            "x = 'synced-v1'",
            "1OpenAtomicFile01",
            "rev-1",
        )?;
        let (staged_path, _) = fx.write_code_nb("staged_open_v2.ipynb", "x = 'remote-open-v2'")?;
        let meta = test_remote_meta("1OpenAtomicFile01", "open_atomic_race.ipynb", Some("rev-2"));

        // 1. External atomic `storage::write_notebook` races Drive Open right before swap.
        let nb_hook = nb_path.clone();
        storage::set_post_backup_before_rename_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_hook, "x = 'open-external-atomic'").unwrap();
        });
        let err = finalize_open_drive_download_in(
            &rt,
            &rec,
            &nb_path,
            &staged_path,
            "1OpenAtomicFile01",
            meta.clone(),
        )
        .unwrap_err();
        assert_refusal_cause(&err, ErrorCause::FileChanged);
        let (src_ext, sha_ext) = read_first_cell(&nb_path)?;
        assert_eq!(src_ext, "x = 'open-external-atomic'");
        assert_eq!(
            load_manifest(&nb_path)?
                .unwrap()
                .head_revision_id
                .as_deref(),
            Some("rev-1")
        );

        // 2. Simulated unsupported filesystem (ENOTSUP) refuses cleanly without overwriting.
        save_manifest(
            &nb_path,
            &test_manifest(
                "1OpenAtomicFile01",
                "open_atomic_race.ipynb",
                Some("rev-1"),
                Some(&sha_ext),
            ),
        )?;
        storage::inject_atomic_exchange_unsupported_fault(nb_path.clone());
        let err_unsup = finalize_open_drive_download_in(
            &rt,
            &rec,
            &nb_path,
            &staged_path,
            "1OpenAtomicFile01",
            meta,
        )
        .unwrap_err();
        assert!(
            format!("{err_unsup:#}").contains("atomic file exchange"),
            "{err_unsup:#}"
        );
        assert_eq!(
            read_first_cell(&nb_path)?,
            ("x = 'open-external-atomic'".into(), sha_ext)
        );
        Ok(())
    }

    #[test]
    fn sync_notebook_pull_uses_atomic_exchange_and_preserves_concurrent_external_edit() -> Result<()>
    {
        let fx = DriveTestFixture::new()?;
        let real_py = crate::python::resolve_python(None, fx.dir.path())?;
        let (nb_path, _, _) = fx.linked_nb(
            "public_sync_pull.ipynb",
            "x = 'initial-synced'",
            "1SyncPullAtomic01",
            "rev-1",
        )?;
        let (remote_fixture, _) = fx.write_code_nb("remote_sync.ipynb", "x = 'remote-v2'")?;

        let mock_py_script = fx.path("mock_sync_pull.py");
        fs::write(
            &mock_py_script,
            format!(
                r#"import json, shutil, sys
req = json.loads(sys.stdin.read())
assert req.get("action") == "drive_download", req
shutil.copyfile(r"{fixture}", req.get("params", req)["local_path"])
print(json.dumps({{"ok": True, "data": {{"file": {{"id": "1SyncPullAtomic01", "name": "public_sync_pull.ipynb", "modifiedTime": "2026-12-31T01:00:00Z", "headRevisionId": "rev-2"}}}}}}))
"#,
                fixture = remote_fixture.display()
            ),
        )?;
        let mock_py = fx.path("mock_sync_pull");
        fs::write(
            &mock_py,
            format!(
                "#!/bin/sh\nexec \"{}\" -u \"{}\"\n",
                real_py.display(),
                mock_py_script.display()
            ),
        )?;
        fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o700))?;

        // 1. Existing file: external save right after verification is caught via atomic exchange.
        let nb_hook = nb_path.clone();
        faults::set_post_verify_before_replace_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_hook, "x = 'external-save-race'").unwrap();
        });
        let err = sync_notebook(Some(&mock_py), &nb_path, false, true).unwrap_err();
        assert_refusal_cause(&err, ErrorCause::FileChanged);
        assert_eq!(read_first_cell(&nb_path)?.0, "x = 'external-save-race'");
        assert_eq!(
            load_manifest(&nb_path)?
                .unwrap()
                .head_revision_id
                .as_deref(),
            Some("rev-1")
        );

        // 2. Initially absent file: external creation right after verification is caught via MustBeAbsent.
        fs::remove_file(&nb_path)?;
        let nb_absent = nb_path.clone();
        faults::set_post_verify_before_replace_hook(nb_path.clone(), move || {
            write_code_notebook(&nb_absent, "x = 'created-mid-pull'").unwrap();
        });
        assert_refusal_cause(
            &sync_notebook(Some(&mock_py), &nb_path, false, true).unwrap_err(),
            ErrorCause::FileChanged,
        );
        assert_eq!(read_first_cell(&nb_path)?.0, "x = 'created-mid-pull'");

        // 3. Unverifiable destination (directory instead of regular file) is refused before pull.
        fs::remove_file(&nb_path)?;
        fs::create_dir(&nb_path)?;
        assert!(sync_notebook(Some(&mock_py), &nb_path, false, true).is_err());
        assert!(nb_path.is_dir());
        Ok(())
    }
}
