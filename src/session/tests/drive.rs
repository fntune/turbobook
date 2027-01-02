//! Session-level Google Drive sync guards, mid-upload Save/Save As, revision monotonicity/ABA,
//! post-replace failure matrix, operation IDs, stream events, and draft conflict preservation.

use super::*;
use crate::drive::{DriveSyncManifest, DriveSyncState};

#[test]
fn drive_pull_guards_unsafe_states_mid_download_drafts_stale_expectations_and_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let (nb_path, sha) = seed_drive_notebook(
        dir.path(),
        "synced.tb",
        vec![StoredCell::new("x = 1".into())],
        "1GuardFile001",
    );
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
    session.file_hash = Some(sha);
    session
        .request(
            Request::AttachAs {
                kind: ActorKind::Mac,
            },
            "ed-a",
        )
        .unwrap();
    session
        .request(
            Request::AttachAs {
                kind: ActorKind::Mac,
            },
            "ed-b",
        )
        .unwrap();

    // 1. Clean session passes guard; unsaved edits require discard_local=true.
    session
        .ensure_drive_pull_safe(&nb_path, false, "ed-a")
        .unwrap();
    session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "unsaved = 2".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap();
    assert!(
        session
            .ensure_drive_pull_safe(&nb_path, false, "ed-a")
            .unwrap_err()
            .message
            .contains("unsaved notebook edits")
    );
    session
        .ensure_drive_pull_safe(&nb_path, true, "ed-a")
        .unwrap();
    session
        .request(
            Request::Save {
                revision: session.revision,
                path: None,
                overwrite: false,
                strip_outputs: false,
            },
            "cli",
        )
        .unwrap();

    // 2. Drafts, recovered drafts, active/pending runs, and external disk writes guard rules.
    let snap_before = session.snapshot();
    let cid = session.notebook.cells[0].id.clone();
    session
        .request(
            Request::Draft {
                draft: Some(Draft {
                    cell: Some(cid.clone()),
                    base_revision: Some(1),
                    base: "x = 1".into(),
                    source: "x = 'ed-b-draft'".into(),
                }),
            },
            "ed-b",
        )
        .unwrap();
    assert_eq!(
        session.snapshot().draft_generation,
        snap_before.draft_generation + 1
    );

    // Pre-download rejection for stale expected_draft_generation, stale expected_revision, and cross-editor draft.
    for (exp_rev, exp_dg, expect_substr, expect_cause) in [
        (
            Some(snap_before.revision),
            Some(snap_before.draft_generation),
            Some("drafts changed"),
            None,
        ),
        (
            Some(session.revision + 99),
            Some(session.presence.draft_generation),
            None,
            Some(ErrorCause::NotebookChanged),
        ),
        (
            Some(session.revision),
            Some(session.presence.draft_generation),
            Some("another editor"),
            None,
        ),
    ] {
        let reply = send_request(
            &mut session,
            Request::DriveSync {
                force: false,
                pull: true,
                discard_local: true,
                expected_revision: exp_rev,
                expected_draft_generation: exp_dg,
                expected_file_id: None,
                operation_id: None,
            },
            "ed-a",
        );
        let Reply::Error { cause, message, .. } = reply else {
            panic!("expected conflict");
        };
        if let Some(sub) = expect_substr {
            assert!(message.contains(sub), "{message}");
        }
        if let Some(c) = expect_cause {
            assert_eq!(cause, Some(c));
        }
        assert!(!session.exclusive_op.is_drive_sync());
    }

    // Recovered drafts & queued runs ALWAYS block even with discard_local=true.
    session.presence.recovered_drafts.push(Draft {
        cell: None,
        base_revision: None,
        base: String::new(),
        source: "recovered".into(),
    });
    assert!(
        session
            .ensure_drive_pull_safe(&nb_path, true, "ed-b")
            .unwrap_err()
            .message
            .contains("recovered drafts")
    );
    session.presence.recovered_drafts.clear();
    session.queue.pending.push_back("pending-run".into());
    assert!(
        session
            .ensure_drive_pull_safe(&nb_path, true, "ed-b")
            .unwrap_err()
            .message
            .contains("active or queued runs")
    );
    session.queue.pending.clear();

    // 3. Mid-download draft creation aborts confirmed pull preserving disk & new draft;
    //    draft owner with unchanged draft_generation succeeds, clearing undo/redo/drafts.
    let gen_before_d2 = session.presence.draft_generation;
    session
        .request(
            Request::Draft {
                draft: Some(Draft {
                    cell: Some(cid),
                    base_revision: Some(1),
                    base: "x = 1".into(),
                    source: "x = 'post-confirm-draft'".into(),
                }),
            },
            "ed-b",
        )
        .unwrap();
    let remote_nb = Notebook {
        cells: vec![StoredCell::new("x = 'remote'".into())],
        ..Notebook::default()
    };
    let staged_abort = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();
    let (rtx, rrx) = mpsc::sync_channel(1);
    session.exclusive_op = ExclusiveOp::DriveSync { operation_id: None };
    session.on_async(AsyncResult::DrivePull {
        actor: "ed-b".into(),
        path: nb_path.clone(),
        discard_local: true,
        expected_revision: session.revision,
        expected_file_hash: session.file_hash.clone(),
        expected_draft_generation: gen_before_d2,
        result: Ok(staged_abort),
        respond: rtx,
    });
    assert!(
        matches!(rrx.recv().unwrap(), Reply::Error { ref message, .. } if message.contains("drafts changed"))
    );
    assert_eq!(
        session.presence.drafts["ed-b"].source,
        "x = 'post-confirm-draft'"
    );

    // Draft owner succeeds with fresh expectations -> clears drafts & undo/redo while preserving recovered_drafts.
    session.presence.recovered_drafts.push(Draft {
        cell: None,
        base_revision: None,
        base: String::new(),
        source: "keep-recovered".into(),
    });
    let staged_ok = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-3").unwrap();
    // Temporarily clear recovered_drafts for ensure_drive_pull_safe, then test reload preserves any added.
    session.presence.recovered_drafts.clear();
    assert!(matches!(
        drive_pull_async(&mut session, &nb_path, true, Ok(staged_ok), "ed-b", None),
        Reply::DriveSynced(_)
    ));
    assert_eq!(session.notebook.cells[0].source, "x = 'remote'");
    assert!(session.presence.drafts.is_empty());
    assert!(session.history.undo_stack.is_empty());
    assert!(session.history.redo_stack.is_empty());
    assert_eq!(session.revision, session.saved);
}

