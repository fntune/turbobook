//! Core session lifecycle, history, analytics, run queue, save, recovery, status, and shutdown tests.

use super::*;

fn insert_completed_run(session: &mut Session, id: &str, payload: &str) {
    let run = Run {
        id: id.into(),
        cell: None,
        revision: None,
        source: "1".into(),
        actor: "cli".into(),
        started: true,
        outcome: Some(Outcome::Succeeded),
        outputs: vec![Output {
            kind: "stdout".into(),
            name: Some("stdout".into()),
            text: Some(payload.into()),
            ..Default::default()
        }],
        duration_ms: Some(1),
    };
    session
        .runs
        .insert(id.into(), RunRecord::new(run, ActorKind::Cli, None));
    session.queue.order.push(id.into());
    session.queue.requests.insert(
        format!("req-{id}"),
        (
            Request::Eval {
                source: "1".into(),
                request_id: format!("req-{id}"),
            },
            id.into(),
        ),
    );
}

#[test]
fn explore_history_reopens_the_original_notebook_across_runtime_sessions() {
    use crate::guided::{Action, Decision, Mode, Policy, Submission};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("training.ipynb");
    let mut notebook = Notebook::default();
    executions::assign_id(&mut notebook);
    storage::write_notebook(&path, &mut notebook).unwrap();
    let before = fs::read(&path).unwrap();
    let open = |root: &Path, notebook_path: &Path| {
        let (tx, _rx) = mpsc::channel();
        dummy_session_with(root, Some(notebook_path.to_owned()), tx)
    };

    let actor = "agent:training@codex";
    let exploration = new_id();
    let output = Output {
        kind: "display_data".into(),
        data: [
            (
                "application/vnd.turbobook.chart+json".into(),
                "chart".into(),
            ),
            ("image/png".into(), "png".into()),
        ]
        .into(),
        ..Output::default()
    };
    let mut colab = open(dir.path(), &path);
    colab.supervisor.backend = colab_backend("training");
    colab
        .guided
        .owners
        .insert(exploration.clone(), actor.into());
    let Reply::Review(review) = colab
        .submit_review(
            Submission {
                turn: "training".into(),
                request_id: "plot".into(),
                policy: Policy {
                    mode: Mode::Explore,
                    explore_turbo: false,
                    live_turbo: false,
                },
                anchor: None,
                action: Action::Experiment {
                    exploration: exploration.clone(),
                    source: "plt.show()".into(),
                },
            },
            actor,
        )
        .unwrap()
    else {
        panic!("expected Explore review");
    };
    let Reply::Review(approved) = colab
        .resolve_review(&review.id, Decision::Allow, "cli")
        .unwrap()
    else {
        panic!("expected approved Explore review");
    };
    let reference = ExperimentRef {
        id: approved.runs[0].clone(),
        actor: actor.into(),
        session: colab.config.id.clone(),
    };
    let read = |session: &mut Session, notebook: &Path, references: Vec<ExperimentRef>| {
        session.request(
            Request::ExperimentEvidence {
                notebook: notebook.to_owned(),
                references,
            },
            "cli",
        )
    };
    assert_eq!(
        read(&mut colab, &path, vec![reference.clone()]).unwrap(),
        Reply::ExperimentEvidence(vec![])
    );
    colab.queue.active = colab.queue.pending.pop_front();
    assert_eq!(colab.take_experiment(&reference.id), Some(exploration));
    let record = colab.runs.get_mut(&reference.id).unwrap();
    record.run.started = true;
    record.run.outputs.push(output);
    record.started_at = Some(Instant::now());
    colab.finish(&reference.id, Outcome::Succeeded, PauseReason::RunFailed);
    let expected = Reply::ExperimentEvidence(vec![ExperimentEvidence {
        session: reference.session.clone(),
        run: colab.runs[&reference.id].run.clone(),
    }]);
    assert_eq!(
        read(&mut colab, &path, vec![reference.clone()]).unwrap(),
        expected
    );
    drop(colab);

    let key = storage::digest(path.as_os_str().as_encoded_bytes());
    let receipt = dir
        .path()
        .join("experiments")
        .join(key)
        .join(format!("{}.json", reference.id));
    assert_eq!(
        receipt.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(&path).unwrap(), before);

    let mut local = open(dir.path(), &path);
    local.config.id = new_id();
    assert!(!local.supervisor.backend.is_colab());
    let wrong_actor = ExperimentRef {
        actor: "agent:other@codex".into(),
        ..reference.clone()
    };
    let wrong_session = ExperimentRef {
        session: new_id(),
        ..reference.clone()
    };
    assert_eq!(
        read(
            &mut local,
            &path,
            vec![wrong_actor, reference.clone(), wrong_session]
        )
        .unwrap(),
        expected
    );
    assert!(local.supervisor.worker.is_none());
    assert!(local.runs.is_empty());
    assert!(local.notebook.cells.is_empty());
    assert_eq!(local.revision, 1);

    let copied = dir.path().join("copy.ipynb");
    fs::copy(&path, &copied).unwrap();
    let mut other = open(dir.path(), &copied);
    assert!(read(&mut other, &path, vec![reference.clone()]).is_err());
    assert_eq!(
        read(&mut other, &copied, vec![reference.clone()]).unwrap(),
        Reply::ExperimentEvidence(vec![])
    );
    let separate = tempfile::tempdir().unwrap();
    let mut other_profile = open(separate.path(), &path);
    assert_eq!(
        read(&mut other_profile, &path, vec![reference.clone()]).unwrap(),
        Reply::ExperimentEvidence(vec![])
    );
    assert!(!separate.path().join("experiments").exists());

    let mut replacement = Notebook::default();
    executions::assign_id(&mut replacement);
    storage::write_notebook(&path, &mut replacement).unwrap();
    let mut replaced = open(dir.path(), &path);
    assert_eq!(
        read(&mut replaced, &path, vec![reference.clone()]).unwrap(),
        Reply::ExperimentEvidence(vec![])
    );
    fs::write(&receipt, b"invalid JSON").unwrap();
    assert_eq!(
        read(&mut local, &path, vec![reference.clone()]).unwrap(),
        Reply::ExperimentEvidence(vec![])
    );
    fs::remove_file(&receipt).unwrap();
    assert_eq!(
        read(&mut local, &path, vec![reference]).unwrap(),
        Reply::ExperimentEvidence(vec![])
    );
}

