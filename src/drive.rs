//! Google Drive `.ipynb` URL parsing, shadow-cache management, and conflict-checked sync.

use crate::{colab, storage};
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DriveSyncOutcome {
    pub action: String,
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
    let file_changed = manifest.last_synced_sha256.as_deref().is_some_and(|saved| {
        fs::read(local_path)
            .map(|bytes| storage::digest(&bytes) != saved)
            .unwrap_or(false)
    });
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
/// Caller must hold `crate::client::registry_lock(runtime_root)` AND `manifest_lock` (acquired
/// in that order) continuously across verification, replacement, and manifest write.
fn ensure_open_destination_safe_locked(
    runtime_root: &Path,
    recovery_root: &Path,
    abs_path: &Path,
    manifest_path: &Path,
    expected_file_id: &str,
    manifest_lock: &fs::File,
) -> Result<Option<String>> {
    if crate::client::lookup(runtime_root, abs_path)?.is_some() {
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
    // Prepare replacement bytes and staged synced temp file BEFORE acquiring locks or inspecting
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

    // Consistent lock order: session registry lock FIRST, then Drive manifest lock.
    // Hold BOTH locks continuously through final verification, replacement, and manifest write.
    let _registry = crate::client::registry_lock(runtime_root)?;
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
    run_post_verify_before_replace_hook(&abs_path);
    if let Some(expected_sha) = existing_sha {
        prepared_write
            .commit_replacing_expected_digest(&abs_path, &expected_sha, &sha)
            .map_err(|err| err.source)?;
    } else if let Err(err) = prepared_write.commit_exclusive(&abs_path) {
        if err
            .source
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .is_some_and(|refusal| refusal.cause == Some(crate::protocol::ErrorCause::FileChanged))
        {
            return Err(open_destination_file_changed_error(&abs_path));
        }
        return Err(err.source);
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

#[cfg(test)]
fn finalize_open_drive_download(
    local_path: &Path,
    staged_path: &Path,
    file_id: &str,
    downloaded_meta: DriveFileMeta,
) -> Result<DriveOpenReport> {
    let runtime_root = crate::client::root()?;
    let recovery_root = storage::recovery_dir()?;
    finalize_open_drive_download_in(
        &runtime_root,
        &recovery_root,
        local_path,
        staged_path,
        file_id,
        downloaded_meta,
    )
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
    let runtime_root = crate::client::root()?;
    let recovery_root = storage::recovery_dir()?;
    // Fail fast if an active session, pending recovery journal, or unsynced file already owns
    // this destination; re-verified under the same lock pair immediately before replacement.
    {
        let _registry = crate::client::registry_lock(&runtime_root)?;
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

    #[cfg(test)]
    pub(crate) fn upload_path(&self) -> &Path {
        &self.prepared.upload_path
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
            action: "conflict".into(),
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
        action: "pushed".into(),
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

#[cfg(test)]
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

pub(crate) struct CommittedDrivePull {
    pub(crate) outcome: DriveSyncOutcome,
    pub(crate) written_sha256: String,
    pub(crate) notebook: storage::Notebook,
    pub(crate) durability_error: Option<anyhow::Error>,
    pub(crate) restore_failed_backup_path: Option<PathBuf>,
    pub(crate) manifest_error: Option<anyhow::Error>,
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
    // Prepare replacement bytes AND write + `sync_all()` the replacement temporary file FIRST
    // BEFORE acquiring the manifest lock and running final destination verification!
    let (prepared_bytes, expected_sha) = prepare_staged_pull_bytes(
        &staged.staged_ipynb,
        &mut staged.parsed_notebook,
        &staged.abs_path,
        &patches,
    )?;
    let prepared_write = storage::PreparedAtomicWrite::prepare(&staged.abs_path, &prepared_bytes)?;

    let (
        written_sha256,
        durability_error,
        external_write_conflict,
        restore_failed_backup_path,
        manifest_error,
    ) = {
        let (manifest_path, manifest_lock) = lock_manifest(&staged.abs_path)?;
        verify_manifest_linked_with_guard(
            &manifest_path,
            &staged.abs_path,
            &staged.manifest.file_id,
            !staged.had_manifest,
            &manifest_lock,
        )?;
        // Verify the on-disk destination state under the manifest lock IMMEDIATELY before
        // replacement — INCLUDING for confirmed destructive pulls (`discard_local = true`),
        // because discard only authorizes state already observed at confirmation time, never a
        // newly created or modified external local file!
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
        run_post_verify_before_replace_hook(&staged.abs_path);
        let (written_sha256, durability_error, external_write_conflict, restore_failed_backup_path) =
            replace_local_notebook_from_prepared(
                &staged.abs_path,
                prepared_write,
                &expected_sha,
                expected_local,
                &mut staged.parsed_notebook,
            )?;
        let manifest_error = if durability_error.is_none() {
            staged.manifest.name = staged.remote.name.clone();
            staged.manifest.web_view_link = staged
                .remote
                .web_view_link
                .as_deref()
                .and_then(sanitize_web_view_link);
            staged.manifest.head_revision_id = staged.remote.head_revision_id.clone();
            staged.manifest.remote_modified_time = staged.remote.modified_time.clone();
            staged.manifest.last_synced_at = Some(chrono::Utc::now().to_rfc3339());
            staged.manifest.last_synced_sha256 = Some(written_sha256.clone());
            staged.manifest.conflict = false;
            staged.manifest.conflict_message = None;
            write_manifest_with_guard(&manifest_path, &staged.manifest, &manifest_lock).err()
        } else {
            None
        };
        (
            written_sha256,
            durability_error,
            external_write_conflict,
            restore_failed_backup_path,
            manifest_error,
        )
    };

    if let Some(durability_err) = durability_error {
        let mut drive = unsynced_drive_meta(
            &staged.abs_path,
            &previous_manifest,
            if restore_failed_backup_path.is_some() {
                format!(
                    "Drive pull replaced the file during a concurrent external write and restoring the displaced file failed: {durability_err:#}"
                )
            } else if external_write_conflict {
                format!(
                    "Drive pull replaced the file before directory sync failed, and an external concurrent write modified it: {durability_err:#}"
                )
            } else {
                format!(
                    "Drive pull committed to disk, but directory sync failed: {durability_err:#}"
                )
            },
        );
        if external_write_conflict {
            drive.state = DriveSyncState::Conflict;
        }
        return Ok(CommittedDrivePull {
            outcome: DriveSyncOutcome {
                action: "pulled".into(),
                conflict: external_write_conflict,
                local_path: staged.abs_path,
                drive,
                remote: Some(staged.remote),
            },
            written_sha256,
            notebook: staged.parsed_notebook,
            durability_error: Some(durability_err),
            restore_failed_backup_path,
            manifest_error: None,
        });
    }
    let drive = if let Some(ref err) = manifest_error {
        unsynced_drive_meta(
            &staged.abs_path,
            &previous_manifest,
            format!("Saving local Drive sync manifest failed: {err:#}"),
        )
    } else {
        manifest_to_meta(&staged.manifest, &staged.abs_path, false)
    };
    Ok(CommittedDrivePull {
        outcome: DriveSyncOutcome {
            action: "pulled".into(),
            conflict: false,
            local_path: staged.abs_path,
            drive,
            remote: Some(staged.remote),
        },
        written_sha256,
        notebook: staged.parsed_notebook,
        durability_error: None,
        restore_failed_backup_path: None,
        manifest_error,
    })
}

pub(crate) fn commit_drive_pull(
    staged: StagedDrivePull,
    discard_local: bool,
) -> Result<DriveSyncOutcome> {
    let committed = commit_drive_pull_checked(staged, discard_local)?;
    if let Some(error) = committed.durability_error {
        return Err(error);
    }
    if let Some(error) = committed.manifest_error {
        return Err(error);
    }
    Ok(committed.outcome)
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
std::thread_local! {
    static POST_REPLACE_VERIFY_READ_FAULT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    static POST_REPLACE_EXTERNAL_WRITE: std::cell::RefCell<Option<(PathBuf, Vec<u8>)>> =
        const { std::cell::RefCell::new(None) };
    #[allow(clippy::type_complexity)]
    static POST_VERIFY_BEFORE_REPLACE_HOOK: std::cell::RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn set_post_verify_before_replace_hook(path: PathBuf, hook: impl FnOnce() + 'static) {
    POST_VERIFY_BEFORE_REPLACE_HOOK.with(|slot| {
        *slot.borrow_mut() = Some((path, Box::new(hook)));
    });
}

#[cfg(test)]
fn run_post_verify_before_replace_hook(path: &Path) {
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

#[cfg(test)]
pub(crate) fn inject_post_replace_verify_read_fault(path: PathBuf) {
    POST_REPLACE_VERIFY_READ_FAULT.with(|slot| {
        *slot.borrow_mut() = Some(path);
    });
}

#[cfg(test)]
pub(crate) fn inject_post_replace_external_write(path: PathBuf, bytes: Vec<u8>) {
    POST_REPLACE_EXTERNAL_WRITE.with(|slot| {
        *slot.borrow_mut() = Some((path, bytes));
    });
}

#[cfg(test)]
fn take_post_replace_verify_read_fault(path: &Path) -> Option<anyhow::Error> {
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

#[cfg(test)]
fn apply_post_replace_external_write_if_injected(path: &Path) {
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

fn read_post_replace_verification_bytes(path: &Path) -> Result<Vec<u8>> {
    #[cfg(test)]
    if let Some(err) = take_post_replace_verify_read_fault(path) {
        return Err(err);
    }
    #[cfg(test)]
    apply_post_replace_external_write_if_injected(path);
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

fn replace_local_notebook_from_prepared(
    abs_path: &Path,
    prepared: storage::PreparedAtomicWrite,
    expected_sha: &str,
    expected_local: &ExpectedLocalFile,
    parsed_notebook: &mut storage::Notebook,
) -> Result<(String, Option<anyhow::Error>, bool, Option<PathBuf>)> {
    let commit_result = match expected_local {
        ExpectedLocalFile::MustBeAbsent => prepared.commit_exclusive(abs_path),
        ExpectedLocalFile::Digest(expected_hash) => {
            prepared.commit_replacing_expected_digest(abs_path, expected_hash, expected_sha)
        }
    };
    match commit_result {
        Ok(()) => Ok((expected_sha.to_owned(), None, false, None)),
        Err(write_err) => {
            if !write_err.replaced {
                return Err(write_err.source);
            }
            let external_conflict = write_err.external_conflict;
            let restore_backup = write_err
                .source
                .downcast_ref::<storage::ExternalConflictRestoreError>()
                .map(|err| err.backup_path.clone());
            // The replacement already landed on `abs_path` BEFORE parent-dir `sync_all` failed
            // (or restoring a displaced concurrent external edit failed).
            // Verify on-disk contents if readable, but NEVER discard the committed replacement
            // just because a second I/O error makes verification unreadable — and ALWAYS carry
            // `external_conflict` and `restore_backup` forward so drafts are never discarded and
            // restore failures are never mislabeled as directory sync failures!
            match read_post_replace_verification_bytes(abs_path) {
                Ok(disk_bytes) => {
                    let actual_sha = storage::digest(&disk_bytes);
                    if actual_sha == expected_sha {
                        Ok((
                            expected_sha.to_owned(),
                            Some(write_err.source),
                            external_conflict,
                            restore_backup,
                        ))
                    } else {
                        match storage::decode_notebook_bytes_for_path(abs_path, &disk_bytes) {
                            Ok(disk_notebook) => {
                                *parsed_notebook = disk_notebook;
                                let conflict_err = anyhow::anyhow!(
                                    "{:#}; external concurrent write modified {} after atomic replace; resynchronized session to latest on-disk notebook",
                                    write_err.source,
                                    abs_path.display()
                                );
                                Ok((actual_sha, Some(conflict_err), true, restore_backup))
                            }
                            Err(parse_err) => {
                                let conflict_err = anyhow::anyhow!(
                                    "{:#}; external concurrent write modified {} after atomic replace (latest on-disk bytes could not be parsed: {parse_err:#})",
                                    write_err.source,
                                    abs_path.display()
                                );
                                Ok((
                                    expected_sha.to_owned(),
                                    Some(conflict_err),
                                    true,
                                    restore_backup,
                                ))
                            }
                        }
                    }
                }
                Err(read_err) => {
                    let combined = anyhow::anyhow!(
                        "{:#}; verification read after atomic replace also failed: {read_err:#}",
                        write_err.source
                    );
                    Ok((
                        expected_sha.to_owned(),
                        Some(combined),
                        external_conflict,
                        restore_backup,
                    ))
                }
            }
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

    #[test]
    fn parses_all_colab_and_drive_url_formats() {
        assert_eq!(
            parse_drive_file_id(
                "https://colab.research.google.com/drive/1AbCdEfGhIjKlMnOpQrStUvWxYz?usp=sharing#scrollTo=abc"
            ),
            Some("1AbCdEfGhIjKlMnOpQrStUvWxYz".into())
        );
        assert_eq!(
            parse_drive_file_id(
                "https://drive.google.com/file/d/1XyZ_0987654321-abc/view?usp=drive_link"
            ),
            Some("1XyZ_0987654321-abc".into())
        );
        assert_eq!(
            parse_drive_file_id("https://drive.google.com/open?id=1OpenQueryId12345"),
            Some("1OpenQueryId12345".into())
        );
        assert_eq!(
            parse_drive_file_id("gdrive://1DirectUriId98765/ignored"),
            Some("1DirectUriId98765".into())
        );
        assert_eq!(
            parse_drive_file_id("1BareFileId_123456"),
            Some("1BareFileId_123456".into())
        );
        assert_eq!(
            parse_drive_file_id(
                "https://colab.research.google.com/github/org/repo/blob/main/nb.ipynb"
            ),
            None
        );
        assert_eq!(parse_drive_file_id("short"), None);
        assert_eq!(
            parse_drive_file_id("https://example.com/file/1234567890"),
            None
        );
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

        let dir = tempfile::tempdir()?;
        let nb_path = dir.path().join("demo.ipynb");
        fs::write(&nb_path, b"{}")?;
        let sha = storage::digest(b"{}");
        let manifest = DriveSyncManifest {
            file_id: "1AbCdEfGhIjK".into(),
            name: "demo.ipynb".into(),
            web_view_link: Some("https://colab.research.google.com/drive/1AbCdEfGhIjK".into()),
            head_revision_id: Some("rev-1".into()),
            remote_modified_time: Some("2026-12-05T10:00:00Z".into()),
            last_synced_at: Some("2026-12-05T10:01:00Z".into()),
            last_synced_sha256: Some(sha),
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&nb_path, &manifest)?;
        let loaded = load_manifest(&nb_path)?.expect("manifest loaded");
        assert_eq!(loaded, manifest);

        let synced = status_for_path(&nb_path, false).expect("status");
        assert_eq!(synced.state, DriveSyncState::Synced);

        // Editing local file makes status Dirty even when session_dirty=false.
        fs::write(&nb_path, b"{\"cells\":[]}")?;
        let dirty = status_for_path(&nb_path, false).expect("status");
        assert_eq!(dirty.state, DriveSyncState::Dirty);
        Ok(())
    }

    #[test]
    fn drive_cache_dir_precedence() {
        let explicit = drive_cache_dir_from(
            Some(OsString::from("/tmp/state")),
            Some(OsString::from("/tmp/drive-cache")),
            Some(PathBuf::from("/Users/alice")),
        )
        .unwrap();
        assert_eq!(explicit, PathBuf::from("/tmp/drive-cache"));

        let from_state = drive_cache_dir_from(
            Some(OsString::from("/tmp/state")),
            None,
            Some(PathBuf::from("/Users/alice")),
        )
        .unwrap();
        assert_eq!(from_state, PathBuf::from("/tmp/state/drive"));

        let from_home =
            drive_cache_dir_from(None, None, Some(PathBuf::from("/Users/alice"))).unwrap();
        assert_eq!(
            from_home,
            PathBuf::from("/Users/alice/.cache/turbobook/drive")
        );
    }

    #[test]
    fn staged_pull_converts_ipynb_to_tb_protects_dirty_local_and_cleans_up_tempdir() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tb_path = dir.path().join("analysis.tb");
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 1".into())],
            ..storage::Notebook::default()
        };
        let initial_sha = storage::write_notebook(&tb_path, &mut initial)?;
        let manifest = DriveSyncManifest {
            file_id: "1AbCdEfGhIjK".into(),
            name: "analysis.ipynb".into(),
            web_view_link: None,
            head_revision_id: Some("rev-1".into()),
            remote_modified_time: Some("2026-12-05T10:00:00Z".into()),
            last_synced_at: Some("2026-12-05T10:01:00Z".into()),
            last_synced_sha256: Some(initial_sha),
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&tb_path, &manifest)?;

        // Prepare a valid staged .ipynb download in a TempDir.
        let staging_dir = tempfile::Builder::new()
            .prefix("turbobook-drive-pull-test-")
            .tempdir()?;
        let staging_path = staging_dir.path().to_path_buf();
        let staged_ipynb = staging_dir.path().join("pulled.ipynb");
        let mut remote_nb = storage::Notebook::default();
        let mut sql =
            storage::StoredCell::new_with_kind(crate::protocol::CellKind::Sql, "SELECT 42".into());
        sql.set_sql_connection(Some("warehouse".into()));
        sql.set_sql_into(Some("out_df".into()));
        remote_nb.cells.push(sql);
        let remote_bytes = crate::ipynb::build_ipynb_bytes(&remote_nb)?;
        fs::write(&staged_ipynb, &remote_bytes)?;

        let (parsed_notebook, _) = storage::read_notebook(&staged_ipynb)?;
        let staged = StagedDrivePull {
            abs_path: tb_path.clone(),
            manifest: manifest.clone(),
            had_manifest: true,
            expected_local: capture_expected_local_file(&tb_path)?,
            remote: DriveFileMeta {
                id: "1AbCdEfGhIjK".into(),
                name: "analysis.ipynb".into(),
                modified_time: Some("2026-12-06T10:00:00Z".into()),
                head_revision_id: Some("rev-2".into()),
                ..DriveFileMeta::default()
            },
            _staging_dir: staging_dir,
            staged_ipynb,
            parsed_notebook,
        };
        let outcome = commit_drive_pull(staged, false)?;
        assert_eq!(outcome.action, "pulled");
        assert!(!outcome.conflict);
        assert!(
            !staging_path.exists(),
            "staging temp dir must be cleaned up on commit"
        );

        let (loaded, _) = storage::read_notebook(&tb_path)?;
        assert_eq!(loaded.cells.len(), 1);
        assert_eq!(loaded.cells[0].kind, crate::protocol::CellKind::Sql);
        assert_eq!(loaded.cells[0].source, "SELECT 42");
        assert_eq!(
            loaded.cells[0].sql_connection().as_deref(),
            Some("warehouse")
        );

        // Modifying local file on disk blocks subsequent pulls cleanly when discard_local=false.
        let updated_manifest = load_manifest(&tb_path)?.expect("updated manifest");
        let mut dirty_nb = loaded;
        dirty_nb.cells[0].source = "SELECT 99".into();
        storage::write_notebook(&tb_path, &mut dirty_nb)?;
        let err = ensure_pull_safe_on_disk(&tb_path, &updated_manifest)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unpushed changes"), "{err}");

        // Explicit discard_local=true permits overwriting unpushed local changes on pull.
        let discard_dir = tempfile::Builder::new()
            .prefix("turbobook-drive-pull-discard-")
            .tempdir()?;
        let discard_ipynb = discard_dir.path().join("pulled.ipynb");
        fs::write(&discard_ipynb, &remote_bytes)?;
        let (parsed_discard, _) = storage::read_notebook(&discard_ipynb)?;
        let staged_discard = StagedDrivePull {
            abs_path: tb_path.clone(),
            manifest: updated_manifest,
            had_manifest: true,
            expected_local: capture_expected_local_file(&tb_path)?,
            remote: DriveFileMeta {
                id: "1AbCdEfGhIjK".into(),
                name: "analysis.ipynb".into(),
                modified_time: Some("2026-12-06T11:00:00Z".into()),
                head_revision_id: Some("rev-3".into()),
                ..DriveFileMeta::default()
            },
            _staging_dir: discard_dir,
            staged_ipynb: discard_ipynb,
            parsed_notebook: parsed_discard,
        };
        let discarded_outcome = commit_drive_pull(staged_discard, true)?;
        assert_eq!(discarded_outcome.action, "pulled");
        let (reloaded, _) = storage::read_notebook(&tb_path)?;
        assert_eq!(reloaded.cells[0].source, "SELECT 42");
        Ok(())
    }

    #[test]
    fn staged_push_snapshots_bytes_and_leaves_mid_upload_save_b_unsynced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for filename in ["work.tb", "work.ipynb"] {
            let path = dir.path().join(filename);
            let mut nb_a = storage::Notebook {
                cells: vec![storage::StoredCell::new("version = 'A'".into())],
                ..storage::Notebook::default()
            };
            let sha_a = storage::write_notebook(&path, &mut nb_a)?;
            let manifest = DriveSyncManifest {
                file_id: "1AbCdEfGhIjK".into(),
                name: "work.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: Some("2026-12-05T10:00:00Z".into()),
                last_synced_at: Some("2026-12-05T10:01:00Z".into()),
                last_synced_sha256: Some("old-sha".into()),
                conflict: false,
                conflict_message: None,
            };
            save_manifest(&path, &manifest)?;

            // Stage push of snapshot A BEFORE save B occurs.
            let staged = stage_drive_push(&path)?;
            assert_eq!(staged.source_sha256(), sha_a);
            assert_ne!(staged.upload_path(), path.as_path());
            let uploaded_snapshot = fs::read_to_string(staged.upload_path())?;
            assert!(uploaded_snapshot.contains("version = 'A'"));

            // Save newer edit B to disk while upload A is in flight.
            let mut nb_b = storage::Notebook {
                cells: vec![storage::StoredCell::new("version = 'B'".into())],
                ..storage::Notebook::default()
            };
            let sha_b = storage::write_notebook(&path, &mut nb_b)?;
            assert_ne!(sha_a, sha_b);
            // Upload temp snapshot must still hold immutable A, not B.
            assert!(fs::read_to_string(staged.upload_path())?.contains("version = 'A'"));

            // Complete upload A.
            let outcome = finalize_drive_push(
                staged,
                json!({
                    "file": {
                        "id": "1AbCdEfGhIjK",
                        "name": "work.ipynb",
                        "headRevisionId": "rev-2",
                        "modifiedTime": "2026-12-05T10:05:00Z"
                    }
                }),
            )?;
            assert_eq!(outcome.action, "pushed");
            // Newer save B must remain marked Dirty (unsynced).
            assert_eq!(outcome.drive.state, DriveSyncState::Dirty);
            let saved_manifest = load_manifest(&path)?.expect("manifest persisted");
            assert_eq!(
                saved_manifest.last_synced_sha256.as_deref(),
                Some(sha_a.as_str())
            );
            // Subsequent pull without discard_local must refuse to overwrite B.
            let err = ensure_pull_safe_on_disk(&path, &saved_manifest)
                .unwrap_err()
                .to_string();
            assert!(err.contains("unpushed changes"), "{err}");
        }
        Ok(())
    }

    #[test]
    fn commit_drive_pull_checked_reports_manifest_error_after_disk_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tb_path = dir.path().join("manifest_fail.tb");
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'old'".into())],
            ..storage::Notebook::default()
        };
        let initial_sha = storage::write_notebook(&tb_path, &mut initial)?;
        let manifest = DriveSyncManifest {
            file_id: "1AbCdEfGhIjK".into(),
            name: "manifest_fail.ipynb".into(),
            web_view_link: None,
            head_revision_id: Some("rev-1".into()),
            remote_modified_time: Some("2026-12-05T10:00:00Z".into()),
            last_synced_at: Some("2026-12-05T10:01:00Z".into()),
            last_synced_sha256: Some(initial_sha),
            conflict: false,
            conflict_message: None,
        };
        // Block manifest write by placing a directory at the manifest path.
        let manifest_path = manifest_path_for(&tb_path).expect("manifest path");
        fs::create_dir_all(&manifest_path)?;

        let staging_dir = tempfile::Builder::new()
            .prefix("turbobook-drive-manifest-err-")
            .tempdir()?;
        let staged_ipynb = staging_dir.path().join("pulled.ipynb");
        let remote_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'pulled'".into())],
            ..storage::Notebook::default()
        };
        fs::write(&staged_ipynb, crate::ipynb::build_ipynb_bytes(&remote_nb)?)?;
        let (parsed_notebook, _) = storage::read_notebook(&staged_ipynb)?;
        let staged = StagedDrivePull {
            abs_path: tb_path.clone(),
            manifest,
            had_manifest: false,
            expected_local: capture_expected_local_file(&tb_path)?,
            remote: DriveFileMeta {
                id: "1AbCdEfGhIjK".into(),
                name: "manifest_fail.ipynb".into(),
                head_revision_id: Some("rev-2".into()),
                ..DriveFileMeta::default()
            },
            _staging_dir: staging_dir,
            staged_ipynb,
            parsed_notebook,
        };

        let committed = commit_drive_pull_checked(staged, false)?;
        assert!(
            committed.manifest_error.is_some(),
            "expected manifest save failure to be surfaced"
        );
        let (reloaded, _) = storage::read_notebook(&tb_path)?;
        assert_eq!(reloaded.cells[0].source, "x = 'pulled'");
        Ok(())
    }

    #[test]
    fn sanitize_web_view_link_accepts_allowed_google_https_and_rejects_unsafe_urls() -> Result<()> {
        assert_eq!(
            sanitize_web_view_link("https://colab.research.google.com/drive/1AbCdEfGhIjK")
                .as_deref(),
            Some("https://colab.research.google.com/drive/1AbCdEfGhIjK")
        );
        assert_eq!(
            sanitize_web_view_link(
                "https://drive.google.com/file/d/1AbCdEfGhIjK/view?usp=drivesdk&authuser=a@b.com"
            )
            .as_deref(),
            Some("https://drive.google.com/file/d/1AbCdEfGhIjK/view?usp=drivesdk&authuser=a@b.com")
        );
        assert_eq!(
            sanitize_web_view_link("https://docs.google.com/document/d/1AbCdEfGhIjK/edit")
                .as_deref(),
            Some("https://docs.google.com/document/d/1AbCdEfGhIjK/edit")
        );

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
            assert_eq!(
                sanitize_web_view_link(evil),
                None,
                "expected unsafe web_view_link to be rejected: {evil:?}"
            );
        }

        // Tampered sidecar `.drive.json` must strip unsafe `web_view_link` on load and status.
        let dir = tempfile::tempdir()?;
        let nb_path = dir.path().join("tampered.ipynb");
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
        let loaded = load_manifest(&nb_path)?.expect("manifest loaded");
        assert_eq!(loaded.web_view_link, None);
        let meta = status_for_path(&nb_path, false).expect("status");
        assert_eq!(meta.web_view_link, None);

        // `save_manifest` also strips unsafe `web_view_link` before writing to disk.
        let unsafe_manifest = DriveSyncManifest {
            file_id: "1AbCdEfGhIjK".into(),
            name: "tampered.ipynb".into(),
            web_view_link: Some("javascript:alert(1)".into()),
            head_revision_id: None,
            remote_modified_time: None,
            last_synced_at: None,
            last_synced_sha256: None,
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&nb_path, &unsafe_manifest)?;
        let persisted_raw: serde_json::Value = serde_json::from_slice(&fs::read(&sidecar)?)?;
        assert!(persisted_raw.get("web_view_link").is_none());

        // Drive API parse (`finalize_drive_push`) strips unsafe `webViewLink` from API response.
        let mut nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 1".into())],
            ..storage::Notebook::default()
        };
        let nb_tb = dir.path().join("api_link.tb");
        storage::write_notebook(&nb_tb, &mut nb)?;
        save_manifest(
            &nb_tb,
            &DriveSyncManifest {
                file_id: "1AbCdEfGhIjK".into(),
                name: "api_link.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: None,
                conflict: false,
                conflict_message: None,
            },
        )?;
        let staged = stage_drive_push(&nb_tb)?;
        let outcome = finalize_drive_push(
            staged,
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
        let dir = tempfile::tempdir()?;
        let staged_dir = tempfile::tempdir()?;
        let staged = staged_dir.path().join("remote.ipynb");
        let remote_bytes = b"{\"nbformat\":4,\"nbformat_minor\":5,\"metadata\":{},\"cells\":[]}\n";
        fs::write(&staged, remote_bytes)?;
        let remote_meta = DriveFileMeta {
            id: "1DriveFileAbcdef".into(),
            name: "demo.ipynb".into(),
            head_revision_id: Some("rev-2".into()),
            ..DriveFileMeta::default()
        };

        // 1. Existing local file WITHOUT a `.drive.json` manifest must NOT be overwritten.
        let untracked = dir.path().join("untracked.tb");
        fs::write(&untracked, b"LOCAL_UNTRACKED_EDITS")?;
        let err = finalize_open_drive_download(
            &untracked,
            &staged,
            "1DriveFileAbcdef",
            remote_meta.clone(),
        )
        .unwrap_err();
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal.cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        assert_eq!(fs::read(&untracked)?, b"LOCAL_UNTRACKED_EDITS");

        // 2. Existing local file with unsynced local changes (SHA mismatch) must NOT be overwritten.
        let dirty = dir.path().join("dirty.tb");
        fs::write(&dirty, b"UNSYNCED_LOCAL_CHANGES")?;
        save_manifest(
            &dirty,
            &DriveSyncManifest {
                file_id: "1DriveFileAbcdef".into(),
                name: "dirty.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(storage::digest(b"OLDER_SYNCED_VERSION")),
                conflict: false,
                conflict_message: None,
            },
        )?;
        let err =
            finalize_open_drive_download(&dirty, &staged, "1DriveFileAbcdef", remote_meta.clone())
                .unwrap_err();
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal.cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        assert_eq!(fs::read(&dirty)?, b"UNSYNCED_LOCAL_CHANGES");

        // 3. Existing local file linked to a DIFFERENT Drive file ID must NOT be overwritten.
        let wrong_id = dir.path().join("wrong_id.tb");
        fs::write(&wrong_id, b"OTHER_NOTEBOOK")?;
        save_manifest(
            &wrong_id,
            &DriveSyncManifest {
                file_id: "1OtherDriveFile99".into(),
                name: "other.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(storage::digest(b"OTHER_NOTEBOOK")),
                conflict: false,
                conflict_message: None,
            },
        )?;
        let err = finalize_open_drive_download(
            &wrong_id,
            &staged,
            "1DriveFileAbcdef",
            remote_meta.clone(),
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::protocol::SessionRefusal>()
                .and_then(|r| r.cause),
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        assert_eq!(fs::read(&wrong_id)?, b"OTHER_NOTEBOOK");

        // 4. Existing file matching manifest file_id AND last_synced_sha256 CAN be updated cleanly.
        let clean = dir.path().join("clean.ipynb");
        fs::write(&clean, b"CLEAN_SYNCED_BASE")?;
        save_manifest(
            &clean,
            &DriveSyncManifest {
                file_id: "1DriveFileAbcdef".into(),
                name: "clean.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(storage::digest(b"CLEAN_SYNCED_BASE")),
                conflict: false,
                conflict_message: None,
            },
        )?;
        let report =
            finalize_open_drive_download(&clean, &staged, "1DriveFileAbcdef", remote_meta.clone())?;
        assert_eq!(fs::read(&clean)?, remote_bytes);
        assert_eq!(report.drive.state, DriveSyncState::Synced);

        // 5. Brand-new destination succeeds and writes matching manifest.
        let fresh = dir.path().join("fresh.ipynb");
        let report =
            finalize_open_drive_download(&fresh, &staged, "1DriveFileAbcdef", remote_meta)?;
        assert_eq!(fs::read(&fresh)?, remote_bytes);
        assert_eq!(report.drive.state, DriveSyncState::Synced);
        Ok(())
    }

    #[test]
    fn stage_drive_push_rejects_duplicate_and_empty_tb_cell_ids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let link = |path: &Path| -> Result<()> {
            save_manifest(
                path,
                &DriveSyncManifest {
                    file_id: "1PushValidateId1".into(),
                    name: "val.ipynb".into(),
                    web_view_link: None,
                    head_revision_id: Some("rev-1".into()),
                    remote_modified_time: None,
                    last_synced_at: None,
                    last_synced_sha256: None,
                    conflict: false,
                    conflict_message: None,
                },
            )
        };

        // Duplicate cell IDs in `.tb` MUST be rejected by shared `storage::decode_tb_bytes`.
        let dup_path = dir.path().join("dup.tb");
        fs::write(
            &dup_path,
            serde_json::to_vec(&json!({
                "version": 1,
                "metadata": {},
                "cells": [
                    {"id": "dup-id", "type": "code", "source": "a = 1", "outputs": []},
                    {"id": "dup-id", "type": "code", "source": "b = 2", "outputs": []}
                ]
            }))?,
        )?;
        link(&dup_path)?;
        let dup_err = stage_drive_push(&dup_path)
            .err()
            .expect("reject duplicate IDs");
        assert!(
            format!("{dup_err:#}").contains("invalid or duplicate cell ID"),
            "{dup_err:#}"
        );

        // Empty cell ID in `.tb` MUST also be rejected.
        let empty_path = dir.path().join("empty.tb");
        fs::write(
            &empty_path,
            serde_json::to_vec(&json!({
                "version": 1,
                "metadata": {},
                "cells": [
                    {"id": "", "type": "code", "source": "a = 1", "outputs": []}
                ]
            }))?,
        )?;
        link(&empty_path)?;
        let empty_err = stage_drive_push(&empty_path)
            .err()
            .expect("reject empty ID");
        assert!(
            format!("{empty_err:#}").contains("invalid or duplicate cell ID"),
            "{empty_err:#}"
        );
        Ok(())
    }

    #[test]
    fn commit_drive_pull_with_revisions_writes_final_bytes_once_with_exact_manifest_sha()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        for filename in ["single_write.tb", "single_write.ipynb"] {
            let path = dir.path().join(filename);
            let mut local = storage::StoredCell::new("x = 1".into());
            local.id = "cell-sw-1".into();
            local.set_source_revision(1);
            let mut local_nb = storage::Notebook {
                cells: vec![local],
                ..storage::Notebook::default()
            };
            let sha = storage::write_notebook(&path, &mut local_nb)?;
            save_manifest(
                &path,
                &DriveSyncManifest {
                    file_id: "1SingleWriteTest".into(),
                    name: "single_write.ipynb".into(),
                    web_view_link: None,
                    head_revision_id: Some("rev-1".into()),
                    remote_modified_time: None,
                    last_synced_at: None,
                    last_synced_sha256: Some(sha),
                    conflict: false,
                    conflict_message: None,
                },
            )?;

            let mut remote = storage::StoredCell::new("x = 2".into());
            remote.id = "cell-sw-1".into();
            remote.set_source_revision(1);
            let remote_nb = storage::Notebook {
                cells: vec![remote],
                ..storage::Notebook::default()
            };
            let staged = test_stage_drive_pull(&path, &remote_nb, "rev-2")?;
            let bumped = HashMap::from([("cell-sw-1".to_owned(), 7u64)]);
            let expected_local = staged.expected_local.clone();
            let committed =
                commit_drive_pull_checked_with_revisions(staged, false, &bumped, &expected_local)?;
            assert!(committed.manifest_error.is_none());

            let disk_bytes = fs::read(&path)?;
            let disk_sha = storage::digest(&disk_bytes);
            assert_eq!(committed.written_sha256, disk_sha);
            let manifest = load_manifest(&path)?.expect("manifest written");
            assert_eq!(
                manifest.last_synced_sha256.as_deref(),
                Some(disk_sha.as_str())
            );
            let (reloaded, _) = storage::read_notebook(&path)?;
            assert_eq!(reloaded.cells[0].source_revision(), 7);
            assert_eq!(committed.outcome.drive.state, DriveSyncState::Synced);
        }
        Ok(())
    }

    #[test]
    fn open_drive_download_refuses_active_session_pending_recovery_and_concurrent_local_save()
    -> Result<()> {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;

        let dir = tempfile::Builder::new()
            .prefix("tb-drv-open-")
            .tempdir_in("/tmp")?;
        let runtime_root = dir.path().join("rt");
        let recovery_root = dir.path().join("rec");
        storage::private_dir(&runtime_root)?;
        storage::private_dir(&recovery_root)?;
        let staged = dir.path().join("remote.ipynb");
        let remote_bytes = b"{\"nbformat\":4,\"nbformat_minor\":5,\"metadata\":{},\"cells\":[]}\n";
        fs::write(&staged, remote_bytes)?;
        let remote_meta = DriveFileMeta {
            id: "1DriveLockTest99".into(),
            name: "demo.ipynb".into(),
            head_revision_id: Some("rev-2".into()),
            ..DriveFileMeta::default()
        };

        // 1. Pending recovery journal for destination MUST refuse destructive replacement even
        // when the on-disk file matches the synced manifest SHA-256!
        let rec_nb = storage::absolute(&dir.path().join("with_recovery.ipynb"))?;
        fs::write(&rec_nb, b"SYNCED_BASE")?;
        save_manifest(
            &rec_nb,
            &DriveSyncManifest {
                file_id: "1DriveLockTest99".into(),
                name: "with_recovery.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(storage::digest(b"SYNCED_BASE")),
                conflict: false,
                conflict_message: None,
            },
        )?;
        let rec_file = storage::recovery_path_for_notebook_in(&recovery_root, &rec_nb);
        fs::write(&rec_file, b"{\"recovery\":true}")?;
        let err = finalize_open_drive_download_in(
            &runtime_root,
            &recovery_root,
            &rec_nb,
            &staged,
            "1DriveLockTest99",
            remote_meta.clone(),
        )
        .unwrap_err();
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal.cause,
            Some(crate::protocol::ErrorCause::DestinationRecovery)
        );
        assert_eq!(fs::read(&rec_nb)?, b"SYNCED_BASE");
        assert!(rec_file.is_file());

        // 2. Active session bound to destination MUST refuse and direct to session-aware Drive pull.
        let open_nb = storage::absolute(&dir.path().join("open_in_session.ipynb"))?;
        fs::write(&open_nb, b"OPEN_BASE")?;
        save_manifest(
            &open_nb,
            &DriveSyncManifest {
                file_id: "1DriveLockTest99".into(),
                name: "open_in_session.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(storage::digest(b"OPEN_BASE")),
                conflict: false,
                conflict_message: None,
            },
        )?;
        let session_id = "0123456789abcdef0123456789abcdef";
        let sock_path = crate::client::session_socket(&runtime_root, session_id);
        let _listener = UnixListener::bind(&sock_path)?;
        crate::client::write_binding(&runtime_root, &open_nb, session_id)?;
        let err = finalize_open_drive_download_in(
            &runtime_root,
            &recovery_root,
            &open_nb,
            &staged,
            "1DriveLockTest99",
            remote_meta.clone(),
        )
        .unwrap_err();
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal.cause,
            Some(crate::protocol::ErrorCause::DestinationOpen)
        );
        assert!(
            refusal.message.contains("drive sync --pull"),
            "{}",
            refusal.message
        );
        assert_eq!(fs::read(&open_nb)?, b"OPEN_BASE");

        // 3. Concurrent local save under the shared registry lock changes destination digest
        // immediately before replacement -> refused with FileChanged without clobbering!
        let race_nb = storage::absolute(&dir.path().join("concurrent_save.ipynb"))?;
        fs::write(&race_nb, b"SYNCED_BEFORE_SAVE")?;
        save_manifest(
            &race_nb,
            &DriveSyncManifest {
                file_id: "1DriveLockTest99".into(),
                name: "concurrent_save.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(storage::digest(b"SYNCED_BEFORE_SAVE")),
                conflict: false,
                conflict_message: None,
            },
        )?;
        let lock_guard = crate::client::registry_lock(&runtime_root)?;
        let runtime_clone = runtime_root.clone();
        let recovery_clone = recovery_root.clone();
        let race_nb_clone = race_nb.clone();
        let staged_clone = staged.clone();
        let meta_clone = remote_meta.clone();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started_t = started.clone();
        let opener = std::thread::spawn(move || {
            started_t.store(true, std::sync::atomic::Ordering::SeqCst);
            finalize_open_drive_download_in(
                &runtime_clone,
                &recovery_clone,
                &race_nb_clone,
                &staged_clone,
                "1DriveLockTest99",
                meta_clone,
            )
        });
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        // Concurrent local save writes new content while holding the registry lock.
        storage::write_atomic(&race_nb, b"CONCURRENT_LOCAL_SAVE_BYTES")?;
        drop(lock_guard);
        let err = opener.join().unwrap().unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::protocol::SessionRefusal>()
                .and_then(|r| r.cause),
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        assert_eq!(fs::read(&race_nb)?, b"CONCURRENT_LOCAL_SAVE_BYTES");
        Ok(())
    }

    #[test]
    fn ipynb_drive_pull_duplicate_cell_ids_patches_by_position_and_persists_unique_ids()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nb_path = dir.path().join("dup_cells.ipynb");
        let mut local_cell = storage::StoredCell::new("x = 1".into());
        local_cell.id = "dup-id-1".into();
        local_cell.set_source_revision(2);
        let mut local_nb = storage::Notebook {
            cells: vec![local_cell],
            ..storage::Notebook::default()
        };
        let local_sha = storage::write_notebook(&nb_path, &mut local_nb)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1DupIpynbFile123".into(),
                name: "dup_cells.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(local_sha),
                conflict: false,
                conflict_message: None,
            },
        )?;

        // Craft raw `.ipynb` containing TWO cells with identical `"id": "dup-id-1"`.
        let raw_dup_ipynb = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [
                {
                    "id": "dup-id-1",
                    "cell_type": "code",
                    "metadata": {
                        "turbobook": {
                            "source_revision": 1,
                            "result_revision": 1,
                            "result_actor": { "id": "colab", "kind": "cli" }
                        }
                    },
                    "execution_count": 1,
                    "source": ["x = 1"],
                    "outputs": []
                },
                {
                    "id": "dup-id-1",
                    "cell_type": "code",
                    "metadata": {
                        "turbobook": {
                            "source_revision": 1
                        }
                    },
                    "execution_count": null,
                    "source": ["y = 2"],
                    "outputs": []
                }
            ]
        });
        let staging_dir = tempfile::Builder::new()
            .prefix("turbobook-dup-ipynb-")
            .tempdir()?;
        let staged_ipynb = staging_dir.path().join("pulled.ipynb");
        fs::write(&staged_ipynb, serde_json::to_vec_pretty(&raw_dup_ipynb)?)?;
        let (parsed_notebook, _) = storage::read_notebook(&staged_ipynb)?;
        assert_eq!(parsed_notebook.cells.len(), 2);
        assert_eq!(parsed_notebook.cells[0].id, "dup-id-1");
        assert_ne!(parsed_notebook.cells[1].id, "dup-id-1");
        let second_unique_id = parsed_notebook.cells[1].id.clone();

        let abs_nb = storage::absolute(&nb_path)?;
        let staged = StagedDrivePull {
            abs_path: abs_nb.clone(),
            manifest: load_manifest(&nb_path)?.unwrap(),
            had_manifest: true,
            expected_local: capture_expected_local_file(&abs_nb)?,
            remote: DriveFileMeta {
                id: "1DupIpynbFile123".into(),
                name: "dup_cells.ipynb".into(),
                head_revision_id: Some("rev-2".into()),
                ..DriveFileMeta::default()
            },
            _staging_dir: staging_dir,
            staged_ipynb,
            parsed_notebook,
        };
        let bumped = HashMap::from([("dup-id-1".to_owned(), 3u64)]);
        let expected_local = staged.expected_local.clone();
        let committed =
            commit_drive_pull_checked_with_revisions(staged, false, &bumped, &expected_local)?;
        assert!(committed.durability_error.is_none());
        assert!(committed.manifest_error.is_none());

        // Cell 0 gets bumped source_revision=3 AND translated fresh result_revision=3;
        // Cell 1 keeps source_revision=1 (NOT bumped!) and persists its normalized unique ID!
        assert_eq!(committed.notebook.cells[0].id, "dup-id-1");
        assert_eq!(committed.notebook.cells[0].source_revision(), 3);
        assert_eq!(committed.notebook.cells[0].result_revision(), Some(3));
        assert_eq!(committed.notebook.cells[1].id, second_unique_id);
        assert_eq!(committed.notebook.cells[1].source_revision(), 1);

        // Reopening from disk yields IDENTICAL cell IDs and revisions!
        let (reopened, disk_sha) = storage::read_notebook(&nb_path)?;
        assert_eq!(disk_sha, committed.written_sha256);
        assert_eq!(reopened.cells.len(), 2);
        assert_eq!(reopened.cells[0].id, "dup-id-1");
        assert_eq!(reopened.cells[0].source_revision(), 3);
        assert_eq!(reopened.cells[0].result_revision(), Some(3));
        assert_eq!(reopened.cells[1].id, second_unique_id);
        assert_eq!(reopened.cells[1].source_revision(), 1);
        Ok(())
    }

    #[test]
    fn stale_drive_push_and_pull_cannot_overwrite_relinked_manifest_and_manifest_writes_are_locked()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("relink_guard.ipynb"))?;
        let mut nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'local'".into())],
            ..storage::Notebook::default()
        };
        let initial_sha = storage::write_notebook(&nb_path, &mut nb)?;

        // 1. Link notebook to file A and stage BOTH a push and a pull for file A.
        let manifest_a = DriveSyncManifest {
            file_id: "1FileAlpha000001".into(),
            name: "alpha.ipynb".into(),
            web_view_link: Some("https://colab.research.google.com/drive/1FileAlpha000001".into()),
            head_revision_id: Some("rev-a1".into()),
            remote_modified_time: Some("2026-12-30T00:00:00Z".into()),
            last_synced_at: Some("2026-12-30T00:00:00Z".into()),
            last_synced_sha256: Some(initial_sha.clone()),
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&nb_path, &manifest_a)?;
        let staged_push_ok = stage_drive_push(&nb_path)?;
        let staged_push_conflict = stage_drive_push(&nb_path)?;
        let remote_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'stale_remote_a'".into())],
            ..storage::Notebook::default()
        };
        let staged_pull = test_stage_drive_pull(&nb_path, &remote_nb, "rev-a2")?;

        // 2. Relink the notebook to newly created file B (simulating `push_local_notebook`).
        let manifest_b = DriveSyncManifest {
            file_id: "1FileBravo000002".into(),
            name: "bravo.ipynb".into(),
            web_view_link: Some("https://colab.research.google.com/drive/1FileBravo000002".into()),
            head_revision_id: Some("rev-b1".into()),
            remote_modified_time: Some("2026-12-31T00:00:00Z".into()),
            last_synced_at: Some("2026-12-31T00:00:00Z".into()),
            last_synced_sha256: Some(initial_sha.clone()),
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&nb_path, &manifest_b)?;

        // 3. Stale push (success response) for file A MUST fail and preserve file B metadata!
        let err_ok = finalize_drive_push(
            staged_push_ok,
            json!({
                "file": {
                    "id": "1FileAlpha000001",
                    "name": "alpha.ipynb",
                    "headRevisionId": "rev-a2",
                    "modifiedTime": "2026-12-31T00:05:00Z"
                }
            }),
        )
        .unwrap_err();
        let refusal_ok = err_ok
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected conflict refusal");
        assert_eq!(refusal_ok.code, "conflict");
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1FileBravo000002",
            "stale file A push success must NEVER overwrite file B manifest"
        );

        // 4. Stale push (conflict response) for file A MUST ALSO fail and preserve file B metadata!
        let err_conflict = finalize_drive_push(
            staged_push_conflict,
            json!({
                "conflict": true,
                "remote": {
                    "id": "1FileAlpha000001",
                    "name": "alpha.ipynb",
                    "headRevisionId": "rev-a2"
                }
            }),
        )
        .unwrap_err();
        let refusal_conflict = err_conflict
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected conflict refusal");
        assert_eq!(refusal_conflict.code, "conflict");
        let preserved = load_manifest(&nb_path)?.unwrap();
        assert_eq!(preserved.file_id, "1FileBravo000002");
        assert!(!preserved.conflict);

        // 5. Stale pull for file A MUST refuse BEFORE replacing local file and keep file B!
        let err_pull = commit_drive_pull_checked(staged_pull, true)
            .err()
            .expect("stale pull must refuse");
        let refusal_pull = err_pull
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected conflict refusal");
        assert_eq!(refusal_pull.code, "conflict");
        let (still_local, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(still_local.cells[0].source, "x = 'local'");
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1FileBravo000002"
        );

        // 6. Verify `save_manifest` serializes through `manifest_lock_path_for`.
        let lock_path = manifest_lock_path_for(&nb_path).expect("lock path");
        let held_lock = storage::lock(&lock_path)?;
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
                .is_err(),
            "save_manifest must wait while manifest lock is held"
        );
        drop(held_lock);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("save_manifest must complete once manifest lock is released");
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
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("single_lock_pull.ipynb"))?;
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'local-a'".into())],
            ..storage::Notebook::default()
        };
        let initial_sha = storage::write_notebook(&nb_path, &mut initial)?;
        let manifest_a = DriveSyncManifest {
            file_id: "1FileAlphaLock01".into(),
            name: "alpha.ipynb".into(),
            web_view_link: None,
            head_revision_id: Some("rev-a1".into()),
            remote_modified_time: Some("2026-12-31T00:00:00Z".into()),
            last_synced_at: Some("2026-12-31T00:00:00Z".into()),
            last_synced_sha256: Some(initial_sha.clone()),
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&nb_path, &manifest_a)?;

        let remote_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'remote-a-v2'".into())],
            ..storage::Notebook::default()
        };
        let staging_dir = tempfile::Builder::new()
            .prefix("turbobook-single-lock-pull-")
            .tempdir()?;
        let staged_ipynb = staging_dir.path().join("pulled.ipynb");
        fs::write(&staged_ipynb, crate::ipynb::build_ipynb_bytes(&remote_nb)?)?;
        let (parsed_notebook, _) = storage::read_notebook(&staged_ipynb)?;
        let staged = StagedDrivePull {
            abs_path: nb_path.clone(),
            manifest: manifest_a,
            had_manifest: true,
            expected_local: capture_expected_local_file(&nb_path)?,
            remote: DriveFileMeta {
                id: "1FileAlphaLock01".into(),
                name: "alpha.ipynb".into(),
                head_revision_id: Some("rev-a2".into()),
                ..DriveFileMeta::default()
            },
            _staging_dir: staging_dir,
            staged_ipynb,
            parsed_notebook,
        };

        // Attempt a concurrent relink A -> B RIGHT BETWEEN file_id verification and local file
        // replacement. Because ONE manifest lock covers verify -> write_atomic_checked ->
        // manifest publication, the concurrent relink MUST block until AFTER BOTH replace AND
        // manifest A write finish!
        let relink_finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let relink_finished_hook = relink_finished.clone();
        let relink_handle_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let relink_handle_hook = relink_handle_slot.clone();
        let nb_for_hook = nb_path.clone();
        let sha_for_b = initial_sha;
        set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let nb_thread = nb_for_hook.clone();
            let flag = relink_finished_hook.clone();
            let handle = std::thread::spawn(move || {
                let manifest_b = DriveSyncManifest {
                    file_id: "1FileBravoLock02".into(),
                    name: "bravo.ipynb".into(),
                    web_view_link: None,
                    head_revision_id: Some("rev-b1".into()),
                    remote_modified_time: None,
                    last_synced_at: None,
                    last_synced_sha256: Some(sha_for_b),
                    conflict: false,
                    conflict_message: None,
                };
                save_manifest(&nb_thread, &manifest_b).unwrap();
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(80));
            assert!(
                !relink_finished_hook.load(std::sync::atomic::Ordering::SeqCst),
                "concurrent relink MUST remain blocked on manifest lock until pull replaces file and publishes manifest"
            );
            *relink_handle_hook.lock().unwrap() = Some(handle);
        });

        let committed = commit_drive_pull_checked(staged, true)?;
        assert!(committed.durability_error.is_none());
        assert!(committed.manifest_error.is_none());
        assert_eq!(committed.outcome.drive.file_id, "1FileAlphaLock01");
        assert_eq!(
            committed.outcome.drive.head_revision_id.as_deref(),
            Some("rev-a2")
        );

        let handle = relink_handle_slot
            .lock()
            .unwrap()
            .take()
            .expect("hook ran and spawned relink thread");
        handle.join().unwrap();
        assert!(relink_finished.load(std::sync::atomic::Ordering::SeqCst));
        let (on_disk, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk.cells[0].source, "x = 'remote-a-v2'");
        // Relink completed cleanly strictly AFTER pull finished and released its single lock.
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1FileBravoLock02"
        );
        Ok(())
    }

    #[test]
    fn push_local_notebook_cas_preserves_concurrent_manifest_and_reports_created_copy() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("cas_push.ipynb"))?;
        let mut nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 1".into())],
            ..storage::Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut nb)?;

        // 1. Unlinked -> concurrent CLI/Desktop `drive push` links to file B before our upload ends.
        let expected_unlinked = load_manifest_locked(&nb_path)?;
        assert!(expected_unlinked.is_none());
        let concurrent_b = DriveSyncManifest {
            file_id: "1ConcurrentBravo01".into(),
            name: "bravo.ipynb".into(),
            web_view_link: Some("https://drive.google.com/file/d/1ConcurrentBravo01/view".into()),
            head_revision_id: Some("rev-b1".into()),
            remote_modified_time: Some("2026-12-31T01:00:00Z".into()),
            last_synced_at: Some("2026-12-31T01:00:00Z".into()),
            last_synced_sha256: Some(sha.clone()),
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&nb_path, &concurrent_b)?;

        let err_unlinked = finalize_push_local_notebook(
            nb_path.clone(),
            sha.clone(),
            expected_unlinked,
            json!({
                "file": {
                    "id": "1CreatedCopyC001",
                    "name": "copy_c.ipynb",
                    "webViewLink": "https://drive.google.com/file/d/1CreatedCopyC001/view",
                    "headRevisionId": "rev-c1",
                    "modifiedTime": "2026-12-31T01:01:00Z"
                }
            }),
        )
        .unwrap_err();
        let refusal1 = err_unlinked
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected conflict refusal");
        assert_eq!(refusal1.code, "conflict");
        assert!(
            refusal1.message.contains("1CreatedCopyC001"),
            "conflict message must report created copy ID: {}",
            refusal1.message
        );
        assert!(
            refusal1
                .message
                .contains("https://drive.google.com/file/d/1CreatedCopyC001/view"),
            "conflict message must report created copy URL: {}",
            refusal1.message
        );
        let preserved_b = load_manifest(&nb_path)?.unwrap();
        assert_eq!(preserved_b.file_id, "1ConcurrentBravo01");
        assert_eq!(preserved_b.head_revision_id.as_deref(), Some("rev-b1"));

        // 2. Linked to B@rev-b1 -> concurrent DriveSync push updates B to rev-b2 before our upload ends.
        let expected_b1 = load_manifest_locked(&nb_path)?;
        assert!(expected_b1.is_some());
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                head_revision_id: Some("rev-b2".into()),
                ..concurrent_b
            },
        )?;
        let err_rev = finalize_push_local_notebook(
            nb_path.clone(),
            sha.clone(),
            expected_b1,
            json!({
                "file": {
                    "id": "1CreatedCopyD002",
                    "name": "copy_d.ipynb",
                    "webViewLink": "https://drive.google.com/file/d/1CreatedCopyD002/view",
                    "headRevisionId": "rev-d1"
                }
            }),
        )
        .unwrap_err();
        let refusal2 = err_rev
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected conflict refusal");
        assert_eq!(refusal2.code, "conflict");
        assert!(refusal2.message.contains("1CreatedCopyD002"));
        assert!(
            refusal2
                .message
                .contains("https://drive.google.com/file/d/1CreatedCopyD002/view")
        );
        let preserved_b2 = load_manifest(&nb_path)?.unwrap();
        assert_eq!(preserved_b2.file_id, "1ConcurrentBravo01");
        assert_eq!(preserved_b2.head_revision_id.as_deref(), Some("rev-b2"));

        // 3. Matching manifest -> commits new link cleanly!
        let expected_b2 = load_manifest_locked(&nb_path)?;
        let report = finalize_push_local_notebook(
            nb_path.clone(),
            sha,
            expected_b2,
            json!({
                "file": {
                    "id": "1CreatedCopyE003",
                    "name": "copy_e.ipynb",
                    "webViewLink": "https://drive.google.com/file/d/1CreatedCopyE003/view",
                    "headRevisionId": "rev-e1"
                }
            }),
        )?;
        assert_eq!(report.file.id, "1CreatedCopyE003");
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1CreatedCopyE003"
        );
        Ok(())
    }

    #[test]
    fn push_local_notebook_cas_detects_concurrent_conflict_flag_and_message() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("cas_conflict_flag.ipynb"))?;
        let mut nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 1".into())],
            ..storage::Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut nb)?;

        let initial_manifest = DriveSyncManifest {
            file_id: "1FileOriginal0001".into(),
            name: "orig.ipynb".into(),
            web_view_link: Some("https://drive.google.com/file/d/1FileOriginal0001/view".into()),
            head_revision_id: Some("rev-1".into()),
            remote_modified_time: Some("2026-12-31T01:00:00Z".into()),
            last_synced_at: Some("2026-12-31T01:00:00Z".into()),
            last_synced_sha256: Some(sha.clone()),
            conflict: false,
            conflict_message: None,
        };
        save_manifest(&nb_path, &initial_manifest)?;

        // Capture full manifest before new-copy upload starts.
        let expected_before = load_manifest_locked(&nb_path)?;
        assert_eq!(expected_before.as_ref(), Some(&initial_manifest));

        // Concurrently, an ordinary sync records a remote conflict on the SAME file_id & rev-1!
        let staged_sync = stage_drive_push(&nb_path)?;
        let sync_conflict = finalize_drive_push(
            staged_sync,
            json!({
                "conflict": true,
                "remote": {
                    "id": "1FileOriginal0001",
                    "name": "orig.ipynb",
                    "headRevisionId": "rev-2"
                }
            }),
        )?;
        assert!(sync_conflict.conflict);
        let on_disk_conflict = load_manifest(&nb_path)?.unwrap();
        assert!(on_disk_conflict.conflict);
        assert!(on_disk_conflict.conflict_message.is_some());
        assert_eq!(on_disk_conflict.head_revision_id.as_deref(), Some("rev-1"));

        // New-copy CAS MUST refuse to overwrite the newly recorded conflict manifest and MUST
        // report the created copy ID and URL!
        let err = finalize_push_local_notebook(
            nb_path.clone(),
            sha,
            expected_before,
            json!({
                "file": {
                    "id": "1NewCopyConflict99",
                    "name": "new_copy.ipynb",
                    "webViewLink": "https://colab.research.google.com/drive/1NewCopyConflict99",
                    "headRevisionId": "rev-new-1"
                }
            }),
        )
        .unwrap_err();
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected conflict SessionRefusal");
        assert_eq!(refusal.code, "conflict");
        assert!(
            refusal.message.contains("1NewCopyConflict99"),
            "missing created copy ID: {}",
            refusal.message
        );
        assert!(
            refusal
                .message
                .contains("https://colab.research.google.com/drive/1NewCopyConflict99"),
            "missing created copy URL: {}",
            refusal.message
        );
        let preserved = load_manifest(&nb_path)?.unwrap();
        assert_eq!(preserved, on_disk_conflict);
        assert!(preserved.conflict);
        Ok(())
    }

    #[test]
    fn confirmed_destructive_drive_pull_refuses_external_disk_write_under_manifest_lock()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("external_save_race.ipynb"))?;
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'initial'".into())],
            ..storage::Notebook::default()
        };
        let initial_sha = storage::write_notebook(&nb_path, &mut initial)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1TestFileId12345".into(),
                name: "external_save_race.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(initial_sha.clone()),
                conflict: false,
                conflict_message: None,
            },
        )?;

        let remote_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'remote-overwrite'".into())],
            ..storage::Notebook::default()
        };
        let staged = test_stage_drive_pull(&nb_path, &remote_nb, "rev-2")?;

        // Hold manifest lock, spawn confirmed destructive pull (`discard_local = true`) expecting
        // `initial_sha`, write an external local edit while lock is held, then release lock.
        let (_, manifest_lock) = lock_manifest(&nb_path)?;
        let expected_hash = initial_sha.clone();
        let pull_thread = std::thread::spawn(move || {
            commit_drive_pull_checked_with_revisions(
                staged,
                true,
                &HashMap::new(),
                &ExpectedLocalFile::Digest(expected_hash),
            )
        });

        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut external_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new(
                "x = 'external-save-after-confirm'".into(),
            )],
            ..storage::Notebook::default()
        };
        let external_sha = storage::write_notebook(&nb_path, &mut external_nb)?;
        assert_ne!(external_sha, initial_sha);
        drop(manifest_lock);

        let Err(err) = pull_thread.join().expect("pull thread panicked") else {
            panic!("destructive pull must refuse after external disk write");
        };
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal.cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        assert_eq!(refusal.code, "changed");

        // External local edit MUST remain completely intact on disk!
        let (on_disk, on_disk_sha) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk_sha, external_sha);
        assert_eq!(on_disk.cells[0].source, "x = 'external-save-after-confirm'");
        Ok(())
    }

    #[test]
    fn stage_drive_push_validates_expected_file_id_before_upload() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("push_expected_id.ipynb"))?;
        let mut nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 1".into())],
            ..storage::Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut nb)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1FileAuthoritativeB".into(),
                name: "b.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-b1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha),
                conflict: false,
                conflict_message: None,
            },
        )?;

        let Err(err) = stage_drive_push_with_expected_file_id(&nb_path, Some("1FileStaleA0000001"))
        else {
            panic!("expected mismatch refusal");
        };
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(refusal.code, "conflict");
        assert!(refusal.message.contains("1FileStaleA0000001"));
        assert!(refusal.message.contains("1FileAuthoritativeB"));

        let staged_ok =
            stage_drive_push_with_expected_file_id(&nb_path, Some("1FileAuthoritativeB"))?;
        assert_eq!(staged_ok.manifest.file_id, "1FileAuthoritativeB");
        Ok(())
    }

    #[test]
    fn drive_open_holds_registry_and_manifest_locks_preventing_concurrent_link_overwrite()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_root = dir.path().join("runtime");
        let recovery_root = dir.path().join("recovery");
        fs::create_dir_all(&runtime_root)?;
        fs::create_dir_all(&recovery_root)?;

        let nb_path = storage::absolute(&dir.path().join("open_race.ipynb"))?;
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'v1'".into())],
            ..storage::Notebook::default()
        };
        let sha_v1 = storage::write_notebook(&nb_path, &mut initial)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1OpenFileOld00001".into(),
                name: "open_race.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha_v1.clone()),
                conflict: false,
                conflict_message: None,
            },
        )?;

        let staged_path = dir.path().join("staged_open.ipynb");
        let mut remote = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'from-old-file'".into())],
            ..storage::Notebook::default()
        };
        storage::write_notebook(&staged_path, &mut remote)?;

        // Part A: A concurrent publisher holds `manifest_lock`, publishes a new Drive link
        // (`1OpenFileNew00002`), and releases `manifest_lock` while `finalize_open_drive_download_in`
        // for `1OpenFileOld00001` is waiting -> Drive Open MUST observe the new link under lock
        // and REFUSE to overwrite!
        let (manifest_path, manifest_lock) = lock_manifest(&nb_path)?;
        let rt_a = runtime_root.clone();
        let rec_a = recovery_root.clone();
        let nb_a = nb_path.clone();
        let staged_a = staged_path.clone();
        let open_thread = std::thread::spawn(move || {
            finalize_open_drive_download_in(
                &rt_a,
                &rec_a,
                &nb_a,
                &staged_a,
                "1OpenFileOld00001",
                DriveFileMeta {
                    id: "1OpenFileOld00001".into(),
                    name: "open_race.ipynb".into(),
                    head_revision_id: Some("rev-2".into()),
                    ..DriveFileMeta::default()
                },
            )
        });

        std::thread::sleep(std::time::Duration::from_millis(50));
        let new_manifest = DriveSyncManifest {
            file_id: "1OpenFileNew00002".into(),
            name: "open_race.ipynb".into(),
            web_view_link: Some("https://drive.google.com/file/d/1OpenFileNew00002/view".into()),
            head_revision_id: Some("rev-new-1".into()),
            remote_modified_time: None,
            last_synced_at: None,
            last_synced_sha256: Some(sha_v1.clone()),
            conflict: false,
            conflict_message: None,
        };
        write_manifest_with_guard(&manifest_path, &new_manifest, &manifest_lock)?;
        drop(manifest_lock);

        let err = open_thread
            .join()
            .expect("open thread panicked")
            .expect_err("Drive Open must refuse after concurrent new link publish");
        let refusal = err
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal.cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        assert_eq!(
            load_manifest(&nb_path)?.unwrap().file_id,
            "1OpenFileNew00002"
        );
        let (on_disk, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk.cells[0].source, "x = 'v1'");

        // Part B: Verify `finalize_open_drive_download_in` STILL holds `manifest_lock` between
        // destination verification and replacement/manifest write (so `try_lock` returns WouldBlock!).
        let lock_path = manifest_lock_path_for(&nb_path).unwrap();
        let lock_path_hook = lock_path.clone();
        set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let probe = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path_hook)
                .unwrap();
            assert!(
                matches!(probe.try_lock(), Err(fs::TryLockError::WouldBlock)),
                "manifest_lock MUST remain continuously held across verification, replacement, and manifest write"
            );
        });
        let report = finalize_open_drive_download_in(
            &runtime_root,
            &recovery_root,
            &nb_path,
            &staged_path,
            "1OpenFileNew00002",
            DriveFileMeta {
                id: "1OpenFileNew00002".into(),
                name: "open_race.ipynb".into(),
                head_revision_id: Some("rev-new-2".into()),
                ..DriveFileMeta::default()
            },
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
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("missing_until_race.ipynb"))?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1TestFileId12345".into(),
                name: "missing_until_race.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: None,
                conflict: false,
                conflict_message: None,
            },
        )?;
        assert!(!nb_path.exists());

        let remote_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'remote-pull'".into())],
            ..storage::Notebook::default()
        };

        // 1. Another process creates the file DURING temp-file write/fsync -> refused under lock!
        let staged_1 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-2")?;
        let nb_for_prepare = nb_path.clone();
        storage::set_during_prepare_atomic_write_hook(nb_path.clone(), move || {
            let mut ext = storage::Notebook {
                cells: vec![storage::StoredCell::new(
                    "x = 'created-during-prepare'".into(),
                )],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_for_prepare, &mut ext).unwrap();
        });
        let err_1 = commit_drive_pull_checked_with_revisions(
            staged_1,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::MustBeAbsent,
        )
        .err()
        .expect("MustBeAbsent pull must refuse file created during temp-file prepare");
        let refusal_1 = err_1
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal_1.cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (on_disk_1, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk_1.cells[0].source, "x = 'created-during-prepare'");

        // 2. Remove file and race creation AFTER absence verification right before exclusive link!
        fs::remove_file(&nb_path)?;
        let staged_2 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-3")?;
        let nb_for_link = nb_path.clone();
        set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let mut ext = storage::Notebook {
                cells: vec![storage::StoredCell::new(
                    "x = 'created-before-hardlink'".into(),
                )],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_for_link, &mut ext).unwrap();
        });
        let err_2 = commit_drive_pull_checked_with_revisions(
            staged_2,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::MustBeAbsent,
        )
        .err()
        .expect("MustBeAbsent exclusive hard_link must refuse file created after verify");
        let refusal_2 = err_2
            .downcast_ref::<crate::protocol::SessionRefusal>()
            .expect("expected SessionRefusal");
        assert_eq!(
            refusal_2.cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (on_disk_2, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk_2.cells[0].source, "x = 'created-before-hardlink'");

        // 3. When destination stays absent, MustBeAbsent exclusive hard_link commits cleanly!
        fs::remove_file(&nb_path)?;
        let staged_3 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-4")?;
        let committed = commit_drive_pull_checked_with_revisions(
            staged_3,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::MustBeAbsent,
        )?;
        assert!(committed.durability_error.is_none());
        assert!(committed.manifest_error.is_none());
        let (on_disk_3, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk_3.cells[0].source, "x = 'remote-pull'");
        Ok(())
    }

    #[test]
    fn confirmed_drive_pull_digest_preserves_external_edit_across_prepare_verify_and_rename_races()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nb_path = storage::absolute(&dir.path().join("digest_race.ipynb"))?;
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'initial'".into())],
            ..storage::Notebook::default()
        };
        let initial_sha = storage::write_notebook(&nb_path, &mut initial)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1TestFileId12345".into(),
                name: "digest_race.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(initial_sha.clone()),
                conflict: false,
                conflict_message: None,
            },
        )?;

        let remote_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'remote-pull'".into())],
            ..storage::Notebook::default()
        };

        // 1. External edit during temp-file write/sync -> caught by lock-protected re-verify!
        let staged_1 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-2")?;
        let nb_1 = nb_path.clone();
        storage::set_during_prepare_atomic_write_hook(nb_path.clone(), move || {
            let mut ext = storage::Notebook {
                cells: vec![storage::StoredCell::new("x = 'edit-during-prepare'".into())],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_1, &mut ext).unwrap();
        });
        let err_1 = commit_drive_pull_checked_with_revisions(
            staged_1,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::Digest(initial_sha.clone()),
        )
        .err()
        .expect("pull must refuse external edit written during temp-file prepare/sync");
        assert_eq!(
            err_1
                .downcast_ref::<crate::protocol::SessionRefusal>()
                .unwrap()
                .cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (on_disk_1, sha_1) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk_1.cells[0].source, "x = 'edit-during-prepare'");

        // 2. External edit written AFTER initial lock digest verification (before backup/rename)!
        let staged_2 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-3")?;
        let nb_2 = nb_path.clone();
        set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let mut ext = storage::Notebook {
                cells: vec![storage::StoredCell::new("x = 'edit-after-verify'".into())],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_2, &mut ext).unwrap();
        });
        let err_2 = commit_drive_pull_checked_with_revisions(
            staged_2,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::Digest(sha_1),
        )
        .err()
        .expect("pull must refuse external edit written after initial verification");
        assert_eq!(
            err_2
                .downcast_ref::<crate::protocol::SessionRefusal>()
                .unwrap()
                .cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (on_disk_2, sha_2) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk_2.cells[0].source, "x = 'edit-after-verify'");

        // 3. In-place unlocked external edit written AFTER hard-link backup & RIGHT BEFORE rename!
        //    Post-rename backup digest check detects the mismatch and cleanly restores external bytes!
        let staged_3 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-4")?;
        let mut ext_inplace = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'inplace-race-rename'".into())],
            ..storage::Notebook::default()
        };
        let ext_inplace_bytes = storage::notebook_bytes_for_path(&nb_path, &mut ext_inplace)?;
        let ext_inplace_sha = storage::digest(&ext_inplace_bytes);
        let nb_3 = nb_path.clone();
        storage::set_post_backup_before_rename_hook(nb_path.clone(), move || {
            fs::write(&nb_3, &ext_inplace_bytes).unwrap();
        });
        let err_3 = commit_drive_pull_checked_with_revisions(
            staged_3,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::Digest(sha_2),
        )
        .err()
        .expect(
            "pull must detect in-place race during rename and restore displaced external bytes",
        );
        assert_eq!(
            err_3
                .downcast_ref::<crate::protocol::SessionRefusal>()
                .unwrap()
                .cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (on_disk_3, sha_3) = storage::read_notebook(&nb_path)?;
        assert_eq!(sha_3, ext_inplace_sha);
        assert_eq!(on_disk_3.cells[0].source, "x = 'inplace-race-rename'");

        // 4. External ATOMIC temp+rename save (`storage::write_notebook`) right before swap!
        //    Atomic exchange catches the new inode, restores it cleanly, and reports FileChanged!
        let staged_4 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-5")?;
        let nb_4 = nb_path.clone();
        storage::set_post_backup_before_rename_hook(nb_path.clone(), move || {
            let mut ext_atomic = storage::Notebook {
                cells: vec![storage::StoredCell::new("x = 'atomic-rename-race'".into())],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_4, &mut ext_atomic).unwrap();
        });
        let err_4 = commit_drive_pull_checked_with_revisions(
            staged_4,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::Digest(sha_3),
        )
        .err()
        .expect("pull must catch external atomic write_notebook right before swap");
        assert_eq!(
            err_4
                .downcast_ref::<crate::protocol::SessionRefusal>()
                .unwrap()
                .cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (on_disk_4, sha_4) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk_4.cells[0].source, "x = 'atomic-rename-race'");

        // 5. Simulated unsupported filesystem (ENOTSUP) -> Drive Pull refuses cleanly!
        let staged_5 = test_stage_drive_pull(&nb_path, &remote_nb, "rev-6")?;
        storage::inject_atomic_exchange_unsupported_fault(nb_path.clone());
        let err_5 = commit_drive_pull_checked_with_revisions(
            staged_5,
            true,
            &HashMap::new(),
            &ExpectedLocalFile::Digest(sha_4.clone()),
        )
        .err()
        .expect("pull must refuse replacement when filesystem lacks atomic exchange");
        assert!(
            format!("{err_5:#}").contains("atomic file exchange"),
            "unexpected error: {err_5:#}"
        );
        let (on_disk_5, sha_5) = storage::read_notebook(&nb_path)?;
        assert_eq!(sha_5, sha_4);
        assert_eq!(on_disk_5.cells[0].source, "x = 'atomic-rename-race'");
        Ok(())
    }

    #[test]
    fn drive_open_atomic_exchange_catches_external_write_notebook_and_refuses_unsupported_fs()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_root = dir.path().join("rt");
        let recovery_root = dir.path().join("rec");
        fs::create_dir_all(&runtime_root)?;
        fs::create_dir_all(&recovery_root)?;

        let nb_path = storage::absolute(&dir.path().join("open_atomic_race.ipynb"))?;
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'synced-v1'".into())],
            ..storage::Notebook::default()
        };
        let sha_v1 = storage::write_notebook(&nb_path, &mut initial)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1OpenAtomicFile01".into(),
                name: "open_atomic_race.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha_v1.clone()),
                conflict: false,
                conflict_message: None,
            },
        )?;

        let staged_path = dir.path().join("staged_open_v2.ipynb");
        let mut remote = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'remote-open-v2'".into())],
            ..storage::Notebook::default()
        };
        storage::write_notebook(&staged_path, &mut remote)?;

        // 1. External atomic `storage::write_notebook` races Drive Open right before atomic swap!
        let nb_hook = nb_path.clone();
        storage::set_post_backup_before_rename_hook(nb_path.clone(), move || {
            let mut ext = storage::Notebook {
                cells: vec![storage::StoredCell::new(
                    "x = 'open-external-atomic'".into(),
                )],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_hook, &mut ext).unwrap();
        });
        let err = finalize_open_drive_download_in(
            &runtime_root,
            &recovery_root,
            &nb_path,
            &staged_path,
            "1OpenAtomicFile01",
            DriveFileMeta {
                id: "1OpenAtomicFile01".into(),
                name: "open_atomic_race.ipynb".into(),
                head_revision_id: Some("rev-2".into()),
                ..DriveFileMeta::default()
            },
        )
        .expect_err("Drive Open MUST catch external atomic write_notebook right before swap");
        assert_eq!(
            err.downcast_ref::<crate::protocol::SessionRefusal>()
                .expect("expected SessionRefusal")
                .cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (on_disk, sha_ext) = storage::read_notebook(&nb_path)?;
        assert_eq!(on_disk.cells[0].source, "x = 'open-external-atomic'");
        assert_eq!(
            load_manifest(&nb_path)?
                .unwrap()
                .head_revision_id
                .as_deref(),
            Some("rev-1"),
            "manifest must NOT advance after rejected Drive Open"
        );

        // 2. Simulated unsupported filesystem (ENOTSUP) -> Drive Open refuses cleanly!
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1OpenAtomicFile01".into(),
                name: "open_atomic_race.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha_ext.clone()),
                conflict: false,
                conflict_message: None,
            },
        )?;
        storage::inject_atomic_exchange_unsupported_fault(nb_path.clone());
        let err_unsup = finalize_open_drive_download_in(
            &runtime_root,
            &recovery_root,
            &nb_path,
            &staged_path,
            "1OpenAtomicFile01",
            DriveFileMeta {
                id: "1OpenAtomicFile01".into(),
                name: "open_atomic_race.ipynb".into(),
                head_revision_id: Some("rev-2".into()),
                ..DriveFileMeta::default()
            },
        )
        .expect_err("Drive Open must refuse replacement on unsupported filesystem");
        assert!(
            format!("{err_unsup:#}").contains("atomic file exchange"),
            "unexpected error: {err_unsup:#}"
        );
        let (on_disk_after, sha_after) = storage::read_notebook(&nb_path)?;
        assert_eq!(sha_after, sha_ext);
        assert_eq!(on_disk_after.cells[0].source, "x = 'open-external-atomic'");
        Ok(())
    }

    #[test]
    fn sync_notebook_pull_uses_atomic_exchange_and_preserves_concurrent_external_edit() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let real_py = crate::client::resolve_python(None, dir.path())?;
        let nb_path = storage::absolute(&dir.path().join("public_sync_pull.ipynb"))?;
        let mut initial = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'initial-synced'".into())],
            ..storage::Notebook::default()
        };
        let initial_sha = storage::write_notebook(&nb_path, &mut initial)?;
        save_manifest(
            &nb_path,
            &DriveSyncManifest {
                file_id: "1SyncPullAtomic01".into(),
                name: "public_sync_pull.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: Some("2026-12-31T00:00:00Z".into()),
                last_synced_at: Some("2026-12-31T00:00:00Z".into()),
                last_synced_sha256: Some(initial_sha),
                conflict: false,
                conflict_message: None,
            },
        )?;

        let remote_fixture = dir.path().join("remote_sync.ipynb");
        let mut remote_nb = storage::Notebook {
            cells: vec![storage::StoredCell::new("x = 'remote-v2'".into())],
            ..storage::Notebook::default()
        };
        storage::write_notebook(&remote_fixture, &mut remote_nb)?;

        let mock_py_script = dir.path().join("mock_sync_pull.py");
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
        let mock_py = dir.path().join("mock_sync_pull");
        fs::write(
            &mock_py,
            format!(
                "#!/bin/sh\nexec \"{}\" -u \"{}\"\n",
                real_py.display(),
                mock_py_script.display()
            ),
        )?;
        fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o700))?;

        // 1. Existing local file: an external save arrives RIGHT AFTER manifest-locked verification
        //    and right before replacement. Public `sync_notebook(..., false, true)` MUST catch it
        //    via atomic exchange, return a FileChanged conflict, and preserve the external edit!
        let nb_for_hook = nb_path.clone();
        set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let mut ext = storage::Notebook {
                cells: vec![storage::StoredCell::new("x = 'external-save-race'".into())],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_for_hook, &mut ext).unwrap();
        });
        let err = sync_notebook(Some(&mock_py), &nb_path, false, true)
            .expect_err("public sync_notebook pull must reject concurrent external edit");
        assert_eq!(
            err.downcast_ref::<crate::protocol::SessionRefusal>()
                .expect("expected SessionRefusal")
                .cause,
            Some(crate::protocol::ErrorCause::FileChanged),
            "expected FileChanged refusal, got: {err:#}"
        );
        let (preserved, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(preserved.cells[0].source, "x = 'external-save-race'");
        assert_eq!(
            load_manifest(&nb_path)?
                .unwrap()
                .head_revision_id
                .as_deref(),
            Some("rev-1"),
            "manifest must NOT advance after conflicted sync_notebook pull"
        );

        // 2. Initially absent local file: an external file created right after verification MUST
        //    be caught via commit_exclusive (MustBeAbsent) and preserved intact!
        fs::remove_file(&nb_path)?;
        let nb_for_absent_hook = nb_path.clone();
        set_post_verify_before_replace_hook(nb_path.clone(), move || {
            let mut created = storage::Notebook {
                cells: vec![storage::StoredCell::new("x = 'created-mid-pull'".into())],
                ..storage::Notebook::default()
            };
            storage::write_notebook(&nb_for_absent_hook, &mut created).unwrap();
        });
        let err_absent = sync_notebook(Some(&mock_py), &nb_path, false, true)
            .expect_err("public sync_notebook pull must refuse overwriting newly created file");
        assert_eq!(
            err_absent
                .downcast_ref::<crate::protocol::SessionRefusal>()
                .expect("expected SessionRefusal")
                .cause,
            Some(crate::protocol::ErrorCause::FileChanged)
        );
        let (created_on_disk, _) = storage::read_notebook(&nb_path)?;
        assert_eq!(created_on_disk.cells[0].source, "x = 'created-mid-pull'");

        // 3. Unverifiable destination (directory instead of regular file) -> refused before pull!
        fs::remove_file(&nb_path)?;
        fs::create_dir(&nb_path)?;
        assert!(
            sync_notebook(Some(&mock_py), &nb_path, false, true).is_err(),
            "public sync_notebook pull must refuse when initial destination cannot be verified"
        );
        assert!(nb_path.is_dir());
        Ok(())
    }
}
