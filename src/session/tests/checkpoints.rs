//! Checkpoint capture, timeout/orphan cleanup, retiring-worker exit barriers, Colab delete probes,
//! unresolved deletion persistence, pre-transmit rollback, reconnect deadlines, and cross-session
//! download/delete ownership tests.

use super::*;
use crate::branches::BranchRequest;
use crate::colab::{ColabRuntime, RuntimeProbe};
use crate::guided::ExploreOp;

#[test]
fn async_checkpoint_capture_marked_queue_order_missing_dir_delete_and_cancellation_protection() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("cp_async.tb");
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());

    let (wtx, wrx) = mpsc::channel();
    let (worker, mut peer) = FakeWorker::connect(dir.path(), wtx);
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, worker);
    session.spawn_worker_forwarder(1, wrx);

    // 1. Run cell 1, then dispatch async CreateCheckpoint -> Ping succeeds while capture is in flight.
    let Reply::Run(run1) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "x = 10".into(),
                index: None,
                run: Some("run-cp-1".into()),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.advance();
    let exec_cmd = peer.recv_cmd();
    peer.send(serde_json::json!({
        "event": "finished",
        "run": exec_cmd["run"],
        "outcome": "succeeded",
        "rss_bytes": 1024
    }));
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    assert_eq!(session.runs[&run1.id].run.outcome, Some(Outcome::Succeeded));

    let (cp_tx, cp_rx) = mpsc::sync_channel(1);
    let (_s1, s1_rx) = mpsc::channel();
    session.handle_request_message_with_deadline(
        Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::Branch {
                action: BranchRequest::CreateCheckpoint {
                    names: vec!["x".into()],
                },
            },
        },
        cp_tx,
        s1_rx,
        None,
    );
    assert!(session.has_checkpoint_in_flight());
    let cap_cmd = peer.recv_cmd();
    assert_eq!(cap_cmd["command"], "checkpoint_capture");
    assert_eq!(send_request(&mut session, Request::Ping, "cli"), Reply::Ok);

    let cp_dir = PathBuf::from(cap_cmd["root"].as_str().unwrap())
        .join(cap_cmd["checkpoint_id"].as_str().unwrap());
    fs::create_dir_all(&cp_dir).unwrap();
    fs::write(cp_dir.join("manifest.json"), b"{}").unwrap();
    peer.send(serde_json::json!({
        "event": "checkpoint",
        "request_id": cap_cmd["request_id"],
        "result": {
            "checkpoint_id": cap_cmd["checkpoint_id"],
            "manifest_sha256": "a".repeat(64),
            "size_bytes": 1024,
        },
        "error": null
    }));
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    let Reply::Branch(state) = cp_rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
        panic!();
    };
    assert_eq!(state.checkpoints.len(), 1);
    let cp_id = state.checkpoints[0].id.clone();

    // 2. Deleting a local checkpoint whose data dir was externally removed succeeds cleanly.
    fs::remove_dir_all(session.branch.data().join(&cp_id)).unwrap();
    let Reply::Branch(after_del) = send_request(
        &mut session,
        Request::Branch {
            action: BranchRequest::DeleteCheckpoint { checkpoint: cp_id },
        },
        "cli",
    ) else {
        panic!();
    };
    assert!(after_del.checkpoints.is_empty());
    assert!(
        after_del
            .notice
            .as_deref()
            .unwrap_or("")
            .contains("already missing")
    );

    // 3. Marked checkpoint runs async after cell 1 finishes, holds cell 2 until capture finishes,
    //    and protects its run from 512 cancellations without panicking on failure.
    let c1_id = session.notebook.cells[0].id.clone();
    let Reply::Cell(c2) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "y = x + 1".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session
        .request(
            Request::Branch {
                action: BranchRequest::MarkCheckpoint {
                    cell: c1_id.clone(),
                    names: vec!["x".into()],
                },
            },
            "cli",
        )
        .unwrap();
    let Reply::Run(m1) = session
        .request(
            Request::Run {
                cell: c1_id.clone(),
                revision: 1,
                request_id: "m1".into(),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Run(m2) = session
        .request(
            Request::Run {
                cell: c2.id,
                revision: 1,
                request_id: "m2".into(),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.advance();
    let exec_m1 = peer.recv_cmd();
    peer.send(serde_json::json!({
        "event": "finished",
        "run": exec_m1["run"],
        "outcome": "succeeded",
        "rss_bytes": 1024
    }));
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    assert!(session.has_checkpoint_in_flight());
    let marked_cmd = peer.recv_cmd();
    assert_eq!(marked_cmd["command"], "checkpoint_capture");
    assert_eq!(send_request(&mut session, Request::Ping, "cli"), Reply::Ok);
    session.advance();
    assert!(
        session.queue.active.is_none(),
        "cell 2 waits for marked capture"
    );

    // 520 canceled runs must not evict the run referenced by in-flight marked capture.
    for i in 0..520 {
        let extra = session.enqueue(None, None, format!("z = {i}"), "cli");
        session.cancel(&extra.id, "cli").unwrap();
    }
    assert!(session.runs.contains_key(&m1.id));

    let mcp_dir = PathBuf::from(marked_cmd["root"].as_str().unwrap())
        .join(marked_cmd["checkpoint_id"].as_str().unwrap());
    fs::create_dir_all(&mcp_dir).unwrap();
    fs::write(mcp_dir.join("manifest.json"), b"{}").unwrap();
    peer.send(serde_json::json!({
        "event": "checkpoint",
        "request_id": marked_cmd["request_id"],
        "result": {
            "checkpoint_id": marked_cmd["checkpoint_id"],
            "manifest_sha256": "b".repeat(64),
            "size_bytes": 512,
        },
        "error": null
    }));
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    session.advance();
    assert_eq!(session.queue.active.as_deref(), Some(m2.id.as_str()));

    // Failing a MarkedCapture even if its run were absent publishes checkpoint_failed without panic.
    let missing_rpc = PendingWorkerRpc {
        kind: WorkerRpcKind::CheckpointCapture(Box::new(branches::PendingCapture {
            checkpoint_id: new_id(),
            cell: c1_id.clone(),
            run: "already-evicted-run".into(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "0".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: None,
        })),
        recipient: WorkerRpcRecipient::MarkedCapture {
            run_id: "already-evicted-run".into(),
            actor: Actor {
                id: "cli".into(),
                kind: ActorKind::Cli,
            },
            cell: c1_id,
        },
        deadline: Instant::now() + Duration::from_secs(60),
    };
    session.send_empty_worker_rpc(Some("marked-evicted"), missing_rpc, false);
    assert_eq!(
        session.events.back().map(|e| e.event.kind.as_str()),
        Some("checkpoint_failed")
    );
    peer.close();
}

#[test]
fn checkpoint_timeout_advances_queue_enforces_256_cap_and_retiring_worker_exit_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("cp_timeout.tb");
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
    session.init_family().unwrap();

    // 1. Timed-out capture advances queued run immediately and cleans up late orphan files.
    let (wtx, wrx) = mpsc::channel();
    let (worker, mut peer) = FakeWorker::connect(dir.path(), wtx);
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, worker);
    session.spawn_worker_forwarder(1, wrx);

    let Reply::Run(_) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "x = 1".into(),
                index: None,
                run: Some("r1".into()),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.advance();
    let exec1 = peer.recv_cmd();
    peer.send(serde_json::json!({
        "event": "finished",
        "run": exec1["run"],
        "outcome": "succeeded",
        "rss_bytes": 1024
    }));
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);

    let (cp_tx, cp_rx) = mpsc::sync_channel(1);
    let (_s1, s1_rx) = mpsc::channel();
    session.handle_request_message_with_deadline(
        Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::Branch {
                action: BranchRequest::CreateCheckpoint {
                    names: vec!["x".into()],
                },
            },
        },
        cp_tx,
        s1_rx,
        None,
    );
    let cap_cmd = peer.recv_cmd();
    let req_id = cap_cmd["request_id"].as_str().unwrap().to_owned();
    let cp_id = cap_cmd["checkpoint_id"].as_str().unwrap().to_owned();

    let Reply::Run(queued) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "y = 2".into(),
                index: None,
                run: Some("r2".into()),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.advance();
    assert!(session.queue.active.is_none());

    session
        .supervisor
        .pending_worker_rpcs
        .get_mut(&req_id)
        .unwrap()
        .deadline = Instant::now() - Duration::from_secs(1);
    assert!(session.expire_worker_rpcs());
    assert!(matches!(cp_rx.recv().unwrap(), Reply::Error { .. }));

    session.advance();
    assert_eq!(session.queue.active.as_deref(), Some(queued.id.as_str()));
    let exec2 = peer.recv_cmd();
    let orphan_dir = session.branch.data().join(&cp_id);
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join("manifest.json"), b"{}").unwrap();
    peer.send(serde_json::json!({
        "event": "checkpoint",
        "request_id": req_id,
        "result": {"checkpoint_id": cp_id, "manifest_sha256": "a".repeat(64), "size_bytes": 64},
        "error": null
    }));
    peer.send(serde_json::json!({
        "event": "finished",
        "run": exec2["run"],
        "outcome": "succeeded",
        "rss_bytes": 1024
    }));
    for _ in 0..2 {
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);
    }
    assert!(!orphan_dir.exists());
    peer.close();

    // 2. Retiring worker waits for BOTH OldWorkerExited AND WorkerForwarderClosed before reconciling
    //    orphan files or late Colab captures (preserving late capture cleanup on wrong runtime!).
    let (tx_r, rx_r) = mpsc::channel();
    let mut s_ret = dummy_session_with(dir.path(), None, tx_r.clone());
    s_ret.init_family().unwrap();
    let cp_late = "33333333333333333333333333333333";
    let late_manifest = "7".repeat(64);
    let late_orphan = s_ret.branch.data().join(cp_late);
    fs::create_dir_all(&late_orphan).unwrap();
    fs::write(late_orphan.join("late.bin"), b"late").unwrap();

    let (wtx_r, wrx_r) = mpsc::channel();
    let mut slow_w = FakeWorker::slow_exit(dir.path(), wtx_r, 150);
    slow_w.set_shutdown_timeout_for_test(Duration::from_secs(3));
    s_ret.supervisor.backend = colab_backend("retire-colab-a");
    s_ret.supervisor.worker_generation = 1;
    install_worker(&mut s_ret, slow_w);
    s_ret.spawn_worker_forwarder(1, wrx_r);
    s_ret.supervisor.expired_checkpoints.insert(
        "exp-retiring".into(),
        ExpiredCheckpointOp::Capture {
            checkpoint_id: cp_late.into(),
            backend: colab_backend("retire-colab-a"),
            runtime_name: Some("runtimes/retire-colab-a".into()),
            worker_generation: 1,
            late_manifest_sha256: None,
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );

    // Switch to a different Colab runtime B -> retires gen 1 in background.
    let _ = s_ret.finish_backend_switch(colab_backend("retire-colab-b"), None, "cli");
    assert!(s_ret.supervisor.retiring_workers.contains_key(&1));

    // Deliver late capture reply while gen 1 is retiring; must wait until BOTH exit & forwarder close.
    s_ret.on_worker(
        1,
        WorkerEvent::Checkpoint {
            request_id: "exp-retiring".into(),
            result: serde_json::json!({
                "checkpoint_id": cp_late,
                "manifest_sha256": late_manifest,
            }),
            error: None,
        },
    );
    let mut saw_exited = false;
    let mut saw_fwd_closed = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(saw_exited && saw_fwd_closed) && Instant::now() < deadline {
        match rx_r.recv_timeout(Duration::from_secs(3)).unwrap() {
            Message::Worker(1, WorkerEvent::Disconnected(msg)) => {
                s_ret.on_worker(1, WorkerEvent::Disconnected(msg));
                assert!(
                    s_ret
                        .supervisor
                        .expired_checkpoints
                        .contains_key("exp-retiring")
                );
            }
            Message::Async(res) => match *res {
                AsyncResult::OldWorkerExited { generation: 1 } => {
                    s_ret.on_async(*res);
                    saw_exited = true;
                }
                AsyncResult::WorkerForwarderClosed { generation: 1 } => {
                    s_ret.on_async(*res);
                    saw_fwd_closed = true;
                }
                _ => {}
            },
            _ => {}
        }
    }
    assert!(saw_exited && saw_fwd_closed);
    assert!(!late_orphan.exists());
    // Persisted cleanup record targets runtime A (never dispatched to runtime B!).
    let persisted = s_ret.branch.load_remote_capture_cleanups().unwrap();
    assert!(persisted.iter().any(|e| {
        e.checkpoint_id == cp_late
            && e.runtime_name == "runtimes/retire-colab-a"
            && e.manifest_sha256 == late_manifest
    }));
    s_ret.join_background_tasks();

    // 3. Reaching MAX_EXPIRED_CHECKPOINTS (256) rejects new captures instead of dropping records.
    for i in 0..MAX_EXPIRED_CHECKPOINTS {
        s_ret.supervisor.expired_checkpoints.insert(
            format!("cap-{i}"),
            ExpiredCheckpointOp::Download {
                checkpoint_id: format!("{i:032x}"),
                op_id: None,
                worker_generation: 2,
                deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
            },
        );
    }
    let err = s_ret
        .start_deferred_branch_op(
            &BranchRequest::CreateCheckpoint {
                names: vec!["x".into()],
            },
            "cli",
            Instant::now() + CHECKPOINT_OP_TIMEOUT,
        )
        .err()
        .expect("must reject capture at 256 expired cap");
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("Too many timed-out checkpoint"));
}