#[test]
fn first_notebook_save_keeps_explore_receipts_from_the_verified_source_hash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("training.ipynb");
    storage::write_notebook(&path, &mut Notebook::default()).unwrap();
    let open = || {
        let (tx, _rx) = mpsc::channel();
        dummy_session_with(dir.path(), Some(path.clone()), tx)
    };
    let mut session = open();
    assert!(executions::history_id(&session.notebook).is_none());
    let reference = ExperimentRef {
        id: new_id(),
        session: session.config.id.clone(),
        actor: "agent:training@codex".into(),
    };
    let run = Run {
        id: reference.id.clone(),
        cell: None,
        revision: None,
        source: "1 + 1".into(),
        actor: reference.actor.clone(),
        started: true,
        outcome: Some(Outcome::Succeeded),
        outputs: Vec::new(),
        duration_ms: Some(5),
    };
    let identity =
        experiments::NotebookIdentity::new(&path, &session.notebook, session.file_hash.as_deref())
            .unwrap();
    session
        .save(session.revision, None, false, false, "cli")
        .unwrap();
    assert!(executions::history_id(&session.notebook).is_some());
    experiments::History::new(dir.path(), &identity)
        .save(&reference.session, &run)
        .unwrap();
    drop(session);

    let command = Request::ExperimentEvidence {
        notebook: path.clone(),
        references: vec![reference.clone()],
    };
    let mut reopened = open();
    reopened.config.id = new_id();
    assert_eq!(
        reopened.request(command.clone(), "cli").unwrap(),
        Reply::ExperimentEvidence(vec![ExperimentEvidence {
            session: reference.session,
            run,
        }])
    );

    let mut replacement = Notebook::default();
    executions::assign_id(&mut replacement);
    storage::write_notebook(&path, &mut replacement).unwrap();
    assert_eq!(
        open().request(command, "cli").unwrap(),
        Reply::ExperimentEvidence(vec![])
    );
}

#[test]
fn analytics_counts_only_successful_notebook_cells() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());
    let (analytics, events) = crate::analytics::test_event_queue();
    session.analytics = Some(analytics);
    let cell = session.insert_kind(CellKind::Code, "1".into(), 0);

    for (notebook_cell, outcome) in [
        (true, Outcome::Succeeded),
        (true, Outcome::Failed),
        (true, Outcome::Canceled),
        (false, Outcome::Succeeded),
        (true, Outcome::Succeeded),
    ] {
        let run = session.enqueue(
            notebook_cell.then(|| cell.id.clone()),
            notebook_cell.then_some(cell.revision),
            cell.source.clone(),
            "cli",
        );
        session.queue.active = session.queue.pending.pop_front();
        session.runs.get_mut(&run.id).unwrap().run.started = true;
        session.finish(&run.id, outcome, PauseReason::RunFailed);
    }

    drop(session);
    assert_eq!(
        Value::Array(events.collect()),
        serde_json::json!([
            "turbobook_session_started",
            "turbobook_cell_succeeded",
            "turbobook_cell_succeeded",
        ])
    );
}

