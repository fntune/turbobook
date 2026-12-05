//! Google Drive `.ipynb` URL parsing, shadow-cache management, and conflict-checked sync.

use crate::{colab, storage};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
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

pub fn load_manifest(local_path: &Path) -> Result<Option<DriveSyncManifest>> {
    let Some(path) = manifest_path_for(local_path) else {
        return Ok(None);
    };
    storage::read_optional(&path)
}

pub fn save_manifest(local_path: &Path, manifest: &DriveSyncManifest) -> Result<()> {
    let path = manifest_path_for(local_path).with_context(|| {
        format!(
            "cannot derive Drive manifest path for {}",
            local_path.display()
        )
    })?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    storage::write_json(&path, manifest)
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
        web_view_link: manifest.web_view_link.clone(),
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
    Ok(serde_json::from_value(files)?)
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
    let meta: DriveFileMeta = serde_json::from_value(
        meta_data
            .get("file")
            .cloned()
            .context("drive_get_meta missing file")?,
    )?;
    let base_dir = match dest_dir {
        Some(dir) => storage::absolute(dir)?,
        None => drive_cache_dir()?.join(&file_id),
    };
    fs::create_dir_all(&base_dir)?;
    let filename = sanitize_notebook_filename(&meta.name, &file_id);
    let local_path = base_dir.join(filename);

    let dl = colab::call_colab_api(
        python,
        "drive_download",
        json!({
            "file_id": file_id,
            "local_path": local_path.to_string_lossy(),
        }),
    )?;
    let downloaded_meta: DriveFileMeta = dl
        .get("file")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(meta);
    let sha = dl
        .get("sha256")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| fs::read(&local_path).ok().map(|b| storage::digest(&b)));
    let now = chrono::Utc::now().to_rfc3339();
    let manifest = DriveSyncManifest {
        file_id: downloaded_meta.id.clone(),
        name: downloaded_meta.name.clone(),
        web_view_link: downloaded_meta.web_view_link.clone(),
        head_revision_id: downloaded_meta.head_revision_id.clone(),
        remote_modified_time: downloaded_meta.modified_time.clone(),
        last_synced_at: Some(now),
        last_synced_sha256: sha,
        conflict: false,
        conflict_message: None,
    };
    save_manifest(&local_path, &manifest)?;
    let drive = manifest_to_meta(&manifest, &local_path, false);
    Ok(DriveOpenReport {
        file: downloaded_meta,
        local_path,
        drive,
    })
}

/// Upload a local `.ipynb` or `.tb` notebook as a new file in Google Drive and bind sync metadata.
pub fn push_local_notebook(
    python: Option<&Path>,
    local_path: &Path,
    name: Option<&str>,
    folder_id: Option<&str>,
) -> Result<DriveOpenReport> {
    let abs_path = storage::absolute(local_path)?;
    let (upload_path, _temp_guard) = prepare_ipynb_for_upload(&abs_path)?;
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
            "local_path": upload_path.to_string_lossy(),
            "name": upload_name,
            "folder_id": folder_id,
        }),
    )?;
    let created: DriveFileMeta = serde_json::from_value(
        res.get("file")
            .cloned()
            .context("drive_create missing file")?,
    )?;
    let local_sha = fs::read(&abs_path).ok().map(|b| storage::digest(&b));
    let now = chrono::Utc::now().to_rfc3339();
    let manifest = DriveSyncManifest {
        file_id: created.id.clone(),
        name: created.name.clone(),
        web_view_link: created.web_view_link.clone(),
        head_revision_id: created.head_revision_id.clone(),
        remote_modified_time: created.modified_time.clone(),
        last_synced_at: Some(now),
        last_synced_sha256: local_sha,
        conflict: false,
        conflict_message: None,
    };
    save_manifest(&abs_path, &manifest)?;
    let drive = manifest_to_meta(&manifest, &abs_path, false);
    Ok(DriveOpenReport {
        file: created,
        local_path: abs_path,
        drive,
    })
}