#[test]
fn stale_socket_and_ambiguous_catalog_sync_preserve_live_session_and_committed_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("stale_sock.tb");
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.init_family().unwrap();
    let Reply::Cell(cell) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "x = 7".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };

    // 1. Dead Unix socket file and stale self pending_op do not wedge PruneCheckpoint.
    let dead_session = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let dead_sock = client::session_socket(dir.path(), dead_session);
    drop(UnixListener::bind(&dead_sock).unwrap());
    assert!(dead_sock.exists());

    let cp_dead = "11111111111111111111111111111111";
    let cp_self = "22222222222222222222222222222222";
    seed_colab_checkpoint(
        &mut session,
        cp_dead,
        "rt-stale",
        false,
        Some(serde_json::json!({"kind": "deleting", "session": dead_session})),
    );
    let sid = session.config.id.clone();
    seed_colab_checkpoint(
        &mut session,
        cp_self,
        "rt-stale",
        false,
        Some(serde_json::json!({"kind": "downloading", "session": sid})),
    );
    for cp in [cp_dead, cp_self] {
        session
            .request(
                Request::Branch {
                    action: BranchRequest::PruneCheckpoint {
                        checkpoint: cp.into(),
                    },
                },
                "cli",
            )
            .expect("stale pending_op must not wedge prune");
    }

    // 2. Ambiguous post-persist dir-fsync error preserves committed frozen notebook & data dir.
    let fdir = branch_dir(&session);
    let family_path = fdir.join("family.json");
    let cp_sync = "abcdef0123456789abcdef0123456789";
    let data_dir = fdir.join("data").join(cp_sync);
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(data_dir.join("manifest.json"), b"{}").unwrap();
    storage::inject_post_persist_sync_fault(family_path.clone());
    let reply = session.finish_async_capture(
        branches::PendingCapture {
            checkpoint_id: cp_sync.into(),
            cell: cell.id,
            run: "run-sync-fault".into(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "a".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: None,
        },
        serde_json::json!({
            "checkpoint_id": cp_sync,
            "manifest_sha256": "b".repeat(64),
            "size_bytes": 16
        }),
        None,
        None,
    );
    assert!(matches!(reply, Reply::Error { .. }));
    assert!(fdir.join(format!("{cp_sync}.tb")).is_file());
    assert!(data_dir.join("manifest.json").is_file());
    let fam: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(
        fam["points"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["info"]["id"] == cp_sync)
    );
}

