//! Worker RPCs (vars, complete, stdin, widgets, schema, SQL meta), inspection deadlines,
//! disconnect semantics, and corrupted-worker retirement tests.

use super::*;
use crate::branches::BranchRequest;
use std::os::unix::fs::PermissionsExt;

#[test]
fn sql_meta_validation_collapsed_storage_and_queue_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());

    // 1. Non-SQL cell rejects SetSqlMeta; SQL cell validates expected_revision & toggles collapsed/meta.
    let Reply::Cell(code) = session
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
        panic!();
    };
    assert_eq!(
        session
            .request(
                Request::SetSqlMeta {
                    id: code.id,
                    connection: Some("warehouse".into()),
                    into: None,
                    expected_revision: Some(1),
                },
                "cli",
            )
            .unwrap_err()
            .code,
        "invalid"
    );

    let Reply::Cell(sql) = session
        .request(
            Request::Add {
                kind: CellKind::Sql,
                source: "SELECT 1".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(
        session
            .request(
                Request::SetSqlMeta {
                    id: sql.id.clone(),
                    connection: Some("warehouse".into()),
                    into: None,
                    expected_revision: Some(99),
                },
                "cli",
            )
            .unwrap_err()
            .cause,
        Some(ErrorCause::CellChanged)
    );

    let Reply::Cell(collapsed) = session
        .request(
            Request::SetCellCollapsed {
                id: sql.id.clone(),
                collapsed: Some(true),
                output_collapsed: Some(true),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    assert!(collapsed.collapsed && collapsed.output_collapsed);

    let Reply::Cell(with_sql) = session
        .request(
            Request::SetSqlMeta {
                id: sql.id.clone(),
                connection: Some("analytics".into()),
                into: Some("df_out".into()),
                expected_revision: Some(sql.revision),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(with_sql.revision, sql.revision + 1);
    assert_eq!(with_sql.sql_connection.as_deref(), Some("analytics"));
    assert_eq!(with_sql.sql_into.as_deref(), Some("df_out"));

    // 2. Changing SQL options invalidates a queued run for that cell.
    let run = session.enqueue(
        Some(sql.id.clone()),
        Some(with_sql.revision),
        "SELECT 1".into(),
        "cli",
    );
    session
        .request(
            Request::SetSqlMeta {
                id: sql.id,
                connection: Some("other-conn".into()),
                into: None,
                expected_revision: None,
            },
            "cli",
        )
        .unwrap();
    session.advance();
    let pause = session.current_pause().expect("queue paused");
    assert_eq!(pause.run, run.id);
    assert_eq!(pause.reason, PauseReason::SourceChanged);
    assert!(session.queue.active.is_none());
}

#[test]
fn extended_worker_rpcs_stdin_sequence_and_legacy_reply_rules() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), None, tx.clone());
    let Reply::Cell(cell) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "alp".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };

    let (wtx, wrx) = mpsc::channel();
    let (worker, peer) = FakeWorker::connect_custom(
        dir.path(),
        wtx,
        r#"{"event":"ready","version":2,"pid":__PID__,"python_version":"3.13.1","rss_bytes":12345}"#,
        0,
    );
    let _responder = peer.spawn_responder({
        let mut replies = Vec::<String>::new();
        move |cmd, tx| match cmd["command"].as_str().unwrap_or("") {
            "inspect_vars" => tx.send(serde_json::json!({
                "event": "variables",
                "request_id": cmd["request_id"],
                "variables": [{"name": "alpha", "type_name": "int", "preview": "7"}],
            })),
            "complete" => tx.send(serde_json::json!({
                "event": "completions",
                "request_id": cmd["request_id"],
                "items": [{"label": "alpha", "kind": "variable", "source": "runtime"}],
            })),
            "execute" => {
                replies.clear();
                tx.send(serde_json::json!({
                    "event": "stdin_request",
                    "run": cmd["run"],
                    "prompt": "Password: ",
                    "password": true,
                }));
            }
            "stdin_reply" => {
                replies.push(cmd["text"].as_str().unwrap_or("").to_owned());
                if replies.len() == 1 {
                    tx.send(serde_json::json!({
                        "event": "stdin_request",
                        "run": cmd["run"],
                        "prompt": "Username: ",
                        "password": false,
                    }));
                } else {
                    tx.send(serde_json::json!({
                        "event": "output",
                        "run": cmd["run"],
                        "output": {"type": "stdout", "text": replies.join("|")},
                    }));
                    tx.send(serde_json::json!({
                        "event": "finished",
                        "run": cmd["run"],
                        "outcome": "succeeded",
                        "rss_bytes": 23456,
                    }));
                }
            }
            _ => {}
        }
    });
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, worker);
    session.spawn_worker_forwarder(1, wrx);
    assert_eq!(session.snapshot().python_version.as_deref(), Some("3.13.1"));
    assert_eq!(session.snapshot().kernel_rss_bytes, Some(12345));

    // 1. Variables & Complete RPCs route through deferred worker RPCs.
    let (vtx, vrx) = mpsc::sync_channel(1);
    let (_s1, srx1) = mpsc::channel();
    session.handle_request_message_with_deadline(
        Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::Variables,
        },
        vtx,
        srx1,
        None,
    );
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    let Reply::Variables(vars) = vrx.recv_timeout(Duration::from_secs(2)).unwrap() else {
        panic!();
    };
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].name, "alpha");

    let (ctx, crx) = mpsc::sync_channel(1);
    let (_s2, srx2) = mpsc::channel();
    session.handle_request_message_with_deadline(
        Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::Complete {
                cell: cell.id,
                line: 0,
                col: 3,
                source: None,
            },
        },
        ctx,
        srx2,
        None,
    );
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    let Reply::Completions(items) = crx.recv_timeout(Duration::from_secs(2)).unwrap() else {
        panic!();
    };
    assert_eq!(items[0].label, "alpha");

    // 2. Consecutive stdin prompts: legacy unnumbered reply accepted on seq=1, rejected on seq=2;
    //    stale seq=1 rejected on seq=2; matching seq=2 completes and updates RSS.
    let Reply::Run(run) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "getpass(); input()".into(),
                index: None,
                run: Some("stdin-2".into()),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.advance();
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    let p1 = session.snapshot().stdin_prompt.unwrap();
    assert_eq!(p1.sequence, 1);
    assert!(p1.password);
    session
        .request(
            Request::StdinReply {
                run: run.id.clone(),
                text: "s3cr3t".into(),
                sequence: None, // legacy unnumbered accepted on prompt 1
            },
            "cli",
        )
        .unwrap();

    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    let p2 = session.snapshot().stdin_prompt.unwrap();
    assert_eq!(p2.sequence, 2);
    assert!(!p2.password);

    // Both stale sequence=Some(1) AND legacy unnumbered sequence=None fail on prompt 2.
    assert!(
        session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "stale".into(),
                    sequence: Some(1),
                },
                "cli",
            )
            .unwrap_err()
            .message
            .contains("stdin prompt has changed")
    );
    assert_eq!(
        session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "stale-unnumbered".into(),
                    sequence: None,
                },
                "cli",
            )
            .unwrap_err()
            .code,
        "conflict"
    );

    session
        .request(
            Request::StdinReply {
                run: run.id.clone(),
                text: "ada".into(),
                sequence: Some(2),
            },
            "cli",
        )
        .unwrap();
    for _ in 0..2 {
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);
    }
    assert_eq!(
        session.runs[&run.id].run.outputs[0].text.as_deref(),
        Some("s3cr3t|ada")
    );
    assert_eq!(session.snapshot().kernel_rss_bytes, Some(23456));
}