#[test]
fn prune_runs_and_get_run_state_enforce_eviction_protections_and_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());
    for i in 0..6 {
        insert_completed_run(&mut session, &format!("r{i}"), "ok");
    }
    session.queue.pause = Some(Pause {
        id: "p1".into(),
        run: "r0".into(),
        reason: PauseReason::RunFailed,
        submitted_revision: None,
        current_revision: None,
    });
    session.recovery.unknown_runs.push("r1".into());

    session.prune_runs_with(3, MAX_COMPLETED_RUN_BYTES, Some("r5"));
    assert!(session.runs.contains_key("r0"));
    assert!(session.runs.contains_key("r1"));
    assert!(!session.runs.contains_key("r2"));
    assert!(!session.runs.contains_key("r3"));
    assert!(!session.runs.contains_key("r4"));
    assert!(session.runs.contains_key("r5"));
    assert!(!session.queue.requests.contains_key("req-r2"));
    assert!(session.queue.requests.contains_key("req-r5"));

    // GetRunState returns metadata without outputs for live runs (including pause for the paused
    // run, omitting it for unrelated completed runs) and NotFound for evicted runs.
    let Reply::RunState { run: status, pause } = session
        .request(Request::GetRunState { id: "r5".into() }, "cli")
        .unwrap()
    else {
        panic!("expected RunState");
    };
    assert_eq!(status.id, "r5");
    assert_eq!(status.outcome, Some(Outcome::Succeeded));
    assert_eq!(status.outputs.count, 1);
    assert!(pause.is_none());

    let Reply::RunState {
        run: paused_run,
        pause: paused_info,
    } = session
        .request(Request::GetRunState { id: "r0".into() }, "cli")
        .unwrap()
    else {
        panic!("expected RunState");
    };
    assert_eq!(paused_run.id, "r0");
    assert!(paused_info.is_some());

    let err = session
        .request(Request::GetRunState { id: "r2".into() }, "cli")
        .unwrap_err();
    assert_eq!(err.code, "not_found");
    assert_eq!(err.cause, Some(ErrorCause::NotFound));

    // Byte cap keeps newest run even when it exceeds the cap alone.
    insert_completed_run(&mut session, "r6", &"x".repeat(4096));
    session.queue.pause = None;
    session.recovery.unknown_runs.clear();
    session.prune_runs_with(10, 512, Some("r6"));
    assert_eq!(session.queue.order, vec!["r6"]);
    assert!(session.runs.contains_key("r6"));
}