#[test]
fn colab_delete_probe_and_unresolved_delete_persist_across_restart_unreadable_catalog_and_failed_prune()
 {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("colab_del.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();

    // 1. RuntimeProbe::Found / AmbiguousError preserve Colab checkpoint; ConfirmedNotFound deletes it.
    let (tx, _rx) = mpsc::channel();
    let mut s1 = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
    s1.init_family().unwrap();
    s1.supervisor.backend = colab_backend("live-rt");
    let cp_probe = "33333333333333333333333333333333";
    let s1_id = s1.config.id.clone();
    let (_, frozen_probe) = seed_colab_checkpoint(
        &mut s1,
        cp_probe,
        "live-rt",
        false,
        Some(serde_json::json!({"kind": "deleting", "session": s1_id})),
    );
    assert!(matches!(
        s1.finish_colab_delete_probe_with_deadline(
            cp_probe,
            "runtimes/live-rt",
            None,
            RuntimeProbe::AmbiguousError("HTTP 503".into()),
            None,
        ),
        Reply::Error { .. }
    ));
    let (rtx, rrx) = mpsc::sync_channel(1);
    s1.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Delete {
            checkpoint_id: cp_probe.into(),
            runtime_name: "runtimes/live-rt".into(),
            manifest: "c".repeat(64),
            py_hint: None,
            was_unresolved: false,
            op_id: None,
        },
        s1.supervisor.worker_generation,
        s1.supervisor.backend.clone(),
        Instant::now() + CHECKPOINT_OP_TIMEOUT,
        branches::ReconnectWorkerOutcome::LaunchFailed(anyhow::anyhow!("HTTP 404 kernel missing")),
        Some(RuntimeProbe::Found(ColabRuntime {
            name: "runtimes/live-rt".into(),
            ..Default::default()
        })),
        rtx,
    );
    assert!(matches!(rrx.recv().unwrap(), Reply::Error { .. }));
    assert!(frozen_probe.is_file());

    let (rtx2, rrx2) = mpsc::sync_channel(1);
    s1.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Delete {
            checkpoint_id: cp_probe.into(),
            runtime_name: "runtimes/live-rt".into(),
            manifest: "c".repeat(64),
            py_hint: None,
            was_unresolved: false,
            op_id: None,
        },
        s1.supervisor.worker_generation,
        s1.supervisor.backend.clone(),
        Instant::now() + CHECKPOINT_OP_TIMEOUT,
        branches::ReconnectWorkerOutcome::LaunchFailed(anyhow::anyhow!("worker failed")),
        Some(RuntimeProbe::ConfirmedNotFound),
        rtx2,
    );
    let Reply::Branch(after_nf) = rrx2.recv().unwrap() else {
        panic!("ConfirmedNotFound must remove local checkpoint");
    };
    assert!(after_nf.checkpoints.is_empty());
    assert!(!frozen_probe.exists());

    // 2. Remote delete persists unresolved:true BEFORE transmit, stays blocked across
    //    unreadable catalog + shutdown + restart + failed prune write, and clears on --prune.
    let cp_unres = "81111111111111111111111111111111";
    let (family_path, _) = seed_colab_checkpoint(&mut s1, cp_unres, "live-rt", false, None);
    let (wtx, _wrx) = mpsc::channel();
    s1.supervisor.worker_generation = 1;
    install_worker(&mut s1, FakeWorker::silent(dir.path(), wtx));

    let op = s1
        .start_deferred_branch_op(
            &BranchRequest::DeleteCheckpoint {
                checkpoint: cp_unres.into(),
            },
            "cli",
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap()
        .expect("expected WorkerRpc for remote delete");
    assert!(matches!(op, branches::DeferredBranchOp::WorkerRpc { .. }));
    let fam_dispatch: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert_eq!(fam_dispatch["points"][0]["pending_op"]["unresolved"], true);
    let pre_corrupt_bytes = fs::read(&family_path).unwrap();

    // Corrupt catalog during confirmed delete -> stays blocked in memory even if catalog recovers
    // without unresolved:true or prune write fails!
    fs::write(&family_path, b"{corrupt").unwrap();
    assert!(matches!(
        s1.finish_async_delete(
            cp_unres,
            None,
            serde_json::json!({"checkpoint_id": cp_unres}),
            None,
            None,
        ),
        Reply::Error { .. }
    ));
    let mut no_unres_fam = fam_dispatch.clone();
    no_unres_fam["points"][0]["pending_op"]["unresolved"] = Value::Bool(false);
    storage::write_json(&family_path, &no_unres_fam).unwrap();
    storage::inject_pre_persist_write_fault(family_path.clone());
    assert!(s1.prune_point(cp_unres).is_err());
    // In-memory unresolved lock still blocks pin even though disk had unresolved=false!
    assert!(
        s1.branch_action(
            BranchRequest::PinCheckpoint {
                checkpoint: cp_unres.into(),
                pinned: true,
            },
            "cli",
        )
        .is_err()
    );
    // And branch_action persisted unresolved=true once catalog writes succeeded.
    assert_eq!(
        storage::read_optional::<Value>(&family_path)
            .unwrap()
            .unwrap()["points"][0]["pending_op"]["unresolved"],
        true
    );

    // Restore pre-corrupt catalog bytes and reopen in brand-new Session 2 (different session ID).
    fs::write(&family_path, &pre_corrupt_bytes).unwrap();
    drop(s1);
    let (tx2, _rx2) = mpsc::channel();
    let mut s2 = dummy_session_with(dir.path(), Some(nb_path), tx2);
    s2.config.id = "fedcba9876543210fedcba9876543210".into();
    assert!(
        s2.request(
            Request::Branch {
                action: BranchRequest::PinCheckpoint {
                    checkpoint: cp_unres.into(),
                    pinned: true,
                },
            },
            "cli",
        )
        .is_err()
    );
    assert!(
        s2.request(
            Request::Branch {
                action: BranchRequest::CreateBranch {
                    checkpoint: cp_unres.into(),
                    name: "blocked".into(),
                },
            },
            "cli",
        )
        .is_err()
    );

    // Mismatched reply ID & reconnect send failure on dead worker preserve unresolved=true.
    assert!(matches!(
        s2.finish_async_delete(
            cp_unres,
            None,
            serde_json::json!({"checkpoint_id": "wrong-id"}),
            None,
            None,
        ),
        Reply::Error { .. }
    ));
    let (dw_tx, dw_rx) = mpsc::channel();
    let dead_w = FakeWorker::exit_after_ready(dir.path(), dw_tx);
    let _ = dw_rx.recv_timeout(Duration::from_secs(2));
    s2.supervisor.backend = colab_backend("live-rt");
    let (dtx, drx) = mpsc::sync_channel(1);
    s2.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Delete {
            checkpoint_id: cp_unres.into(),
            runtime_name: "runtimes/live-rt".into(),
            manifest: "c".repeat(64),
            py_hint: None,
            was_unresolved: true,
            op_id: None,
        },
        s2.supervisor.worker_generation,
        s2.supervisor.backend.clone(),
        Instant::now() + CHECKPOINT_OP_TIMEOUT,
        branches::ReconnectWorkerOutcome::Ready {
            worker: Box::new(dead_w),
            rx: dw_rx,
            restored: true,
        },
        None,
        dtx,
    );
    assert!(matches!(drx.recv().unwrap(), Reply::Error { .. }));
    assert_eq!(
        storage::read_optional::<Value>(&family_path)
            .unwrap()
            .unwrap()["points"][0]["pending_op"]["unresolved"],
        true
    );

    // Explicit --prune resolves the unresolved checkpoint.
    let Reply::Branch(pruned) = s2
        .request(
            Request::Branch {
                action: BranchRequest::PruneCheckpoint {
                    checkpoint: cp_unres.into(),
                },
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    assert!(pruned.checkpoints.is_empty());
}

#[test]
fn expired_and_unsent_pre_transmit_delete_rolls_back_via_op_id_without_transmitting() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("unsent_del.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.init_family().unwrap();
    session.supervisor.backend = colab_backend("unsent-rt");

    let cp_fresh = "a1111111111111111111111111111111";
    let cp_deferred = "a2222222222222222222222222222222";
    let cp_prior = "a3333333333333333333333333333333";
    let (family_path, _) = seed_colab_checkpoint(&mut session, cp_fresh, "unsent-rt", false, None);
    seed_colab_checkpoint(&mut session, cp_deferred, "unsent-rt", false, None);
    let sid = session.config.id.clone();
    seed_colab_checkpoint(
        &mut session,
        cp_prior,
        "unsent-rt",
        false,
        Some(serde_json::json!({
            "kind": "deleting",
            "session": sid,
            "unresolved": true,
            "op_id": "earlier-unresolved-op"
        })),
    );

    let (wtx, _wrx) = mpsc::channel();
    let (worker, mut peer) = FakeWorker::connect(dir.path(), wtx);
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, worker);

    // 1. Expired deadline (both held lock and already-expired) never mutates catalog or transmits.
    let lock_path = branch_dir(&session).join("family.lock");
    {
        let _held = storage::lock_guard(&lock_path).unwrap();
        let err = session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_fresh.into(),
                },
                "cli",
                Instant::now() + Duration::from_millis(50),
            )
            .err()
            .unwrap();
        assert_eq!(err.code, "unavailable");
    }
    assert!(
        session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_fresh.into(),
                },
                "cli",
                Instant::now() - Duration::from_secs(1),
            )
            .is_err()
    );

    // 2. Post-replace dir-fsync fault rolls back unsent cp_fresh immediately so Pin succeeds.
    storage::inject_post_persist_sync_fault(family_path.clone());
    assert!(
        session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_fresh.into(),
                },
                "cli",
                Instant::now() + Duration::from_secs(5),
            )
            .is_err()
    );
    session
        .request(
            Request::Branch {
                action: BranchRequest::PinCheckpoint {
                    checkpoint: cp_fresh.into(),
                    pinned: true,
                },
            },
            "cli",
        )
        .expect("pin must succeed after unsent dir-fsync rollback");

    // 3. Post-replace dir-fsync + immediate rollback write fault defers rollback via op_id,
    //    and reconcile_deferred_ops clears ONLY cp_deferred so Pin succeeds.
    storage::inject_post_persist_sync_fault_then_pre_fault(family_path.clone());
    assert!(
        session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_deferred.into(),
                },
                "cli",
                Instant::now() + Duration::from_secs(5),
            )
            .is_err()
    );
    session
        .branch
        .reconcile_deferred_ops(&session.config.id, None)
        .unwrap();
    session
        .request(
            Request::Branch {
                action: BranchRequest::PinCheckpoint {
                    checkpoint: cp_deferred.into(),
                    pinned: true,
                },
            },
            "cli",
        )
        .expect("pin must succeed after deferred op_id rollback");

    // 4. Prior unresolved marker (was_unresolved == true) stays protected across dir-fsync fault.
    storage::inject_post_persist_sync_fault(family_path);
    assert!(
        session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_prior.into(),
                },
                "cli",
                Instant::now() + Duration::from_secs(5),
            )
            .is_err()
    );
    session
        .branch
        .reconcile_deferred_ops(&session.config.id, None)
        .unwrap();
    assert_eq!(
        session
            .request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: cp_prior.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .unwrap_err()
            .code,
        "conflict"
    );

    assert!(
        peer.try_recv_cmd(Duration::from_millis(80)).is_none(),
        "zero checkpoint_delete commands may be transmitted on unsent/expired failures"
    );
    peer.close();
}