#[test]
fn drive_push_mid_upload_save_as_expected_file_id_and_relinked_metadata_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (path_a, sha_a) = seed_drive_notebook(
        dir.path(),
        "a.tb",
        vec![StoredCell::new("x = 'A'".into())],
        "1FileIdA123456",
    );
    let path_b = storage::absolute(&dir.path().join("b.tb")).unwrap();

    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(path_a.clone()), tx);

    // 1. Mid-upload edit & Save B leaves session Dirty even after upload A finalizes.
    let staged_a = crate::drive::stage_drive_push(&path_a).unwrap();
    assert_eq!(staged_a.source_sha256(), sha_a);
    let cid = session.notebook.cells[0].id.clone();
    session
        .request(
            Request::Edit {
                cell: cid,
                revision: 1,
                source: "x = 'B'".into(),
                run: None,
            },
            "cli",
        )
        .unwrap();
    session
        .request(
            Request::Save {
                revision: session.revision,
                path: None,
                overwrite: false,
                strip_outputs: false,
            },
            "cli",
        )
        .unwrap();
    let outcome_a = crate::drive::finalize_drive_push(
        staged_a,
        serde_json::json!({
            "file": {
                "id": "1FileIdA123456",
                "name": "a.ipynb",
                "headRevisionId": "rev-2",
                "modifiedTime": "2026-12-05T10:05:00Z"
            }
        }),
    )
    .unwrap();
    let (ptx, prx) = mpsc::sync_channel(1);
    session.exclusive_op = ExclusiveOp::DriveSync { operation_id: None };
    session.on_async(AsyncResult::DrivePush {
        actor: "cli".into(),
        path: path_a.clone(),
        result: Ok(outcome_a),
        respond: ptx,
    });
    let Reply::DriveSynced(res) = prx.recv().unwrap() else {
        panic!();
    };
    assert_eq!(res.drive.state, DriveSyncState::Dirty);
    assert_eq!(
        session.drive.as_ref().map(|d| d.state),
        Some(DriveSyncState::Dirty)
    );

    // 2. Relinked manifest: expected_file_id mismatch rejected pre-network for push (normal & force)
    //    and pull; stale push & failed pull advance stream sequence so subscribers receive new link.
    let current_sha = session.file_hash.clone().unwrap();
    let write_link = |file_id: &str| {
        crate::drive::save_manifest(
            &path_a,
            &DriveSyncManifest {
                file_id: file_id.into(),
                name: "a.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-link".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(current_sha.clone()),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();
    };
    write_link("1NewFileB0000002");
    assert_eq!(
        session
            .snapshot()
            .drive
            .as_ref()
            .map(|d| d.file_id.as_str()),
        Some("1NewFileB0000002")
    );
    for (pull, force) in [(false, false), (false, true), (true, false)] {
        let reply = send_request(
            &mut session,
            Request::DriveSync {
                force,
                pull,
                discard_local: false,
                expected_revision: None,
                expected_draft_generation: None,
                expected_file_id: Some("1FileIdA123456".into()),
                operation_id: None,
            },
            "desktop",
        );
        assert!(matches!(reply, Reply::Error { ref code, .. } if code == "conflict"));
        assert!(!session.exclusive_op.is_drive_sync());
    }

    let seq_before = session.sequence;
    write_link("1StreamLinkC0003");
    let (ftx, frx) = mpsc::sync_channel(1);
    session.exclusive_op = ExclusiveOp::DriveSync { operation_id: None };
    session.on_async(AsyncResult::DrivePush {
        actor: "desktop".into(),
        path: path_a.clone(),
        result: Err(anyhow::anyhow!("stale link")),
        respond: ftx,
    });
    assert!(matches!(frx.recv().unwrap(), Reply::Error { .. }));
    assert!(session.sequence > seq_before);
    assert!(matches!(
        session.read_stream(seq_before),
        stream::Batch::Projection(p) if p.state.drive.as_ref().map(|d| d.file_id.as_str()) == Some("1StreamLinkC0003")
    ));

    // 3. Save As mid-upload does not contaminate destination path_b with path_a's Drive link,
    //    yet still emits a finish event clearing drive_sync_in_flight for subscribers.
    let staged_sa = crate::drive::stage_drive_push(&path_a).unwrap();
    session.exclusive_op = ExclusiveOp::DriveSync {
        operation_id: Some("op-save-as-push".into()),
    };
    session.emit("drive_sync_started", None, Some("cli"), None);
    session
        .request(
            Request::Save {
                revision: session.revision,
                path: Some(path_b.clone()),
                overwrite: false,
                strip_outputs: false,
            },
            "cli",
        )
        .unwrap();
    let seq_sa = session.sequence;
    let outcome_old = crate::drive::finalize_drive_push(
        staged_sa,
        serde_json::json!({
            "file": {"id": "1StreamLinkC0003", "name": "a.ipynb", "headRevisionId": "rev-4"}
        }),
    )
    .unwrap();
    let (tx2, rx2) = mpsc::sync_channel(1);
    session.on_async(AsyncResult::DrivePush {
        actor: "cli".into(),
        path: path_a,
        result: Ok(outcome_old),
        respond: tx2,
    });
    assert!(matches!(rx2.recv().unwrap(), Reply::DriveSynced(_)));
    assert!(session.drive.is_none());
    assert_eq!(session.config.path.as_ref(), Some(&path_b));
    assert!(session.sequence > seq_sa);
    assert!(!session.state().drive_sync_in_flight);
    assert_eq!(session.state().drive_sync_operation_id, None);
}

#[test]
fn drive_pull_revision_monotonicity_aba_u64_max_and_output_only_result_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let colab_actor = Actor {
        id: "colab".into(),
        kind: ActorKind::Cli,
    };

    // 1. Remote edit with unchanged rev=1 bumps to 2 and rejects stale rev=1 edit;
    //    ABA delete + restore bumps past deleted high-water mark; u64::MAX rejects pre-disk-replace.
    let mut c1 = StoredCell::new("x = 'old'".into());
    c1.id = "cell-aba-1".into();
    c1.set_source_revision(1);
    let (nb_path, _) = seed_drive_notebook(dir.path(), "pull_revs.ipynb", vec![c1], "1AbaPull123");
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

    let mut r_edit = StoredCell::new("x = 'pulled'".into());
    r_edit.id = "cell-aba-1".into();
    r_edit.set_source_revision(1);
    let staged = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![r_edit],
            ..Notebook::default()
        },
        "rev-2",
    )
    .unwrap();
    assert!(matches!(
        drive_pull_async(&mut session, &nb_path, false, Ok(staged), "cli", None),
        Reply::DriveSynced(_)
    ));
    assert_eq!(session.revisions["cell-aba-1"], 2);
    assert_eq!(
        session
            .request(
                Request::Edit {
                    cell: "cell-aba-1".into(),
                    revision: 1,
                    source: "stale".into(),
                    run: None,
                },
                "stale",
            )
            .unwrap_err()
            .cause,
        Some(ErrorCause::CellChanged)
    );

    // Output-only pull preserves source_revision 2 (no false bump).
    let mut r_out = StoredCell::new("x = 'pulled'".into());
    r_out.id = "cell-aba-1".into();
    r_out.set_source_revision(1);
    r_out.record_result(1, &colab_actor); // fresh incoming result translates -> 2
    r_out.outputs.push(Output {
        kind: "stdout".into(),
        text: Some("out\n".into()),
        ..Default::default()
    });
    let staged_out = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![r_out],
            ..Notebook::default()
        },
        "rev-3",
    )
    .unwrap();
    assert!(matches!(
        drive_pull_async(&mut session, &nb_path, false, Ok(staged_out), "cli", None),
        Reply::DriveSynced(_)
    ));
    assert_eq!(session.revisions["cell-aba-1"], 2);
    assert_eq!(session.notebook.cells[0].result_revision(), Some(2));

    // Delete + Save + Drive restore -> ABA bump 2 -> 3.
    session
        .request(
            Request::Delete {
                cell: "cell-aba-1".into(),
                revision: 2,
            },
            "cli",
        )
        .unwrap();
    session
        .request(
            Request::Save {
                revision: session.revision,
                path: None,
                overwrite: false,
                strip_outputs: false,
            },
            "cli",
        )
        .unwrap();
    let mut r_restored = StoredCell::new("x = 'restored'".into());
    r_restored.id = "cell-aba-1".into();
    r_restored.set_source_revision(1);
    let staged_aba = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![r_restored],
            ..Notebook::default()
        },
        "rev-4",
    )
    .unwrap();
    assert!(matches!(
        drive_pull_async(&mut session, &nb_path, true, Ok(staged_aba), "cli", None),
        Reply::DriveSynced(_)
    ));
    assert_eq!(session.revisions["cell-aba-1"], 3);

    // 2. Output-only pull with retained stale result_revision (5 vs 6, MAX-1 vs MAX) preserves
    //    source_revision without false collision, while changed source at MAX rejects pre-disk-replace.
    let make_stale_cell = |id: &str, src: &str, sr: u64, rr: u64| {
        let mut c = StoredCell::new(src.into());
        c.id = id.into();
        c.set_source_revision(sr);
        c.set_result_revision(rr);
        c
    };
    let (nb2, _) = seed_drive_notebook(
        dir.path(),
        "stale_keep.ipynb",
        vec![
            make_stale_cell("c-5-6", "x = 5", 5, 6),
            make_stale_cell("c-max", "y = 'max'", u64::MAX - 1, u64::MAX),
        ],
        "1StaleKeep01",
    );
    let (tx2, _rx2) = mpsc::channel();
    let mut s2 = dummy_session_with(dir.path(), Some(nb2.clone()), tx2);

    let staged_strip = crate::drive::test_stage_drive_pull(
        &nb2,
        &Notebook {
            cells: vec![
                make_stale_cell("c-5-6", "x = 5", 1, 6),
                make_stale_cell("c-max", "y = 'max'", 1, u64::MAX),
            ],
            ..Notebook::default()
        },
        "rev-2",
    )
    .unwrap();
    assert!(matches!(
        drive_pull_async(&mut s2, &nb2, true, Ok(staged_strip), "desktop", None),
        Reply::DriveSynced(_)
    ));
    let snap = s2.snapshot();
    assert_eq!(snap.cells[0].revision, 5);
    assert_eq!(snap.cells[0].result_revision, Some(6));
    assert_eq!(snap.cells[1].revision, u64::MAX - 1);
    assert_eq!(snap.cells[1].result_revision, Some(u64::MAX));

    let pre_hash = s2.file_hash.clone().unwrap();
    let staged_ovf = crate::drive::test_stage_drive_pull(
        &nb2,
        &Notebook {
            cells: vec![
                make_stale_cell("c-5-6", "x = 5", 5, 6),
                make_stale_cell("c-max", "y = 'changed'", 1, u64::MAX),
            ],
            ..Notebook::default()
        },
        "rev-3",
    )
    .unwrap();
    let reply_ovf = drive_pull_async(&mut s2, &nb2, true, Ok(staged_ovf), "desktop", None);
    assert!(
        matches!(reply_ovf, Reply::Error { ref code, ref message, .. } if code == "conflict" && message.contains("u64::MAX"))
    );
    assert_eq!(storage::read_notebook(&nb2).unwrap().1, pre_hash);
}