#[test]
fn selected_runs_and_run_range_expected_cells_enforce_order_dedup_and_staleness() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());
    for (i, kind) in [
        CellKind::Code,
        CellKind::Markdown,
        CellKind::Code,
        CellKind::Sql,
    ]
    .into_iter()
    .enumerate()
    {
        session.insert_kind(kind, format!("x = {i}"), i);
    }

    // Selected runs skip markdown, preserve order, and deduplicate by request_id.
    let selection = Request::CellBlock {
        cells: session.structure_key()[..3].to_vec(),
        operation: BlockAction::Run {
            request_id: "block-test".into(),
        },
    };
    let first = session.request(selection.clone(), "mac").unwrap();
    assert_eq!(first, session.request(selection, "mac").unwrap());
    let Reply::Runs(runs) = first else {
        panic!("expected queued runs");
    };
    assert_eq!(
        runs.iter().map(|r| r.source.as_str()).collect::<Vec<_>>(),
        ["x = 0", "x = 2"]
    );

    // RunRange expected_cells rejects concurrent reorder or revision change before queueing.
    let mut s2 = dummy_session(dir.path());
    let add = |s: &mut Session, kind: CellKind, src: &str| {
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
    let c1 = add(&mut s2, CellKind::Code, "x = 1");
    let c2 = add(&mut s2, CellKind::Code, "y = 2");
    let c3 = add(&mut s2, CellKind::Sql, "SELECT 1");

    s2.request(
        Request::MoveCell {
            cell: c3.id.clone(),
            revision: 1,
            target: MoveTarget::Index { index: 0 },
        },
        "other",
    )
    .unwrap();
    let err = s2
        .request(
            Request::RunRange {
                scope: RunScope::Above,
                cell: Some(c2.id.clone()),
                request_id: "range-above".into(),
                expected_cells: Some(vec![(c1.id, 1)]),
            },
            "tui",
        )
        .unwrap_err();
    assert_eq!(err.cause, Some(ErrorCause::NotebookChanged));
    assert!(s2.queue.pending.is_empty());

    s2.request(
        Request::Edit {
            cell: c2.id.clone(),
            revision: 1,
            source: "y = 99".into(),
            run: None,
        },
        "other",
    )
    .unwrap();
    let err_below = s2
        .request(
            Request::RunRange {
                scope: RunScope::Below,
                cell: Some(c2.id.clone()),
                request_id: "range-below".into(),
                expected_cells: Some(vec![(c2.id.clone(), 1)]),
            },
            "tui",
        )
        .unwrap_err();
    assert_eq!(err_below.cause, Some(ErrorCause::NotebookChanged));
    assert!(s2.queue.pending.is_empty());

    let Reply::Runs(ok_runs) = s2
        .request(
            Request::RunRange {
                scope: RunScope::Below,
                cell: Some(c2.id.clone()),
                request_id: "range-valid".into(),
                expected_cells: Some(vec![(c2.id, 2)]),
            },
            "tui",
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(ok_runs.len(), 1);
}

#[test]
fn save_with_strip_outputs_cleans_disk_file_without_mutating_live_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let tb_path = dir.path().join("clean_test.tb");
    let ipynb_path = dir.path().join("clean_test.ipynb");
    let mut session = dummy_session(dir.path());
    session.config.path = Some(tb_path.clone());

    let Reply::Cell(added) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "x = 42\nx".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.notebook.cells[0].outputs.push(Output {
        kind: "execute_result".into(),
        text: Some("42".into()),
        data: BTreeMap::from([("text/plain".into(), "42".into())]),
        ..Default::default()
    });
    session.notebook.cells[0]
        .meta
        .insert("exec_count".into(), Value::from(1));
    session.notebook.cells[0]
        .meta
        .insert("exec_ms".into(), Value::from(17));

    session
        .request(
            Request::Save {
                revision: session.revision,
                path: Some(tb_path.clone()),
                overwrite: true,
                strip_outputs: true,
            },
            "cli",
        )
        .unwrap();

    let live = session.snapshot();
    assert_eq!(live.cells[0].id, added.id);
    assert_eq!(live.cells[0].outputs.len(), 1);
    assert_eq!(live.cells[0].exec_count, Some(1));
    assert_eq!(live.cells[0].exec_ms, Some(17));

    let (on_disk_tb, _) = storage::read_notebook(&tb_path).unwrap();
    assert!(on_disk_tb.cells[0].outputs.is_empty());
    assert_eq!(on_disk_tb.cells[0].exec_count(), None);

    session
        .request(
            Request::Save {
                revision: session.revision,
                path: Some(ipynb_path.clone()),
                overwrite: true,
                strip_outputs: true,
            },
            "cli",
        )
        .unwrap();
    let raw_ipynb: Value = serde_json::from_slice(&fs::read(&ipynb_path).unwrap()).unwrap();
    assert_eq!(raw_ipynb["cells"][0]["outputs"], serde_json::json!([]));
    assert!(raw_ipynb["cells"][0]["execution_count"].is_null());
    assert_eq!(session.snapshot().cells[0].outputs.len(), 1);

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
    let (reloaded_ipynb, _) = storage::read_notebook(&ipynb_path).unwrap();
    assert_eq!(reloaded_ipynb.cells[0].outputs.len(), 1);
    assert_eq!(reloaded_ipynb.cells[0].exec_count(), Some(1));
}

#[test]
fn restart_and_run_all_wipes_kernel_and_executes_only_executable_cells() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), None, tx);

    for (kind, source) in [
        (CellKind::Code, "val = 20"),
        (CellKind::Markdown, "# Note"),
        (CellKind::Code, "(val + 22, 'stale_marker' in globals())"),
    ] {
        session
            .request(
                Request::Add {
                    kind,
                    source: source.into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();
    }

    let drive_until_idle = |session: &mut Session, rx: &Receiver<Message>| {
        session.advance();
        let deadline = Instant::now() + Duration::from_secs(10);
        while session.queue.active.is_some() || !session.queue.pending.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let msg = rx.recv_timeout(remaining).expect("worker message");
            if let Message::Worker(generation, ev) = msg {
                session.on_worker(generation, ev);
                session.advance();
            }
        }
    };

    let Reply::Run(seed) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "stale_marker = True".into(),
                index: None,
                run: Some("seed".into()),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!("expected run");
    };
    drive_until_idle(&mut session, &rx);
    session
        .request(
            Request::Delete {
                cell: seed.cell.unwrap(),
                revision: seed.revision.unwrap(),
            },
            "cli",
        )
        .unwrap();
    let old_pid = session.supervisor.kernel_pid;
    assert!(old_pid.is_some());

    let Reply::Runs(runs) = session.request(Request::RestartAndRunAll, "cli").unwrap() else {
        panic!("expected Runs");
    };
    assert_eq!(runs.len(), 2);
    drive_until_idle(&mut session, &rx);

    let snap = session.snapshot();
    assert_ne!(snap.kernel_pid, old_pid);
    assert!(snap.vars_generation > 0);
    assert_eq!(snap.cells[0].exec_count, Some(1));
    assert_eq!(snap.cells[1].exec_count, None);
    assert_eq!(snap.cells[2].exec_count, Some(2));
    assert_eq!(
        snap.cells[2].outputs[0].text.as_deref(),
        Some("(42, False)")
    );
}