#[test]
fn colab_checkpoint_reconnect_blocks_rpcs_verifies_generation_restores_child_and_shares_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("reconnect_parent.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
    let backend = colab_backend("rt-reconn");
    session.supervisor.backend = backend.clone();

    // 1. In-flight CheckpointReconnect blocks competing Variables, Explore, Complete, ensure_worker.
    session.exclusive_op = ExclusiveOp::CheckpointReconnect {
        cancel: Arc::new(AtomicBool::new(false)),
        task: None,
    };
    assert!(matches!(
        session.try_defer_worker_rpc(&Request::Variables, "cli", None),
        Some(Err(Fault {
            code: "conflict",
            ..
        }))
    ));
    assert!(matches!(
        session.try_defer_worker_rpc(
            &Request::Explore {
                action: ExploreOp::InspectRuntime
            },
            "cli",
            None,
        ),
        Some(Err(Fault {
            code: "conflict",
            ..
        }))
    ));
    assert!(session.ensure_worker().is_err());
    session.exclusive_op = ExclusiveOp::Idle;

    // 2. Stale worker_generation rejects and drops reconnected worker.
    let (wtx_s, wrx_s) = mpsc::channel();
    session.supervisor.worker_generation = 5;
    let (rtx, rrx) = mpsc::sync_channel(1);
    session.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Download {
            checkpoint_id: "cp-stale".into(),
            manifest: "a".repeat(64),
            op_id: None,
        },
        4,
        backend.clone(),
        Instant::now() + CHECKPOINT_OP_TIMEOUT,
        branches::ReconnectWorkerOutcome::Ready {
            worker: Box::new(FakeWorker::silent(dir.path(), wtx_s)),
            rx: wrx_s,
            restored: false,
        },
        None,
        rtx,
    );
    assert!(matches!(rrx.recv().unwrap(), Reply::Error { ref code, .. } if code == "conflict"));
    assert!(session.supervisor.worker.is_none());

    // 3. Child branch reconnect: RestoreFailed sets available=false and replies immediately
    //    without waiting on slow worker Drop; Ready restores saved inputs before installing.
    session.init_family().unwrap();
    let fdir = branch_dir(&session);
    let cp_id = "0123456789abcdef0123456789abcde0";
    let child_id = "0123456789abcdef0123456789abcde1";
    let (family_path, _) = seed_colab_checkpoint(&mut session, cp_id, "rt-reconn", false, None);
    let child_dir = fdir.join(child_id);
    storage::private_dir(&child_dir).unwrap();
    let child_nb_path = child_dir.join("notebook.tb");
    let mut child_nb = session.notebook.clone();
    child_nb.cells.push(StoredCell::new("y = x + 1".into()));
    storage::write_notebook(&child_nb_path, &mut child_nb).unwrap();
    let mut raw_fam: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let root_id = raw_fam["nodes"][0]["info"]["id"].clone();
    raw_fam["nodes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "info": {
                "id": child_id,
                "name": "child",
                "path": child_nb_path,
                "parent": root_id,
                "checkpoint": cp_id,
                "inherited": 1,
                "session": null,
                "available": true,
                "last_run": null,
                "compute": "Colab · T4"
            },
            "marks": {},
            "local_copy": null
        }));
    storage::write_json(&family_path, &raw_fam).unwrap();

    let (ctx, _crx) = mpsc::channel();
    let mut child = dummy_session_with(dir.path(), Some(child_nb_path), ctx);
    assert!(child.branch.child());
    child.supervisor.backend = backend.clone();

    let (sw_tx, _sw_rx) = mpsc::channel();
    let mut slow_w = FakeWorker::slow_exit(dir.path(), sw_tx, 600);
    slow_w.set_shutdown_timeout_for_test(Duration::from_secs(3));
    let (fail_tx, fail_rx) = mpsc::sync_channel(1);
    let t0 = Instant::now();
    child.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Download {
            checkpoint_id: cp_id.into(),
            manifest: "c".repeat(64),
            op_id: None,
        },
        child.supervisor.worker_generation,
        backend.clone(),
        Instant::now() + CHECKPOINT_OP_TIMEOUT,
        branches::ReconnectWorkerOutcome::RestoreFailed {
            error: anyhow::anyhow!("restore timed out"),
            worker: Some(Box::new(slow_w)),
        },
        None,
        fail_tx,
    );
    assert!(matches!(
        fail_rx.recv_timeout(Duration::from_millis(350)).unwrap(),
        Reply::Error { .. }
    ));
    assert!(t0.elapsed() < Duration::from_millis(350));
    assert_eq!(
        storage::read_optional::<Value>(&family_path)
            .unwrap()
            .unwrap()["nodes"][1]["info"]["available"],
        false
    );
    child.join_background_tasks();

    let (wtx_c, wrx_c) = mpsc::channel();
    let (child_w, child_peer) = FakeWorker::connect(dir.path(), wtx_c);
    let child_resp = child_peer.spawn_responder(|cmd, tx| {
        if matches!(
            cmd["command"].as_str(),
            Some("checkpoint_restore" | "checkpoint_download")
        ) {
            tx.send(serde_json::json!({
                "event": "checkpoint",
                "request_id": cmd["request_id"],
                "result": {"checkpoint_id": cmd["checkpoint_id"]}
            }));
        }
    });
    let (ok_tx, _ok_rx) = mpsc::sync_channel(1);
    child.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Download {
            checkpoint_id: cp_id.into(),
            manifest: "c".repeat(64),
            op_id: None,
        },
        child.supervisor.worker_generation,
        backend.clone(),
        Instant::now() + CHECKPOINT_OP_TIMEOUT,
        branches::ReconnectWorkerOutcome::Ready {
            worker: Box::new(child_w),
            rx: wrx_c,
            restored: false,
        },
        None,
        ok_tx,
    );
    assert!(child.supervisor.worker.is_some());
    assert!(
        child_resp
            .commands()
            .iter()
            .any(|c| c["command"] == "checkpoint_restore")
    );
    assert_eq!(
        storage::read_optional::<Value>(&family_path)
            .unwrap()
            .unwrap()["nodes"][1]["info"]["available"],
        true
    );
    drop(child);

    // 4. Shared single operation deadline across connection -> reconnect -> RPC expiry replies
    //    before connection closes; already-expired reconnect dispatches zero RPCs.
    let cp_dl = "99999999999999999999999999999999";
    let sid = session.config.id.clone();
    seed_colab_checkpoint(
        &mut session,
        cp_dl,
        "rt-reconn",
        false,
        Some(serde_json::json!({
            "kind": "deleting",
            "session": sid,
            "unresolved": false,
            "op_id": "op-deadline-1"
        })),
    );
    let (wtx_d, wrx_d) = mpsc::channel();
    let silent_d = FakeWorker::silent(dir.path(), wtx_d);
    let (cs, ss) = UnixStream::pair().unwrap();
    cs.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let c_tx = tx.clone();
    let conn = thread::spawn(move || {
        handle_connection_with_timeouts_at(
            ss,
            &c_tx,
            ConnectionTimeoutOverrides {
                checkpoint: Some(Duration::from_secs(10)),
                ..ConnectionTimeoutOverrides::default()
            },
            Instant::now(),
        )
    });
    let mut cw = cs.try_clone().unwrap();
    client::send(
        &mut cw,
        &Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::Branch {
                action: BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_dl.into(),
                },
            },
        },
    )
    .unwrap();
    let Message::Request(_, respond, _, op_dl) = rx.recv_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!();
    };
    let op_deadline = op_dl.expect("checkpoint op deadline");
    session.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Delete {
            checkpoint_id: cp_dl.into(),
            runtime_name: "runtimes/rt-reconn".into(),
            manifest: "c".repeat(64),
            py_hint: None,
            was_unresolved: false,
            op_id: Some("op-deadline-1".into()),
        },
        session.supervisor.worker_generation,
        backend.clone(),
        op_deadline,
        branches::ReconnectWorkerOutcome::Ready {
            worker: Box::new(silent_d),
            rx: wrx_d,
            restored: true,
        },
        None,
        respond,
    );
    let rpc = session
        .supervisor
        .pending_worker_rpcs
        .values_mut()
        .next()
        .unwrap();
    assert_eq!(rpc.deadline, op_deadline);
    rpc.deadline = Instant::now() - Duration::from_secs(1);
    assert!(session.expire_worker_rpcs());

    let mut rd = BufReader::new(cs);
    let Reply::Error { message, .. } = client::receive::<Reply>(&mut rd).unwrap().unwrap() else {
        panic!("expected timeout warning");
    };
    assert!(message.contains("unresolved deleting state") && message.contains("--prune"));
    conn.join().unwrap().unwrap();

    // Already-expired reconnect dispatches zero RPCs.
    session.supervisor.worker.take();
    session.supervisor.pending_worker_rpcs.clear();
    let (wtx_e, wrx_e) = mpsc::channel();
    let (exp_tx, exp_rx) = mpsc::sync_channel(1);
    session.finish_checkpoint_worker_reconnect(
        branches::PendingReconnectCheckpoint::Delete {
            checkpoint_id: cp_dl.into(),
            runtime_name: "runtimes/rt-reconn".into(),
            manifest: "c".repeat(64),
            py_hint: None,
            was_unresolved: false,
            op_id: Some("op-deadline-1".into()),
        },
        session.supervisor.worker_generation,
        backend,
        Instant::now() - Duration::from_secs(1),
        branches::ReconnectWorkerOutcome::Ready {
            worker: Box::new(FakeWorker::silent(dir.path(), wtx_e)),
            rx: wrx_e,
            restored: true,
        },
        None,
        exp_tx,
    );
    assert!(session.supervisor.pending_worker_rpcs.is_empty());
    assert!(
        matches!(exp_rx.recv().unwrap(), Reply::Error { ref code, .. } if code == "unavailable")
    );
}

#[test]
fn checkpoint_operations_and_reconcile_respect_deadlines_under_held_locks() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("bounded_locks.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.init_family().unwrap();
    let fdir = branch_dir(&session);
    let lock_path = fdir.join("family.lock");

    let cp_id = "85555555555555555555555555555555";
    let (_, frozen_path) =
        seed_colab_checkpoint(&mut session, cp_id, "bounded-lock-rt", true, None);
    let data_dir = session.branch.data().join(cp_id);
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(data_dir.join("blob.bin"), b"keep").unwrap();

    // 1. Held lock bounds unresolved reconcile, PruneCheckpoint, and runtime-absence probe.
    let _ = session.fail_async_delete_unresolved(
        "85555555555555555555555555555556",
        None,
        "t".into(),
        None,
    );
    {
        let _held = storage::lock_guard(&lock_path).unwrap();
        let err = session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                Instant::now() + Duration::from_millis(50),
            )
            .err()
            .unwrap();
        assert_eq!(err.code, "unavailable");
    }
    let _ = session
        .branch
        .reconcile_deferred_ops(&session.config.id, None);

    {
        let _held = storage::lock_guard(&lock_path).unwrap();
        let err = session
            .start_deferred_branch_op(
                &BranchRequest::PruneCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                Instant::now() + Duration::from_millis(50),
            )
            .err()
            .unwrap();
        assert_eq!(err.code, "unavailable");

        let (ptx, prx) = mpsc::sync_channel(1);
        session.exclusive_op = ExclusiveOp::CheckpointProbe;
        session.on_async(AsyncResult::ColabCheckpointDeleteProbe {
            checkpoint_id: cp_id.into(),
            runtime_name: "runtimes/bounded-lock-rt".into(),
            op_id: None,
            deadline: Instant::now() + Duration::from_millis(50),
            result: RuntimeProbe::ConfirmedNotFound,
            respond: ptx,
        });
        assert!(
            matches!(prx.recv().unwrap(), Reply::Error { ref code, .. } if code == "unavailable")
        );
    }
    assert!(data_dir.exists() && frozen_path.is_file());

    // 2. Confirmed remote delete still reconciles cleanly once lock is free.
    let Reply::Branch(after) = session.finish_async_delete(
        cp_id,
        None,
        serde_json::json!({"checkpoint_id": cp_id}),
        None,
        None,
    ) else {
        panic!();
    };
    assert!(after.checkpoints.is_empty());
    assert!(!data_dir.exists() && !frozen_path.exists());
}

