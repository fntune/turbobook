//! Cell editing, block edits, and structural undo/redo revision & result-provenance tests.

use super::*;

#[test]
fn split_and_merge_cells_handle_utf8_boundaries_newlines_and_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());

    let Reply::Cell(added) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "a = 1\nb = 2".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!("expected Cell");
    };

    let err = session
        .request(
            Request::SplitCell {
                id: added.id.clone(),
                offset: 5,
                expected_revision: Some(99),
            },
            "cli",
        )
        .unwrap_err();
    assert_eq!(err.cause, Some(ErrorCause::CellChanged));

    let err = session
        .request(
            Request::SplitCell {
                id: added.id.clone(),
                offset: 100,
                expected_revision: Some(1),
            },
            "cli",
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid");

    let Reply::Cell(lower) = session
        .request(
            Request::SplitCell {
                id: added.id.clone(),
                offset: 5,
                expected_revision: Some(1),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!("expected lower Cell");
    };
    assert_eq!(session.notebook.cells.len(), 2);
    assert_eq!(session.notebook.cells[0].source, "a = 1");
    assert_eq!(session.notebook.cells[1].id, lower.id);
    assert_eq!(session.notebook.cells[1].source, "b = 2");

    let Reply::Cell(merged) = session
        .request(
            Request::MergeCells {
                id: added.id.clone(),
                expected_revision: Some(2),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!("expected merged Cell");
    };
    assert_eq!(session.notebook.cells.len(), 1);
    assert_eq!(merged.source, "a = 1\nb = 2");
    assert_eq!(merged.revision, 3);

    let err = session
        .request(
            Request::MergeCells {
                id: added.id,
                expected_revision: None,
            },
            "cli",
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid");

    // Mid-UTF-8-character offset snaps cleanly to a valid char boundary.
    let Reply::Cell(utf8) = session
        .request(
            Request::Add {
                kind: CellKind::Markdown,
                source: "héllo".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!("expected utf8 Cell");
    };
    let Reply::Cell(utf8_lower) = session
        .request(
            Request::SplitCell {
                id: utf8.id,
                offset: 2,
                expected_revision: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!("expected lower utf8 Cell");
    };
    assert_eq!(session.notebook.cells[1].source, "h");
    assert_eq!(utf8_lower.source, "éllo");
}

#[test]
fn block_edits_reject_stale_ranges_and_undo_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());
    for (i, s) in ["one", "two", "three"].into_iter().enumerate() {
        session.insert_kind(CellKind::Code, s.into(), i);
    }
    let all = session.structure_key();
    let selected = all[..2].to_vec();
    let edit = |cells: Vec<(String, u64)>, operation| Request::CellBlock { cells, operation };

    assert!(
        session
            .request(
                edit(vec![all[0].clone(), all[2].clone()], BlockAction::Delete),
                "mac"
            )
            .is_err()
    );
    assert_eq!(session.structure_key(), all);

    session
        .request(
            edit(selected.clone(), BlockAction::Move { down: true }),
            "mac",
        )
        .unwrap();
    assert_eq!(&session.structure_key()[1..], &selected);

    let undo = edit(vec![], BlockAction::Undo);
    assert!(session.request(undo.clone(), "other").is_err());
    session.request(undo.clone(), "mac").unwrap();
    assert_eq!(session.structure_key(), all);

    session
        .request(edit(selected.clone(), BlockAction::Delete), "mac")
        .unwrap();
    assert_eq!(session.structure_key(), all[2..]);
    session.request(undo.clone(), "mac").unwrap();

    let expected_v2 = vec![(all[0].0.clone(), 2), (all[1].0.clone(), 2), all[2].clone()];
    assert_eq!(session.structure_key(), expected_v2);
    assert!(
        session
            .request(edit(selected, BlockAction::Delete), "mac")
            .is_err()
    );

    let selected_v2 = expected_v2[..2].to_vec();
    session
        .request(
            edit(
                selected_v2.clone(),
                BlockAction::Paste {
                    above: false,
                    cells: vec![
                        (CellKind::Markdown, "note".into()),
                        (CellKind::Code, "new".into()),
                    ],
                },
            ),
            "mac",
        )
        .unwrap();
    assert_eq!(session.notebook.cells[2].source, "note");
    assert_eq!(session.notebook.cells[3].source, "new");
    session.request(undo, "mac").unwrap();
    assert_eq!(session.structure_key(), expected_v2);

    session
        .request(
            edit(
                selected_v2.clone(),
                BlockAction::Convert { to: CellKind::Sql },
            ),
            "mac",
        )
        .unwrap();
    assert!(
        session
            .request(edit(selected_v2, BlockAction::Delete), "mac")
            .is_err()
    );
    assert_eq!(session.notebook.cells.len(), 3);
}

#[test]
fn undo_and_redo_structure_cover_all_ops_bound_ring_and_retry_keep() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());

    assert!(session.request(Request::UndoStructure, "cli").is_err());
    assert!(session.request(Request::RedoStructure, "cli").is_err());

    // Exercise all 7 structural operations: Add, Split, Move, Duplicate, SetKind, Merge, Delete.
    let Reply::Cell(c1) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "first\nsecond".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Cell(c2) = session
        .request(
            Request::SplitCell {
                id: c1.id.clone(),
                offset: 5,
                expected_revision: Some(1),
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session
        .request(
            Request::MoveCell {
                cell: c2.id.clone(),
                revision: 1,
                target: MoveTarget::Up,
            },
            "cli",
        )
        .unwrap();
    let Reply::Cell(c3) = session
        .request(
            Request::DuplicateCell {
                cell: c2.id.clone(),
                revision: 1,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session
        .request(
            Request::SetCellKind {
                cell: c3.id,
                revision: 1,
                kind: CellKind::Sql,
            },
            "cli",
        )
        .unwrap();
    session
        .request(
            Request::MergeCells {
                id: c2.id.clone(),
                expected_revision: Some(1),
            },
            "cli",
        )
        .unwrap();
    session
        .request(
            Request::Delete {
                cell: c2.id,
                revision: 2,
            },
            "cli",
        )
        .unwrap();

    for expected_len in [2, 3, 3, 2, 2, 1, 0] {
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells.len(), expected_len);
    }

    let Reply::Snapshot(s) = session.request(Request::RedoStructure, "cli").unwrap() else {
        panic!();
    };
    assert_eq!(s.cells.len(), 1);
    assert_eq!(s.cells[0].source, "first\nsecond");

    // New mutation clears redo stack.
    session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "branch".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap();
    assert!(session.request(Request::RedoStructure, "cli").is_err());

    // Ring cap retains at most MAX_STRUCTURE_UNDO (50) steps.
    let mut fresh = dummy_session(dir.path());
    for i in 0..55 {
        fresh
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: format!("x = {i}"),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();
    }
    assert_eq!(fresh.history.undo_stack.len(), MAX_STRUCTURE_UNDO);
    for _ in 0..MAX_STRUCTURE_UNDO {
        fresh.request(Request::UndoStructure, "cli").unwrap();
    }
    assert_eq!(fresh.notebook.cells.len(), 5);
    assert!(fresh.request(Request::UndoStructure, "cli").is_err());

    // Keep -> Undo -> retry Keep succeeds with a new cell ID.
    let mut keep_s = dummy_session(dir.path());
    let run_id = "scratch-run-1".to_owned();
    keep_s.runs.insert(
        run_id.clone(),
        RunRecord::new(
            Run {
                id: run_id.clone(),
                cell: None,
                revision: None,
                source: "40 + 2".into(),
                actor: "cli".into(),
                started: true,
                outcome: Some(Outcome::Succeeded),
                outputs: vec![Output {
                    kind: "execute_result".into(),
                    text: Some("42".into()),
                    ..Default::default()
                }],
                duration_ms: Some(1),
            },
            ActorKind::Cli,
            None,
        ),
    );
    let Reply::Cell(first) = keep_s
        .apply(Request::Keep { id: run_id.clone() }, "cli", None)
        .unwrap()
    else {
        panic!();
    };
    keep_s.apply(Request::UndoStructure, "cli", None).unwrap();
    let Reply::Cell(rekept) = keep_s
        .apply(Request::Keep { id: run_id }, "cli", None)
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(rekept.source, "40 + 2");
    assert_ne!(rekept.id, first.id);
}

#[test]
fn structural_undo_redo_enforce_monotonic_revisions_overflow_meta_and_failed_undo_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = dummy_session(dir.path());

    // 1. Edit -> Split -> Undo -> Re-edit strictly advances cell revisions without reuse.
    let Reply::Cell(c1) = session
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "a = 1\nb = 2".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    let mut seen = HashSet::from([c1.revision]);
    let Reply::Cell(v2) = session
        .request(
            Request::Edit {
                cell: c1.id.clone(),
                revision: 1,
                source: "a = 10\nb = 20".into(),
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    assert!(seen.insert(v2.revision));
    session
        .request(
            Request::SplitCell {
                id: c1.id.clone(),
                offset: 6,
                expected_revision: Some(2),
            },
            "cli",
        )
        .unwrap();
    assert!(seen.insert(session.revisions[&c1.id]));
    session.request(Request::UndoStructure, "cli").unwrap();
    let rev_after_undo = session.revisions[&c1.id];
    assert!(rev_after_undo > 3 && seen.insert(rev_after_undo));
    let Reply::Cell(reedited) = session
        .request(
            Request::Edit {
                cell: c1.id.clone(),
                revision: rev_after_undo,
                source: "a = 999".into(),
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    assert!(reedited.revision > rev_after_undo && seen.insert(reedited.revision));

    // 2. Delete + Undo and Duplicate + Undo + Redo advance revisions and reject stale Edit/Run.
    let del_rev = reedited.revision;
    session
        .request(
            Request::Delete {
                cell: c1.id.clone(),
                revision: del_rev,
            },
            "cli",
        )
        .unwrap();
    let Reply::Snapshot(after_undo) = session.request(Request::UndoStructure, "cli").unwrap()
    else {
        panic!();
    };
    assert_eq!(after_undo.cells[0].revision, del_rev + 1);
    assert_eq!(
        session
            .request(
                Request::Edit {
                    cell: c1.id.clone(),
                    revision: del_rev,
                    source: "stale".into(),
                    run: None,
                },
                "stale",
            )
            .unwrap_err()
            .cause,
        Some(ErrorCause::CellChanged)
    );
    assert_eq!(
        session
            .request(
                Request::Run {
                    cell: c1.id.clone(),
                    revision: del_rev,
                    request_id: "stale-run".into(),
                },
                "stale",
            )
            .unwrap_err()
            .cause,
        Some(ErrorCause::CellChanged)
    );

    let Reply::Cell(c2) = session
        .request(
            Request::DuplicateCell {
                cell: c1.id.clone(),
                revision: del_rev + 1,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    session.request(Request::UndoStructure, "cli").unwrap();
    let Reply::Snapshot(after_redo) = session.request(Request::RedoStructure, "cli").unwrap()
    else {
        panic!();
    };
    assert_eq!(
        after_redo
            .cells
            .iter()
            .find(|c| c.id == c2.id)
            .unwrap()
            .revision,
        2
    );
    assert_eq!(
        session
            .request(
                Request::Edit {
                    cell: c2.id.clone(),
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

    // 3. u64::MAX overflow aborts without popping the undo stack.
    session.revisions.insert(c2.id.clone(), u64::MAX);
    session
        .highest_reserved_revisions
        .insert(c2.id.clone(), u64::MAX);
    session.notebook.cells[1].set_source_revision(u64::MAX);
    session
        .request(
            Request::Delete {
                cell: c2.id,
                revision: u64::MAX,
            },
            "cli",
        )
        .unwrap();
    let depth = session.history.undo_stack.len();
    let err = session.request(Request::UndoStructure, "cli").unwrap_err();
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("u64::MAX"));
    assert_eq!(session.history.undo_stack.len(), depth);

    // 4. Unchanged inherited cell metadata remains untouched across structural undo.
    let mut child = dummy_session(dir.path());
    let inherited = StoredCell::new("inherited = 1".into());
    let inh_id = inherited.id.clone();
    child.notebook.cells.push(inherited);
    child.revisions.insert(inh_id.clone(), 1);
    child.highest_reserved_revisions.insert(inh_id, 1);
    child.branch.inherited = 1;
    let Reply::Cell(ed) = child
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "editable = 2".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    child
        .request(
            Request::Delete {
                cell: ed.id,
                revision: 1,
            },
            "cli",
        )
        .unwrap();
    child.request(Request::UndoStructure, "cli").unwrap();
    assert!(child.notebook.cells[0].meta.is_empty());

    // 5. Failed undo (journal persistence failure) restores the untouched pre-bump history entry.
    let mut s_fail = dummy_session(dir.path());
    let Reply::Cell(cell_a) = s_fail
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "a = 1".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Cell(cell_b) = s_fail
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "b = 2".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    s_fail
        .request(
            Request::Delete {
                cell: cell_b.id.clone(),
                revision: 1,
            },
            "cli",
        )
        .unwrap();

    let bad_dir = dir.path().join("recovery_is_a_dir");
    fs::create_dir_all(&bad_dir).unwrap();
    let good_recovery = s_fail.recovery.path.clone();
    s_fail.recovery.path = bad_dir;
    assert!(s_fail.request(Request::UndoStructure, "cli").is_err());
    assert_eq!(
        s_fail
            .history
            .undo_stack
            .back()
            .unwrap()
            .revisions
            .get(&cell_b.id),
        Some(&1)
    );

    s_fail.recovery.path = good_recovery;
    let Reply::Snapshot(after_retry) = s_fail.request(Request::UndoStructure, "cli").unwrap()
    else {
        panic!();
    };
    assert_eq!(after_retry.cells.len(), 2);
    assert_eq!(after_retry.cells[1].revision, 2);
    let Reply::Snapshot(after_second) = s_fail.request(Request::UndoStructure, "cli").unwrap()
    else {
        panic!();
    };
    assert_eq!(after_second.cells.len(), 1);
    assert_eq!(after_second.cells[0].id, cell_a.id);
}

#[test]
fn structural_undo_redo_preserve_output_generations_result_revisions_and_previous_session() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Output generations on unchanged cells survive delete/undo/redo while restored cell gets fresh gen,
    //    and fresh result_revision translates across undo while stale result_revision stays stale.
    let mut s = dummy_session(dir.path());
    let Reply::Cell(ca) = s
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "a = 10".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    let Reply::Cell(cb) = s
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "b = 1".into(),
                index: None,
                run: None,
            },
            "cli",
        )
        .unwrap()
    else {
        panic!();
    };
    s.notebook.cells[0].set_result_revision(1);
    s.results.insert(ca.id.clone(), 1);
    s.cell_output_generations.insert(ca.id.clone(), 42);
    s.notebook.cells[1].set_result_revision(1);
    s.results.insert(cb.id.clone(), 1);
    s.cell_output_generations.insert(cb.id.clone(), 43);
    s.request(
        Request::Edit {
            cell: cb.id.clone(),
            revision: 1,
            source: "b = 2".into(),
            run: None,
        },
        "cli",
    )
    .unwrap();

    // Delete cb alone -> undo -> ca keeps generation 42, cb gets fresh generation.
    s.request(
        Request::Delete {
            cell: cb.id.clone(),
            revision: 2,
        },
        "cli",
    )
    .unwrap();
    s.request(Request::UndoStructure, "cli").unwrap();
    assert_eq!(
        s.cell_state(&s.notebook.cells[0]).outputs.owner,
        OutputOwner::Cell {
            id: ca.id.clone(),
            generation: 42
        }
    );
    assert_ne!(
        s.cell_state(&s.notebook.cells[1]).outputs.owner,
        OutputOwner::Cell {
            id: cb.id.clone(),
            generation: 43
        }
    );
    // Fresh ca stays at rev 1, stale cb bumped 2->3 with result_revision staying 1.
    let cb_rev = s.revisions[&cb.id];
    assert_eq!(cb_rev, 3);
    assert_eq!(s.notebook.cells[1].result_revision(), Some(1));

    // Delete both as block -> undo -> fresh ca translates 1->2, stale cb stays 1.
    s.request(
        Request::CellBlock {
            cells: vec![(ca.id.clone(), 1), (cb.id.clone(), cb_rev)],
            operation: BlockAction::Delete,
        },
        "cli",
    )
    .unwrap();
    s.request(Request::UndoStructure, "cli").unwrap();
    assert_eq!(s.revisions[&ca.id], 2);
    assert_eq!(s.notebook.cells[0].result_revision(), Some(2));
    assert_eq!(s.results.get(&ca.id).copied(), Some(2));
    assert_eq!(s.revisions[&cb.id], cb_rev + 1);
    assert_eq!(s.notebook.cells[1].result_revision(), Some(1));
    assert_eq!(s.results.get(&cb.id).copied(), Some(1));

    // 2. Undo and redo after idle worker disconnect mark restored results as previous_session.
    let (tx, _rx) = mpsc::channel();
    let mut s_disc = dummy_session_with(dir.path(), None, tx);
    let (wtx, _wrx) = mpsc::channel();
    s_disc.supervisor.worker_generation = 1;
    install_worker(&mut s_disc, FakeWorker::silent(dir.path(), wtx));
    let Reply::Cell(cell_w) = s_disc
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "tb.checkbox('flag')".into(),
                index: None,
                run: None,
            },
            "ed-1",
        )
        .unwrap()
    else {
        panic!();
    };
    s_disc.notebook.cells[0].outputs.push(Output {
        kind: "display_data".into(),
        data: BTreeMap::from([(
            "application/vnd.turbobook.widget+json".into(),
            r#"{"id":"w1","kind":"checkbox","value":false}"#.into(),
        )]),
        ..Default::default()
    });
    s_disc.notebook.cells[0].set_result_revision(cell_w.revision);
    s_disc.results.insert(cell_w.id.clone(), cell_w.revision);
    s_disc
        .request(
            Request::Delete {
                cell: cell_w.id.clone(),
                revision: cell_w.revision,
            },
            "ed-1",
        )
        .unwrap();
    s_disc.on_worker(1, WorkerEvent::Disconnected("idle exit".into()));
    assert_eq!(s_disc.supervisor.kernel_generation, 1);

    let Reply::Snapshot(snap_undo) = s_disc.request(Request::UndoStructure, "ed-1").unwrap() else {
        panic!();
    };
    assert!(snap_undo.cells[0].previous_session);
    assert!(!s_disc.results.contains_key(&cell_w.id));

    let (wtx2, _wrx2) = mpsc::channel();
    s_disc.supervisor.worker_generation += 1;
    let gen2 = s_disc.supervisor.worker_generation;
    install_worker(&mut s_disc, FakeWorker::silent(dir.path(), wtx2));
    let rev_w = s_disc.revisions[&cell_w.id];
    s_disc.results.insert(cell_w.id.clone(), rev_w);
    s_disc
        .request(
            Request::Add {
                kind: CellKind::Code,
                source: "y = 2".into(),
                index: None,
                run: None,
            },
            "ed-1",
        )
        .unwrap();
    s_disc.request(Request::UndoStructure, "ed-1").unwrap();
    s_disc.on_worker(gen2, WorkerEvent::Disconnected("idle exit 2".into()));
    let Reply::Snapshot(snap_redo) = s_disc.request(Request::RedoStructure, "ed-1").unwrap() else {
        panic!();
    };
    assert!(snap_redo.cells[0].previous_session);

    // 3. Reopened cell reserves retained result_revision (skipping collision & rejecting u64::MAX).
    let nb_res = dir.path().join("reserved_res.ipynb");
    let mut cell_max = StoredCell::new("x = 'max'".into());
    cell_max.id = "cell-max-res".into();
    cell_max.set_source_revision(u64::MAX - 1);
    cell_max.set_result_revision(u64::MAX);
    let mut cell_skip = StoredCell::new("y = 'five'".into());
    cell_skip.id = "cell-skip-res".into();
    cell_skip.set_source_revision(5);
    cell_skip.set_result_revision(6);
    storage::write_notebook(
        &nb_res,
        &mut Notebook {
            cells: vec![cell_max, cell_skip],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx_r, _rx_r) = mpsc::channel();
    let mut s_res = dummy_session_with(dir.path(), Some(nb_res), tx_r);
    assert_eq!(s_res.highest_reserved_revisions["cell-max-res"], u64::MAX);
    assert!(
        s_res
            .request(
                Request::Edit {
                    cell: "cell-max-res".into(),
                    revision: u64::MAX - 1,
                    source: "x = 'edited'".into(),
                    run: None,
                },
                "ed-1",
            )
            .unwrap_err()
            .message
            .contains("u64::MAX")
    );
    let Reply::Cell(edited_skip) = s_res
        .request(
            Request::Edit {
                cell: "cell-skip-res".into(),
                revision: 5,
                source: "y = 'seven'".into(),
                run: None,
            },
            "ed-1",
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(edited_skip.revision, 7);
    assert_eq!(edited_skip.result_revision, Some(6));

    // 4. Restored 0-output cell with saved result_revision reports previous_session=true;
    //    ClearOutputs resets it to false.
    let nb_empty = storage::absolute(&dir.path().join("empty_prov.tb")).unwrap();
    storage::write_notebook(
        &nb_empty,
        &mut Notebook {
            cells: vec![
                StoredCell::new("if show:\n    print(42)\n".into()),
                StoredCell::new("never_run = 1".into()),
            ],
            ..Notebook::default()
        },
    )
    .unwrap();
    let (tx_e, _rx_e) = mpsc::channel();
    let mut s_empty = dummy_session_with(dir.path(), Some(nb_empty.clone()), tx_e);
    let cid = s_empty.notebook.cells[0].id.clone();
    let run1 = "run-empty".to_owned();
    s_empty.runs.insert(
        run1.clone(),
        RunRecord::new(
            Run {
                id: run1.clone(),
                cell: Some(cid.clone()),
                revision: Some(1),
                source: s_empty.notebook.cells[0].source.clone(),
                actor: "desktop".into(),
                started: true,
                outcome: None,
                outputs: vec![],
                duration_ms: None,
            },
            ActorKind::Editor,
            None,
        ),
    );
    s_empty.queue.active = Some(run1.clone());
    s_empty.finish(&run1, Outcome::Succeeded, PauseReason::RunFailed);
    assert!(!s_empty.snapshot().cells[0].previous_session);
    let saved_empty = s_empty.notebook.clone();

    let fake_outcome = crate::drive::DriveSyncOutcome {
        action: crate::drive::DriveSyncAction::Pulled,
        conflict: false,
        local_path: nb_empty,
        drive: crate::drive::DriveSyncMeta {
            file_id: "f-empty".into(),
            name: "empty_prov.tb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: Some("rev-1".into()),
            state: crate::drive::DriveSyncState::Synced,
            message: None,
        },
        remote: None,
    };
    let _ = s_empty.reload_after_drive_pull(
        saved_empty,
        "a".repeat(64),
        fake_outcome,
        None,
        Some("op-empty".into()),
        "desktop",
    );
    assert!(s_empty.snapshot().cells[0].previous_session);
    assert!(!s_empty.snapshot().cells[1].previous_session);

    s_empty
        .request(Request::ClearOutputs { cell: Some(cid) }, "desktop")
        .unwrap();
    assert!(!s_empty.snapshot().cells[0].previous_session);
}
