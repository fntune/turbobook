//! Guided review capacity, idempotency, batching, inherited anchors, and checkpoint review approval tests.

use super::*;
use crate::branches::BranchRequest;
use crate::guided::{Action, BranchProposal, Candidate, Decision, Mode, Policy, Submission};

#[test]
fn review_capacity_and_idempotency_survive_turns_restarts_disconnects_and_switches() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("reviews_cap.tb");
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);

    // 1. Approved active data receipt in open turn "data-turn" survives capacity pressure.
    let Reply::Review(data_review) = session
        .request(
            Request::SubmitReview {
                item: Submission {
                    turn: "data-turn".into(),
                    request_id: "data-req-0".into(),
                    policy: Policy {
                        mode: Mode::Explore,
                        explore_turbo: true,
                        live_turbo: false,
                    },
                    anchor: None,
                    action: Action::Preview { name: "df".into() },
                },
            },
            "agent:data",
        )
        .unwrap()
    else {
        panic!();
    };
    session.finish_review_data(
        &data_review.id,
        Reply::Exploration(serde_json::json!({"value": "important_table"})),
    );

    // 2. Fill remaining 1,023 slots with Live Turbo reviews (>128 old pending cap).
    let mut first_live_id = String::new();
    for i in 0..1023usize {
        let turn = format!("cap-turn-{}", i / 10);
        let Reply::Review(review) = session
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: turn.clone(),
                        request_id: format!("cap-req-{i}"),
                        policy: Policy {
                            mode: Mode::Live,
                            explore_turbo: false,
                            live_turbo: true,
                        },
                        anchor: None,
                        action: Action::Cells {
                            cells: vec![Candidate {
                                cell: None,
                                revision: None,
                                kind: CellKind::Code,
                                source: format!("k = {i}"),
                            }],
                            run: false,
                        },
                    },
                },
                "agent:cap",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(review.decision.is_some());
        if i == 0 {
            first_live_id = review.id;
        }
        if i % 10 == 9 || i == 1022 {
            session
                .request(
                    Request::EndAgentTurn {
                        turn,
                        cancel: false,
                    },
                    "agent:cap",
                )
                .unwrap();
        }
    }
    let cells_before = session.notebook.cells.len();

    // 1,025th distinct submission rejects without evicting earlier idempotency or active data.
    let overflow_err = session
        .request(
            Request::SubmitReview {
                item: Submission {
                    turn: "cap-overflow".into(),
                    request_id: "overflow-req".into(),
                    policy: Policy {
                        mode: Mode::Live,
                        explore_turbo: false,
                        live_turbo: true,
                    },
                    anchor: None,
                    action: Action::Cells {
                        cells: vec![Candidate {
                            cell: None,
                            revision: None,
                            kind: CellKind::Code,
                            source: "overflow = 1".into(),
                        }],
                        run: false,
                    },
                },
            },
            "agent:cap",
        )
        .unwrap_err();
    assert!(
        overflow_err
            .message
            .contains("Too many recent review requests")
    );
    assert_eq!(session.notebook.cells.len(), cells_before);

    // Replaying very first request hits compact idempotency without duplicating cells.
    let Reply::Review(replayed) = session
        .request(
            Request::SubmitReview {
                item: Submission {
                    turn: "cap-turn-0".into(),
                    request_id: "cap-req-0".into(),
                    policy: Policy {
                        mode: Mode::Live,
                        explore_turbo: false,
                        live_turbo: true,
                    },
                    anchor: None,
                    action: Action::Cells {
                        cells: vec![Candidate {
                            cell: None,
                            revision: None,
                            kind: CellKind::Code,
                            source: "k = 0".into(),
                        }],
                        run: false,
                    },
                },
            },
            "agent:cap",
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(replayed.id, first_live_id);
    assert_eq!(session.notebook.cells.len(), cells_before);

    let Reply::Exploration(val) = session
        .request(Request::ReviewedData { id: data_review.id }, "agent:data")
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(val["value"], "important_table");

    // 3. Pending undecided reviews stay capped at 128 and survive EndAgentTurn for Cells.
    let mut s_pend = dummy_session(dir.path());
    for i in 0..128usize {
        let Reply::Review(r) = s_pend
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "pending-turn".into(),
                        request_id: format!("pending-{i}"),
                        policy: Policy {
                            mode: Mode::Explore,
                            explore_turbo: false,
                            live_turbo: false,
                        },
                        anchor: None,
                        action: Action::Cells {
                            cells: vec![Candidate {
                                cell: None,
                                revision: None,
                                kind: CellKind::Code,
                                source: format!("p = {i}"),
                            }],
                            run: false,
                        },
                    },
                },
                "agent:1",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(r.decision.is_none());
    }
    assert!(
        s_pend
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "pending-turn".into(),
                        request_id: "pending-128".into(),
                        policy: Policy {
                            mode: Mode::Explore,
                            explore_turbo: false,
                            live_turbo: false,
                        },
                        anchor: None,
                        action: Action::Cells {
                            cells: vec![Candidate {
                                cell: None,
                                revision: None,
                                kind: CellKind::Code,
                                source: "overflow".into(),
                            }],
                            run: false,
                        },
                    },
                },
                "agent:1",
            )
            .unwrap_err()
            .message
            .contains("Too many pending requests")
    );
    s_pend
        .request(
            Request::EndAgentTurn {
                turn: "pending-turn".into(),
                cancel: false,
            },
            "agent:1",
        )
        .unwrap();
    assert_eq!(s_pend.guided.pending().len(), 128);

    // 4. Session-level mutation idempotency, GetReview, and ReviewStatus survive
    //    EndAgentTurn compaction, kernel restart, worker disconnect, and backend switch.
    let mut s_idem = dummy_session(dir.path());
    let actor = "agent:live@codex";
    let submission = Submission {
        turn: "turn-idem".into(),
        request_id: "req-idem".into(),
        policy: Policy {
            mode: Mode::Live,
            explore_turbo: false,
            live_turbo: true,
        },
        anchor: None,
        action: Action::Cells {
            cells: vec![Candidate {
                kind: CellKind::Code,
                source: "val = 42".into(),
                cell: None,
                revision: None,
            }],
            run: false,
        },
    };
    let Reply::Review(first) = s_idem
        .request(
            Request::SubmitReview {
                item: submission.clone(),
            },
            actor,
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(first.decision, Some(Decision::Add));
    s_idem
        .request(
            Request::EndAgentTurn {
                turn: "turn-idem".into(),
                cancel: false,
            },
            actor,
        )
        .unwrap();
    s_idem
        .request(Request::RestartKernel { python: None }, "cli")
        .unwrap();
    assert!(s_idem.guided.pending().is_empty());

    let Reply::Review(retried_restart) = s_idem
        .request(
            Request::SubmitReview {
                item: submission.clone(),
            },
            actor,
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(retried_restart.id, first.id);
    assert_eq!(s_idem.notebook.cells.len(), 1);

    let Reply::Review(got_get) = s_idem
        .request(
            Request::GetReview {
                id: first.id.clone(),
            },
            actor,
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(got_get.decision, Some(Decision::Add));
    let Reply::Review(got_status) = s_idem
        .request(
            Request::ReviewStatus {
                id: first.id.clone(),
            },
            actor,
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(got_status.decision, Some(Decision::Add));

    // Worker disconnect and backend switch also preserve session-level idempotency.
    let (wtx, _wrx) = mpsc::channel();
    s_idem.supervisor.worker_generation += 1;
    let wgen = s_idem.supervisor.worker_generation;
    install_worker(&mut s_idem, FakeWorker::silent(dir.path(), wtx));
    s_idem.on_worker(wgen, WorkerEvent::Disconnected("crash".into()));
    let Reply::Review(after_disc) = s_idem
        .request(
            Request::SubmitReview {
                item: submission.clone(),
            },
            actor,
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(after_disc.id, first.id);

    s_idem.finish_backend_switch(crate::colab::KernelBackend::Local, None, "cli");
    let Reply::Review(after_switch) = s_idem
        .request(Request::SubmitReview { item: submission }, actor)
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(after_switch.id, first.id);
    assert_eq!(s_idem.notebook.cells.len(), 1);

    let missing = s_idem
        .request(
            Request::GetReview {
                id: "nonexistent-review".into(),
            },
            actor,
        )
        .unwrap_err();
    assert_eq!(missing.cause, Some(ErrorCause::NotFound));
}

#[test]
fn mixed_review_batch_and_u64_max_prevalidation() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());
    let add_cell = |s: &mut Session, kind: CellKind, src: &str| {
        let Reply::Cell(c) = s
            .request(
                Request::Add {
                    kind,
                    source: src.into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        c
    };
    let ca = add_cell(&mut session, CellKind::Code, "a = 1");
    let cb = add_cell(&mut session, CellKind::Code, "b = 1");
    let cc = add_cell(&mut session, CellKind::Code, "c = 1");

    // Insert X after A, then Edit C in the same batch: B stays untouched, C edits at shifted index.
    let Reply::Review(review) = session
        .submit_review(
            Submission {
                turn: "turn-mix".into(),
                request_id: "req-mix".into(),
                policy: Policy {
                    mode: Mode::Live,
                    explore_turbo: false,
                    live_turbo: false,
                },
                anchor: Some((ca.id.clone(), 1)),
                action: Action::Cells {
                    cells: vec![
                        Candidate {
                            cell: None,
                            revision: None,
                            kind: CellKind::Code,
                            source: "x = 1".into(),
                        },
                        Candidate {
                            cell: Some(cc.id.clone()),
                            revision: Some(1),
                            kind: CellKind::Code,
                            source: "c = 2".into(),
                        },
                    ],
                    run: true,
                },
            },
            "agent:mix",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Review(resolved) = session
        .resolve_review(&review.id, Decision::Run, "user")
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(session.notebook.cells.len(), 4);
    assert_eq!(session.notebook.cells[1].source, "x = 1");
    assert_eq!(session.notebook.cells[2].id, cb.id);
    assert_eq!(session.notebook.cells[2].source, "b = 1");
    assert_eq!(session.notebook.cells[3].id, cc.id);
    assert_eq!(session.notebook.cells[3].source, "c = 2");
    assert_eq!(session.revisions[&cc.id], 2);
    assert_eq!(resolved.runs.len(), 2);

    // Prevalidate u64::MAX before mutating either SetSqlMeta or batch review cells.
    let sql_cell = add_cell(&mut session, CellKind::Sql, "SELECT 1");
    session.revisions.insert(sql_cell.id.clone(), u64::MAX);
    session
        .highest_reserved_revisions
        .insert(sql_cell.id.clone(), u64::MAX);
    let sql_idx = session
        .notebook
        .cells
        .iter()
        .position(|c| c.id == sql_cell.id)
        .unwrap();
    session.notebook.cells[sql_idx].set_source_revision(u64::MAX);
    let err = session
        .request(
            Request::SetSqlMeta {
                id: sql_cell.id.clone(),
                connection: Some("analytics".into()),
                into: Some("df".into()),
                expected_revision: Some(u64::MAX),
            },
            "cli",
        )
        .unwrap_err();
    assert!(err.message.contains("u64::MAX"));
    assert_eq!(session.notebook.cells[sql_idx].sql_connection(), None);
    assert_eq!(session.notebook.cells[sql_idx].sql_into(), None);

    // Batch review with a valid first edit + u64::MAX second edit aborts atomically.
    session.revisions.insert(cb.id.clone(), u64::MAX);
    session
        .highest_reserved_revisions
        .insert(cb.id.clone(), u64::MAX);
    let cb_idx = session
        .notebook
        .cells
        .iter()
        .position(|c| c.id == cb.id)
        .unwrap();
    session.notebook.cells[cb_idx].set_source_revision(u64::MAX);
    let Reply::Review(ovf_rev) = session
        .submit_review(
            Submission {
                turn: "turn-ovf".into(),
                request_id: "req-ovf".into(),
                policy: Policy {
                    mode: Mode::Live,
                    explore_turbo: false,
                    live_turbo: false,
                },
                anchor: None,
                action: Action::Cells {
                    cells: vec![
                        Candidate {
                            cell: Some(ca.id.clone()),
                            revision: Some(1),
                            kind: CellKind::Code,
                            source: "a = 999".into(),
                        },
                        Candidate {
                            cell: Some(cb.id),
                            revision: Some(u64::MAX),
                            kind: CellKind::Code,
                            source: "b = 999".into(),
                        },
                    ],
                    run: false,
                },
            },
            "agent:mix",
        )
        .unwrap()
    else {
        panic!();
    };
    assert!(
        session
            .resolve_review(&ovf_rev.id, Decision::Add, "user")
            .unwrap_err()
            .message
            .contains("u64::MAX")
    );
    assert_eq!(session.notebook.cells[0].source, "a = 1");
    assert_eq!(session.revisions[&ca.id], 1);
}

#[test]
fn candidate_anchor_on_inherited_cell_clamps_insertion_while_edit_stays_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("branch_anchor.tb");
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);

    let mut ids = Vec::new();
    for src in ["inherited_0 = 0", "inherited_1 = 1", "editable_2 = 2"] {
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: src.into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        ids.push((cell.id, cell.revision));
    }
    session.branch.inherited = 2;

    let err = session
        .request(
            Request::SubmitReview {
                item: Submission {
                    turn: "t1".into(),
                    request_id: "edit-inh".into(),
                    policy: Policy {
                        mode: Mode::Live,
                        explore_turbo: false,
                        live_turbo: false,
                    },
                    anchor: None,
                    action: Action::Cells {
                        cells: vec![Candidate {
                            cell: Some(ids[0].0.clone()),
                            revision: Some(ids[0].1),
                            kind: CellKind::Code,
                            source: "hacked = 1".into(),
                        }],
                        run: false,
                    },
                },
            },
            "agent:1",
        )
        .unwrap_err();
    assert!(err.message.contains("Inherited cells are read-only"));

    let Reply::Review(pending) = session
        .request(
            Request::SubmitReview {
                item: Submission {
                    turn: "t1".into(),
                    request_id: "ins-inh-anchor".into(),
                    policy: Policy {
                        mode: Mode::Live,
                        explore_turbo: false,
                        live_turbo: false,
                    },
                    anchor: Some(ids[0].clone()),
                    action: Action::Cells {
                        cells: vec![Candidate {
                            cell: None,
                            revision: None,
                            kind: CellKind::Code,
                            source: "inserted_after_inherited = 3".into(),
                        }],
                        run: false,
                    },
                },
            },
            "agent:1",
        )
        .unwrap()
    else {
        panic!();
    };
    session
        .request(
            Request::ResolveReview {
                id: pending.id,
                decision: Decision::Add,
            },
            "cli",
        )
        .unwrap();
    assert_eq!(session.notebook.cells.len(), 4);
    assert_eq!(
        session.notebook.cells[2].source,
        "inserted_after_inherited = 3"
    );
    assert_eq!(session.notebook.cells[3].source, "editable_2 = 2");
}

#[test]
fn approved_checkpoint_review_blocks_concurrent_reject_handles_early_failure_and_budget_lock() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("review_cp.tb");
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
    session.init_family().unwrap();

    let (wtx, wrx) = mpsc::channel();
    let (worker, mut peer) = FakeWorker::connect(dir.path(), wtx);
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, worker);
    session.spawn_worker_forwarder(1, wrx);

    // 1. Run cell so checkpoint capture has a valid last run.
    let Reply::Run(_) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "x = 1".into(),
                index: None,
                run: Some("r-cp".into()),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.advance();
    let exec_cmd = peer.recv_cmd();
    assert_eq!(exec_cmd["command"], "execute");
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

    // 2. Submit & approve checkpoint review -> blocks concurrent Reject & EndAgentTurn(cancel).
    let make_cp_sub = |turn: &str, req: &str| Submission {
        turn: turn.into(),
        request_id: req.into(),
        policy: Policy {
            mode: Mode::Explore,
            explore_turbo: false,
            live_turbo: false,
        },
        anchor: None,
        action: Action::Branch {
            proposal: BranchProposal::CreateCheckpoint {
                names: vec!["x".into()],
            },
        },
    };
    let Reply::Review(review) = session
        .request(
            Request::SubmitReview {
                item: make_cp_sub("turn-cp-1", "req-cp-1"),
            },
            "agent:1",
        )
        .unwrap()
    else {
        panic!();
    };

    let (approve_tx, approve_rx) = mpsc::sync_channel(1);
    let (_s1, s1_rx) = mpsc::channel();
    session.handle_request_message_with_deadline(
        Envelope {
            version: 1,
            actor: "user".into(),
            request: Request::ResolveReview {
                id: review.id.clone(),
                decision: Decision::Allow,
            },
        },
        approve_tx,
        s1_rx,
        None,
    );
    assert!(session.has_checkpoint_in_flight());
    let cap_cmd = peer.recv_cmd();
    assert_eq!(cap_cmd["command"], "checkpoint_capture");

    let reject_err = session
        .request(
            Request::ResolveReview {
                id: review.id.clone(),
                decision: Decision::Reject,
            },
            "user",
        )
        .unwrap_err();
    assert!(reject_err.message.contains("already being resolved"));

    session
        .request(
            Request::EndAgentTurn {
                turn: "turn-cp-1".into(),
                cancel: true,
            },
            "agent:1",
        )
        .unwrap();
    assert_eq!(session.guided.review(&review.id).unwrap().decision, None);

    // Complete capture -> single final Allow decision.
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
            "size_bytes": 512,
        },
        "error": null,
    }));
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    assert!(matches!(
        approve_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        Reply::Branch(_)
    ));
    let Reply::Review(replayed) = session
        .request(
            Request::SubmitReview {
                item: make_cp_sub("turn-cp-1", "req-cp-1"),
            },
            "agent:1",
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(replayed.decision, Some(Decision::Allow));

    // 3. Held budget.lock past deadline rejects both direct capture and review approval with
    //    zero capture commands sent to worker, settling review immediately as Reject.
    let budget_lock_path = branch_dir(&session).parent().unwrap().join("budget.lock");
    {
        let held = storage::lock_guard(&budget_lock_path).unwrap();
        let err = session
            .start_deferred_branch_op(
                &BranchRequest::CreateCheckpoint {
                    names: vec!["x".into()],
                },
                "cli",
                Instant::now() + Duration::from_millis(50),
            )
            .err()
            .expect("direct capture must time out on budget.lock");
        assert_eq!(err.cause, Some(ErrorCause::Disconnected));

        let Reply::Review(rev_budget) = session
            .request(
                Request::SubmitReview {
                    item: make_cp_sub("turn-budget", "req-budget"),
                },
                "agent:1",
            )
            .unwrap()
        else {
            panic!();
        };
        let reply = send_request_with_deadline(
            &mut session,
            Request::ResolveReview {
                id: rev_budget.id.clone(),
                decision: Decision::Allow,
            },
            "user",
            Some(Instant::now() + Duration::from_millis(50)),
        );
        assert!(matches!(
            reply,
            Reply::Error {
                cause: Some(ErrorCause::Disconnected),
                ..
            }
        ));
        let Reply::Review(settled) = session
            .request(Request::GetReview { id: rev_budget.id }, "agent:1")
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(settled.decision, Some(Decision::Reject));
        drop(held);
    }
    assert!(
        peer.try_recv_cmd(Duration::from_millis(80)).is_none(),
        "zero checkpoint commands should reach worker after budget lock timeout"
    );

    // 4. Early approval failure (worker unavailable) settles review immediately as Reject.
    session.supervisor.worker = None;
    let Reply::Review(rev2) = session
        .request(
            Request::SubmitReview {
                item: make_cp_sub("turn-cp-2", "req-cp-2"),
            },
            "agent:1",
        )
        .unwrap()
    else {
        panic!();
    };
    assert!(matches!(
        send_request(
            &mut session,
            Request::ResolveReview {
                id: rev2.id.clone(),
                decision: Decision::Allow,
            },
            "user",
        ),
        Reply::Error { .. }
    ));
    assert_eq!(
        session.guided.review(&rev2.id).unwrap().decision,
        Some(Decision::Reject)
    );
    peer.close();
}

