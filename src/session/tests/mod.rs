//! Session orchestration test suite split by domain with shared fixtures.

use super::*;
use crate::client;

mod checkpoints;
mod colab_switch;
mod core;
mod drive;
mod fake_worker;
mod reviews;
mod undo;
mod worker_rpc;

use fake_worker::{FakeWorker, FakeWorkerResponder, test_python};

pub(in crate::session) fn dummy_session(root: &Path) -> Session {
    let (tx, _rx) = mpsc::channel();
    dummy_session_with(root, None, tx)
}

pub(super) fn dummy_session_with(
    root: &Path,
    path: Option<PathBuf>,
    tx: Sender<Message>,
) -> Session {
    dummy_session_with_overrides(root, path, None, None, tx)
}

pub(super) fn dummy_session_with_overrides(
    root: &Path,
    path: Option<PathBuf>,
    connections_path: Option<PathBuf>,
    schema_cache_dir: Option<PathBuf>,
    tx: Sender<Message>,
) -> Session {
    let config = Config {
        id: "0123456789abcdef0123456789abcdef".into(),
        root: root.to_path_buf(),
        path,
        lifetime: Lifetime::Headless,
        explicit_python: None,
        python: PathBuf::new(),
        cwd: root.to_path_buf(),
        state_dir: Some(root.to_path_buf()),
        connections_path,
        schema_cache_dir,
    };
    let mut session = Session::load(config, tx).expect("load dummy session");
    session.recovery.path = root.join("recovery.json");
    session
}

pub(super) fn branch_dir(session: &Session) -> PathBuf {
    session
        .branch
        .data()
        .parent()
        .expect("branch family dir")
        .to_path_buf()
}

pub(super) fn send_request(session: &mut Session, request: Request, actor: &str) -> Reply {
    send_request_with_deadline(session, request, actor, None)
}

pub(super) fn send_request_with_deadline(
    session: &mut Session,
    request: Request,
    actor: &str,
    deadline: Option<Instant>,
) -> Reply {
    let (resp_tx, resp_rx) = mpsc::sync_channel(1);
    let (sent_tx, sent_rx) = mpsc::channel();
    let _ = sent_tx.send(());
    session.handle_request_message_with_deadline(
        Envelope {
            version: 1,
            actor: actor.into(),
            request,
        },
        resp_tx,
        sent_rx,
        deadline,
    );
    resp_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("session reply")
}

pub(super) fn install_worker(session: &mut Session, worker: Worker) {
    session.install_worker_with_deadline(worker, None);
}

pub(super) fn colab_backend(runtime: &str) -> crate::colab::KernelBackend {
    crate::colab::KernelBackend::Colab {
        runtime_name: crate::colab::normalize_runtime_name(runtime),
        variant: "VARIANT_GPU".into(),
        accelerator: "T4".into(),
        shape: "SHAPE_STANDARD".into(),
        label: "Colab · T4".into(),
        kernel_id: Some("k-test".into()),
    }
}

pub(super) fn seed_colab_checkpoint(
    session: &mut Session,
    cp_id: &str,
    runtime: &str,
    downloaded: bool,
    pending_op: Option<Value>,
) -> (PathBuf, PathBuf) {
    let dir = branch_dir(session);
    let family_path = dir.join("family.json");
    let frozen_path = dir.join(format!("{cp_id}.tb"));
    let mut frozen = session.notebook.clone();
    let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
    let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
    let cell_id = session
        .notebook
        .cells
        .first()
        .map(|c| c.id.clone())
        .unwrap_or_else(|| "cell-0".into());
    let mut point = serde_json::json!({
        "info": {
            "id": cp_id,
            "branch": branch_id,
            "cell": cell_id,
            "run": "run-1",
            "created_ms": 1,
            "names": ["x"],
            "size_bytes": 64,
            "pinned": false,
            "available": true,
            "location": "Colab · T4",
            "downloaded": downloaded,
            "colab": true
        },
        "manifest": "c".repeat(64),
        "context_hash": ctx_hash,
        "parent_hash": "b".repeat(64),
        "backend": colab_backend(runtime),
        "python": "/usr/bin/python3"
    });
    if let Some(op) = pending_op {
        point["pending_op"] = op;
    }
    raw_family["points"].as_array_mut().unwrap().push(point);
    storage::write_json(&family_path, &raw_family).unwrap();
    (family_path, frozen_path)
}

pub(super) fn seed_drive_notebook(
    dir: &Path,
    filename: &str,
    cells: Vec<StoredCell>,
    file_id: &str,
) -> (PathBuf, String) {
    let nb_path = storage::absolute(&dir.join(filename)).unwrap();
    let mut nb = Notebook {
        cells,
        ..Notebook::default()
    };
    let sha = storage::write_notebook(&nb_path, &mut nb).unwrap();
    crate::drive::save_manifest(
        &nb_path,
        &crate::drive::DriveSyncManifest {
            file_id: file_id.into(),
            name: filename.into(),
            web_view_link: Some(format!("https://colab.research.google.com/drive/{file_id}")),
            head_revision_id: Some("rev-1".into()),
            remote_modified_time: None,
            last_synced_at: None,
            last_synced_sha256: Some(sha.clone()),
            conflict: false,
            conflict_message: None,
        },
    )
    .unwrap();
    (nb_path, sha)
}

pub(super) fn drive_pull_async(
    session: &mut Session,
    path: &Path,
    discard_local: bool,
    staged: Result<crate::drive::StagedDrivePull>,
    actor: &str,
    op_id: Option<String>,
) -> Reply {
    let (rtx, rrx) = mpsc::sync_channel(1);
    session.exclusive_op = ExclusiveOp::DriveSync {
        operation_id: op_id,
    };
    session.on_async(AsyncResult::DrivePull {
        actor: actor.into(),
        path: path.to_path_buf(),
        discard_local,
        expected_revision: session.revision,
        expected_file_hash: session.file_hash.clone(),
        expected_draft_generation: session.presence.draft_generation,
        result: staged,
        respond: rtx,
    });
    rrx.recv().expect("drive pull reply")
}

pub(super) fn write_verified_checkpoint_dir(
    dir: &Path,
    checkpoint_id: &str,
    payload: &[u8],
) -> (String, u64) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("0.json"), payload).unwrap();
    let item_sha = storage::digest(payload);
    let manifest_json = serde_json::json!({
        "version": 1,
        "checkpoint_id": checkpoint_id,
        "environment": {"runtime": "colab", "python": "3.12.0", "packages": {}},
        "items": [{
            "name": "x",
            "kind": "python",
            "format": "json",
            "file": "0.json",
            "size_bytes": payload.len(),
            "sha256": item_sha,
            "layout_sha256": "a".repeat(64)
        }],
        "size_bytes": payload.len()
    });
    let manifest_bytes = serde_json::to_vec(&manifest_json).unwrap();
    let manifest_sha = storage::digest(&manifest_bytes);
    fs::write(dir.join("manifest.json"), &manifest_bytes).unwrap();
    (manifest_sha, payload.len() as u64)
}