#[test]
fn connections_and_introspect_schema_cache_error_preservation_and_password_cmd_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let conn_path = dir.path().join("connections.toml");
    let cache_dir = dir.path().join("schemas");
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with_overrides(
        dir.path(),
        None,
        Some(conn_path.clone()),
        Some(cache_dir.clone()),
        tx.clone(),
    );

    let (wtx, wrx) = mpsc::channel();
    let (worker, peer) = FakeWorker::connect(dir.path(), wtx);
    let _responder = peer.spawn_responder(|cmd, tx| {
        if cmd["command"] == "introspect_schema" {
            let name = cmd["connection"]["name"].as_str().unwrap_or("none");
            tx.send(serde_json::json!({
                "event": "schema",
                "request_id": cmd["request_id"],
                "tables": [{
                    "name": format!("tbl_{name}"),
                    "columns": [{"name": "id", "dtype": "INTEGER"}],
                }],
            }));
        }
    });
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, worker);
    session.spawn_worker_forwarder(1, wrx);

    // 1. Connections includes implicit local DuckDB; unknown connection errors with not_found.
    let Reply::Connections(conns) = session.request(Request::Connections, "cli").unwrap() else {
        panic!();
    };
    assert!(conns.iter().any(|c| c.name == "local"));
    assert!(matches!(
        send_request(
            &mut session,
            Request::IntrospectSchema {
                connection: "does_not_exist_xyz".into(),
                refresh: true,
            },
            "cli",
        ),
        Reply::Error { ref code, .. } if code == "not_found"
    ));

    // 2. Refresh calls worker RPC and writes disk cache; refresh=false hits cache without worker.
    let (rtx, rrx) = mpsc::sync_channel(1);
    let (_stx, srx) = mpsc::channel();
    session.handle_request_message_with_deadline(
        Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::IntrospectSchema {
                connection: "local".into(),
                refresh: true,
            },
        },
        rtx,
        srx,
        None,
    );
    let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_worker(g, ev);
    let Reply::Schema(schema) = rrx.recv_timeout(Duration::from_secs(2)).unwrap() else {
        panic!();
    };
    assert_eq!(schema.tables[0].name, "tbl_local");

    let cached_reply = send_request(
        &mut session,
        Request::IntrospectSchema {
            connection: "local".into(),
            refresh: false,
        },
        "cli",
    );
    assert_eq!(cached_reply, Reply::Schema(schema.clone()));
    assert!(rx.try_recv().is_err());

    // 3. Schema error and empty response preserve last good cached schema on disk.
    for (req_id, error) in [
        (
            "req-trunc",
            Some("schema response truncated past 1 MiB".into()),
        ),
        ("req-empty", None),
    ] {
        let (etx, erx) = mpsc::sync_channel(1);
        session.supervisor.pending_worker_rpcs.insert(
            req_id.into(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::IntrospectSchema {
                    connection: "local".into(),
                },
                recipient: WorkerRpcRecipient::Client(etx),
                deadline: Instant::now() + Duration::from_secs(10),
            },
        );
        session.on_worker(
            1,
            WorkerEvent::Schema {
                request_id: req_id.into(),
                tables: Vec::new(),
                error,
            },
        );
        let _ = erx.recv().unwrap();
        assert_eq!(
            session.load_schema_cache("local").unwrap(),
            Some(schema.clone())
        );
    }

    // 4. Expired and short-deadline schema introspection bounds password_cmd before starting worker.
    let marker = dir.path().join("pw_cmd_ran.txt");
    fs::write(
        &conn_path,
        format!(
            "[connections.slowpg]\ntype = \"postgres\"\nhost = \"127.0.0.1\"\ndatabase = \"analytics\"\nuser = \"alice\"\npassword_cmd = \"echo ran >> '{}'; sleep 5; echo secret\"\n",
            marker.display()
        ),
    )
    .unwrap();
    let (tx2, _rx2) = mpsc::channel();
    let mut s2 =
        dummy_session_with_overrides(dir.path(), None, Some(conn_path), Some(cache_dir), tx2);

    let err_exp = s2
        .try_defer_worker_rpc(
            &Request::IntrospectSchema {
                connection: "slowpg".into(),
                refresh: true,
            },
            "cli",
            Some(Instant::now() - Duration::from_millis(10)),
        )
        .unwrap()
        .err()
        .unwrap();
    assert_eq!(err_exp.cause, Some(ErrorCause::Disconnected));
    assert!(!marker.exists());
    assert!(s2.supervisor.worker.is_none());

    let t1 = Instant::now();
    let err_short = s2
        .try_defer_worker_rpc(
            &Request::IntrospectSchema {
                connection: "slowpg".into(),
                refresh: true,
            },
            "cli",
            Some(Instant::now() + Duration::from_millis(120)),
        )
        .unwrap()
        .err()
        .unwrap();
    assert_eq!(err_short.cause, Some(ErrorCause::Disconnected));
    assert!(t1.elapsed() < Duration::from_millis(700));
    assert!(s2.supervisor.worker.is_none());
}