#[test]
fn committed_checkpoint_approval_preserves_allow_on_dir_fsync_failure_and_contended_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());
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
    session.init_family().unwrap();
    let fdir = branch_dir(&session);
    let family_path = fdir.join("family.json");
    let lock_path = fdir.join("family.lock");

    // 1. Uncontended post-persist dir-fsync fault: review records Allow on both GetReview & ReviewStatus.
    let cp1 = "55555555555555555555555555555555";
    let data1 = fdir.join("data").join(cp1);
    fs::create_dir_all(&data1).unwrap();
    fs::write(data1.join("manifest.json"), b"{}").unwrap();
    let Reply::Review(rev1) = session
        .submit_review(
            Submission {
                turn: "t-fsync-1".into(),
                request_id: "r-fsync-1".into(),
                policy: Policy {
                    mode: Mode::Explore,
                    explore_turbo: false,
                    live_turbo: false,
                },
                anchor: None,
                action: Action::Branch {
                    proposal: BranchProposal::CreateCheckpoint {
                        names: vec!["x".into()],
                    },
                },
            },
            "agent:cp",
        )
        .unwrap()
    else {
        panic!();
    };
    storage::inject_post_persist_sync_fault(family_path.clone());
    let reply1 = session.finish_async_capture(
        branches::PendingCapture {
            checkpoint_id: cp1.into(),
            cell: cell.id.clone(),
            run: "run-fsync-1".into(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "a".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: Some((rev1.id.clone(), "user".into())),
        },
        serde_json::json!({
            "checkpoint_id": cp1,
            "manifest_sha256": "b".repeat(64),
            "size_bytes": 16
        }),
        None,
        None,
    );
    assert!(
        matches!(reply1, Reply::Error { ref message, .. } if message.contains("committed to the catalog before sync failed"))
    );
    let Reply::Review(r1_get) = session
        .request(
            Request::GetReview {
                id: rev1.id.clone(),
            },
            "agent:cp",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Review(r1_status) = session
        .request(Request::ReviewStatus { id: rev1.id }, "agent:cp")
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(r1_get.decision, Some(Decision::Allow));
    assert_eq!(r1_status.decision, Some(Decision::Allow));

    // 2. Contended family.lock right after post-persist dir-fsync fault STILL records Decision::Allow.
    let cp2 = "f7000000000000000000000000000001";
    let data2 = fdir.join("data").join(cp2);
    fs::create_dir_all(&data2).unwrap();
    fs::write(data2.join("manifest.json"), b"{}").unwrap();
    let Reply::Review(rev2) = session
        .submit_review(
            Submission {
                turn: "t-fsync-2".into(),
                request_id: "r-fsync-2".into(),
                policy: Policy {
                    mode: Mode::Explore,
                    explore_turbo: false,
                    live_turbo: false,
                },
                anchor: None,
                action: Action::Branch {
                    proposal: BranchProposal::CreateCheckpoint {
                        names: vec!["x".into()],
                    },
                },
            },
            "agent:cp",
        )
        .unwrap()
    else {
        panic!();
    };
    let (trig_tx, trig_rx) = mpsc::channel::<()>();
    let (ent_tx, ent_rx) = mpsc::channel::<()>();
    let (rel_tx, rel_rx) = mpsc::channel::<()>();
    let lock_bg = lock_path.clone();
    let holder = thread::spawn(move || {
        trig_rx.recv().unwrap();
        let _ = ent_tx.send(());
        let _held = storage::lock_guard(&lock_bg).unwrap();
        let _ = rel_rx.recv();
    });
    storage::inject_post_persist_sync_fault_with_hook(family_path.clone(), move || {
        let _ = trig_tx.send(());
        let _ = ent_rx.recv();
        thread::sleep(Duration::from_millis(60));
    });
    let reply2 = session.finish_async_capture(
        branches::PendingCapture {
            checkpoint_id: cp2.into(),
            cell: cell.id,
            run: "run-fsync-2".into(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "a".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: Some((rev2.id.clone(), "desktop".into())),
        },
        serde_json::json!({
            "checkpoint_id": cp2,
            "manifest_sha256": "b".repeat(64),
            "size_bytes": 16
        }),
        None,
        Some(Instant::now() + Duration::from_millis(180)),
    );
    assert!(
        matches!(reply2, Reply::Error { ref message, .. } if message.contains("committed to the catalog before sync failed"))
    );
    let _ = rel_tx.send(());
    holder.join().unwrap();

    let fam: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(
        fam["points"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["info"]["id"] == cp2)
    );
    assert!(fdir.join(format!("{cp2}.tb")).is_file());
    assert!(data2.join("manifest.json").is_file());
    let Reply::Review(r2) = session
        .request(Request::GetReview { id: rev2.id }, "agent:cp")
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(r2.decision, Some(Decision::Allow));
}