#[test]
fn checkpoint_download_and_delete_reservation_ownership_prevents_cross_session_corruption() {
    let dir = tempfile::Builder::new()
        .prefix("tb-dl-own-")
        .tempdir_in("/tmp")
        .unwrap();
    let shared_root = dir.path().join("shared");
    let rt_a = dir.path().join("rt_a");
    let rt_b = dir.path().join("rt_b");
    storage::private_dir(&shared_root).unwrap();
    storage::private_dir(&rt_a).unwrap();
    storage::private_dir(&rt_b).unwrap();

    let nb_path = dir.path().join("shared_dl.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();

    let backend = colab_backend("dl-sep-rt");
    let (tx_a, rx_a) = mpsc::channel();
    let mut s_a = dummy_session_with(&shared_root, Some(nb_path.clone()), tx_a);
    s_a.supervisor.backend = backend.clone();
    s_a.init_family().unwrap();
    let (tx_b, _rx_b) = mpsc::channel();
    let mut s_b = dummy_session_with(&shared_root, Some(nb_path), tx_b);
    s_b.config.id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into();
    s_b.supervisor.backend = backend.clone();

    // Separate runtime dirs so A cannot observe B's socket, while sharing family storage.
    s_a.config.root = rt_a;
    s_b.config.root = rt_b.clone();
    let _listener_b = UnixListener::bind(client::session_socket(&rt_b, &s_b.config.id)).unwrap();

    let fdir = branch_dir(&s_a);
    let family_path = fdir.join("family.json");
    let cp_staged = "c1000000000000000000000000000001";
    let cp_pub = "c1000000000000000000000000000002";
    let cp_del_race = "c1000000000000000000000000000003";
    let cp_del_idem = "c1000000000000000000000000000004";

    let payload_staged = br#"{"kind":"python","value":"session_b_staged"}"#;
    let payload_pub = br#"{"kind":"python","value":"session_b_pub"}"#;
    let tmp_v = dir.path().join("tmp_v");
    let (sha_staged, _) =
        write_verified_checkpoint_dir(&tmp_v.join(cp_staged), cp_staged, payload_staged);
    let (sha_pub, _) = write_verified_checkpoint_dir(&tmp_v.join(cp_pub), cp_pub, payload_pub);

    for (cp, manifest_sha) in [
        (cp_staged, sha_staged.as_str()),
        (cp_pub, sha_pub.as_str()),
        (
            cp_del_race,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            cp_del_idem,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ),
    ] {
        seed_colab_checkpoint(&mut s_a, cp, "dl-sep-rt", false, None);
        let mut fam: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let last = fam["points"].as_array_mut().unwrap().last_mut().unwrap();
        last["manifest"] = Value::String(manifest_sha.into());
        storage::write_json(&family_path, &fam).unwrap();
    }

    let (wa_tx, _wa_rx) = mpsc::channel();
    install_worker(&mut s_a, FakeWorker::silent(dir.path(), wa_tx));
    let (wb_tx, _wb_rx) = mpsc::channel();
    install_worker(&mut s_b, FakeWorker::silent(dir.path(), wb_tx));

    let reserve_dl = |sess: &mut Session, cp: &str| -> String {
        let branches::DeferredBranchOp::WorkerRpc {
            kind:
                WorkerRpcKind::CheckpointDownload {
                    op_id: Some(oid), ..
                },
            ..
        } = sess
            .start_deferred_branch_op(
                &BranchRequest::DownloadCheckpoint {
                    checkpoint: cp.into(),
                },
                "cli",
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
            .unwrap()
        else {
            panic!();
        };
        oid
    };

    // 1. Separate-runtime stale download cleanup cleans ONLY A's staging dir, preserving B's staged & published data.
    let op_a1 = reserve_dl(&mut s_a, cp_staged);
    let op_a2 = reserve_dl(&mut s_a, cp_pub);
    let stg_a1 = s_a.branch.download_staging_root(cp_staged, &op_a1).unwrap();
    let stg_a2 = s_a.branch.download_staging_root(cp_pub, &op_a2).unwrap();
    fs::create_dir_all(stg_a1.join(cp_staged)).unwrap();
    fs::create_dir_all(stg_a2.join(cp_pub)).unwrap();

    let op_b1 = reserve_dl(&mut s_b, cp_staged);
    let op_b2 = reserve_dl(&mut s_b, cp_pub);
    let stg_b1 = s_b.branch.download_staging_root(cp_staged, &op_b1).unwrap();
    write_verified_checkpoint_dir(&stg_b1.join(cp_staged), cp_staged, payload_staged);
    write_verified_checkpoint_dir(&s_b.branch.data().join(cp_pub), cp_pub, payload_pub);

    s_a.cleanup_expired_download_with_deadline(
        cp_staged,
        Some(&op_a1),
        Some(Instant::now() + Duration::from_secs(2)),
    );
    s_a.cleanup_expired_download_with_deadline(
        cp_pub,
        Some(&op_a2),
        Some(Instant::now() + Duration::from_secs(2)),
    );
    assert!(!stg_a1.exists() && !stg_a2.exists());
    assert!(stg_b1.join(cp_staged).join("manifest.json").is_file());
    assert!(
        s_b.branch
            .data()
            .join(cp_pub)
            .join("manifest.json")
            .is_file()
    );

    assert!(matches!(
        s_b.finish_async_download(
            cp_staged,
            Some(&op_b1),
            serde_json::json!({"checkpoint_id": cp_staged}),
            None,
            Some(Instant::now() + Duration::from_secs(5)),
        ),
        Reply::Branch(_)
    ));
    assert!(matches!(
        s_b.finish_async_download(
            cp_pub,
            Some(&op_b2),
            serde_json::json!({"checkpoint_id": cp_pub}),
            None,
            Some(Instant::now() + Duration::from_secs(5)),
        ),
        Reply::Branch(_)
    ));
    assert_eq!(
        fs::read(s_b.branch.data().join(cp_staged).join("0.json")).unwrap(),
        payload_staged
    );

    // 2. Delayed download from A while B holds unresolved delete marker fails with conflict
    //    without clearing B's delete marker.
    let op_a_race = reserve_dl(&mut s_a, cp_del_race);
    let mut fam: Value = storage::read_optional(&family_path).unwrap().unwrap();
    fam["points"][2]["pending_op"] = serde_json::json!({
        "kind": "deleting",
        "session": s_b.config.id,
        "unresolved": true,
        "op_id": "op-b-del-race"
    });
    storage::write_json(&family_path, &fam).unwrap();
    assert!(matches!(
        s_a.finish_async_download(
            cp_del_race,
            Some(&op_a_race),
            serde_json::json!({"checkpoint_id": cp_del_race}),
            None,
            Some(Instant::now() + Duration::from_secs(5)),
        ),
        Reply::Error { ref code, .. } if code == "conflict"
    ));
    let fam_after_race: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert_eq!(
        fam_after_race["points"][2]["pending_op"]["op_id"],
        "op-b-del-race"
    );

    // 3. Delayed confirmed delete receipt from A marks remote_deleted=true on B's newer reservation
    //    without corrupting B's session/op_id, allowing B to finish locally even on remote "missing".
    let mut fam_d: Value = storage::read_optional(&family_path).unwrap().unwrap();
    fam_d["points"][3]["pending_op"] = serde_json::json!({
        "kind": "deleting",
        "session": s_a.config.id,
        "unresolved": true,
        "op_id": "op-a-idem"
    });
    storage::write_json(&family_path, &fam_d).unwrap();
    let branches::DeferredBranchOp::WorkerRpc {
        kind:
            WorkerRpcKind::CheckpointDelete {
                op_id: Some(op_b_idem),
                ..
            },
        ..
    } = s_b
        .start_deferred_branch_op(
            &BranchRequest::DeleteCheckpoint {
                checkpoint: cp_del_idem.into(),
            },
            "cli",
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()
        .unwrap()
    else {
        panic!();
    };
    s_a.finish_expired_delete(
        cp_del_idem,
        Some("op-a-idem"),
        serde_json::json!({"checkpoint_id": cp_del_idem}),
        None,
        Some(Instant::now() - Duration::from_millis(10)),
    );
    let fam_marked: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let pt_idem = fam_marked["points"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["info"]["id"] == cp_del_idem)
        .unwrap();
    assert_eq!(pt_idem["pending_op"]["session"], s_b.config.id);
    assert_eq!(pt_idem["pending_op"]["op_id"], op_b_idem);
    assert_eq!(pt_idem["pending_op"]["remote_deleted"], true);

    assert!(matches!(
        s_b.finish_async_delete(
            cp_del_idem,
            Some(&op_b_idem),
            Value::Null,
            Some("checkpoint file is missing on this runtime".into()),
            Some(Instant::now() + Duration::from_secs(5)),
        ),
        Reply::Branch(_)
    ));
    assert!(!fdir.join(format!("{cp_del_idem}.tb")).exists());

    // 4. Canceled reconnect in A during shutdown never deletes B's completed download.
    s_a.stop = true;
    s_a.finish_shutdown(rx_a, Duration::from_millis(40));
    assert!(
        s_b.branch
            .data()
            .join(cp_staged)
            .join("manifest.json")
            .is_file()
    );
    assert!(
        s_b.branch
            .data()
            .join(cp_pub)
            .join("manifest.json")
            .is_file()
    );
}

#[test]
fn failed_capture_publication_and_remote_receipts_complete_without_blocking_on_locks() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("nonblock_receipts.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();

    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.supervisor.backend = colab_backend("nonblock-rt");
    session.init_family().unwrap();
    let fdir = branch_dir(&session);
    let family_path = fdir.join("family.json");
    let family_lock = fdir.join("family.lock");
    let cleanup_lock = fdir.join("remote_capture_cleanups.lock");

    // 1. Failed Colab capture publication schedules & dispatches compensating remote delete;
    //    when worker disconnects before confirming, reattached worker retries and confirms.
    let (wtx1, _wrx1) = mpsc::channel();
    let (w1, mut peer1) = FakeWorker::connect(dir.path(), wtx1);
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, w1);

    let cp_pub_fail = "84444444444444444444444444444444";
    let sha_pub = "9".repeat(64);
    storage::inject_pre_persist_write_fault(family_path.clone());
    assert!(matches!(
        session.finish_async_capture(
            branches::PendingCapture {
                checkpoint_id: cp_pub_fail.into(),
                cell: "cell-1".into(),
                run: "run-1".into(),
                names: vec!["x".into()],
                frozen_cells: vec![StoredCell::new("x = 1".into())],
                parent_hash: "0".repeat(64),
                backend: colab_backend("nonblock-rt"),
                review: None,
            },
            serde_json::json!({
                "checkpoint_id": cp_pub_fail,
                "manifest_sha256": sha_pub,
                "size_bytes": 128,
            }),
            None,
            None,
        ),
        Reply::Error { .. }
    ));
    let cmd1 = peer1.recv_cmd();
    assert_eq!(cmd1["command"], "checkpoint_delete");
    assert_eq!(cmd1["checkpoint_id"], cp_pub_fail);

    // Worker disconnects before confirming -> persisted cleanup stays on disk.
    session.on_worker(1, WorkerEvent::Disconnected("died".into()));
    peer1.close();
    assert_eq!(
        session.branch.load_remote_capture_cleanups().unwrap().len(),
        1
    );

    // Reattached worker gen 2 automatically re-dispatches compensating delete;
    // confirming it while remote_capture_cleanups.lock is held NEVER blocks, and flushes after unlock!
    let (wtx2, _wrx2) = mpsc::channel();
    let (w2, mut peer2) = FakeWorker::connect(dir.path(), wtx2);
    session.supervisor.worker_generation = 2;
    install_worker(&mut session, w2);
    let cmd2 = peer2.recv_cmd();
    assert_eq!(cmd2["command"], "checkpoint_delete");
    let req2 = cmd2["request_id"].as_str().unwrap().to_owned();

    let held_cleanup = storage::lock_guard(&cleanup_lock).unwrap();
    let t_cap = Instant::now();
    session.on_worker(
        2,
        WorkerEvent::Checkpoint {
            request_id: req2,
            result: serde_json::json!({"checkpoint_id": cp_pub_fail}),
            error: None,
        },
    );
    assert!(t_cap.elapsed() < Duration::from_millis(300));
    assert!(session.is_remote_capture_cleanup_completed(
        cp_pub_fail,
        "runtimes/nonblock-rt",
        &sha_pub
    ));
    drop(held_cleanup);
    session.flush_deferred_local_work_nonblocking();
    assert!(
        session
            .branch
            .load_remote_capture_cleanups()
            .unwrap()
            .is_empty()
    );
    peer2.close();

    // 2. Confirmed checkpoint delete receipts (active & expired) never block on held family.lock
    //    and complete local cleanup on deferred flush without any worker/Colab call.
    let cp_del_active = "e5000000000000000000000000000002";
    let cp_del_expired = "e5000000000000000000000000000003";
    let sid = session.config.id.clone();
    seed_colab_checkpoint(
        &mut session,
        cp_del_active,
        "nonblock-rt",
        false,
        Some(serde_json::json!({
            "kind": "deleting",
            "session": sid,
            "unresolved": true,
            "op_id": "op-act"
        })),
    );
    seed_colab_checkpoint(
        &mut session,
        cp_del_expired,
        "nonblock-rt",
        false,
        Some(serde_json::json!({
            "kind": "deleting",
            "session": sid,
            "unresolved": true,
            "op_id": "op-exp"
        })),
    );
    let (dtx, drx) = mpsc::sync_channel(1);
    session.supervisor.pending_worker_rpcs.insert(
        "req-del-act".into(),
        PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointDelete {
                checkpoint_id: cp_del_active.into(),
                op_id: Some("op-act".into()),
            },
            recipient: WorkerRpcRecipient::Client(dtx),
            deadline: Instant::now() + CHECKPOINT_TIMEOUT,
        },
    );
    session.supervisor.expired_checkpoints.insert(
        "req-del-exp".into(),
        ExpiredCheckpointOp::Delete {
            checkpoint_id: cp_del_expired.into(),
            op_id: Some("op-exp".into()),
            worker_generation: 2,
            deadline: Instant::now() - Duration::from_secs(1),
        },
    );

    let held_fam = storage::lock_guard(&family_lock).unwrap();
    let t_del = Instant::now();
    session.on_worker(
        2,
        WorkerEvent::Checkpoint {
            request_id: "req-del-act".into(),
            result: serde_json::json!({"checkpoint_id": cp_del_active}),
            error: None,
        },
    );
    session.on_worker(
        2,
        WorkerEvent::Checkpoint {
            request_id: "req-del-exp".into(),
            result: serde_json::json!({"checkpoint_id": cp_del_expired}),
            error: None,
        },
    );
    assert!(t_del.elapsed() < Duration::from_millis(400));
    assert!(matches!(drx.recv().unwrap(), Reply::Error { .. }));
    assert!(session.branch.has_deferred_confirmed_delete(cp_del_active));
    assert!(session.branch.has_deferred_confirmed_delete(cp_del_expired));

    drop(held_fam);
    drop(session.supervisor.worker.take());
    session.flush_deferred_local_work_nonblocking();
    assert!(!fdir.join(format!("{cp_del_active}.tb")).exists());
    assert!(!fdir.join(format!("{cp_del_expired}.tb")).exists());
    let fam_final: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(fam_final["points"].as_array().unwrap().is_empty());
}

#[test]
fn failed_download_verification_under_held_catalog_lock_schedules_both_deferred_cleanup_sets() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("dl_verify_defer.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.init_family().unwrap();

    let cp_id = "b2000000000000000000000000000001";
    let op_id = "op-dl-verify-fail";
    session.supervisor.backend = colab_backend("dl-verify-rt");

    let dl_dir = session.branch.data().join(cp_id);
    let (manifest_sha, _) =
        write_verified_checkpoint_dir(&dl_dir, cp_id, br#"{"kind":"python","value":42}"#);
    let sid = session.config.id.clone();
    let (family_path, _) = seed_colab_checkpoint(
        &mut session,
        cp_id,
        "dl-verify-rt",
        false,
        Some(serde_json::json!({
            "kind": "downloading",
            "session": sid,
            "unresolved": false,
            "op_id": op_id
        })),
    );
    let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
    raw_family["points"][0]["manifest"] = Value::String(manifest_sha);
    storage::write_json(&family_path, &raw_family).unwrap();

    // Queue a helper thread on `family.lock` during the post-persist sync fault so the
    // post-replace verification read fails deterministically past `deadline`.
    let lock_path = branch_dir(&session).join("family.lock");
    let (trigger_tx, trigger_rx) = mpsc::channel::<()>();
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let holder = thread::spawn(move || {
        trigger_rx.recv().unwrap();
        let _ = entered_tx.send(());
        let _held = storage::lock_guard(&lock_path).unwrap();
        let _ = release_rx.recv();
    });
    let deadline = Instant::now() + Duration::from_millis(150);
    storage::inject_post_persist_sync_fault_with_hook(family_path.clone(), move || {
        let _ = trigger_tx.send(());
        let _ = entered_rx.recv();
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep((remaining + Duration::from_millis(25)).max(Duration::from_millis(60)));
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    });

    let reply = session.finish_async_download(
        cp_id,
        Some(op_id),
        serde_json::json!({"checkpoint_id": cp_id}),
        None,
        Some(deadline),
    );
    assert!(matches!(reply, Reply::Error { .. }), "{reply:?}");
    assert!(session.branch.has_deferred_download_clear(cp_id));
    assert!(session.branch.has_deferred_download_cleanup(cp_id));

    let _ = release_tx.send(());
    holder.join().unwrap();

    // Once unlocked, reconciliation observes `downloaded: true`, preserves data, and clears both sets.
    session
        .branch
        .reconcile_deferred_ops(&session.config.id, None)
        .unwrap();
    assert!(!session.branch.has_deferred_download_clear(cp_id));
    assert!(!session.branch.has_deferred_download_cleanup(cp_id));
    assert!(dl_dir.join("0.json").is_file() && dl_dir.join("manifest.json").is_file());
}

#[test]
fn deferred_download_cleanup_preserves_other_sessions_completed_data_and_cleans_uncommitted_on_unlock()
 {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("dl_defer_cleanup.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.init_family().unwrap();
    session.supervisor.backend = colab_backend("dl-defer-rt");

    let fdir = branch_dir(&session);
    let family_path = fdir.join("family.json");
    let family_lock_path = fdir.join("family.lock");
    let budget_lock_path = fdir.parent().unwrap().join("budget.lock");
    let sid = session.config.id.clone();

    let cp_other = "b1111111111111111111111111111111";
    let cp_cap = "a1111111111111111111111111111111";
    let cp_dl = "a2222222222222222222222222222222";
    let cp_late = "a3333333333333333333333333333333";
    let cp_del = "a4444444444444444444444444444444";

    for (cp, pending) in [
        (
            cp_other,
            serde_json::json!({"kind": "downloading", "session": sid, "unresolved": false}),
        ),
        (
            cp_dl,
            serde_json::json!({"kind": "downloading", "session": sid, "unresolved": false}),
        ),
        (
            cp_late,
            serde_json::json!({"kind": "downloading", "session": sid, "unresolved": false}),
        ),
        (
            cp_del,
            serde_json::json!({"kind": "deleting", "session": sid, "unresolved": true}),
        ),
    ] {
        seed_colab_checkpoint(&mut session, cp, "dl-defer-rt", false, Some(pending));
    }
    session.branch.mark_unresolved_delete(cp_del);

    // 1. Capture publication under held `budget.lock` respects `op_deadline` and retains remote cleanup.
    {
        let _held_budget = storage::lock_guard(&budget_lock_path).unwrap();
        let t0 = Instant::now();
        let cap_reply = session.finish_async_capture(
            branches::PendingCapture {
                checkpoint_id: cp_cap.into(),
                cell: session.notebook.cells[0].id.clone(),
                run: "run-1".into(),
                names: vec!["x".into()],
                frozen_cells: session.notebook.cells.clone(),
                parent_hash: "e".repeat(64),
                backend: colab_backend("dl-defer-rt"),
                review: None,
            },
            serde_json::json!({
                "checkpoint_id": cp_cap,
                "manifest_sha256": "f".repeat(64),
                "size_bytes": 64
            }),
            None,
            Some(Instant::now() + Duration::from_millis(70)),
        );
        assert!(t0.elapsed() < Duration::from_millis(600));
        assert!(matches!(
            cap_reply,
            Reply::Error {
                ref code,
                cause: Some(ErrorCause::Disconnected),
                ..
            } if code == "unavailable"
        ));
        assert!(session.remote_cleanups.has_dirty() || session.remote_cleanups.has_synced());
    }
    session.flush_deferred_local_work_nonblocking();
    assert!(
        session
            .branch
            .load_remote_capture_cleanups()
            .unwrap()
            .iter()
            .any(|entry| entry.checkpoint_id == cp_cap)
    );

    // 2. Under held `family.lock`:
    //    - Another session completes `cp_other` (`downloaded: true`, `pending_op: null`);
    //    - Live session fails to commit `cp_other` and `cp_dl`, plus handles expired `cp_late` download
    //      and expired `cp_del` delete error without blocking or removing dirs without lock ownership.
    let other_dir = session.branch.data().join(cp_other);
    fs::create_dir_all(&other_dir).unwrap();
    let other_payload = other_dir.join("checkpoint.bin");
    fs::write(&other_payload, b"session-2-completed-payload").unwrap();

    let dl_dir = session.branch.data().join(cp_dl);
    fs::create_dir_all(&dl_dir).unwrap();
    fs::write(dl_dir.join("data.bin"), b"partial").unwrap();

    let late_dir = session.branch.data().join(cp_late);
    fs::create_dir_all(&late_dir).unwrap();
    fs::write(late_dir.join("late.bin"), b"late-bytes").unwrap();

    let held_family = storage::lock_guard(&family_lock_path).unwrap();
    let mut fam: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let other_pt = fam["points"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|p| p["info"]["id"] == cp_other)
        .unwrap();
    other_pt["info"]["downloaded"] = Value::Bool(true);
    other_pt["pending_op"] = Value::Null;
    storage::write_json(&family_path, &fam).unwrap();

    assert!(!session.stop);
    let other_reply = session.finish_async_download(
        cp_other,
        None,
        serde_json::json!({"checkpoint_id": cp_other}),
        None,
        Some(Instant::now() + Duration::from_millis(50)),
    );
    assert!(matches!(
        other_reply,
        Reply::Error {
            ref code,
            cause: Some(ErrorCause::Disconnected),
            ..
        } if code == "unavailable"
    ));
    assert_eq!(
        fs::read(&other_payload).unwrap(),
        b"session-2-completed-payload"
    );

    let t1 = Instant::now();
    let dl_reply = session.finish_async_download(
        cp_dl,
        None,
        serde_json::json!({"checkpoint_id": cp_dl}),
        None,
        Some(Instant::now() + Duration::from_millis(70)),
    );
    assert!(t1.elapsed() < Duration::from_millis(600));
    assert!(matches!(
        dl_reply,
        Reply::Error {
            ref code,
            cause: Some(ErrorCause::Disconnected),
            ..
        } if code == "unavailable"
    ));
    assert!(dl_dir.exists());
    assert!(session.branch.has_deferred_download_clear(cp_dl));
    assert!(session.branch.has_deferred_download_cleanup(cp_dl));

    let t2 = Instant::now();
    session.handle_expired_checkpoint_event(
        ExpiredCheckpointOp::Download {
            checkpoint_id: cp_late.into(),
            op_id: None,
            worker_generation: 1,
            deadline: Instant::now() - Duration::from_millis(10),
        },
        serde_json::json!({"checkpoint_id": cp_late}),
        None,
    );
    assert!(t2.elapsed() < Duration::from_millis(400));
    assert!(late_dir.exists());
    assert!(session.branch.has_deferred_download_cleanup(cp_late));

    let t3 = Instant::now();
    session.handle_expired_checkpoint_event(
        ExpiredCheckpointOp::Delete {
            checkpoint_id: cp_del.into(),
            op_id: None,
            worker_generation: 1,
            deadline: Instant::now() - Duration::from_millis(10),
        },
        Value::Null,
        Some("remote 503".into()),
    );
    assert!(t3.elapsed() < Duration::from_millis(400));
    drop(held_family);

    // 3. On unlock, reconcile preserves `cp_other`'s `downloaded: true` data while removing
    //    uncommitted `dl_dir` and `late_dir` and clearing their `pending_op` markers.
    session
        .branch
        .reconcile_deferred_ops(&session.config.id, None)
        .unwrap();
    assert_eq!(
        fs::read(&other_payload).unwrap(),
        b"session-2-completed-payload"
    );
    assert!(!dl_dir.exists());
    assert!(!late_dir.exists());
    assert!(!session.branch.has_deferred_download_cleanup(cp_dl));
    assert!(!session.branch.has_deferred_download_cleanup(cp_late));
    let fam_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
    for cp in [cp_dl, cp_late] {
        let pt = fam_after["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["info"]["id"] == cp)
            .unwrap();
        assert!(pt["pending_op"].is_null());
    }

    // 4. Confirmed delayed remote delete still reconciles and removes `cp_del`.
    session.handle_expired_checkpoint_event(
        ExpiredCheckpointOp::Delete {
            checkpoint_id: cp_del.into(),
            op_id: None,
            worker_generation: 1,
            deadline: Instant::now() - Duration::from_millis(10),
        },
        serde_json::json!({"checkpoint_id": cp_del}),
        None,
    );
    let fam_final: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(
        fam_final["points"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["info"]["id"] != cp_del)
    );
}

#[test]
fn checkpoint_timeout_and_child_restore_status_defer_under_held_catalog_lock() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("cp_timeout_lock.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.init_family().unwrap();

    let cp_dl = "91111111111111111111111111111111";
    let cp_del = "92222222222222222222222222222222";
    let backend = colab_backend("cp-timeout-rt");
    session.supervisor.backend = backend.clone();
    let (family_path, _) = seed_colab_checkpoint(&mut session, cp_dl, "cp-timeout-rt", false, None);
    seed_colab_checkpoint(&mut session, cp_del, "cp-timeout-rt", false, None);
    let lock_path = branch_dir(&session).join("family.lock");

    let (wtx, _wrx) = mpsc::channel();
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, FakeWorker::silent(dir.path(), wtx));

    // (A) Download timeout under held `family.lock` replies immediately and reconciles on unlock.
    let (dl_tx, dl_rx) = mpsc::sync_channel(1);
    assert!(
        session
            .try_defer_async_request(
                &Request::Branch {
                    action: BranchRequest::DownloadCheckpoint {
                        checkpoint: cp_dl.into(),
                    },
                },
                "cli",
                dl_tx,
                Some(Instant::now() + Duration::from_secs(5)),
            )
            .is_none()
    );
    let dl_req_id = session
        .supervisor
        .pending_worker_rpcs
        .keys()
        .next()
        .cloned()
        .unwrap();
    session
        .supervisor
        .pending_worker_rpcs
        .get_mut(&dl_req_id)
        .unwrap()
        .deadline = Instant::now() - Duration::from_millis(10);
    {
        let _held = storage::lock_guard(&lock_path).unwrap();
        let t0 = Instant::now();
        assert!(session.expire_worker_rpcs());
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert!(matches!(
            dl_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Reply::Error {
                cause: Some(ErrorCause::Disconnected),
                ..
            }
        ));
    }
    session
        .branch
        .reconcile_deferred_ops(&session.config.id, None)
        .unwrap();
    let fam_after_dl: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(
        fam_after_dl["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["info"]["id"] == cp_dl)
            .unwrap()["pending_op"]
            .is_null()
    );

    // (B) Delete timeout under held `family.lock` replies immediately, keeps `unresolved: true`,
    //     and confirmed late delete still removes the checkpoint.
    let (del_tx, del_rx) = mpsc::sync_channel(1);
    assert!(
        session
            .try_defer_async_request(
                &Request::Branch {
                    action: BranchRequest::DeleteCheckpoint {
                        checkpoint: cp_del.into(),
                    },
                },
                "cli",
                del_tx,
                Some(Instant::now() + Duration::from_secs(5)),
            )
            .is_none()
    );
    let del_req_id = session
        .supervisor
        .pending_worker_rpcs
        .keys()
        .next()
        .cloned()
        .unwrap();
    session
        .supervisor
        .pending_worker_rpcs
        .get_mut(&del_req_id)
        .unwrap()
        .deadline = Instant::now() - Duration::from_millis(10);
    {
        let _held = storage::lock_guard(&lock_path).unwrap();
        let t0 = Instant::now();
        assert!(session.expire_worker_rpcs());
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert!(matches!(
            del_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Reply::Error {
                cause: Some(ErrorCause::Disconnected),
                ..
            }
        ));
    }
    let fam_tmo: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let del_pt = fam_tmo["points"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["info"]["id"] == cp_del)
        .unwrap();
    assert_eq!(del_pt["pending_op"]["kind"], "deleting");
    assert_eq!(del_pt["pending_op"]["unresolved"], true);
    session.on_worker(
        1,
        WorkerEvent::Checkpoint {
            request_id: del_req_id,
            result: serde_json::json!({"checkpoint_id": cp_del}),
            error: None,
        },
    );
    let fam_del_done: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(
        fam_del_done["points"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["info"]["id"] != cp_del)
    );

    // (C) Child branch reconnect failure under held `family.lock` defers `restore_status(false)`
    //     without blocking and commits `available = false` once unlocked.
    let child_id = "93333333333333333333333333333333";
    let child_dir = branch_dir(&session).join(child_id);
    fs::create_dir_all(&child_dir).unwrap();
    let child_nb_path = child_dir.join("notebook.tb");
    let mut child_nb = session.notebook.clone();
    storage::write_notebook(&child_nb_path, &mut child_nb).unwrap();
    let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let parent_id = raw_family["nodes"][0]["info"]["id"].clone();
    raw_family["nodes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "info": {
                "id": child_id,
                "name": "child",
                "path": child_nb_path,
                "parent": parent_id,
                "checkpoint": cp_dl,
                "inherited": 1,
                "session": null,
                "available": true,
                "last_run": null,
                "compute": "Colab · T4"
            },
            "marks": {},
            "local_copy": null
        }));
    storage::write_json(&family_path, &raw_family).unwrap();

    let (ctx, _crx) = mpsc::channel();
    let mut child_session = dummy_session_with(dir.path(), Some(child_nb_path), ctx);
    assert!(child_session.branch.child());
    child_session.supervisor.backend = backend.clone();
    child_session.supervisor.worker_generation = 0;

    {
        let _held = storage::lock_guard(&lock_path).unwrap();
        let (rec_tx, rec_rx) = mpsc::sync_channel(1);
        let t0 = Instant::now();
        child_session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Download {
                checkpoint_id: cp_dl.into(),
                manifest: "c".repeat(64),
                op_id: None,
            },
            0,
            backend,
            Instant::now() - Duration::from_millis(10),
            branches::ReconnectWorkerOutcome::LaunchFailed(anyhow::anyhow!(
                "simulated reconnect failure"
            )),
            None,
            rec_tx,
        );
        assert!(t0.elapsed() < Duration::from_millis(400));
        assert!(matches!(
            rec_rx.recv_timeout(Duration::from_millis(200)).unwrap(),
            Reply::Error { .. }
        ));
        assert!(child_session.branch.has_pending_deferred_reconciliation());
        let fam_locked: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(fam_locked["nodes"][1]["info"]["available"], true);
    }

    child_session
        .branch
        .reconcile_deferred_ops(&child_session.config.id, None)
        .unwrap();
    assert!(!child_session.branch.has_pending_deferred_reconciliation());
    let fam_child: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let child_node = fam_child["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["info"]["id"] == child_id)
        .unwrap();
    assert_eq!(child_node["info"]["available"], false);
}

#[test]
fn failed_inspection_child_branch_restore_retires_colab_worker_in_background() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let real_py = test_python(dir.path());
    let nb_path = dir.path().join("child_colab_restore.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.init_family().unwrap();

    let cp_id = "d1111111111111111111111111111111";
    let (family_path, _) =
        seed_colab_checkpoint(&mut session, cp_id, "restore-timeout-rt", false, None);
    let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
    raw_family["nodes"][0]["info"]["checkpoint"] = Value::String(cp_id.into());
    raw_family["nodes"][0]["info"]["inherited"] = Value::from(1);
    storage::write_json(&family_path, &raw_family).unwrap();

    // Executable wrapper around real Python: announces ready (v2), logs `checkpoint_restore`
    // without replying so restore times out at 500ms, then sleeps 3.0s after EOF before exit.
    let restore_log = dir.path().join("restore_received.log");
    let slow_drop_py = dir.path().join("slow_drop_worker_py.sh");
    let script = format!(
        "#!/bin/sh\nwhile [ \"$#\" -gt 0 ] && [ \"$1\" != \"-c\" ]; do shift; done\nshift\nshift\nfd=\"$1\"\nexec \"{}\" -c 'import json, os, socket, sys, time\nwith socket.socket(fileno=int(sys.argv[1])) as sock:\n    sock.sendall((json.dumps({{\"event\":\"ready\",\"version\":2,\"pid\":os.getpid(),\"python_version\":\"3.12.0\",\"rss_bytes\":1024}}) + \"\\n\").encode(\"utf-8\"))\n    with sock.makefile(\"rb\") as ch:\n        for line in ch:\n            with open(r\"{}\", \"ab\") as f:\n                f.write(line)\ntime.sleep(3.0)\n' \"$fd\"\n",
        real_py.display(),
        restore_log.display(),
    );
    fs::write(&slow_drop_py, script).unwrap();
    fs::set_permissions(&slow_drop_py, fs::Permissions::from_mode(0o700)).unwrap();

    session.branch.inherited = 1;
    session.supervisor.backend = crate::colab::KernelBackend::Local;
    session.config.python = slow_drop_py;
    session.supervisor.python_verified = true;
    assert!(session.supervisor.worker.is_none());

    let t0 = Instant::now();
    let res = session
        .try_defer_worker_rpc(
            &Request::Variables,
            "cli",
            Some(Instant::now() + Duration::from_millis(500)),
        )
        .unwrap();
    let elapsed = t0.elapsed();
    let err = res.err().expect("timed-out restore must return Err");
    assert!(
        elapsed < Duration::from_millis(1800),
        "failed restore must retire ready worker in background instead of blocking 3s+ (took {elapsed:?}, err={})",
        err.message
    );
    assert!(session.supervisor.worker.is_none());
    assert!(!session.supervisor.background_release_tasks.is_empty());
    assert!(
        fs::read_to_string(&restore_log)
            .unwrap_or_default()
            .contains("checkpoint_restore")
    );
    session.join_background_tasks();
}

#[test]
fn checkpoint_reconnect_task_tracked_canceled_and_joined_through_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("reconnect_track.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
    session.init_family().unwrap();

    let cp_dl = "e1111111111111111111111111111111";
    let backend = colab_backend("reconnect-track-rt");
    session.supervisor.backend = backend.clone();
    let sid = session.config.id.clone();
    let (family_path, _) = seed_colab_checkpoint(
        &mut session,
        cp_dl,
        "reconnect-track-rt",
        false,
        Some(serde_json::json!({"kind": "downloading", "session": sid, "unresolved": false})),
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let saw_cancel_bg = saw_cancel.clone();
    let task_finished = Arc::new(AtomicBool::new(false));
    let task_finished_bg = task_finished.clone();
    let worker_pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let worker_pid_bg = worker_pid.clone();
    let commands_bg = tx.clone();
    let cwd_bg = dir.path().to_path_buf();
    let (rc_resp_tx, rc_resp_rx) = mpsc::sync_channel(1);

    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !cancel_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        saw_cancel_bg.store(cancel_bg.load(Ordering::SeqCst), Ordering::SeqCst);
        let (wtx, wrx) = mpsc::channel();
        let worker = FakeWorker::silent(&cwd_bg, wtx);
        worker_pid_bg.store(worker.info().pid, Ordering::SeqCst);
        let _ = commands_bg.send(Message::Async(Box::new(
            AsyncResult::CheckpointWorkerReconnected {
                action: branches::PendingReconnectCheckpoint::Download {
                    checkpoint_id: cp_dl.into(),
                    manifest: "c".repeat(64),
                    op_id: None,
                },
                expected_generation: 0,
                expected_backend: backend,
                deadline: Instant::now() + Duration::from_secs(10),
                outcome: branches::ReconnectWorkerOutcome::Ready {
                    worker: Box::new(worker),
                    rx: wrx,
                    restored: false,
                },
                colab_probe: None,
                respond: rc_resp_tx,
            },
        )));
        task_finished_bg.store(true, Ordering::SeqCst);
    });
    session.exclusive_op = ExclusiveOp::CheckpointReconnect {
        cancel,
        task: Some(handle),
    };

    let t0 = Instant::now();
    assert_eq!(
        send_request(&mut session, Request::Stop { force: true }, "cli"),
        Reply::Ok
    );
    assert!(t0.elapsed() < Duration::from_millis(500));

    drop(tx);
    session.finish_shutdown(rx, Duration::from_secs(2));

    assert!(saw_cancel.load(Ordering::SeqCst));
    assert!(task_finished.load(Ordering::SeqCst));
    assert!(matches!(
        rc_resp_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        Reply::Error { ref code, .. } if code == "conflict"
    ));
    assert!(session.supervisor.worker.is_none());
    let pid = worker_pid.load(Ordering::SeqCst);
    assert!(pid > 0);
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    assert!(!alive, "late worker child pid {pid} must be reaped");
    let raw_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(raw_after["points"][0]["pending_op"].is_null());
}