#[test]
fn widget_update_enforces_per_client_sequence_kernel_generation_and_disconnect_retry() {
    // Legacy JSON without client_id/sequence/kernel_generation round-trips cleanly.
    let decoded: Request = serde_json::from_value(serde_json::json!({
        "command": "widget_update",
        "widget_id": "w_legacy",
        "value": 42
    }))
    .unwrap();
    let reencoded = serde_json::to_value(&decoded).unwrap();
    assert!(reencoded.get("client_id").is_none());
    assert!(reencoded.get("sequence").is_none());
    assert!(reencoded.get("kernel_generation").is_none());

    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), None, tx);
    assert_eq!(session.snapshot().kernel_generation, 0);

    let spawn_recorder = |cwd: &Path| {
        let (wtx, wrx) = mpsc::channel();
        let (worker, peer) = FakeWorker::connect(cwd, wtx);
        let resp = peer.spawn_responder(|cmd, tx| {
            if cmd["command"] == "inspect_vars" {
                tx.send(serde_json::json!({
                    "event": "variables",
                    "request_id": cmd["request_id"],
                    "variables": [],
                }));
            }
        });
        (worker, wrx, resp)
    };
    let flush_widgets = |s: &Session, wrx: &Receiver<WorkerEvent>, resp: &FakeWorkerResponder| {
        s.supervisor
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars_with_deadline("flush", Duration::from_secs(8), None)
            .unwrap();
        assert!(matches!(
            wrx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        resp.commands()
            .into_iter()
            .filter(|c| c["command"] == "widget_update")
            .map(|c| serde_json::json!({"widget_id": c["widget_id"], "value": c["value"]}))
            .collect::<Vec<_>>()
    };

    // 1. Disconnected worker rejects sequenced update without advancing sequence or vars_generation.
    let vars_before = session.vars_generation;
    let err = session
        .request(
            Request::WidgetUpdate {
                widget_id: "w1".into(),
                value: serde_json::json!(20),
                client_id: Some("c1".into()),
                sequence: Some(2),
                kernel_generation: Some(0),
            },
            "desktop",
        )
        .unwrap_err();
    assert_eq!(err.cause, Some(ErrorCause::Disconnected));
    assert_eq!(session.vars_generation, vars_before);

    // 2. Attach worker in gen 0 -> retry succeeds; out-of-order & duplicate dropped; other client & legacy forwarded.
    let (w0, wrx0, resp0) = spawn_recorder(dir.path());
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, w0);
    for (val, cid, seq) in [
        (20, Some("c1"), Some(2)),
        (10, Some("c1"), Some(1)), // out-of-order -> ignored
        (20, Some("c1"), Some(2)), // duplicate -> ignored
        (30, Some("c1"), Some(3)),
        (99, Some("c2"), Some(1)),
        (100, None, None), // legacy
    ] {
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(val),
                        client_id: cid.map(str::to_owned),
                        sequence: seq,
                        kernel_generation: Some(0),
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
    }
    assert_eq!(
        flush_widgets(&session, &wrx0, &resp0),
        vec![
            serde_json::json!({"widget_id": "w1", "value": 20}),
            serde_json::json!({"widget_id": "w1", "value": 30}),
            serde_json::json!({"widget_id": "w1", "value": 99}),
            serde_json::json!({"widget_id": "w1", "value": 100}),
        ]
    );

    // 3. RestartKernel (gen 0->1), backend switch (gen 1->2), and disconnect (gen 2->3) each
    //    increment kernel_generation, clear sequences, and ignore stale generations.
    session
        .request(Request::RestartKernel { python: None }, "desktop")
        .unwrap();
    assert_eq!(session.snapshot().kernel_generation, 1);
    let (w1, _wrx1, resp1) = spawn_recorder(dir.path());
    install_worker(&mut session, w1);
    session
        .request(
            Request::WidgetUpdate {
                widget_id: "w1".into(),
                value: serde_json::json!(999),
                client_id: Some("c1".into()),
                sequence: Some(1),
                kernel_generation: Some(0), // stale gen
            },
            "desktop",
        )
        .unwrap();

    let (w2, _wrx2, resp2) = spawn_recorder(dir.path());
    let Reply::Snapshot(switch_snap) = session.finish_backend_switch(
        crate::colab::KernelBackend::Local,
        Some((w2, None)),
        "desktop",
    ) else {
        panic!();
    };
    assert_eq!(switch_snap.kernel_generation, 2);
    let seq_before_disc = session.sequence;
    let wgen = session.supervisor.worker_generation;
    session.on_worker(wgen, WorkerEvent::Disconnected("boom".into()));
    assert_eq!(session.snapshot().kernel_generation, 3);
    assert!(matches!(
        session.read_stream(seq_before_disc),
        stream::Batch::Projection(p) if p.state.kernel_generation == 3
    ));

    let (w3, wrx3, resp3) = spawn_recorder(dir.path());
    install_worker(&mut session, w3);
    session
        .request(
            Request::WidgetUpdate {
                widget_id: "w1".into(),
                value: serde_json::json!(777),
                client_id: Some("c1".into()),
                sequence: Some(1),
                kernel_generation: Some(2), // stale gen
            },
            "desktop",
        )
        .unwrap();
    session
        .request(
            Request::WidgetUpdate {
                widget_id: "w1".into(),
                value: serde_json::json!(333),
                client_id: Some("c1".into()),
                sequence: Some(1),
                kernel_generation: Some(3), // current gen
            },
            "desktop",
        )
        .unwrap();
    assert_eq!(
        flush_widgets(&session, &wrx3, &resp3),
        vec![serde_json::json!({"widget_id": "w1", "value": 333})]
    );
    drop(session);
    assert!(
        resp1
            .commands()
            .iter()
            .all(|c| c["command"] != "widget_update")
    );
    assert!(
        resp2
            .commands()
            .iter()
            .all(|c| c["command"] != "widget_update")
    );
}