#[test]
fn verify_fails_fast_on_input_instead_of_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("input-test.tb");
    let mut nb = Notebook {
        cells: vec![StoredCell::new("input('name: ')".into())],
        ..Notebook::default()
    };
    storage::write_notebook(&nb_path, &mut nb).unwrap();
    let python = test_python(dir.path());
    let report = verify(&nb_path, Some(&python)).unwrap();
    assert_eq!(report["passed"], serde_json::json!(false));
    assert_eq!(report["cells"][0]["outputs"][0]["ename"], "EOFError");
}

#[test]
fn recovery_discard_restore_and_failed_discard_preserve_unknown_runs_safely() {
    let dir = tempfile::tempdir().unwrap();
    let make_session = |name: &str, unknown: &str, rec_name: &str| {
        let nb_path = dir.path().join(name);
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let hash = storage::write_notebook(&nb_path, &mut nb).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        session.file_hash = Some(hash.clone());
        session.recovery.path = dir.path().join(rec_name);
        session.recovery.unknown_runs = vec![unknown.into()];
        session.recovery.pending = Some(Recovery {
            path: Some(nb_path),
            base_hash: Some(hash),
            next_hash: None,
            notebook: session.notebook.clone(),
            edits: Vec::new(),
            revisions: session.revisions.clone(),
            drafts: Vec::new(),
            active: None,
            unknown_runs: vec![unknown.into()],
        });
        session
    };

    // 1. Successful discard clears unknown_runs and removes recovery file permanently.
    let mut s_discard = make_session("discard.tb", "unknown-1", "rec_discard.json");
    storage::write_json(
        &s_discard.recovery.path,
        s_discard.recovery.pending.as_ref().unwrap(),
    )
    .unwrap();
    s_discard
        .request(Request::Recover { restore: false }, "cli")
        .unwrap();
    assert!(s_discard.recovery.unknown_runs.is_empty());
    assert!(!s_discard.recovery.path.exists());
    s_discard
        .request(
            Request::Save {
                revision: s_discard.revision,
                path: None,
                overwrite: false,
                strip_outputs: false,
            },
            "cli",
        )
        .unwrap();
    assert!(!s_discard.recovery.path.exists());

    // 2. Restore preserves unknown_runs across subsequent saves.
    let mut s_restore = make_session("restore.tb", "unknown-2", "rec_restore.json");
    storage::write_json(
        &s_restore.recovery.path,
        s_restore.recovery.pending.as_ref().unwrap(),
    )
    .unwrap();
    s_restore
        .request(Request::Recover { restore: true }, "cli")
        .unwrap();
    assert_eq!(s_restore.recovery.unknown_runs, vec!["unknown-2"]);
    s_restore
        .request(
            Request::Save {
                revision: s_restore.revision,
                path: None,
                overwrite: false,
                strip_outputs: false,
            },
            "cli",
        )
        .unwrap();
    assert_eq!(s_restore.recovery.unknown_runs, vec!["unknown-2"]);
    assert!(s_restore.recovery.path.exists());

    // 3. Failed discard (recovery path is a directory) preserves unknown_runs for later restore.
    let mut s_fail = make_session("fail_discard.tb", "unknown-3", "rec_dir");
    fs::create_dir_all(&s_fail.recovery.path).unwrap();
    assert!(
        s_fail
            .request(Request::Recover { restore: false }, "cli")
            .is_err()
    );
    assert_eq!(s_fail.recovery.unknown_runs, vec!["unknown-3"]);
    assert!(s_fail.recovery.pending.is_some());
    fs::remove_dir(&s_fail.recovery.path).unwrap();
    s_fail
        .request(Request::Recover { restore: true }, "cli")
        .unwrap();
    assert_eq!(s_fail.recovery.unknown_runs, vec!["unknown-3"]);
}