/// Push local changes to Google Drive (with conflict checking) or pull remote changes from Drive.
pub fn sync_notebook(
    python: Option<&Path>,
    local_path: &Path,
    force: bool,
    pull: bool,
) -> Result<DriveSyncOutcome> {
    let abs_path = storage::absolute(local_path)?;
    let mut manifest = load_manifest(&abs_path)?.with_context(|| {
        format!(
            "{} is not linked to Google Drive (use `turbobook drive push` first)",
            abs_path.display()
        )
    })?;

    if pull {
        let dl_target = if storage::is_ipynb_path(&abs_path) {
            abs_path.clone()
        } else {
            let tmp = tempfile::NamedTempFile::new()?;
            tmp.into_temp_path().keep()?
        };
        let dl = colab::call_colab_api(
            python,
            "drive_download",
            json!({
                "file_id": manifest.file_id,
                "local_path": dl_target.to_string_lossy(),
            }),
        )?;
        if !storage::is_ipynb_path(&abs_path) {
            // Convert pulled .ipynb back into the local .tb file atomically.
            let (mut nb, _) = storage::read_notebook(&dl_target)?;
            storage::write_notebook(&abs_path, &mut nb)?;
            let _ = fs::remove_file(&dl_target);
        }
        let remote: DriveFileMeta = serde_json::from_value(
            dl.get("file")
                .cloned()
                .context("drive_download missing file")?,
        )?;
        let local_sha = fs::read(&abs_path).ok().map(|b| storage::digest(&b));
        manifest.name = remote.name.clone();
        manifest.web_view_link = remote.web_view_link.clone();
        manifest.head_revision_id = remote.head_revision_id.clone();
        manifest.remote_modified_time = remote.modified_time.clone();
        manifest.last_synced_at = Some(chrono::Utc::now().to_rfc3339());
        manifest.last_synced_sha256 = local_sha;
        manifest.conflict = false;
        manifest.conflict_message = None;
        save_manifest(&abs_path, &manifest)?;
        let drive = manifest_to_meta(&manifest, &abs_path, false);
        return Ok(DriveSyncOutcome {
            action: "pulled".into(),
            conflict: false,
            local_path: abs_path,
            drive,
            remote: Some(remote),
        });
    }

    let (upload_path, _temp_guard) = prepare_ipynb_for_upload(&abs_path)?;
    let res = colab::call_colab_api(
        python,
        "drive_upload_update",
        json!({
            "file_id": manifest.file_id,
            "local_path": upload_path.to_string_lossy(),
            "expected_revision_id": manifest.head_revision_id,
            "expected_modified_time": manifest.remote_modified_time,
            "force": force,
        }),
    )?;

    if res.get("conflict").and_then(|v| v.as_bool()) == Some(true) {
        let remote: Option<DriveFileMeta> = res
            .get("remote")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok());
        manifest.conflict = true;
        manifest.conflict_message = Some(
            "Remote Google Drive notebook changed since last sync. Pull remote changes or force push to overwrite."
                .into(),
        );
        save_manifest(&abs_path, &manifest)?;
        let drive = manifest_to_meta(&manifest, &abs_path, true);
        return Ok(DriveSyncOutcome {
            action: "conflict".into(),
            conflict: true,
            local_path: abs_path,
            drive,
            remote,
        });
    }

    let updated: DriveFileMeta = serde_json::from_value(
        res.get("file")
            .cloned()
            .context("drive_upload_update missing file")?,
    )?;
    let local_sha = fs::read(&abs_path).ok().map(|b| storage::digest(&b));
    manifest.name = updated.name.clone();
    manifest.web_view_link = updated.web_view_link.clone();
    manifest.head_revision_id = updated.head_revision_id.clone();
    manifest.remote_modified_time = updated.modified_time.clone();
    manifest.last_synced_at = Some(chrono::Utc::now().to_rfc3339());
    manifest.last_synced_sha256 = local_sha;
    manifest.conflict = false;
    manifest.conflict_message = None;
    save_manifest(&abs_path, &manifest)?;
    let drive = manifest_to_meta(&manifest, &abs_path, false);
    Ok(DriveSyncOutcome {
        action: "pushed".into(),
        conflict: false,
        local_path: abs_path,
        drive,
        remote: Some(updated),
    })
}

fn prepare_ipynb_for_upload(
    local_path: &Path,
) -> Result<(PathBuf, Option<tempfile::NamedTempFile>)> {
    if !local_path.is_file() {
        bail!("notebook file does not exist: {}", local_path.display());
    }
    if storage::is_ipynb_path(local_path) {
        return Ok((local_path.to_owned(), None));
    }
    let (notebook, _) = storage::read_notebook(local_path)?;
    let bytes = crate::ipynb::build_ipynb_bytes(&notebook)?;
    let mut tmp = tempfile::Builder::new()
        .prefix("turbobook-drive-")
        .suffix(".ipynb")
        .tempfile()?;
    std::io::Write::write_all(&mut tmp, &bytes)?;
    tmp.as_file().sync_all()?;
    let path = tmp.path().to_owned();
    Ok((path, Some(tmp)))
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
}