#[test]
fn worker_disconnect_cancels_experiments_imports_emits_worker_lost_and_clears_results() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), None, tx);
    let Reply::Cell(c1) = session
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
        panic!();
    };

    let (wtx, _wrx) = mpsc::channel();
    session.supervisor.worker_generation = 1;
    install_worker(&mut session, FakeWorker::silent(dir.path(), wtx));

    let active_run = session.enqueue(
        Some(c1.id.clone()),
        Some(c1.revision),
        "x = 1".into(),
        "cli",
    );
    session.queue.pending.clear();
    session.queue.active = Some(active_run.id.clone());
    session.runs.get_mut(&active_run.id).unwrap().run.started = true;
    session.results.insert(c1.id.clone(), c1.revision);

    let exp_run = session.enqueue(None, None, "exp_var + 1".into(), "agent:1");
    session.guided.experiments.insert(
        exp_run.id.clone(),
        experiments::Queued {
            exploration: "explore-1".into(),
            notebook: None,
        },
    );
    let Reply::Run(import_run) = session
        .request(
            Request::EvalWithImports {
                names: vec!["df".into()],
                source: "len(df)".into(),
                request_id: "imp-1".into(),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Run(plain_eval) = session
        .request(
            Request::Eval {
                source: "1 + 1".into(),
                request_id: "eval-1".into(),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Run(cancel_imp) = session
        .request(
            Request::EvalWithImports {
                names: vec!["x".into()],
                source: "x".into(),
                request_id: "imp-cancel".into(),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.cancel(&cancel_imp.id, "cli").unwrap();
    assert!(!session.guided.imports.contains_key(&cancel_imp.id));

    session.on_worker(1, WorkerEvent::Disconnected("crash".into()));

    assert!(session.events.iter().any(|e| {
        e.event.kind == "worker_lost" && e.event.run.as_deref() == Some(active_run.id.as_str())
    }));
    assert!(session.results.is_empty());
    assert!(session.snapshot().cells[0].previous_session);
    assert!(!session.queue.pending.contains(&exp_run.id));
    assert!(!session.queue.pending.contains(&import_run.id));
    assert!(session.queue.pending.contains(&plain_eval.id));
    assert_eq!(
        session.runs[&exp_run.id].run.outcome,
        Some(Outcome::Canceled)
    );
    assert_eq!(
        session.runs[&import_run.id].run.outcome,
        Some(Outcome::Canceled)
    );

    // RestartKernel and finish_backend_switch also clear live results.
    session.results.insert(c1.id.clone(), c1.revision);
    session
        .request(Request::RestartKernel { python: None }, "cli")
        .unwrap();
    assert!(session.results.is_empty());

    session.results.insert(c1.id, c1.revision);
    let (wtx2, _wrx2) = mpsc::channel();
    let _ = session.finish_backend_switch(
        crate::colab::KernelBackend::Local,
        Some((FakeWorker::silent(dir.path(), wtx2), None)),
        "cli",
    );
    assert!(session.results.is_empty());
}

#[test]
fn connection_inspection_deadlines_anchor_at_accept_and_abort_cold_worker_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let real_py = test_python(dir.path());

    // 1. Production handle_connection_at sets ~8s for Variables/Complete and ~10s for Schema.
    for (req, expected_secs) in [
        (Request::Variables, 8u64),
        (
            Request::Complete {
                cell: "c1".into(),
                line: 0,
                col: 0,
                source: None,
            },
            8,
        ),
        (
            Request::IntrospectSchema {
                connection: "local".into(),
                refresh: true,
            },
            10,
        ),
    ] {
        let (tx, rx) = mpsc::channel();
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let accepted_at = Instant::now();
        let conn = thread::spawn(move || handle_connection_at(server_sock, &tx, accepted_at));
        let mut cw = client_sock.try_clone().unwrap();
        client::send(
            &mut cw,
            &Envelope {
                version: 1,
                actor: "cli".into(),
                request: req,
            },
        )
        .unwrap();
        let Message::Request(_, respond, _, deadline) =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!();
        };
        let budget = deadline.unwrap().saturating_duration_since(accepted_at);
        assert!(
            budget >= Duration::from_secs(expected_secs - 1)
                && budget <= Duration::from_secs(expected_secs + 1),
            "got {budget:?}"
        );
        let _ = respond.send(Reply::Ok);
        let mut rd = BufReader::new(client_sock);
        let _: Option<Reply> = client::receive(&mut rd).unwrap();
        conn.join().unwrap().unwrap();
    }

    // 2. Cold worker startup exceeding caller deadline times out with 0 commands dispatched.
    let cmd_log = dir.path().join("slow_startup_cmds.log");
    let slow_py = dir.path().join("slow_worker_python.sh");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ] || [ \"$1\" = \"-V\" ]; then echo 'Python 3.11.0'; exit 0; fi\nif [ \"$1\" = \"-c\" ] && printf '%s' \"$2\" | grep -q 'sys.version_info'; then echo '3.11.0'; exit 0; fi\nfor arg in \"$@\"; do last=\"$arg\"; done\nsleep 0.45\nexec \"{}\" -c 'import json, os, socket, sys\nwith socket.socket(fileno=int(sys.argv[1])) as sock:\n    sock.sendall((json.dumps({{\"event\":\"ready\",\"version\":2,\"pid\":os.getpid(),\"python_version\":\"3.12.0\",\"rss_bytes\":1024}}) + \"\\n\").encode(\"utf-8\"))\n    with sock.makefile(\"rb\") as ch:\n        for line in ch:\n            with open(r\"{}\", \"ab\") as f:\n                f.write(line)\n' \"$last\"\n",
        real_py.display(),
        cmd_log.display()
    );
    fs::write(&slow_py, script).unwrap();
    fs::set_permissions(&slow_py, fs::Permissions::from_mode(0o700)).unwrap();

    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), None, tx.clone());
    session.config.explicit_python = Some(slow_py.clone());
    session.config.python = slow_py;
    session.supervisor.python_verified = true;

    let (cs, ss) = UnixStream::pair().unwrap();
    let c_tx = tx.clone();
    let conn_thread = thread::spawn(move || {
        handle_connection_with_timeouts_at(
            ss,
            &c_tx,
            ConnectionTimeoutOverrides {
                schema: Some(Duration::from_millis(160)),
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
            request: Request::IntrospectSchema {
                connection: "local".into(),
                refresh: true,
            },
        },
    )
    .unwrap();
    let Message::Request(env, respond, sent, deadline) =
        rx.recv_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!();
    };
    session.handle_request_message_with_deadline(env, respond, sent, deadline);
    let mut rd = BufReader::new(cs);
    let reply: Reply = client::receive(&mut rd).unwrap().unwrap();
    assert!(matches!(
        reply,
        Reply::Error {
            ref code,
            cause: Some(ErrorCause::Disconnected),
            ..
        } if code == "unavailable"
    ));
    conn_thread.join().unwrap().unwrap();
    assert!(
        fs::read_to_string(&cmd_log)
            .unwrap_or_default()
            .trim()
            .is_empty()
    );

    // 3. Delayed frame decode anchors at accept() so expired frames dispatch 0 worker commands.
    let (wtx, _wrx) = mpsc::channel();
    let (live_worker, mut peer) = FakeWorker::connect(dir.path(), wtx);
    install_worker(&mut session, live_worker);

    let (cs2, ss2) = UnixStream::pair().unwrap();
    let c_tx2 = tx.clone();
    let conn2 = thread::spawn(move || {
        handle_connection_with_timeouts_at(
            ss2,
            &c_tx2,
            ConnectionTimeoutOverrides {
                inspect: Some(Duration::from_millis(100)),
                ..ConnectionTimeoutOverrides::default()
            },
            Instant::now(),
        )
    });
    thread::sleep(Duration::from_millis(140));
    let mut cw2 = cs2.try_clone().unwrap();
    client::send(
        &mut cw2,
        &Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::Variables,
        },
    )
    .unwrap();
    let Message::Request(env2, respond2, sent2, dl2) =
        rx.recv_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!();
    };
    assert!(dl2.unwrap() <= Instant::now());
    session.handle_request_message_with_deadline(env2, respond2, sent2, dl2);
    let mut rd2 = BufReader::new(cs2);
    assert!(matches!(
        client::receive::<Reply>(&mut rd2).unwrap().unwrap(),
        Reply::Variables(ref v) if v.is_empty()
    ));
    conn2.join().unwrap().unwrap();
    assert!(peer.try_recv_cmd(Duration::from_millis(60)).is_none());
    peer.close();
}