#[test]
fn status_request_stays_under_1kib_for_64mib_notebook_and_4096_byte_path() {
    let dir = tempfile::Builder::new()
        .prefix("tb-status-")
        .tempdir_in("/tmp")
        .unwrap();
    let nb_path = storage::absolute(&dir.path().join("huge_output.tb")).unwrap();
    let mut cell = StoredCell::new("print('huge')".into());
    cell.outputs.push(Output {
        kind: "stream".into(),
        name: Some("stdout".into()),
        text: Some("A".repeat(66 * 1024 * 1024)),
        ..Default::default()
    });
    let mut huge_nb = Notebook {
        cells: vec![cell],
        ..Notebook::default()
    };
    storage::write_notebook(&nb_path, &mut huge_nb).unwrap();

    let id = new_id();
    let config = Config {
        id: id.clone(),
        root: dir.path().to_path_buf(),
        path: Some(nb_path.clone()),
        lifetime: Lifetime::Headless,
        explicit_python: None,
        python: PathBuf::new(),
        cwd: dir.path().to_path_buf(),
        state_dir: Some(dir.path().to_path_buf()),
        connections_path: None,
        schema_cache_dir: None,
    };
    let socket_path = client::session_socket(dir.path(), &id);
    let listener = UnixListener::bind(&socket_path).unwrap();
    let server = thread::spawn(move || serve(config, listener));

    let client = client::Client::connect_in(dir.path().to_path_buf(), &id).unwrap();
    assert!(client.call(Request::Snapshot).is_err());

    let status = client.status().expect("Client::status() must succeed");
    assert_eq!(status.id, id);
    assert_eq!(status.path, None);
    assert_eq!(
        status.path_digest.as_deref(),
        Some(storage::digest(nb_path.as_os_str().as_encoded_bytes()).as_str())
    );
    let encoded = serde_json::to_vec(&Reply::Status(status)).unwrap();
    assert!(encoded.len() <= 1024, "got {} bytes", encoded.len());

    client
        .call(Request::Stop { force: true })
        .unwrap()
        .checked()
        .unwrap();
    server.join().unwrap().unwrap();

    // 4096-byte path + max-length operation IDs also stay strictly <= 1 KiB.
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), None, tx);
    let long_path = PathBuf::from(format!("/{}", "p".repeat(4095)));
    assert_eq!(long_path.as_os_str().len(), 4096);
    session.config.path = Some(long_path.clone());
    let max_op = "m".repeat(crate::protocol::MAX_DRIVE_SYNC_OPERATION_ID_BYTES);
    session.config.id = "s".repeat(64);
    session.sequence = u64::MAX;
    session.supervisor.kernel_generation = u64::MAX;
    session.exclusive_op = ExclusiveOp::DriveSync {
        operation_id: Some(max_op.clone()),
    };
    session.last_drive_pull_outcome = Some(DrivePullCompletion {
        operation_id: max_op,
        committed: true,
        discard_drafts: true,
    });
    let st = session.status();
    assert_eq!(st.path, None);
    assert_eq!(
        st.path_digest.as_deref(),
        Some(storage::digest(long_path.as_os_str().as_encoded_bytes()).as_str())
    );
    let encoded_max = serde_json::to_vec(&Reply::Status(st)).unwrap();
    assert!(encoded_max.len() <= 1024, "got {} bytes", encoded_max.len());
}

#[test]
fn at_notebook_complete_and_explore_follow_unified_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let nb_path = dir.path().join("complete_at_nb.tb");
    let mut nb = Notebook {
        cells: vec![StoredCell::new("x = 1".into())],
        ..Notebook::default()
    };
    storage::write_notebook(&nb_path, &mut nb).unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
    let cell_id = session.notebook.cells[0].id.clone();

    let sid = session.config.id.clone();
    let reply = send_request(
        &mut session,
        Request::AtNotebook {
            path: nb_path.clone(),
            expected_session: Some(sid),
            request: Box::new(Request::Complete {
                cell: cell_id,
                line: 0,
                col: 1,
                source: None,
            }),
        },
        "cli",
    );
    assert_eq!(reply, Reply::Completions(Vec::new()));

    let nested = send_request(
        &mut session,
        Request::AtNotebook {
            path: nb_path.clone(),
            expected_session: None,
            request: Box::new(Request::AtNotebook {
                path: nb_path,
                expected_session: None,
                request: Box::new(Request::Status),
            }),
        },
        "cli",
    );
    assert!(matches!(nested, Reply::Error { ref code, .. } if code == "invalid"));
}