#[test]
fn checkpoint_reconnect_interpreter_discovery_uses_remaining_op_deadline() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("reconnect_py_deadline.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();

    let slow_py = dir.path().join("slow_python.sh");
    fs::write(&slow_py, "#!/bin/sh\nsleep 5\n").unwrap();
    fs::set_permissions(&slow_py, fs::Permissions::from_mode(0o700)).unwrap();

    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
    session.config.explicit_python = Some(slow_py.clone());
    session.config.python = slow_py;
    session.supervisor.python_verified = false;
    session.init_family().unwrap();

    let cp_id = "b1111111111111111111111111111111";
    session.supervisor.backend = colab_backend("reconnect-py-rt");
    let (family_path, _) =
        seed_colab_checkpoint(&mut session, cp_id, "reconnect-py-rt", false, None);

    // DownloadCheckpoint reconnect path bounds interpreter verification by remaining `op_deadline`.
    let t0 = Instant::now();
    let err = session
        .start_deferred_branch_op(
            &BranchRequest::DownloadCheckpoint {
                checkpoint: cp_id.into(),
            },
            "cli",
            Instant::now() + Duration::from_millis(250),
        )
        .err()
        .expect("slow interpreter probe must fail at op_deadline");
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!(err.code, "unavailable");
    assert!(err.message.contains("timed out"), "{}", err.message);
    let fam_after_dl: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(fam_after_dl["points"][0]["pending_op"].is_null());

    // DeleteCheckpoint reconnect path likewise honors remaining `op_deadline`.
    let t1 = Instant::now();
    let err_del = session
        .start_deferred_branch_op(
            &BranchRequest::DeleteCheckpoint {
                checkpoint: cp_id.into(),
            },
            "cli",
            Instant::now() + Duration::from_millis(250),
        )
        .err()
        .expect("delete reconnect interpreter probe must fail at op_deadline");
    assert!(t1.elapsed() < Duration::from_secs(2));
    assert_eq!(err_del.code, "unavailable");
    assert!(err_del.message.contains("timed out"), "{}", err_del.message);
}