#[test]
fn retire_corrupted_worker_stamps_old_generation_and_never_blocks_on_held_locks() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("corrupt_retire.tb");
    storage::write_notebook(
        &nb_path,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();

    // 1. Stalled socket write retires corrupted worker immediately, stamps pending Capture/Download/Delete
    //    with old_generation BEFORE bumping worker_generation, never blocks on held family.lock,
    //    and reconciles cleanly after unlock & exit.
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
    session.init_family().unwrap();
    let fdir = branch_dir(&session);
    let family_path = fdir.join("family.json");
    let lock_path = fdir.join("family.lock");

    let rt = "corrupt-retire-rt";
    session.supervisor.backend = colab_backend(rt);
    let (wtx, wrx) = mpsc::channel();
    let old_gen = 7u64;
    session.supervisor.worker_generation = old_gen;
    install_worker(&mut session, FakeWorker::stalled(dir.path(), wtx));
    session.spawn_worker_forwarder(old_gen, wrx);
    let kgen_before = session.supervisor.kernel_generation;

    let cp_cap = "e1111111111111111111111111111111";
    let cp_dl = "d4000000000000000000000000000001";
    let cp_del = "d4000000000000000000000000000002";
    let manifest_cap = "7".repeat(64);
    let orphan_dir = session.branch.data().join(cp_cap);
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join("orphan.bin"), b"orphan").unwrap();

    let sid = session.config.id.clone();
    seed_colab_checkpoint(
        &mut session,
        cp_dl,
        rt,
        false,
        Some(serde_json::json!({
            "kind": "downloading",
            "session": sid,
            "unresolved": false,
            "op_id": "op-retire-dl"
        })),
    );
    seed_colab_checkpoint(
        &mut session,
        cp_del,
        rt,
        false,
        Some(serde_json::json!({
            "kind": "deleting",
            "session": sid,
            "unresolved": false,
            "op_id": "op-retire-del"
        })),
    );
    let dl_dir = session.branch.data().join(cp_dl);
    fs::create_dir_all(&dl_dir).unwrap();
    fs::write(dl_dir.join("partial.bin"), b"partial").unwrap();

    let (cap_tx, cap_rx) = mpsc::sync_channel(1);
    let (dl_tx, dl_rx) = mpsc::sync_channel(1);
    let (del_tx, del_rx) = mpsc::sync_channel(1);
    session.supervisor.pending_worker_rpcs.insert(
        "req-cap".into(),
        PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointCapture(Box::new(branches::PendingCapture {
                checkpoint_id: cp_cap.into(),
                cell: session.notebook.cells[0].id.clone(),
                run: "run-1".into(),
                names: vec!["x".into()],
                frozen_cells: session.notebook.cells.clone(),
                parent_hash: "a".repeat(64),
                backend: colab_backend(rt),
                review: None,
            })),
            recipient: WorkerRpcRecipient::Client(cap_tx),
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );
    session.supervisor.pending_worker_rpcs.insert(
        "req-dl".into(),
        PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointDownload {
                checkpoint_id: cp_dl.into(),
                op_id: Some("op-retire-dl".into()),
            },
            recipient: WorkerRpcRecipient::Client(dl_tx),
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );
    session.supervisor.pending_worker_rpcs.insert(
        "req-del".into(),
        PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointDelete {
                checkpoint_id: cp_del.into(),
                op_id: Some("op-retire-del".into()),
            },
            recipient: WorkerRpcRecipient::Client(del_tx),
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );

    // Hold family.lock across partial-write inspection timeout!
    let held_lock = storage::lock_guard(&lock_path).unwrap();
    let t0 = Instant::now();
    let deferred = session
        .try_defer_worker_rpc(
            &Request::Complete {
                cell: session.notebook.cells[0].id.clone(),
                line: 0,
                col: 1,
                source: Some("a".repeat(512 * 1024)),
            },
            "cli",
            Some(t0 + Duration::from_millis(100)),
        )
        .unwrap()
        .unwrap();
    assert!(t0.elapsed() < Duration::from_millis(450));
    assert!(matches!(
        deferred,
        DeferredWorkerRpc::Immediate(reply) if matches!(*reply, Reply::Completions(ref items) if items.is_empty())
    ));
    assert!(matches!(cap_rx.recv().unwrap(), Reply::Error { .. }));
    assert!(matches!(dl_rx.recv().unwrap(), Reply::Error { .. }));
    assert!(matches!(del_rx.recv().unwrap(), Reply::Error { .. }));
    assert!(session.supervisor.worker.is_none());
    assert_eq!(session.supervisor.worker_generation, old_gen + 1);
    assert_eq!(session.supervisor.kernel_generation, kgen_before + 1);

    // All three expired ops MUST carry old_gen (stamped BEFORE bumping worker_generation!).
    for req_id in ["req-cap", "req-dl", "req-del"] {
        assert_eq!(
            session
                .supervisor
                .expired_checkpoints
                .get(req_id)
                .map(ExpiredCheckpointOp::worker_generation),
            Some(old_gen),
            "{req_id} must carry old_gen"
        );
    }

    // Late capture receipt on old_gen attaches manifest_sha256 without prematurely deleting orphan dir.
    session.on_worker(
        old_gen,
        WorkerEvent::Checkpoint {
            request_id: "req-cap".into(),
            result: serde_json::json!({
                "checkpoint_id": cp_cap,
                "manifest_sha256": manifest_cap,
                "size_bytes": 64,
            }),
            error: None,
        },
    );
    assert!(orphan_dir.exists());

    // Retiring worker exit + forwarder close stays nonblocking even while family.lock is held.
    let t_exit = Instant::now();
    session.on_async(AsyncResult::OldWorkerExited {
        generation: old_gen,
    });
    session.on_async(AsyncResult::WorkerForwarderClosed {
        generation: old_gen,
    });
    assert!(t_exit.elapsed() < Duration::from_millis(300));
    assert!(!orphan_dir.exists());
    assert!(
        dl_dir.exists(),
        "download dir stays until family.lock releases"
    );

    // Release family.lock -> deferred reconciliation cleans dl_dir, clears dl pending_op,
    // persists unresolved delete lock on cp_del, and persists late capture cleanup record.
    drop(held_lock);
    session
        .branch
        .reconcile_deferred_ops(&session.config.id, None)
        .unwrap();
    session.persist_unresolved_remote_capture_cleanups();
    assert!(!dl_dir.exists());
    let fam_final: Value = storage::read_optional(&family_path).unwrap().unwrap();
    assert!(fam_final["points"][0]["pending_op"].is_null());
    assert_eq!(fam_final["points"][1]["pending_op"]["unresolved"], true);
    assert!(
        session
            .request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: cp_del.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .is_err()
    );
    let cleanups = session.branch.load_remote_capture_cleanups().unwrap();
    assert!(
        cleanups
            .iter()
            .any(|c| { c.checkpoint_id == cp_cap && c.manifest_sha256 == manifest_cap })
    );
    session.join_background_tasks();

    // 2. Corrupted worker retirement during an active branch run defers branch finish update
    //    without blocking on held family.lock, then flushes cleanly once unlocked.
    let dir2 = tempfile::tempdir().unwrap();
    let nb2 = dir2.path().join("retire_active_run.tb");
    storage::write_notebook(
        &nb2,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx2, _rx2) = mpsc::channel();
    let mut s2 = dummy_session_with(dir2.path(), Some(nb2), tx2);
    s2.init_family().unwrap();
    let fdir2 = branch_dir(&s2);
    let fam2 = fdir2.join("family.json");
    let lock2 = fdir2.join("family.lock");

    // Stalled worker accepts small execute command in OS socket buffer while never draining FD 3,
    // so the subsequent 512 KiB Complete write hits EAGAIN and retires the corrupted worker!
    let (wtx2, _wrx2) = mpsc::channel();
    install_worker(&mut s2, FakeWorker::stalled(dir2.path(), wtx2));
    let cid = s2.notebook.cells[0].id.clone();
    let Reply::Run(run) = s2
        .request(
            Request::Run {
                cell: cid.clone(),
                revision: 1,
                request_id: "req-active-run".into(),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    s2.advance();
    assert_eq!(s2.queue.active.as_deref(), Some(run.id.as_str()));

    let held2 = storage::lock_guard(&lock2).unwrap();
    let t_run = Instant::now();
    let _ = s2
        .try_defer_worker_rpc(
            &Request::Complete {
                cell: cid,
                line: 0,
                col: 1,
                source: Some("a".repeat(512 * 1024)),
            },
            "cli",
            Some(t_run + Duration::from_millis(100)),
        )
        .unwrap()
        .unwrap();
    assert!(t_run.elapsed() < Duration::from_millis(450));
    assert!(s2.queue.active.is_none());
    assert_eq!(s2.runs[&run.id].run.outcome, Some(Outcome::Unknown));
    let fam_locked: Value = storage::read_optional(&fam2).unwrap().unwrap();
    assert!(fam_locked["nodes"][0]["info"]["last_run"].is_null());

    drop(held2);
    s2.flush_deferred_local_work_nonblocking();
    let fam_after: Value = storage::read_optional(&fam2).unwrap().unwrap();
    assert_eq!(
        fam_after["nodes"][0]["info"]["last_run"].as_str(),
        Some(run.id.as_str())
    );
    s2.join_background_tasks();
}