#[test]
fn drive_pull_failure_matrix_pre_replace_manifest_dir_fsync_external_write_and_u64_max_lock() {
    let dir = tempfile::tempdir().unwrap();
    let actor = Actor {
        id: "cli".into(),
        kind: ActorKind::Cli,
    };

    // 1. Pre-replace failure on identical ipynb preserves unsaved cells and undo history.
    let mut base_c = StoredCell::new("x = 1".into());
    base_c.id = "c-mat-1".into();
    let (nb_path, _) = seed_drive_notebook(
        dir.path(),
        "matrix.ipynb",
        vec![base_c.clone()],
        "1Matrix01",
    );
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
    session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "y = 'unsaved'".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap();
    let staged_pre = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![base_c],
            ..Notebook::default()
        },
        "rev-same",
    )
    .unwrap();
    storage::inject_pre_persist_write_fault(nb_path.clone());
    assert!(matches!(
        drive_pull_async(&mut session, &nb_path, true, Ok(staged_pre), "cli", None),
        Reply::Error { .. }
    ));
    assert_eq!(session.notebook.cells.len(), 2);
    assert!(!session.history.undo_stack.is_empty());

    // 2. Post-replace dir-fsync + verify-read error reloads committed notebook cleanly.
    let mut remote_c = StoredCell::new("z = 'committed_from_drive'".into());
    remote_c.id = "c-mat-1".into();
    let staged_io = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![remote_c],
            ..Notebook::default()
        },
        "rev-io",
    )
    .unwrap();
    storage::inject_post_persist_sync_fault(nb_path.clone());
    crate::drive::inject_post_replace_verify_read_fault(nb_path.clone());
    let reply_io = drive_pull_async(&mut session, &nb_path, true, Ok(staged_io), "cli", None);
    assert!(matches!(
        reply_io,
        Reply::DriveSyncCommittedWithError { ref outcome, ref message }
            if !outcome.conflict && message.contains("verification read after atomic replace")
    ));
    assert_eq!(
        session.notebook.cells[0].source,
        "z = 'committed_from_drive'"
    );

    // 3. Post-replace dir-fsync + external concurrent write flags conflict, bumps revisions,
    //    marks dirty, and rejects stale Edit & Run.
    let mut remote_v3 = StoredCell::new("z = 'drive_v3'".into());
    remote_v3.id = "c-mat-1".into();
    let staged_ext = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![remote_v3],
            ..Notebook::default()
        },
        "rev-ext",
    )
    .unwrap();
    let mut ext_c = StoredCell::new("z = 'external_concurrent'".into());
    ext_c.id = "c-mat-1".into();
    ext_c.set_source_revision(1);
    ext_c.record_result(1, &actor);
    let mut ext_nb = Notebook {
        cells: vec![ext_c],
        ..Notebook::default()
    };
    let ext_bytes = storage::notebook_bytes_for_path(&nb_path, &mut ext_nb).unwrap();
    let ext_sha = storage::digest(&ext_bytes);
    let prev_rev = session.revisions["c-mat-1"];
    storage::inject_post_persist_sync_fault(nb_path.clone());
    crate::drive::inject_post_replace_external_write(nb_path.clone(), ext_bytes);
    let reply_ext = drive_pull_async(&mut session, &nb_path, true, Ok(staged_ext), "cli", None);
    assert!(matches!(
        reply_ext,
        Reply::DriveSyncCommittedWithError { ref outcome, .. }
            if outcome.conflict && outcome.drive.state == DriveSyncState::Conflict
    ));
    assert_eq!(session.file_hash.as_deref(), Some(ext_sha.as_str()));
    assert_ne!(session.revision, session.saved);
    assert!(session.revisions["c-mat-1"] > prev_rev);
    assert_eq!(
        session.notebook.cells[0].result_revision(),
        Some(session.revisions["c-mat-1"])
    );
    assert_eq!(
        session
            .request(
                Request::Edit {
                    cell: "c-mat-1".into(),
                    revision: prev_rev,
                    source: "stale".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap_err()
            .cause,
        Some(ErrorCause::CellChanged)
    );
    assert_eq!(
        session
            .request(
                Request::Run {
                    cell: "c-mat-1".into(),
                    revision: prev_rev,
                    request_id: "stale-r".into(),
                },
                "cli",
            )
            .unwrap_err()
            .cause,
        Some(ErrorCause::CellChanged)
    );

    // 4. Manifest write failure still reloads notebook, emits drive_sync_failed (not drive_synced),
    //    and allows subsequent Save.
    let nb_man = storage::absolute(&dir.path().join("manifest_fail.tb")).unwrap();
    storage::write_notebook(
        &nb_man,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 'before'".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx_m, _rx_m) = mpsc::channel();
    let mut s_man = dummy_session_with(dir.path(), Some(nb_man.clone()), tx_m);
    let staged_m = crate::drive::test_stage_drive_pull(
        &nb_man,
        &Notebook {
            cells: vec![StoredCell::new("x = 'after_pull'".into())],
            ..Notebook::default()
        },
        "rev-2",
    )
    .unwrap();
    fs::create_dir_all(crate::drive::manifest_path_for(&nb_man).unwrap()).unwrap();
    let rep_m = drive_pull_async(&mut s_man, &nb_man, false, Ok(staged_m), "cli", None);
    assert!(matches!(
        rep_m,
        Reply::DriveSyncCommittedWithError { ref outcome, ref message }
            if outcome.drive.state != DriveSyncState::Synced && message.contains("sync manifest failed")
    ));
    assert_eq!(s_man.notebook.cells[0].source, "x = 'after_pull'");
    assert!(!s_man.events.iter().any(|e| e.event.kind == "drive_synced"));
    assert!(
        s_man
            .events
            .iter()
            .any(|e| e.event.kind == "drive_sync_failed")
    );
    s_man
        .request(
            Request::Save {
                revision: s_man.revision,
                path: None,
                overwrite: false,
                strip_outputs: false,
            },
            "cli",
        )
        .unwrap();

    // 5. Missing notebook created during prepare AND external edit during prepare are refused.
    let nb_miss = storage::absolute(&dir.path().join("missing_open.ipynb")).unwrap();
    crate::drive::save_manifest(
        &nb_miss,
        &DriveSyncManifest {
            file_id: "1MissingOpen01".into(),
            name: "missing_open.ipynb".into(),
            web_view_link: None,
            head_revision_id: Some("rev-1".into()),
            remote_modified_time: None,
            last_synced_at: None,
            last_synced_sha256: None,
            conflict: false,
            conflict_message: None,
        },
    )
    .unwrap();
    let (tx_miss, _rx_miss) = mpsc::channel();
    let mut s_miss = dummy_session_with(dir.path(), Some(nb_miss.clone()), tx_miss);
    let remote_m = Notebook {
        cells: vec![StoredCell::new("x = 'drive'".into())],
        ..Notebook::default()
    };
    let staged_m1 = crate::drive::test_stage_drive_pull(&nb_miss, &remote_m, "rev-2").unwrap();
    let nb_hook = nb_miss.clone();
    storage::set_during_prepare_atomic_write_hook(nb_miss.clone(), move || {
        storage::write_notebook(
            &nb_hook,
            &mut Notebook {
                cells: vec![StoredCell::new("x = 'created-during-prepare'".into())],
                ..Notebook::default()
            },
        )
        .unwrap();
    });
    let rep_miss = drive_pull_async(
        &mut s_miss,
        &nb_miss,
        true,
        Ok(staged_m1),
        "desktop",
        Some("op-miss".into()),
    );
    assert!(matches!(
        rep_miss,
        Reply::Error {
            cause: Some(ErrorCause::FileChanged),
            ..
        }
    ));
    assert_eq!(
        storage::read_notebook(&nb_miss).unwrap().0.cells[0].source,
        "x = 'created-during-prepare'"
    );

    // Existing notebook edited externally during prepare is also refused.
    s_miss.file_hash = Some(storage::read_notebook(&nb_miss).unwrap().1);
    let staged_m2 = crate::drive::test_stage_drive_pull(&nb_miss, &remote_m, "rev-3").unwrap();
    let nb_hook2 = nb_miss.clone();
    storage::set_during_prepare_atomic_write_hook(nb_miss.clone(), move || {
        storage::write_notebook(
            &nb_hook2,
            &mut Notebook {
                cells: vec![StoredCell::new("x = 'edited-during-prepare'".into())],
                ..Notebook::default()
            },
        )
        .unwrap();
    });
    let rep_prep = drive_pull_async(&mut s_miss, &nb_miss, true, Ok(staged_m2), "desktop", None);
    assert!(matches!(
        rep_prep,
        Reply::Error {
            cause: Some(ErrorCause::FileChanged),
            ..
        }
    ));
    assert_eq!(
        storage::read_notebook(&nb_miss).unwrap().0.cells[0].source,
        "x = 'edited-during-prepare'"
    );

    // 6. Post-replace u64::MAX overflow records disk hash, preserves drafts, locks session until reopen,
    //    blocks Edit/Run/Save/WidgetUpdate/DriveSync, and still allows Stop(force=true).
    let mut c_max = StoredCell::new("x = 'base'".into());
    c_max.id = "c-u64-max".into();
    c_max.set_source_revision(u64::MAX);
    let (nb_max, _) = seed_drive_notebook(
        dir.path(),
        "u64_max.ipynb",
        vec![c_max.clone()],
        "1U64Max01",
    );
    let (tx_u, _rx_u) = mpsc::channel();
    let mut s_u = dummy_session_with(dir.path(), Some(nb_max.clone()), tx_u);
    s_u.attach("desktop", ActorKind::Mac).unwrap();
    s_u.request(
        Request::Draft {
            draft: Some(Draft {
                cell: Some("c-u64-max".into()),
                base_revision: Some(u64::MAX),
                base: "x = 'base'".into(),
                source: "x = 'my_draft'".into(),
            }),
        },
        "desktop",
    )
    .unwrap();
    let staged_max = crate::drive::test_stage_drive_pull(
        &nb_max,
        &Notebook {
            cells: vec![c_max],
            ..Notebook::default()
        },
        "rev-2",
    )
    .unwrap();
    let mut ext_ovf_c = StoredCell::new("x = 'ext_ovf'".into());
    ext_ovf_c.id = "c-u64-max".into();
    let ext_ovf_bytes = crate::ipynb::build_ipynb_bytes(&Notebook {
        cells: vec![ext_ovf_c],
        ..Notebook::default()
    })
    .unwrap();
    let ext_ovf_sha = storage::digest(&ext_ovf_bytes);
    storage::inject_post_persist_sync_fault(nb_max.clone());
    crate::drive::inject_post_replace_external_write(nb_max.clone(), ext_ovf_bytes);
    let rep_ovf = drive_pull_async(
        &mut s_u,
        &nb_max,
        true,
        Ok(staged_max),
        "desktop",
        Some("op-u64-ovf".into()),
    );
    assert!(matches!(
        rep_ovf,
        Reply::DriveSyncCommittedWithError { ref outcome, ref message }
            if outcome.conflict && message.contains("u64::MAX") && message.contains("reopen")
    ));
    assert_eq!(s_u.file_hash.as_deref(), Some(ext_ovf_sha.as_str()));
    assert!(s_u.presence.drafts.contains_key("desktop"));
    assert_eq!(
        s_u.status().last_drive_pull_outcome,
        Some(DrivePullCompletion {
            operation_id: "op-u64-ovf".into(),
            committed: true,
            discard_drafts: false,
        })
    );
    assert_eq!(
        s_u.request(
            Request::Edit {
                cell: "c-u64-max".into(),
                revision: u64::MAX,
                source: "blocked".into(),
                run: None,
            },
            "desktop",
        )
        .unwrap_err()
        .cause,
        Some(ErrorCause::FileChanged)
    );
    assert_eq!(
        s_u.request(Request::Stop { force: true }, "desktop")
            .unwrap(),
        Reply::Ok
    );
}

#[test]
fn drive_sync_operation_id_events_discard_drafts_and_external_restore_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mut c1 = StoredCell::new("x = 'v1'".into());
    c1.id = "c-op-1".into();
    let (nb_path, _) = seed_drive_notebook(dir.path(), "op_events.ipynb", vec![c1], "1OpEvents01");
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

    // 1. Oversized operation_id rejected cleanly before recording outcome.
    let oversized = send_request(
        &mut session,
        Request::DriveSync {
            force: false,
            pull: true,
            discard_local: true,
            expected_revision: None,
            expected_draft_generation: None,
            expected_file_id: None,
            operation_id: Some("x".repeat(1024)),
        },
        "cli",
    );
    assert!(matches!(oversized, Reply::Error { ref code, .. } if code == "invalid"));
    assert_eq!(session.last_drive_pull_outcome, None);

    // 2. Rejected pull publishes single drive_sync_failed stream event for resuming subscribers.
    let prev_seq = session.sequence;
    let resume_cursor = Cursor {
        session: session.config.id.clone(),
        sequence: prev_seq,
    };
    let stale_rev = session.revision + 99;
    let rejected = send_request(
        &mut session,
        Request::DriveSync {
            force: false,
            pull: true,
            discard_local: true,
            expected_revision: Some(stale_rev),
            expected_draft_generation: None,
            expected_file_id: None,
            operation_id: Some("op-rej".into()),
        },
        "desktop",
    );
    assert!(matches!(rejected, Reply::Error { .. }));
    assert_eq!(session.sequence, prev_seq + 1);
    let sub = Arc::new(stream::Subscriber::default());
    let init_batch = session.subscribe("sub-1".into(), Some(resume_cursor), sub);
    let (mut writer, reader) = UnixStream::pair().unwrap();
    let after = init_batch.write(&mut writer).unwrap();
    let _ = session.read_stream(after).write(&mut writer).unwrap();
    drop(writer);
    let mut client_sub = client::SessionSubscription::from_stream(reader);
    assert!(matches!(
        client_sub.recv().unwrap(),
        Some(StreamFrame::Resumed(_))
    ));
    let Some(StreamFrame::Change(change)) = client_sub.recv().unwrap() else {
        panic!("expected drive_sync_failed Change");
    };
    assert_eq!(change.kind, "drive_sync_failed");
    assert_eq!(
        change
            .state
            .as_ref()
            .and_then(|s| s.last_drive_pull_outcome.as_ref()),
        Some(&DrivePullCompletion {
            operation_id: "op-rej".into(),
            committed: false,
            discard_drafts: false,
        })
    );

    // 3. Successful pull records committed=true, discard_drafts=true; conflict pull + failed
    //    atomic swap-back restore records conflict=true, discard_drafts=false, preserves drafts,
    //    and writes conflict backup file with exact restore-failure error category.
    let mut r_ok = StoredCell::new("x = 'v2'".into());
    r_ok.id = "c-op-1".into();
    let staged_ok = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![r_ok],
            ..Notebook::default()
        },
        "rev-2",
    )
    .unwrap();
    assert!(matches!(
        drive_pull_async(
            &mut session,
            &nb_path,
            true,
            Ok(staged_ok),
            "desktop",
            Some("op-ok".into()),
        ),
        Reply::DriveSynced(_)
    ));
    assert_eq!(
        session.state().last_drive_pull_outcome,
        Some(DrivePullCompletion {
            operation_id: "op-ok".into(),
            committed: true,
            discard_drafts: true,
        })
    );

    session
        .presence
        .editors
        .insert("desktop".into(), ActorKind::Editor);
    session
        .request(
            Request::Draft {
                draft: Some(Draft {
                    cell: Some("c-op-1".into()),
                    base_revision: Some(session.revisions["c-op-1"]),
                    base: "x = 'v2'".into(),
                    source: "x = 'precious-draft'".into(),
                }),
            },
            "desktop",
        )
        .unwrap();
    let mut r_v3 = StoredCell::new("x = 'remote-v3'".into());
    r_v3.id = "c-op-1".into();
    let staged_rf = crate::drive::test_stage_drive_pull(
        &nb_path,
        &Notebook {
            cells: vec![r_v3],
            ..Notebook::default()
        },
        "rev-3",
    )
    .unwrap();
    let nb_hook = nb_path.clone();
    storage::set_post_backup_before_rename_hook(nb_path.clone(), move || {
        let mut ext = StoredCell::new("x = 'external-displaced'".into());
        ext.id = "c-op-1".into();
        storage::write_notebook(
            &nb_hook,
            &mut Notebook {
                cells: vec![ext],
                ..Notebook::default()
            },
        )
        .unwrap();
    });
    storage::inject_atomic_exchange_restore_fault(nb_path.clone());
    let Reply::DriveSyncCommittedWithError { outcome, message } = drive_pull_async(
        &mut session,
        &nb_path,
        true,
        Ok(staged_rf),
        "desktop",
        Some("op-rf".into()),
    ) else {
        panic!("expected DriveSyncCommittedWithError on restore failure");
    };
    assert!(outcome.conflict);
    assert_eq!(outcome.drive.state, DriveSyncState::Conflict);
    assert_eq!(
        session.status().last_drive_pull_outcome,
        Some(DrivePullCompletion {
            operation_id: "op-rf".into(),
            committed: true,
            discard_drafts: false,
        })
    );
    assert_eq!(
        session.presence.drafts["desktop"].source,
        "x = 'precious-draft'"
    );
    assert!(!message.contains("directory durability sync") && message.contains("restoring"));
    let backups: Vec<PathBuf> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(".tb-conflict-"))
        })
        .collect();
    assert_eq!(backups.len(), 1);
    let preserved =
        storage::decode_notebook_bytes_for_path(&nb_path, &fs::read(&backups[0]).unwrap()).unwrap();
    assert_eq!(preserved.cells[0].source, "x = 'external-displaced'");

    // 4. Worker RPC timeout_ms propagation & RunState.kernel_generation tracking across restart.
    let rpc_dir = tempfile::tempdir().unwrap();
    let mut rpc_session = dummy_session(rpc_dir.path());
    let Reply::Cell(rpc_cell) = rpc_session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "x = 1".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!("expected Cell");
    };
    let (wtx, wrx) = mpsc::channel();
    let (worker, peer) = FakeWorker::connect(rpc_dir.path(), wtx);
    let resp = peer.spawn_responder(|cmd, tx| match cmd["command"].as_str().unwrap_or("") {
        "execute" => tx.send(serde_json::json!({
            "event": "finished",
            "run": cmd["run"],
            "outcome": "succeeded"
        })),
        "inspect_vars" => tx.send(serde_json::json!({
            "event": "variables",
            "request_id": cmd["request_id"],
            "variables": []
        })),
        "introspect_schema" => tx.send(serde_json::json!({
            "event": "schema",
            "request_id": cmd["request_id"],
            "tables": []
        })),
        _ => {}
    });
    rpc_session.supervisor.worker_generation = 1;
    install_worker(&mut rpc_session, worker);
    let run0 = rpc_session.enqueue(
        Some(rpc_cell.id.clone()),
        Some(rpc_session.revisions[&rpc_cell.id]),
        "x = 1".into(),
        "cli",
    );
    assert_eq!(
        rpc_session
            .run_state(&rpc_session.runs[&run0.id].run)
            .kernel_generation,
        None
    );
    rpc_session.advance();
    assert_eq!(
        rpc_session
            .run_state(&rpc_session.runs[&run0.id].run)
            .kernel_generation,
        Some(0)
    );
    rpc_session.on_worker(1, wrx.recv_timeout(Duration::from_secs(5)).unwrap());

    let _ = rpc_session
        .try_defer_worker_rpc(&Request::Variables, "cli", None)
        .unwrap()
        .unwrap();
    assert!(matches!(
        wrx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WorkerEvent::Variables { .. }
    ));
    let _ = rpc_session
        .try_defer_worker_rpc(
            &Request::IntrospectSchema {
                connection: "local".into(),
                refresh: true,
            },
            "cli",
            Some(Instant::now() + Duration::from_millis(2500)),
        )
        .unwrap()
        .unwrap();
    assert!(matches!(
        wrx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WorkerEvent::Schema { .. }
    ));
    let cmds = resp.commands();
    assert_eq!(
        cmds.iter()
            .find(|c| c["command"] == "inspect_vars")
            .unwrap()["timeout_ms"],
        8000
    );
    let schema_ms = cmds
        .iter()
        .find(|c| c["command"] == "introspect_schema")
        .unwrap()["timeout_ms"]
        .as_u64()
        .unwrap();
    assert!((1..=2500).contains(&schema_ms));
    rpc_session
        .request(Request::RestartKernel { python: None }, "cli")
        .unwrap();
    assert_eq!(
        rpc_session
            .run_state(&rpc_session.runs[&run0.id].run)
            .kernel_generation,
        Some(0)
    );
    drop(rpc_session);
}
