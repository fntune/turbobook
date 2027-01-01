//! Colab backend switch, runtime-name validation, deferred allocation cleanup, and reattach blocking tests.

use super::*;
use crate::colab::{
    ColabAllocation, ColabRuntimeName, KernelBackend, KernelTarget, OwnedColabAllocation,
};
use std::os::unix::fs::PermissionsExt;

#[test]
fn switch_backend_colab_existing_rejects_invalid_runtime_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());
    for bad in [
        "runtimes/../../etc/passwd",
        "runtimes/rt?alt=media",
        "runtimes/rt#frag",
        "runtimes/rt name",
        "",
    ] {
        let reply = send_request(
            &mut session,
            Request::SwitchBackend {
                target: KernelTarget::ColabExisting {
                    runtime_name: bad.into(),
                },
            },
            "cli",
        );
        assert!(
            matches!(reply, Reply::Error { ref code, .. } if code == "invalid"),
            "invalid runtime name {bad:?} must be rejected: {reply:?}"
        );
        assert!(matches!(session.exclusive_op, ExclusiveOp::Idle));
    }
}

#[test]
fn abandoned_unconfirmed_and_malformed_colab_allocations_follow_cleanup_rules() {
    let dir = tempfile::tempdir().unwrap();
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let make_hook = |log: Arc<std::sync::Mutex<Vec<String>>>| {
        move |name: &str| {
            log.lock().unwrap().push(name.to_owned());
            Ok(name.to_owned())
        }
    };

    // 1. Stop before BackendSwitched deletes confirmed allocation synchronously.
    {
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.stop = true;
        let (wtx, wrx) = mpsc::channel();
        let worker = FakeWorker::silent(dir.path(), wtx);
        let alloc = OwnedColabAllocation::new_with_hook(
            "runtimes/paid-on-stop",
            make_hook(deleted.clone()),
        );
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.on_async(AsyncResult::BackendSwitched {
            actor: "cli".into(),
            deadline: Instant::now() + Duration::from_secs(60),
            result: Ok(PreparedBackendSwitch {
                backend: colab_backend("paid-test"),
                worker,
                rx: wrx,
                allocation: Some(alloc),
                discovered_python: None,
            }),
            deferred_cleanup: None,
            respond: resp_tx,
        });
        let Reply::Error { message, .. } = resp_rx.recv().unwrap() else {
            panic!("expected stop error");
        };
        assert!(
            message.contains("confirmed deletion") && message.contains("runtimes/paid-on-stop")
        );
    }

    // 2. Expired deadline defers deletion and emits colab_cleanup_completed.
    {
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        let (wtx, wrx) = mpsc::channel();
        let worker = FakeWorker::silent(dir.path(), wtx);
        let alloc = OwnedColabAllocation::new_with_hook(
            "runtimes/paid-on-deadline",
            make_hook(deleted.clone()),
        );
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.on_async(AsyncResult::BackendSwitched {
            actor: "cli".into(),
            deadline: Instant::now() - Duration::from_secs(1),
            result: Ok(PreparedBackendSwitch {
                backend: colab_backend("paid-test"),
                worker,
                rx: wrx,
                allocation: Some(alloc),
                discovered_python: None,
            }),
            deferred_cleanup: None,
            respond: resp_tx,
        });
        let Reply::Error { message, .. } = resp_rx.recv().unwrap() else {
            panic!("expected timeout error");
        };
        assert!(
            message.contains("cleanup pending")
                && message.contains("turbobook colab stop runtimes/paid-on-deadline"),
            "{message}"
        );
        session.join_background_tasks();
        if let Ok(Message::Async(res)) = rx.recv_timeout(Duration::from_secs(2)) {
            session.on_async(*res);
        }
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "colab_cleanup_completed")
        );
    }

    // 3. Dropping unread PreparedBackendSwitch releases confirmed allocation.
    {
        let (wtx, wrx) = mpsc::channel();
        let worker = FakeWorker::silent(dir.path(), wtx);
        let alloc = OwnedColabAllocation::new_with_hook(
            "runtimes/paid-on-drop",
            make_hook(deleted.clone()),
        );
        drop(PreparedBackendSwitch {
            backend: colab_backend("paid-test"),
            worker,
            rx: wrx,
            allocation: Some(alloc),
            discovered_python: None,
        });
    }

    let logged = deleted.lock().unwrap().clone();
    for expected in [
        "runtimes/paid-on-stop",
        "runtimes/paid-on-deadline",
        "runtimes/paid-on-drop",
    ] {
        assert!(logged.iter().any(|s| s == expected), "{logged:?}");
    }

    // 4. Unconfirmed allocation reports skipped deletion & emits colab_cleanup_skipped (never cleanup pending).
    let (tx_u, _rx_u) = mpsc::channel();
    let mut s_u = dummy_session_with(dir.path(), None, tx_u);
    let unconfirmed = OwnedColabAllocation::new(ColabAllocation::Unconfirmed {
        name: ColabRuntimeName::parse("runtimes/unconfirmed-55").unwrap(),
    });
    let (rtx, rrx) = mpsc::sync_channel(1);
    s_u.on_async(AsyncResult::BackendSwitched {
        actor: "cli".into(),
        deadline: Instant::now() - Duration::from_secs(1),
        result: Err(anyhow::anyhow!("Colab worker startup timed out")),
        deferred_cleanup: Some((None, Some(unconfirmed))),
        respond: rtx,
    });
    let Reply::Error { message, .. } = rrx.recv().unwrap() else {
        panic!();
    };
    assert!(
        !message.contains("cleanup pending")
            && message.contains("automatic deletion was skipped")
            && message.contains("turbobook colab stop runtimes/unconfirmed-55"),
        "{message}"
    );
    assert!(
        s_u.events
            .iter()
            .any(|e| e.event.kind == "colab_cleanup_skipped")
    );
    assert!(
        !s_u.supervisor
            .pending_release_runtimes
            .contains("runtimes/unconfirmed-55")
    );

    // ColabReleaseFinished { result: Ok(None) } also emits colab_cleanup_skipped.
    s_u.events.clear();
    s_u.on_async(AsyncResult::ColabReleaseFinished {
        actor: "cli".into(),
        runtime_name: Some("runtimes/unconfirmed-56".into()),
        result: Ok(None),
    });
    assert!(
        s_u.events
            .iter()
            .any(|e| e.event.kind == "colab_cleanup_skipped")
    );

    // 5. Malformed Colab allocation details route through shared cleanup handler for created=false & created=true.
    let real_py = test_python(dir.path());
    let make_mock_python = |script_name: &str,
                            runtime_name: &str,
                            created: bool,
                            delete_log: &Path|
     -> PathBuf {
        let py_script = dir.path().join(format!("{script_name}.py"));
        let created_py = if created { "True" } else { "False" };
        let py_body = format!(
            r#"import json, sys
req = json.loads(sys.stdin.read())
action = req.get("action")
if action == "create_runtime":
    print(json.dumps({{"ok": True, "data": {{"runtime": {{"name": "{runtime_name}", "version": 1}}, "created": {created_py}}}}}))
elif action == "delete_runtime":
    with open(r"{delete_log}", "a") as fh:
        fh.write(json.dumps(req) + "\n")
    print(json.dumps({{"ok": True, "data": {{"deleted": "{runtime_name}"}}}}))
"#,
            delete_log = delete_log.display(),
        );
        fs::write(&py_script, py_body).unwrap();
        let path = dir.path().join(script_name);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nexec \"{}\" -u \"{}\"\n",
                real_py.display(),
                py_script.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };

    let req = Request::SwitchBackend {
        target: KernelTarget::ColabNew {
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
        },
    };
    let del_false = dir.path().join("deletes_false.log");
    let (tx1, rx1) = mpsc::channel();
    let mut s1 = dummy_session_with(dir.path(), None, tx1);
    s1.config.python = make_mock_python(
        "mock_m_false",
        "runtimes/malformed-unconfirmed-9",
        false,
        &del_false,
    );
    s1.supervisor.python_verified = true;
    let (rt1, rr1) = mpsc::sync_channel(1);
    assert!(
        s1.try_defer_async_request(
            &req,
            "cli",
            rt1,
            Some(Instant::now() + Duration::from_secs(30))
        )
        .is_none()
    );
    let Message::Async(res1) = rx1.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    s1.on_async(*res1);
    let Reply::Error { message: msg1, .. } = rr1.recv().unwrap() else {
        panic!();
    };
    assert!(!msg1.contains("cleanup pending") && msg1.contains("ownership was unconfirmed"));
    assert!(!del_false.exists());
    s1.join_background_tasks();

    let del_true = dir.path().join("deletes_true.log");
    let (tx2, rx2) = mpsc::channel();
    let mut s2 = dummy_session_with(dir.path(), None, tx2);
    s2.config.python = make_mock_python(
        "mock_m_true",
        "runtimes/malformed-created-9",
        true,
        &del_true,
    );
    s2.supervisor.python_verified = true;
    let (rt2, rr2) = mpsc::sync_channel(1);
    assert!(
        s2.try_defer_async_request(
            &req,
            "cli",
            rt2,
            Some(Instant::now() + Duration::from_secs(30))
        )
        .is_none()
    );
    let Message::Async(res2) = rx2.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    s2.on_async(*res2);
    let Reply::Error { message: msg2, .. } = rr2.recv().unwrap() else {
        panic!();
    };
    assert!(msg2.contains("cleanup pending") && msg2.contains("runtimes/malformed-created-9"));
    let Message::Async(rel2) = rx2.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    s2.on_async(*rel2);
    assert!(
        s2.events
            .iter()
            .any(|e| e.event.kind == "colab_cleanup_completed")
    );
    assert!(
        fs::read_to_string(&del_true)
            .unwrap()
            .contains("runtimes/malformed-created-9")
    );
    s2.join_background_tasks();
}