#[test]
fn stop_replies_immediately_under_background_job_or_held_locks_and_drains_late_receipts() {
    // 1. Long background Colab job + late capture receipt: Stop replies immediately,
    //    closes socket admission, cancels background job, and finish_shutdown drains & persists.
    let dir1 = tempfile::tempdir().unwrap();
    let nb1 = dir1.path().join("stop_bg.tb");
    storage::write_notebook(
        &nb1,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx1, rx1) = mpsc::channel();
    let mut s1 = dummy_session_with(dir1.path(), Some(nb1), tx1.clone());
    s1.init_family().unwrap();
    let bdir1 = branch_dir(&s1);
    let sock_path = client::session_socket(&s1.config.root, &s1.config.id);
    fs::write(&sock_path, b"placeholder").unwrap();

    let cp_cap = "94444444444444444444444444444444";
    let manifest_sha = "c".repeat(64);
    s1.supervisor.expired_checkpoints.insert(
        "req-stop-late-cap".into(),
        ExpiredCheckpointOp::Capture {
            checkpoint_id: cp_cap.into(),
            backend: colab_backend("stop-drain-a"),
            runtime_name: Some("runtimes/stop-drain-a".into()),
            worker_generation: 1,
            late_manifest_sha256: None,
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );
    s1.supervisor.retiring_workers.insert(
        1,
        RetiringWorkerState {
            process_exited: false,
            forwarder_closed: false,
        },
    );
    s1.supervisor.worker_generation = 2;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel_flag.clone();
    let bg_finished = Arc::new(AtomicBool::new(false));
    let bg_done = bg_finished.clone();
    s1.exclusive_op = ExclusiveOp::BackendSwitch {
        cancel: cancel_flag.clone(),
        task: Some(thread::spawn(move || {
            let start = Instant::now();
            while !cancel_bg.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(450));
            bg_done.store(true, Ordering::SeqCst);
        })),
    };

    let run_thread = thread::spawn(move || s1.run(rx1));
    let (resp_tx, resp_rx) = mpsc::sync_channel(1);
    let (sent_tx, sent_rx) = mpsc::channel();
    let t0 = Instant::now();
    tx1.send(Message::Request(
        Envelope {
            version: 1,
            actor: "cli".into(),
            request: Request::Stop { force: true },
        },
        resp_tx,
        sent_rx,
        None,
    ))
    .unwrap();
    assert_eq!(
        resp_rx.recv_timeout(Duration::from_millis(350)).unwrap(),
        Reply::Ok
    );
    assert!(t0.elapsed() < Duration::from_millis(350));
    assert!(cancel_flag.load(Ordering::SeqCst));
    assert!(!sock_path.exists());
    assert!(!bg_finished.load(Ordering::SeqCst));
    let _ = sent_tx.send(());

    thread::sleep(Duration::from_millis(40));
    tx1.send(Message::Worker(
        1,
        WorkerEvent::Checkpoint {
            request_id: "req-stop-late-cap".into(),
            result: serde_json::json!({
                "checkpoint_id": cp_cap,
                "manifest_sha256": manifest_sha,
                "size_bytes": 256,
            }),
            error: None,
        },
    ))
    .unwrap();
    tx1.send(Message::Async(Box::new(AsyncResult::OldWorkerExited {
        generation: 1,
    })))
    .unwrap();
    tx1.send(Message::Async(Box::new(
        AsyncResult::WorkerForwarderClosed { generation: 1 },
    )))
    .unwrap();
    run_thread.join().unwrap();

    assert!(bg_finished.load(Ordering::SeqCst));
    let persisted: Vec<UnresolvedRemoteCaptureCleanup> =
        storage::read_optional(&bdir1.join("remote_capture_cleanups.json"))
            .unwrap()
            .unwrap_or_default();
    assert!(persisted.iter().any(|e| {
        e.checkpoint_id == cp_cap
            && e.runtime_name == "runtimes/stop-drain-a"
            && e.manifest_sha256 == manifest_sha
    }));

    // 2. Held family.lock + queue.lock: Stop replies immediately and releases in-memory lease;
    //    finish_shutdown completes reconciliation once locks release.
    let dir2 = tempfile::tempdir().unwrap();
    let nb2 = dir2.path().join("stop_locks.tb");
    storage::write_notebook(
        &nb2,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx2, rx2) = mpsc::channel();
    let mut s2 = dummy_session_with(dir2.path(), Some(nb2), tx2);
    s2.init_family().unwrap();
    assert!(s2.branch.slot(&s2.config, true).unwrap());
    let bdir2 = branch_dir(&s2);
    let lease_path = bdir2.join(format!("{}.lease", s2.config.id));
    s2.supervisor.backend = colab_backend("stop-locks-rt");

    let cp_del = "c1111111111111111111111111111111";
    let cp_dl = "c2222222222222222222222222222222";
    let s2_id = s2.config.id.clone();
    let (family_path, _) = seed_colab_checkpoint(
        &mut s2,
        cp_del,
        "stop-locks-rt",
        false,
        Some(serde_json::json!({"kind": "deleting", "session": s2_id, "unresolved": false})),
    );
    seed_colab_checkpoint(
        &mut s2,
        cp_dl,
        "stop-locks-rt",
        false,
        Some(serde_json::json!({"kind": "downloading", "session": s2_id, "unresolved": false})),
    );
    let (del_tx, del_rx) = mpsc::sync_channel(1);
    let (dl_tx, dl_rx) = mpsc::sync_channel(1);
    s2.supervisor.pending_worker_rpcs.insert(
        "req-del".into(),
        PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointDelete {
                checkpoint_id: cp_del.into(),
                op_id: None,
            },
            recipient: WorkerRpcRecipient::Client(del_tx),
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );
    s2.supervisor.pending_worker_rpcs.insert(
        "req-dl".into(),
        PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointDownload {
                checkpoint_id: cp_dl.into(),
                op_id: None,
            },
            recipient: WorkerRpcRecipient::Client(dl_tx),
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );

    let held_family = storage::lock_guard(&bdir2.join("family.lock")).unwrap();
    let held_queue = storage::lock_guard(&bdir2.join("queue.lock")).unwrap();
    let (stop_tx, stop_rx) = mpsc::sync_channel(1);
    let (sent_tx2, sent_rx2) = mpsc::channel();
    let _ = sent_tx2.send(());
    let (done_tx, done_rx) = mpsc::channel();
    let t2 = thread::spawn(move || {
        s2.handle_request_message_with_deadline(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Stop { force: true },
            },
            stop_tx,
            sent_rx2,
            None,
        );
        s2.finish_shutdown(rx2, Duration::from_millis(80));
        let _ = done_tx.send(());
    });
    assert_eq!(
        stop_rx.recv_timeout(Duration::from_millis(400)).unwrap(),
        Reply::Ok
    );
    assert!(matches!(
        del_rx.recv_timeout(Duration::from_millis(200)).unwrap(),
        Reply::Error { .. }
    ));
    assert!(matches!(
        dl_rx.recv_timeout(Duration::from_millis(200)).unwrap(),
        Reply::Error { .. }
    ));
    assert!(
        fs::File::open(&lease_path)
            .unwrap()
            .try_lock_shared()
            .is_ok()
    );
    assert!(done_rx.recv_timeout(Duration::from_millis(60)).is_err());

    drop(held_queue);
    drop(held_family);
    done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    t2.join().unwrap();
    assert!(!lease_path.exists());
    let raw_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
    let pts = raw_after["points"].as_array().unwrap();
    assert_eq!(
        pts.iter().find(|p| p["info"]["id"] == cp_del).unwrap()["pending_op"]["unresolved"],
        true
    );
    assert!(pts.iter().find(|p| p["info"]["id"] == cp_dl).unwrap()["pending_op"].is_null());

    // 3. Stop preserves dispatched delete request ID & finish_shutdown joins delayed worker
    //    forwarder (beyond idle_timeout) to commit late deletion receipt.
    let dir3 = tempfile::tempdir().unwrap();
    let nb3 = dir3.path().join("stop_delayed_fwd.tb");
    storage::write_notebook(
        &nb3,
        &mut Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx3, rx3) = mpsc::channel();
    let mut s3 = dummy_session_with(dir3.path(), Some(nb3), tx3.clone());
    s3.init_family().unwrap();
    s3.supervisor.backend = colab_backend("stop-fwd-rt");
    let cp_del3 = "d1111111111111111111111111111111";
    let s3_id = s3.config.id.clone();
    let (family_path3, _) = seed_colab_checkpoint(
        &mut s3,
        cp_del3,
        "stop-fwd-rt",
        false,
        Some(serde_json::json!({"kind": "deleting", "session": s3_id, "unresolved": true})),
    );
    let (wtx3, _wrx3) = mpsc::channel();
    let worker3 = FakeWorker::silent(dir3.path(), wtx3);
    s3.supervisor.worker_generation = 1;
    install_worker(&mut s3, worker3);

    let req_del = "req-dispatched-del-stop".to_owned();
    let (rtx3, _rrx3) = mpsc::sync_channel(1);
    s3.supervisor.pending_worker_rpcs.insert(
        req_del.clone(),
        PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointDelete {
                checkpoint_id: cp_del3.into(),
                op_id: None,
            },
            recipient: WorkerRpcRecipient::Client(rtx3),
            deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
        },
    );
    s3.branch.mark_unresolved_delete(cp_del3);

    // Attach a delayed forwarder for generation 1 (> idle_timeout) delivering the confirmed
    // delete receipt after `Stop` replies, exercising `finish_shutdown`'s forwarder join barrier.
    let (release_tx, release_rx) = mpsc::channel();
    let cmd_tx = tx3.clone();
    let req_del_bg = req_del.clone();
    let delayed = thread::spawn(move || {
        let _ = release_rx.recv();
        thread::sleep(Duration::from_millis(120));
        let _ = cmd_tx.send(Message::Worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: req_del_bg,
                result: serde_json::json!({"checkpoint_id": cp_del3}),
                error: None,
            },
        ));
        let _ = cmd_tx.send(Message::Async(Box::new(
            AsyncResult::WorkerForwarderClosed { generation: 1 },
        )));
    });
    s3.supervisor.forwarder_handles.insert(1, delayed);

    let reply = send_request(&mut s3, Request::Stop { force: true }, "cli");
    assert_eq!(reply, Reply::Ok);
    assert!(s3.supervisor.expired_checkpoints.contains_key(&req_del));
    let _ = release_tx.send(());
    drop(tx3);
    s3.finish_shutdown(rx3, Duration::from_millis(40));

    let fam3: Value = storage::read_optional(&family_path3).unwrap().unwrap();
    assert!(fam3["points"].as_array().unwrap().is_empty());
}