#[test]
fn slow_colab_release_replies_immediately_tracks_shutdown_and_blocks_reattach() {
    let dir = tempfile::tempdir().unwrap();

    // 1. 50s threshold defers cleanup when <50s remain (e.g. 37s).
    let now = Instant::now();
    assert!(should_defer_colab_cleanup(
        now + Duration::from_secs(37),
        now
    ));
    assert!(should_defer_colab_cleanup(
        now + Duration::from_secs(49),
        now
    ));
    assert!(!should_defer_colab_cleanup(
        now + Duration::from_secs(50),
        now
    ));

    // 2. Slow background release through real connection replies immediately with cleanup pending,
    //    blocks reattach at admission AND installation, and records 503 failure with stop command.
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), None, tx.clone());
    let (wtx, wrx) = mpsc::channel();
    let worker = FakeWorker::silent(dir.path(), wtx);

    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let alloc = OwnedColabAllocation::new_with_hook("runtimes/slow-conn-77", move |_| {
        let _ = started_tx.send(());
        let _ = gate_rx.recv();
        anyhow::bail!("Colab API 503 slow delete failure");
    });

    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    client_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let conn_tx = tx.clone();
    let conn_thread = thread::spawn(move || {
        handle_connection_with_timeouts_at(
            server_sock,
            &conn_tx,
            ConnectionTimeoutOverrides {
                colab_switch: Some(Duration::from_millis(50)),
                ..ConnectionTimeoutOverrides::default()
            },
            Instant::now(),
        )
    });
    let mut cw = client_sock.try_clone().unwrap();
    client::send(
        &mut cw,
        &Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::SwitchBackend {
                target: KernelTarget::ColabNew {
                    variant: "VARIANT_GPU".into(),
                    accelerator: "T4".into(),
                    shape: "SHAPE_STANDARD".into(),
                },
            },
        },
    )
    .unwrap();
    let Message::Request(_, respond, _, op_deadline) =
        rx.recv_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!();
    };
    let deadline = op_deadline.expect("colab switch deadline");
    if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
        thread::sleep(wait + Duration::from_millis(5));
    }
    session.on_async(AsyncResult::BackendSwitched {
        actor: "cli".into(),
        deadline,
        result: Ok(PreparedBackendSwitch {
            backend: colab_backend("slow-conn-77"),
            worker,
            rx: wrx,
            allocation: Some(alloc),
            discovered_python: None,
        }),
        deferred_cleanup: None,
        respond,
    });

    let mut reader = BufReader::new(client_sock);
    let Reply::Error { message, .. } = client::receive::<Reply>(&mut reader).unwrap().unwrap()
    else {
        panic!("expected immediate error reply");
    };
    assert!(
        message.contains("cleanup pending")
            && message.contains("turbobook colab stop runtimes/slow-conn-77"),
        "{message}"
    );
    conn_thread.join().unwrap().unwrap();

    // While background release is active, reattach is blocked at BOTH admission and installation.
    let adm_reply = send_request(
        &mut session,
        Request::SwitchBackend {
            target: KernelTarget::ColabExisting {
                runtime_name: "slow-conn-77".into(),
            },
        },
        "cli",
    );
    assert!(
        matches!(adm_reply, Reply::Error { ref code, ref message, .. } if code == "conflict" && message.contains("being released"))
    );

    let (wtx_inst, wrx_inst) = mpsc::channel();
    let worker_inst = FakeWorker::silent(dir.path(), wtx_inst);
    let (inst_tx, inst_rx) = mpsc::sync_channel(1);
    session.on_async(AsyncResult::BackendSwitched {
        actor: "cli".into(),
        deadline: Instant::now() + Duration::from_secs(60),
        result: Ok(PreparedBackendSwitch {
            backend: colab_backend("slow-conn-77"),
            worker: worker_inst,
            rx: wrx_inst,
            allocation: None,
            discovered_python: None,
        }),
        deferred_cleanup: None,
        respond: inst_tx,
    });
    assert!(matches!(inst_rx.recv().unwrap(), Reply::Error { ref code, .. } if code == "conflict"));
    assert_eq!(session.supervisor.backend, KernelBackend::Local);

    // Unblock background release -> records 503 failure, emits colab_cleanup_failed, clears block.
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    gate_tx.send(()).unwrap();
    let Message::Async(res) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!();
    };
    session.on_async(*res);
    assert!(
        session
            .events
            .iter()
            .any(|e| e.event.kind == "colab_cleanup_failed")
    );
    assert!(
        session
            .supervisor
            .last_colab_cleanup
            .as_deref()
            .is_some_and(
                |s| s.contains("turbobook colab stop runtimes/slow-conn-77") && s.contains("503")
            )
    );
    assert!(
        !session
            .supervisor
            .pending_release_runtimes
            .contains("runtimes/slow-conn-77")
    );
    session.join_background_tasks();

    // 3. finish_backend_switch commits immediately without waiting on slow old-worker Drop,
    //    and join_background_tasks waits for active background release threads.
    let (tx2, _rx2) = mpsc::channel();
    let mut s2 = dummy_session_with(dir.path(), None, tx2);
    let (wtx2, _wrx2) = mpsc::channel();
    let mut slow_old = FakeWorker::slow_exit(dir.path(), wtx2, 300);
    slow_old.set_shutdown_timeout_for_test(Duration::from_millis(400));
    s2.supervisor.worker_generation = 1;
    install_worker(&mut s2, slow_old);
    let t0 = Instant::now();
    let reply = s2.finish_backend_switch(KernelBackend::Local, None, "cli");
    assert!(matches!(reply, Reply::Snapshot(_)));
    assert!(t0.elapsed() < Duration::from_millis(200));
    s2.join_background_tasks();
}
